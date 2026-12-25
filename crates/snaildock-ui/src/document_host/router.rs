//! Unified `DocumentWorkbench` controller bridging `snaildock-document`, `snaildock-code`,
//! `snaildock-code-gpui`, `snaildock-markdown`, and `snaildock-markdown-gpui` into
//! `ProjectDeckView` across all three hosts (`EmbeddedWorkspace`, `PersistentFilesWindow`,
//! `StandaloneFilePreview`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use gpui::{
    div, prelude::*, px, rgb, AnyElement, ClickEvent, ClipboardItem, Context, Div, FontWeight,
    KeyDownEvent, MouseDownEvent, MouseMoveEvent, SharedString, Window,
};
use snaildock_code::{
    shared_code_engine, IndentStyle, JsonNodeId, LanguageId, LanguageRegistry,
    NavigationConfidence, NavigationTarget, SemanticStatus,
};
use snaildock_code_gpui::{
    render_json_tree_panel, render_outline_panel, render_virtualized_code_list_with_hscroll,
    CodeSurfaceState, CodeTheme, JsonViewTab, PresentationMode,
};
use snaildock_document::{
    AccessMode, CancellationToken, Capabilities, CodeLocation, ConflictState, ContentDigest,
    DocumentId, DocumentScope, DocumentSession, DocumentSource, EditTransaction, ImmutableText,
    LinkTarget, NavigationEntry, NavigationHistory, NewlineStyle, ResourceBudget, Revision,
    ScrollAnchor, SearchOptions, SourceEncoding, SourceSelection, SourceSnapshot, SourceSpan,
    TrustScope, ViewId,
};
use snaildock_markdown::{parse_markdown_snapshot, MarkdownDocumentSnapshot, NodeId};
use snaildock_markdown_gpui::{
    render_markdown_virtual_body, DiagramCamera, MarkdownAction, MarkdownTheme, MarkdownViewState,
};
use snaildock_runtime::FilePreviewKind;
use parking_lot::Mutex;

use crate::deck_view::ProjectDeckView;
use crate::document_host::file_bridge::{
    poll_session_disk_change, reload_session_from_disk, save_session_atomic, save_snapshot_as,
    FileSaveError,
};
use crate::document_host::handoff::{
    apply_restored_handoff_to_session, build_handoff_payloads_with_extras, HandoffV2ViewExtras,
    RestoredHandoffDocument,
};
use crate::document_host::lsp_broker::{semantic_status_short_label, LspBroker};
use crate::document_host::session_store::{DocumentSessionStore, SessionKey};
use crate::document_host::{code_theme_from_palette, markdown_theme_from_palette};
use crate::lightbox::{
    fetch_remote_image_to_cache, is_allowed_remote_image_url, ImageLightboxState,
};
use crate::text_input::{render_single_line_input, InputSurfaceId, TextInputBuffer};
use crate::theme::{hex_with_alpha as ha, ThemePalette};
use crate::workspace::{DeckMode, DeckPreviewMode};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WorkbenchKind {
    #[default]
    None,
    Markdown,
    Code,
    Json,
}

#[derive(Debug, Clone)]
pub enum WorkbenchJumpOutcome {
    SameFile {
        byte: usize,
        label: String,
    },
    OtherFile {
        path: PathBuf,
        line_1based: usize,
        col_1based: usize,
        label: String,
    },
    MultipleTargets {
        targets: Vec<NavigationTarget>,
        label: String,
    },
    ExternalPathNeedsApproval {
        path: PathBuf,
        line_1based: usize,
        col_1based: usize,
        label: String,
    },
    NoneFound(String),
}

#[derive(Debug, Clone)]
pub struct WorkbenchNavLocation {
    pub path: PathBuf,
    pub line_1based: usize,
    pub byte_offset: Option<usize>,
}

pub struct DocumentWorkbench {
    pub view_id: ViewId,
    pub kind: WorkbenchKind,
    pub session_key: Option<SessionKey>,
    pub session: Option<Arc<Mutex<DocumentSession>>>,
    pub alias_lock: Option<Arc<Mutex<()>>>,
    pub observed_revision: Revision,
    pub language_override: Option<LanguageId>,
    pub code_surface: Option<CodeSurfaceState>,
    pub markdown_view: Option<MarkdownViewState>,
    pub navigation_history: NavigationHistory,
    pub find_open: bool,
    pub find_buf: TextInputBuffer,
    pub find_options: SearchOptions,
    pub goto_line_open: bool,
    pub goto_line_buf: TextInputBuffer,
    pub show_outline: bool,
    pub show_language_picker: bool,
    pub show_symbol_jump_picker: bool,
    pub show_lsp_target_picker: bool,
    pub pending_external_jump: Option<(PathBuf, usize, usize)>,
    pub hardlink_warning: bool,
    pub split_sync_enabled: bool,
    pub virtual_snippet_return_path: Option<PathBuf>,
    pub last_lsp_targets: Vec<NavigationTarget>,
    pub last_toast: Option<String>,
    pub last_split_sync_at: Option<Instant>,
    pub markdown_scroll_hook_attached: bool,
    pub pending_remote_images: HashMap<String, PathBuf>,
}

impl Default for DocumentWorkbench {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for DocumentWorkbench {
    fn drop(&mut self) {
        self.detach_session();
    }
}

impl DocumentWorkbench {
    pub fn new() -> Self {
        Self {
            view_id: ViewId::next(),
            kind: WorkbenchKind::None,
            session_key: None,
            session: None,
            alias_lock: None,
            observed_revision: Revision::INITIAL,
            language_override: None,
            code_surface: None,
            markdown_view: None,
            navigation_history: NavigationHistory::new(64),
            find_open: false,
            find_buf: TextInputBuffer::new_single_line(""),
            find_options: SearchOptions::default(),
            goto_line_open: false,
            goto_line_buf: TextInputBuffer::new_single_line(""),
            show_outline: false,
            show_language_picker: false,
            show_symbol_jump_picker: false,
            show_lsp_target_picker: false,
            pending_external_jump: None,
            hardlink_warning: false,
            split_sync_enabled: true,
            virtual_snippet_return_path: None,
            last_lsp_targets: Vec::new(),
            last_toast: None,
            last_split_sync_at: None,
            markdown_scroll_hook_attached: false,
            pending_remote_images: HashMap::new(),
        }
    }

    pub fn is_active(&self) -> bool {
        self.kind != WorkbenchKind::None && self.session.is_some()
    }

    pub fn attached_view_count(&self) -> usize {
        self.session_key
            .as_ref()
            .map(|k| DocumentSessionStore::global().attached_view_count(k))
            .unwrap_or(0)
    }

    pub fn detach_session(&mut self) {
        // Notify LSP broker of document close before releasing the session!
        if let (Some(ref sess_arc), Some(ref surf)) = (&self.session, &self.code_surface) {
            let g = sess_arc.lock();
            if let Some(id) = g.source.file_identity() {
                LspBroker::global().did_close(&g.current, &id.canonical_path, &surf.language);
            }
        }
        if let Some(key) = self.session_key.take() {
            DocumentSessionStore::global().detach_view(&key, self.view_id);
        }
        self.session = None;
        self.alias_lock = None;
        self.code_surface = None;
        self.markdown_view = None;
        self.kind = WorkbenchKind::None;
        self.language_override = None;
        self.last_lsp_targets.clear();
        self.hardlink_warning = false;
        self.show_language_picker = false;
        self.show_symbol_jump_picker = false;
        self.show_lsp_target_picker = false;
        self.pending_external_jump = None;
        self.virtual_snippet_return_path = None;
        self.markdown_scroll_hook_attached = false;
    }

    /// Open a read-only virtual in-memory `CodeSurface` for an embedded Markdown code block
    /// ("独立阅读" — Doc 05 §8.13) with a one-click return path back to the originating Markdown file.
    pub fn open_virtual_snippet(
        &mut self,
        language: LanguageId,
        content: String,
        title: String,
        return_path: Option<PathBuf>,
        wrap: bool,
    ) {
        self.detach_session();
        let doc_id = DocumentId::next();
        let scope = DocumentScope::standalone(None, TrustScope::Untrusted);
        let snap = Arc::new(SourceSnapshot::from_utf8(
            doc_id,
            scope.clone(),
            Revision::INITIAL,
            content,
        ));
        let sess = DocumentSession::new(
            DocumentSource::InMemory {
                id: snaildock_document::SnippetId::next(),
                label: title,
            },
            (*snap).clone(),
            None,
            Capabilities::read_only("virtual_code_snippet"),
        );
        let budget = DocumentSessionStore::global().budget();
        let cancel = CancellationToken::new();
        let analysis =
            Arc::new(shared_code_engine().analyze(&snap, language.clone(), budget, &cancel));
        let mut surface = CodeSurfaceState::new(
            self.view_id,
            PresentationMode::Standalone,
            Arc::clone(&snap),
            language.clone(),
            analysis,
        );
        surface.wrap = wrap;
        surface.show_outline = self.show_outline;
        surface.semantic_status = SemanticStatus::NotConfigured;
        if language.is_json() {
            surface.json_tab = JsonViewTab::Raw;
        }
        surface.rebuild_display_map();
        self.kind = if language.is_json() {
            WorkbenchKind::Json
        } else {
            WorkbenchKind::Code
        };
        self.session = Some(Arc::new(Mutex::new(sess)));
        self.observed_revision = snap.revision;
        self.code_surface = Some(surface);
        self.markdown_view = None;
        self.virtual_snippet_return_path = return_path;
    }

    /// Determine whether a `FilePreviewKind` is handled by the unified native Document Workbench.
    pub fn handles_kind(kind: FilePreviewKind, viewing_diff: bool, deck_mode: DeckMode) -> bool {
        if viewing_diff || deck_mode != DeckMode::Files {
            return false;
        }
        matches!(
            kind,
            FilePreviewKind::Markdown
                | FilePreviewKind::Code
                | FilePreviewKind::Json
                | FilePreviewKind::Html
                | FilePreviewKind::Svg
                | FilePreviewKind::Csv
        )
    }

    /// Open (or attach to existing shared) `DocumentSession` for a file.
    #[allow(clippy::too_many_arguments)]
    pub fn open_file(
        &mut self,
        file_path: &Path,
        authorized_root: Option<&Path>,
        preview_kind: FilePreviewKind,
        trust: TrustScope,
        truncation_note: &str,
        wrap: bool,
        avail_width: f32,
    ) -> bool {
        let target_kind = match preview_kind {
            FilePreviewKind::Markdown => WorkbenchKind::Markdown,
            FilePreviewKind::Json => WorkbenchKind::Json,
            FilePreviewKind::Code
            | FilePreviewKind::Html
            | FilePreviewKind::Svg
            | FilePreviewKind::Csv => WorkbenchKind::Code,
            _ => {
                self.detach_session();
                return false;
            }
        };

        let store = DocumentSessionStore::global();
        let next_key = SessionKey::from_paths(authorized_root, file_path);
        let same_session = self.session_key.as_ref() == Some(&next_key) && self.session.is_some();

        if !same_session {
            self.detach_session();
            let attached = store.open_or_attach(
                self.view_id,
                file_path,
                authorized_root,
                trust,
                truncation_note,
            );
            if attached.is_binary {
                store.detach_view(&attached.key, self.view_id);
                return false;
            }
            self.session_key = Some(attached.key);
            self.session = Some(attached.session);
            self.alias_lock = Some(attached.alias_lock);
            self.hardlink_warning = attached.hardlink_warning;
        }

        self.kind = target_kind;
        self.language_override = None;
        self.show_language_picker = false;
        self.show_symbol_jump_picker = false;
        self.show_lsp_target_picker = false;
        self.pending_external_jump = None;
        self.virtual_snippet_return_path = None;
        self.last_lsp_targets.clear();

        let Some(sess_arc) = self.session.clone() else {
            return false;
        };
        let snapshot = Arc::clone(&sess_arc.lock().current);
        self.observed_revision = snapshot.revision;

        let registry = LanguageRegistry::builtin();
        let detected_lang = match target_kind {
            WorkbenchKind::Json => LanguageId::Json,
            WorkbenchKind::Markdown => LanguageId::Markdown,
            WorkbenchKind::Code => {
                let first_chunk = snapshot.text.as_str();
                registry.detect(None, Some(file_path), Some(first_chunk.as_ref()))
            }
            WorkbenchKind::None => LanguageId::PlainText,
        };

        let budget = store.budget();
        let cancel = CancellationToken::new();
        let engine = shared_code_engine();
        let analysis = Arc::new(engine.analyze(&snapshot, detected_lang.clone(), budget, &cancel));

        let mut surface = CodeSurfaceState::new(
            self.view_id,
            PresentationMode::Standalone,
            Arc::clone(&snapshot),
            detected_lang.clone(),
            analysis,
        );
        surface.wrap = wrap;
        surface.show_outline = self.show_outline;
        surface.semantic_status = LspBroker::global().status_for_scope(trust, &detected_lang);
        if target_kind == WorkbenchKind::Json {
            // Doc 05 §7.1: JSON defaults to lossless Raw view; users explicitly choose Pretty or Tree.
            surface.json_tab = JsonViewTab::Raw;
        }
        surface.rebuild_display_map();
        self.code_surface = Some(surface);

        if target_kind == WorkbenchKind::Markdown {
            let md_doc = Arc::new(parse_markdown_snapshot(Arc::clone(&snapshot), &budget));
            let mut md_view = MarkdownViewState::new(
                self.view_id,
                md_doc,
                Some(file_path.to_path_buf()),
                authorized_root.map(Path::to_path_buf),
            );
            md_view.code_wrap = wrap;
            let eff_w = avail_width.max(360.0);
            if (eff_w - md_view.last_avail_width).abs() > 1.0 {
                md_view.rebuild_projection_preserving_anchor(eff_w);
            }
            self.markdown_view = Some(md_view);
            self.markdown_scroll_hook_attached = false;
        } else {
            self.markdown_view = None;
            self.markdown_scroll_hook_attached = false;
        }

        if self.find_open && !self.find_buf.as_str().is_empty() {
            self.run_find();
        }
        true
    }

    /// Synchronize local `CodeSurfaceState` and `MarkdownViewState` whenever the shared
    /// `DocumentSession` revision has changed (including edits from another window!).
    pub fn sync_from_session_if_changed(&mut self, avail_width: f32) -> bool {
        let Some(sess_arc) = self.session.clone() else {
            return false;
        };
        let snapshot = Arc::clone(&sess_arc.lock().current);
        if snapshot.revision == self.observed_revision {
            return false;
        }
        self.observed_revision = snapshot.revision;
        self.rebuild_views_for_snapshot(snapshot, avail_width);
        true
    }

    fn rebuild_views_for_snapshot(&mut self, snapshot: Arc<SourceSnapshot>, avail_width: f32) {
        let budget = DocumentSessionStore::global().budget();
        let cancel = CancellationToken::new();
        let engine = shared_code_engine();

        if let Some(ref mut surf) = self.code_surface {
            let lang = self
                .language_override
                .clone()
                .unwrap_or_else(|| surf.language.clone());
            let analysis = Arc::new(engine.analyze(&snapshot, lang.clone(), budget, &cancel));
            surf.update_snapshot(Arc::clone(&snapshot), lang, analysis, &budget);
        }
        if self.kind == WorkbenchKind::Markdown {
            let md_doc = Arc::new(parse_markdown_snapshot(snapshot, &budget));
            if let Some(ref mut mv) = self.markdown_view {
                mv.replace_document(md_doc, avail_width.max(360.0), true);
            }
        }
    }

    pub fn is_dirty(&self) -> bool {
        self.session.as_ref().is_some_and(|s| s.lock().is_dirty())
    }

    pub fn has_conflict(&self) -> bool {
        self.session
            .as_ref()
            .is_some_and(|s| s.lock().has_conflict())
    }

    pub fn conflict_state(&self) -> ConflictState {
        self.session
            .as_ref()
            .map(|s| s.lock().conflict.clone())
            .unwrap_or(ConflictState::None)
    }

    pub fn access_mode(&self) -> AccessMode {
        self.session
            .as_ref()
            .map(|s| s.lock().access)
            .unwrap_or(AccessMode::ReadOnly)
    }

    pub fn readonly_reason(&self) -> Option<String> {
        self.session
            .as_ref()
            .and_then(|s| s.lock().capabilities.readonly_reason.clone())
    }

    pub fn is_writable(&self) -> bool {
        self.session.as_ref().is_some_and(|s| s.lock().can_edit())
            && !snaildock_runtime::is_tier2_shadow_readonly()
    }

    pub fn current_text_string(&self) -> String {
        self.session
            .as_ref()
            .map(|s| s.lock().current.text.as_str().into_owned())
            .unwrap_or_default()
    }

    pub fn current_markdown_doc(&self) -> Option<Arc<MarkdownDocumentSnapshot>> {
        self.markdown_view.as_ref().map(|m| Arc::clone(&m.doc))
    }

    pub fn set_language_override(&mut self, lang: LanguageId) {
        self.language_override = Some(lang.clone());
        self.show_language_picker = false;
        let Some(sess_arc) = self.session.clone() else {
            return;
        };
        let snapshot = Arc::clone(&sess_arc.lock().current);
        let budget = DocumentSessionStore::global().budget();
        let cancel = CancellationToken::new();
        let analysis =
            Arc::new(shared_code_engine().analyze(&snapshot, lang.clone(), budget, &cancel));
        if let Some(ref mut surf) = self.code_surface {
            let trust = snapshot.scope.trust;
            surf.semantic_status = LspBroker::global().status_for_scope(trust, &lang);
            surf.update_snapshot(snapshot, lang, analysis, &budget);
        }
    }

    pub fn set_wrap(&mut self, wrap: bool) {
        if let Some(ref mut surf) = self.code_surface {
            surf.wrap = wrap;
            surf.rebuild_display_map();
        }
        if let Some(ref mut mv) = self.markdown_view {
            mv.code_wrap = wrap;
            mv.rebuild_projection_preserving_anchor(mv.last_avail_width);
        }
    }

    pub fn set_git_line_marks(&mut self, marks: Arc<HashMap<usize, char>>) {
        if let Some(ref mut surf) = self.code_surface {
            surf.git_line_marks = marks;
        }
    }

    pub fn set_editable_mode(&mut self, editable: bool) {
        let writable = self.is_writable();
        if let Some(ref mut surf) = self.code_surface {
            surf.editable_mode = editable && writable;
        }
    }

    pub fn poll_disk_change(
        &mut self,
        _authorized_root: Option<&Path>,
        _truncation_note: &str,
        avail_width: f32,
    ) -> bool {
        let Some(sess_arc) = self.session.clone() else {
            return false;
        };
        let changed = {
            let mut g = sess_arc.lock();
            poll_session_disk_change(&mut g)
        };
        if changed {
            self.sync_from_session_if_changed(avail_width);
            true
        } else {
            false
        }
    }

    pub fn reload_from_disk(
        &mut self,
        authorized_root: Option<&Path>,
        truncation_note: &str,
        avail_width: f32,
    ) -> bool {
        let Some(sess_arc) = self.session.clone() else {
            return false;
        };
        let new_snap = {
            let mut g = sess_arc.lock();
            reload_session_from_disk(&mut g, authorized_root, truncation_note)
        };
        let Some(new_snap) = new_snap else {
            return false;
        };
        self.observed_revision = new_snap.revision;
        self.rebuild_views_for_snapshot(new_snap, avail_width);
        true
    }

    /// Single-writer atomic save through `file_bridge::save_session_atomic`.
    pub fn save(&mut self, force_overwrite: bool) -> Result<String, FileSaveError> {
        let Some(sess_arc) = self.session.clone() else {
            return Err(FileSaveError::NoBackingPath);
        };
        let Some(lock_arc) = self.alias_lock.clone() else {
            return Err(FileSaveError::NoBackingPath);
        };
        let (hardlink_warn, saved_snap, saved_path) = {
            let mut g = sess_arc.lock();
            let (_, hl) = save_session_atomic(&mut g, &lock_arc, force_overwrite)?;
            let p = g.source.file_identity().map(|id| id.canonical_path.clone());
            (hl, Arc::clone(&g.current), p)
        };
        if let (Some(path), Some(ref surf)) = (saved_path, &self.code_surface) {
            LspBroker::global().did_save(&saved_snap, &path, &surf.language);
        }
        let msg = if hardlink_warn {
            "✓ 已原子保存（提示：该文件存在硬链接，原子替换已断开旧硬链接）".to_string()
        } else {
            "✓ 已保存文档".to_string()
        };
        Ok(msg)
    }

    /// Explicit "Save As" creating a sibling copy without modifying the original file (Doc 05 §10).
    pub fn save_as_copy(&self, suffix: &str) -> Result<PathBuf, FileSaveError> {
        let Some(ref sess_arc) = self.session else {
            return Err(FileSaveError::NoBackingPath);
        };
        let (snap, orig_path) = {
            let g = sess_arc.lock();
            let p = g
                .source
                .file_identity()
                .map(|id| id.canonical_path.clone())
                .ok_or(FileSaveError::NoBackingPath)?;
            (Arc::clone(&g.current), p)
        };
        let target = non_colliding_sibling_path(&orig_path, suffix);
        save_snapshot_as(&snap, &target)?;
        Ok(target)
    }

    /// Explicit "Save Pretty As" exporting formatted JSON to a sibling file (32 MiB Save As cap).
    pub fn save_pretty_json_as(&self) -> Result<PathBuf, FileSaveError> {
        let Some(ref sess_arc) = self.session else {
            return Err(FileSaveError::NoBackingPath);
        };
        let Some(ref surf) = self.code_surface else {
            return Err(FileSaveError::NoBackingPath);
        };
        let Some(ref pretty_snap) = surf.json_pretty_snapshot else {
            return Err(FileSaveError::ReadOnly("json_pretty_unavailable".into()));
        };
        let orig_path = {
            let g = sess_arc.lock();
            g.source
                .file_identity()
                .map(|id| id.canonical_path.clone())
                .ok_or(FileSaveError::NoBackingPath)?
        };
        let mut export_snap = (**pretty_snap).clone();
        export_snap.encoding = surf.snapshot.encoding;
        let target = non_colliding_sibling_path(&orig_path, "formatted");
        save_snapshot_as(&export_snap, &target)?;
        Ok(target)
    }

    /// Apply a single atomic edit transaction directly to the shared `DocumentSession`.
    pub fn apply_session_edit(
        &mut self,
        range: SourceSpan,
        replacement: impl Into<String>,
        selection_after: SourceSelection,
        label: &'static str,
        avail_width: f32,
    ) -> Result<(), String> {
        let Some(sess_arc) = self.session.clone() else {
            return Err("无活动文档会话".into());
        };
        let new_snap = {
            let mut g = sess_arc.lock();
            let base_rev = g.revision();
            let mut tx = EditTransaction::single(base_rev, range, replacement);
            tx.label = Some(label.to_string());
            g.apply_transaction(tx).map_err(|e| e.to_string())?;
            Arc::clone(&g.current)
        };
        self.observed_revision = new_snap.revision;
        self.rebuild_views_for_snapshot(new_snap, avail_width);
        if let Some(ref mut surf) = self.code_surface {
            let max_b = surf.snapshot.byte_len();
            surf.selection = selection_after.clamp(max_b);
            surf.reveal_source_byte(surf.selection.focus);
        }
        Ok(())
    }

    pub fn undo(&mut self, avail_width: f32) -> bool {
        let Some(sess_arc) = self.session.clone() else {
            return false;
        };
        let res = {
            let mut g = sess_arc.lock();
            match g.undo() {
                Ok(Some((_, edit_map))) => Some((Arc::clone(&g.current), edit_map)),
                _ => None,
            }
        };
        if let Some((snap, edit_map)) = res {
            self.observed_revision = snap.revision;
            self.rebuild_views_for_snapshot(snap, avail_width);
            if let Some(ref mut surf) = self.code_surface {
                let mapped = surf
                    .selection
                    .map_through(&edit_map)
                    .clamp(surf.snapshot.byte_len());
                surf.selection = mapped;
                surf.reveal_source_byte(mapped.focus);
            }
            return true;
        }
        false
    }

    pub fn redo(&mut self, avail_width: f32) -> bool {
        let Some(sess_arc) = self.session.clone() else {
            return false;
        };
        let res = {
            let mut g = sess_arc.lock();
            match g.redo() {
                Ok(Some((_, edit_map))) => Some((Arc::clone(&g.current), edit_map)),
                _ => None,
            }
        };
        if let Some((snap, edit_map)) = res {
            self.observed_revision = snap.revision;
            self.rebuild_views_for_snapshot(snap, avail_width);
            if let Some(ref mut surf) = self.code_surface {
                let mapped = surf
                    .selection
                    .map_through(&edit_map)
                    .clamp(surf.snapshot.byte_len());
                surf.selection = mapped;
                surf.reveal_source_byte(mapped.focus);
            }
            return true;
        }
        false
    }

    /// Toggle a Markdown task checkbox `[ ]` ↔ `[x]` directly in the shared `DocumentSession`
    /// as a single undoable transaction (works directly from Preview or Split!).
    pub fn toggle_markdown_task_checkbox(
        &mut self,
        item_span: SourceSpan,
        currently_checked: bool,
        avail_width: f32,
    ) -> Result<(), String> {
        let Some(sess_arc) = self.session.clone() else {
            return Err("无活动文档".into());
        };
        let (target_span, replacement) = {
            let g = sess_arc.lock();
            let snap = &g.current;
            let clamped = SourceSpan::new(
                snap.text.snap_byte_floor(item_span.start),
                snap.text.snap_byte_ceil(item_span.end),
            );
            let slice = snap.text.slice_bytes(clamped);
            let needle_pos = slice
                .find("[ ]")
                .or_else(|| slice.find("[x]"))
                .or_else(|| slice.find("[X]"))
                .ok_or_else(|| "未找到任务复选框标记".to_string())?;
            let abs = clamped.start + needle_pos;
            let rep = if currently_checked { "[ ]" } else { "[x]" };
            (SourceSpan::new(abs, abs + 3), rep.to_string())
        };
        self.apply_session_edit(
            target_span,
            replacement,
            SourceSelection::caret(target_span.start),
            "toggle_task_checkbox",
            avail_width,
        )
    }

    /// Explicitly apply lossless JSON Pretty formatting to the draft buffer as ONE undoable
    /// transaction (Doc 05 §7.2: NEVER writes to disk automatically, checks conflict + noop + revision + budget + RO!).
    pub fn apply_json_pretty_to_draft(&mut self, avail_width: f32) -> Result<String, String> {
        if !self.is_writable() {
            return Err("只读文档无法应用格式化到草稿".into());
        }
        if self.has_conflict() {
            return Err("文档存在外部冲突，请先解决冲突后再应用格式化".into());
        }
        let Some(ref surf) = self.code_surface else {
            return Err("JSON 视图未就绪".into());
        };
        let Some(proposal) = surf.json_proposal.clone() else {
            return Err("当前 JSON 存在语法错误或超出格式化上限，无法应用".into());
        };
        if proposal.is_noop {
            return Ok("当前 JSON 已符合目标缩进格式，无需变更".into());
        }
        if !proposal.can_apply_to_draft
            || proposal.formatted_text.len() > ResourceBudget::default().max_edit_buffer_bytes
        {
            return Err(proposal
                .apply_disabled_reason
                .clone()
                .unwrap_or_else(|| "格式化结果超出应用预算，无法应用到草稿（可使用另存 Pretty）".into()));
        }
        let Some(sess_arc) = self.session.clone() else {
            return Err("无活动文档会话".into());
        };
        let (cur_rev, cur_len) = {
            let g = sess_arc.lock();
            (g.revision(), g.current.byte_len())
        };
        if cur_rev != proposal.base_revision {
            return Err("文档内容已变化，请刷新后再应用格式化".into());
        }
        self.apply_session_edit(
            SourceSpan::new(0, cur_len),
            proposal.formatted_text.clone(),
            SourceSelection::caret(0),
            "apply_json_pretty",
            avail_width,
        )?;
        if let Some(ref mut surf) = self.code_surface {
            surf.json_tab = JsonViewTab::Raw;
        }
        Ok("✓ 已将无损格式化内容应用到草稿（未写盘，⌘S 保存，⌘Z 可一键撤销）".into())
    }

    /// Handle editing keystrokes directly on the shared `DocumentSession` when in editable mode.
    /// Strictly blocks mutations (`Cmd+Z`, `Cmd+X` deletion, typing) in Read-only mode & JSON Pretty!
    pub fn handle_editor_key_down(
        &mut self,
        ev: &KeyDownEvent,
        avail_width: f32,
        cx: &mut Context<ProjectDeckView>,
    ) -> bool {
        let (key, mods) = (ev.keystroke.key.as_str(), &ev.keystroke.modifiers);
        let cmd = mods.platform;
        let shift = mods.shift;
        let alt = mods.alt;

        let can_edit_surface = self.is_writable()
            && self
                .code_surface
                .as_ref()
                .is_some_and(|s| s.editable_mode && !s.is_showing_json_pretty());

        if cmd && key.eq_ignore_ascii_case("z") {
            if !can_edit_surface {
                return false;
            }
            return if shift {
                self.redo(avail_width)
            } else {
                self.undo(avail_width)
            };
        }
        if cmd && key.eq_ignore_ascii_case("x") {
            if let Some(sel_txt) = self.copy_selected_text(true) {
                cx.write_to_clipboard(ClipboardItem::new_string(sel_txt));
                if can_edit_surface {
                    let _ = self.delete_selection_or_char(false, avail_width);
                }
                return true;
            }
            return false;
        }

        // Cursor navigation (works in both Read and Edit modes!)
        match key {
            "left" | "right" | "up" | "down" | "home" | "end" => {
                return self.move_caret(key, shift, cmd || alt);
            }
            _ => {}
        }

        if !can_edit_surface {
            return false;
        }

        match key {
            "backspace" => {
                let _ = self.delete_selection_or_char(false, avail_width);
                true
            }
            "delete" => {
                let _ = self.delete_selection_or_char(true, avail_width);
                true
            }
            "enter" => {
                let _ = self.insert_text_at_selection("\n", avail_width);
                true
            }
            "tab" => {
                let _ = self.insert_text_at_selection("    ", avail_width);
                true
            }
            _ => {
                if !cmd && !mods.control {
                    if let Some(ref kc) = ev.keystroke.key_char {
                        if !kc.is_empty() && !kc.chars().all(|c| c.is_control()) {
                            let _ = self.insert_text_at_selection(kc, avail_width);
                            return true;
                        }
                    }
                }
                false
            }
        }
    }

    pub fn insert_text_at_selection(&mut self, text: &str, avail_width: f32) -> Result<(), String> {
        if !self.is_writable() {
            return Err("只读模式禁止修改".into());
        }
        let sel = self
            .code_surface
            .as_ref()
            .map(|s| s.selection)
            .unwrap_or_else(|| SourceSelection::caret(0));
        let range = sel.range();
        let next_caret = range.start + text.len();
        self.apply_session_edit(
            range,
            text.to_string(),
            SourceSelection::caret(next_caret),
            "insert_text",
            avail_width,
        )
    }

    fn delete_selection_or_char(&mut self, forward: bool, avail_width: f32) -> Result<(), String> {
        let Some(ref surf) = self.code_surface else {
            return Ok(());
        };
        let snap = &surf.snapshot;
        let sel = surf.selection;
        let range = if !sel.is_empty() {
            sel.range()
        } else if forward {
            let start = sel.focus;
            if start >= snap.byte_len() {
                return Ok(());
            }
            let next = next_char_byte(&snap.text, start);
            SourceSpan::new(start, next)
        } else {
            let end = sel.focus;
            if end == 0 {
                return Ok(());
            }
            let prev = prev_char_byte(&snap.text, end);
            SourceSpan::new(prev, end)
        };
        self.apply_session_edit(
            range,
            String::new(),
            SourceSelection::caret(range.start),
            "delete",
            avail_width,
        )
    }

    fn move_caret(&mut self, key: &str, extend: bool, line_edge: bool) -> bool {
        let Some(ref mut surf) = self.code_surface else {
            return false;
        };
        let snap = Arc::clone(&surf.snapshot);
        let focus = surf.selection.focus.min(snap.byte_len());
        let next_focus = match key {
            "left" => {
                if line_edge {
                    let lc = snap.lines.byte_to_line_col_utf8(focus);
                    snap.lines.line_start_byte(lc.line)
                } else {
                    prev_char_byte(&snap.text, focus)
                }
            }
            "right" => {
                if line_edge {
                    let lc = snap.lines.byte_to_line_col_utf8(focus);
                    snap.lines.line_content_span(lc.line, &snap.text).end
                } else {
                    next_char_byte(&snap.text, focus)
                }
            }
            "home" => {
                let lc = snap.lines.byte_to_line_col_utf8(focus);
                snap.lines.line_start_byte(lc.line)
            }
            "end" => {
                let lc = snap.lines.byte_to_line_col_utf8(focus);
                snap.lines.line_content_span(lc.line, &snap.text).end
            }
            "up" => {
                let lc = snap.lines.byte_to_line_col_utf8(focus);
                if lc.line == 0 {
                    0
                } else {
                    let prev_span = snap.lines.line_content_span(lc.line - 1, &snap.text);
                    let target = (prev_span.start + lc.col).min(prev_span.end);
                    snap.text.snap_byte_floor(target)
                }
            }
            "down" => {
                let lc = snap.lines.byte_to_line_col_utf8(focus);
                if lc.line + 1 >= snap.line_count() {
                    snap.byte_len()
                } else {
                    let next_span = snap.lines.line_content_span(lc.line + 1, &snap.text);
                    let target = (next_span.start + lc.col).min(next_span.end);
                    snap.text.snap_byte_floor(target)
                }
            }
            _ => return false,
        };
        if extend {
            surf.selection.focus = next_focus;
        } else {
            surf.selection = SourceSelection::caret(next_focus);
        }
        surf.reveal_source_byte(next_focus);
        true
    }

    pub fn set_ime_preedit(&mut self, preedit: String) {
        if let Some(ref mut surf) = self.code_surface {
            surf.ime_preedit = preedit;
        }
    }

    pub fn run_find(&mut self) {
        let q = self.find_buf.as_str().to_string();
        if let Some(ref mut surf) = self.code_surface {
            surf.search_query = q.clone();
            surf.search_options = self.find_options.clone();
            surf.run_search();
        }
        if let Some(ref mut mv) = self.markdown_view {
            mv.search_query = q;
            mv.search_options = self.find_options.clone();
            mv.run_search();
        }
    }

    pub fn step_find(&mut self, forward: bool, in_markdown_preview: bool) {
        if in_markdown_preview {
            if let Some(ref mut mv) = self.markdown_view {
                mv.step_search(forward);
            }
        } else if let Some(ref mut surf) = self.code_surface {
            surf.step_search(forward);
        }
    }

    pub fn find_status_label(&self, in_markdown_preview: bool) -> String {
        let q = self.find_buf.as_str();
        if q.is_empty() {
            return String::new();
        }
        if in_markdown_preview {
            if let Some(ref mv) = self.markdown_view {
                let n = mv.search_matches.len();
                return if n == 0 {
                    "0 处匹配".into()
                } else {
                    format!("{}/{}", mv.active_search_idx + 1, n)
                };
            }
        }
        if let Some(ref surf) = self.code_surface {
            if let Some(ref sr) = surf.search_result {
                let n = sr.matches.len();
                return if n == 0 {
                    "0 处匹配".into()
                } else if sr.truncated {
                    format!("{}/{}+", surf.active_match_idx + 1, n)
                } else {
                    format!("{}/{}", surf.active_match_idx + 1, n)
                };
            }
        }
        "0 处匹配".into()
    }

    pub fn submit_goto_line(&mut self) -> bool {
        let raw = self.goto_line_buf.as_str().trim();
        let (line_str, col_str) = raw.split_once(':').unwrap_or((raw, "1"));
        let Ok(line) = line_str.trim().parse::<usize>() else {
            return false;
        };
        let col = col_str.trim().parse::<usize>().unwrap_or(1);
        self.push_current_nav_entry("goto_line");
        if let Some(ref mut surf) = self.code_surface {
            surf.reveal_line_col(line.max(1), col.max(1));
        }
        if let Some(ref mut mv) = self.markdown_view {
            mv.scroll_to_source_line(line.max(1));
        }
        self.goto_line_open = false;
        true
    }

    pub fn reveal_line_range(&mut self, start_line_1based: usize) {
        if let Some(ref mut surf) = self.code_surface {
            surf.reveal_line_col(start_line_1based.max(1), 1);
        }
        if let Some(ref mut mv) = self.markdown_view {
            mv.scroll_to_source_line(start_line_1based.max(1));
        }
    }

    pub fn copy_selected_text(&self, prefer_source: bool) -> Option<String> {
        if self.kind == WorkbenchKind::Markdown && !prefer_source {
            if let Some(ref mv) = self.markdown_view {
                if let Some(sel) = mv.copy_selection(false) {
                    return Some(sel);
                }
            }
        }
        self.code_surface
            .as_ref()
            .and_then(|s| s.selected_active_text())
    }

    pub fn select_all(&mut self, in_markdown_preview: bool) {
        if in_markdown_preview {
            if let Some(ref mut mv) = self.markdown_view {
                mv.select_all();
                return;
            }
        }
        if let Some(ref mut surf) = self.code_surface {
            surf.select_all_source();
        }
    }

    pub fn push_current_nav_entry_public(&mut self, label: &str) {
        self.push_current_nav_entry(label);
    }

    /// Copy `relative_path:line` reference at current cursor.
    pub fn copy_file_line_reference(&self, rel_path: &str) -> String {
        let line_1based = self
            .code_surface
            .as_ref()
            .map(|s| {
                s.snapshot
                    .lines
                    .byte_to_line_col_utf8(s.selection.focus)
                    .display_line()
            })
            .unwrap_or(1);
        format!("{rel_path}:{line_1based}")
    }

    fn push_current_nav_entry(&mut self, label: &str) {
        let Some(ref sess_arc) = self.session else {
            return;
        };
        let byte = if self.kind == WorkbenchKind::Markdown {
            self.markdown_view
                .as_ref()
                .map(|m| m.scroll_anchor.byte)
                .or_else(|| self.code_surface.as_ref().map(|s| s.selection.focus))
                .unwrap_or(0)
        } else {
            self.code_surface
                .as_ref()
                .map(|s| s.selection.focus)
                .unwrap_or(0)
        };
        let g = sess_arc.lock();
        let line_1based = g
            .current
            .lines
            .byte_to_line_col_utf8(byte)
            .display_line();
        let entry = NavigationEntry {
            location: CodeLocation {
                scope: g.scope.clone(),
                source: g.source.clone(),
                span: SourceSpan::point(byte),
                revision_hint: Some(g.revision()),
            },
            anchor: ScrollAnchor::at_byte(byte),
            label: Some(format!("{label}@L{line_1based}")),
        };
        self.navigation_history.push(entry);
    }

    /// Resolve and jump to a specific `NavigationTarget`, checking workspace root authorization
    /// before opening external files (Doc 05 §10 / Doc 06 §4.2).
    pub fn jump_to_navigation_target(
        &mut self,
        target: &NavigationTarget,
        allow_external: bool,
    ) -> WorkbenchJumpOutcome {
        let Some(sess_arc) = self.session.clone() else {
            return WorkbenchJumpOutcome::NoneFound("无活动文档".into());
        };
        let (cur_path, auth_root) = {
            let g = sess_arc.lock();
            let cur = g
                .source
                .file_identity()
                .map(|id| id.canonical_path.clone());
            let root = g.scope.root_path().map(Path::to_path_buf);
            (cur, root)
        };
        let Some(cur_path) = cur_path else {
            return WorkbenchJumpOutcome::NoneFound("当前文档无磁盘路径".into());
        };
        let Some(ref surf) = self.code_surface else {
            return WorkbenchJumpOutcome::NoneFound("当前视图不支持跳转定义".into());
        };
        let snap = Arc::clone(&surf.snapshot);
        let lang = surf.language.clone();
        let pos_enc = LspBroker::global().negotiated_position_encoding(&snap, &lang);

        let same_file = target.path == cur_path
            || std::fs::canonicalize(&target.path).ok().as_ref() == Some(&cur_path);

        let conf = match target.confidence {
            NavigationConfidence::SemanticLsp => "LSP",
            NavigationConfidence::SyntaxCandidate => "语法候选",
        };
        let label = format!("已跳转至定义 ({conf})");

        if !same_file && !allow_external {
            if let Some(ref root) = auth_root {
                let canon_root =
                    std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
                let canon_target = std::fs::canonicalize(&target.path)
                    .unwrap_or_else(|_| target.path.clone());
                if !canon_target.starts_with(&canon_root) {
                    self.pending_external_jump =
                        Some((canon_target.clone(), target.line + 1, target.col + 1));
                    return WorkbenchJumpOutcome::ExternalPathNeedsApproval {
                        path: canon_target,
                        line_1based: target.line + 1,
                        col_1based: target.col + 1,
                        label: format!("目标位于工作区外（{conf}），请确认只读打开"),
                    };
                }
            }
        }

        self.show_lsp_target_picker = false;
        self.pending_external_jump = None;
        self.push_current_nav_entry("before_goto_def");

        if same_file {
            let target_byte = if !target.span.is_empty() || target.span.start > 0 {
                target.span.start.min(snap.byte_len())
            } else {
                snap.lines.line_col_to_byte(
                    snaildock_document::LineCol::new(target.line, target.col),
                    &snap.text,
                    pos_enc,
                )
            };
            if let Some(ref mut surf) = self.code_surface {
                surf.reveal_source_byte(target_byte);
            }
            self.push_current_nav_entry("goto_def_target");
            WorkbenchJumpOutcome::SameFile {
                byte: target_byte,
                label,
            }
        } else {
            WorkbenchJumpOutcome::OtherFile {
                path: target.path.clone(),
                line_1based: target.line + 1,
                col_1based: target.col + 1,
                label,
            }
        }
    }

    /// Execute F12 / Cmd+Click Go-to-Definition through `LspBroker` with multi-target picker
    /// and external-path read-only confirmation gate.
    pub fn goto_definition_at_cursor(&mut self) -> WorkbenchJumpOutcome {
        let Some(sess_arc) = self.session.clone() else {
            return WorkbenchJumpOutcome::NoneFound("无活动文档".into());
        };
        let Some(cur_path) = sess_arc
            .lock()
            .source
            .file_identity()
            .map(|id| id.canonical_path.clone())
        else {
            return WorkbenchJumpOutcome::NoneFound("当前文档无磁盘路径".into());
        };
        let Some(ref mut surf) = self.code_surface else {
            return WorkbenchJumpOutcome::NoneFound("当前视图不支持跳转定义".into());
        };
        let snap = Arc::clone(&surf.snapshot);
        let lang = surf.language.clone();
        let anal = Arc::clone(&surf.analysis);
        let byte = surf.selection.focus;
        let cancel = CancellationToken::new();

        let (targets, status) =
            LspBroker::global().goto_definition(&snap, &cur_path, &lang, &anal, byte, &cancel);
        surf.semantic_status = status.clone();
        self.last_lsp_targets = targets.clone();

        if targets.is_empty() {
            self.show_lsp_target_picker = false;
            return WorkbenchJumpOutcome::NoneFound(format!(
                "未找到符号定义（{}）",
                semantic_status_short_label(&status)
            ));
        }
        if targets.len() > 1 {
            self.show_lsp_target_picker = true;
            return WorkbenchJumpOutcome::MultipleTargets {
                label: format!("找到 {} 个候选定义，请选择跳转目标", targets.len()),
                targets,
            };
        }

        let first = targets[0].clone();
        self.jump_to_navigation_target(&first, false)
    }

    pub fn navigate_history(&mut self, back: bool) -> Option<WorkbenchNavLocation> {
        let entry = if back {
            self.navigation_history.go_back()?.clone()
        } else {
            self.navigation_history.go_forward()?.clone()
        };
        let path = entry
            .location
            .source
            .file_identity()?
            .canonical_path
            .clone();
        let parsed_line = entry
            .label
            .as_deref()
            .and_then(|l| l.rsplit_once("@L"))
            .and_then(|(_, num)| num.parse::<usize>().ok())
            .unwrap_or(1)
            .max(1);
        Some(WorkbenchNavLocation {
            path,
            line_1based: parsed_line,
            byte_offset: Some(entry.anchor.byte),
        })
    }

    /// Sync split preview scroll to the editor's active source byte using an anti-loop token.
    pub fn sync_split_preview_to_editor(&mut self) {
        if !self.split_sync_enabled {
            return;
        }
        if let (Some(ref surf), Some(ref mut mv)) = (&self.code_surface, &mut self.markdown_view) {
            self.last_split_sync_at = Some(Instant::now());
            mv.split_sync_token = mv.split_sync_token.wrapping_add(1);
            mv.scroll_to_source_byte(surf.selection.focus);
        }
    }

    /// Reverse split sync (Preview scroll → Source editor viewport) guarded by anti-loop cooldown.
    pub fn sync_split_editor_to_preview_byte(&mut self, byte: usize) -> bool {
        if !self.split_sync_enabled {
            return false;
        }
        if self
            .last_split_sync_at
            .is_some_and(|t| t.elapsed() < std::time::Duration::from_millis(140))
        {
            return false;
        }
        if let Some(ref mut surf) = self.code_surface {
            let clamped = surf.snapshot.text.snap_byte_floor(byte);
            let row = surf.display_map.source_byte_to_display_row(clamped);
            self.last_split_sync_at = Some(Instant::now());
            surf.anchor = ScrollAnchor::at_byte(clamped);
            surf.scroll_handle
                .scroll_to_item(row, gpui::ScrollStrategy::Top);
            return true;
        }
        false
    }

    pub fn export_handoff(
        &self,
        window_id: u64,
        preview_mode: DeckPreviewMode,
        show_toc: bool,
    ) -> (
        Option<snaildock_domain::DeckDraftSnapshot>,
        Option<snaildock_domain::DocumentWorkbenchHandoffV2>,
    ) {
        let Some(ref sess_arc) = self.session else {
            return (None, None);
        };
        let sess = sess_arc.lock();
        let mode_str = match (self.kind, preview_mode) {
            (WorkbenchKind::Markdown, DeckPreviewMode::Rendered) => "preview",
            (WorkbenchKind::Markdown, DeckPreviewMode::Split) => "split",
            (WorkbenchKind::Markdown, _) => "source",
            (WorkbenchKind::Json, _) => match self.code_surface.as_ref().map(|s| s.json_tab) {
                Some(JsonViewTab::Pretty) => "json_pretty",
                Some(JsonViewTab::Tree) => "json_tree",
                _ => "json_raw",
            },
            (WorkbenchKind::Code, _) => {
                if self.code_surface.as_ref().is_some_and(|s| s.editable_mode) {
                    "code_edit"
                } else {
                    "code_read"
                }
            }
            (WorkbenchKind::None, _) => "none",
        };
        let (sel, anchor, wrap, json_tab, folded_lines, folded_keys) = self
            .code_surface
            .as_ref()
            .map(|s| {
                let jt = s.language.is_json().then(|| match s.json_tab {
                    JsonViewTab::Raw => "raw".to_string(),
                    JsonViewTab::Pretty => "pretty".to_string(),
                    JsonViewTab::Tree => "tree".to_string(),
                });
                let fl: Vec<usize> = s
                    .analysis
                    .folds
                    .regions()
                    .iter()
                    .filter(|r| s.fold_map.is_folded(&r.key))
                    .map(|r| r.start_line)
                    .collect();
                let fk: Vec<String> = s
                    .fold_map
                    .folded_keys()
                    .iter()
                    .map(|k| format!("{:?}:{}:{:x}", k.kind, k.occurrence, k.context_hash))
                    .collect();
                (s.selection, s.anchor.byte, s.wrap, jt, fl, fk)
            })
            .unwrap_or((
                SourceSelection::caret(0),
                0,
                false,
                None,
                Vec::new(),
                Vec::new(),
            ));

        let md_anchor = self
            .markdown_view
            .as_ref()
            .map(|m| m.scroll_anchor.byte)
            .unwrap_or(anchor);
        let eff_anchor = if self.kind == WorkbenchKind::Markdown
            && preview_mode == DeckPreviewMode::Rendered
        {
            md_anchor
        } else {
            anchor
        };
        let diagram_cameras = self
            .markdown_view
            .as_ref()
            .map(|m| {
                m.diagram_cameras
                    .iter()
                    .map(|((nid, dig), cam)| snaildock_domain::DiagramCameraHandoff {
                        node_id: nid.0,
                        digest_hex: dig.hex(),
                        zoom: cam.zoom,
                        show_source: cam.show_source,
                        fit_mode: cam.fit_mode,
                        pan_x: cam.pan_x,
                        pan_y: cam.pan_y,
                    })
                    .collect()
            })
            .unwrap_or_default();

        let extras = HandoffV2ViewExtras {
            language_override: self
                .language_override
                .as_ref()
                .map(|l| l.display_name().to_string()),
            folded_keys,
            diagram_cameras,
        };

        build_handoff_payloads_with_extras(
            window_id,
            Some(&sess),
            mode_str,
            sel,
            eff_anchor,
            0.0,
            wrap,
            self.show_outline,
            show_toc,
            json_tab,
            folded_lines,
            extras,
        )
    }

    pub fn restore_handoff(
        &mut self,
        restored: &RestoredHandoffDocument,
        preview_kind: FilePreviewKind,
        trust: TrustScope,
        truncation_note: &str,
        avail_width: f32,
    ) -> bool {
        let wrap = restored.wrap.unwrap_or(false);
        if !self.open_file(
            &restored.path,
            restored.scope_root.as_deref(),
            preview_kind,
            trust,
            truncation_note,
            wrap,
            avail_width,
        ) {
            return false;
        }
        if let Some(ref sess_arc) = self.session {
            if restored.unsaved_content.is_some()
                || restored.encoding.is_some()
                || restored.base_disk_version.is_some()
                || restored.has_conflict
            {
                let new_snap = {
                    let mut g = sess_arc.lock();
                    apply_restored_handoff_to_session(&mut g, restored);
                    if !g.has_conflict() {
                        let _ = poll_session_disk_change(&mut g);
                    }
                    Arc::clone(&g.current)
                };
                self.observed_revision = new_snap.revision;
                self.rebuild_views_for_snapshot(new_snap, avail_width);
            }
        }
        if let Some(ref lang_name) = restored.language_override {
            if let Some(lang) = LanguageRegistry::builtin()
                .selectable_languages()
                .into_iter()
                .find(|l| l.display_name().eq_ignore_ascii_case(lang_name))
            {
                self.set_language_override(lang);
            }
        }
        if let Some(show_ol) = restored.show_outline {
            self.show_outline = show_ol;
        }
        if let Some(ref mut surf) = self.code_surface {
            surf.show_outline = self.show_outline;
            if !restored.folded_keys.is_empty() {
                let wanted: std::collections::HashSet<&str> =
                    restored.folded_keys.iter().map(String::as_str).collect();
                let mut matched_any = false;
                for r in surf.analysis.folds.regions() {
                    let kstr =
                        format!("{:?}:{}:{:x}", r.key.kind, r.key.occurrence, r.key.context_hash);
                    if wanted.contains(kstr.as_str()) {
                        surf.fold_map.toggle(&r.key);
                        matched_any = true;
                    }
                }
                if matched_any {
                    surf.rebuild_display_map();
                } else {
                    for &line in &restored.folded_lines {
                        surf.toggle_fold_at_source_line(line);
                    }
                }
            } else {
                for &line in &restored.folded_lines {
                    surf.toggle_fold_at_source_line(line);
                }
            }
            if let Some(ref jt) = restored.json_tab {
                surf.json_tab = match jt.as_str() {
                    "pretty" => JsonViewTab::Pretty,
                    "tree" => JsonViewTab::Tree,
                    _ => JsonViewTab::Raw,
                };
            }
            let max_b = surf.snapshot.byte_len();
            let focus = restored.cursor_byte.min(max_b);
            let anchor = restored.selection_anchor_byte.unwrap_or(focus).min(max_b);
            surf.selection = SourceSelection::new(anchor, focus);
            surf.reveal_source_byte(restored.scroll_anchor_byte.min(max_b));
        }
        if let Some(ref mut mv) = self.markdown_view {
            for cam_h in &restored.diagram_cameras {
                if let Some(dig) = parse_digest_hex_64(&cam_h.digest_hex) {
                    mv.diagram_cameras.insert(
                        (NodeId(cam_h.node_id), dig),
                        DiagramCamera {
                            zoom: cam_h.zoom.clamp(0.4, 3.0),
                            show_source: cam_h.show_source,
                            fit_mode: cam_h.fit_mode,
                            pan_x: cam_h.pan_x,
                            pan_y: cam_h.pan_y,
                        },
                    );
                }
            }
            mv.scroll_to_source_byte(restored.scroll_anchor_byte);
        }
        true
    }
}

fn parse_digest_hex_64(hex: &str) -> Option<ContentDigest> {
    if hex.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, chunk) in hex.as_bytes().chunks_exact(2).enumerate() {
        let s = std::str::from_utf8(chunk).ok()?;
        out[i] = u8::from_str_radix(s, 16).ok()?;
    }
    Some(ContentDigest(out))
}

fn non_colliding_sibling_path(orig: &Path, suffix: &str) -> PathBuf {
    let parent = orig.parent().unwrap_or_else(|| Path::new("."));
    let stem = orig
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("document");
    let ext = orig.extension().and_then(|e| e.to_str());
    for idx in 0..1000usize {
        let tag = if idx == 0 {
            format!("{stem}.{suffix}")
        } else {
            format!("{stem}.{suffix}-{idx}")
        };
        let fname = match ext {
            Some(e) if !e.is_empty() => format!("{tag}.{e}"),
            _ => tag,
        };
        let cand = parent.join(fname);
        if !cand.exists() {
            return cand;
        }
    }
    parent.join(format!("{stem}.{suffix}"))
}

fn prev_char_byte(text: &ImmutableText, byte: usize) -> usize {
    let cur = text.snap_byte_floor(byte);
    if cur == 0 {
        return 0;
    }
    text.snap_byte_floor(cur - 1)
}

fn next_char_byte(text: &ImmutableText, byte: usize) -> usize {
    let len = text.len_bytes();
    let cur = text.snap_byte_floor(byte);
    if cur >= len {
        return len;
    }
    text.snap_byte_ceil((cur + 1).min(len))
}

// ============================================================================
// GPUI Render Builders for Code, JSON, and Markdown Workbench Panes
// ============================================================================

fn chip(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    fg: u32,
    bg_hex: u32,
    bg_alpha: f32,
    scale: f32,
) -> gpui::Stateful<Div> {
    div()
        .id(id.into())
        .px(px(7.0 * scale))
        .py(px(2.5 * scale))
        .rounded(px(4.5 * scale))
        .bg(ha(bg_hex, bg_alpha))
        .text_size(px(10.5 * scale))
        .text_color(rgb(fg))
        .cursor_pointer()
        .child(label.into())
}

/// Render the Code / JSON / Markdown Source toolbar & status bar above the viewport.
pub fn render_workbench_subtoolbar(
    deck: &ProjectDeckView,
    pal: &ThemePalette,
    cx: &Context<ProjectDeckView>,
) -> Option<AnyElement> {
    let wb = &deck.workbench;
    if !wb.is_active() {
        return None;
    }
    let scale = deck.cfg().ui_scale.max(0.75);
    let surf = wb.code_surface.as_ref()?;
    let rel = deck
        .deck_selected_rel_path
        .clone()
        .unwrap_or_else(|| "file".into());

    let mut left_items: Vec<AnyElement> = Vec::new();
    let mut right_items: Vec<AnyElement> = Vec::new();

    match wb.kind {
        WorkbenchKind::Code => {
            if let Some(ref return_path) = wb.virtual_snippet_return_path {
                let rp = return_path.clone();
                let back_doc = chip("wb-snippet-return", "← 返回原文档", pal.accent, pal.accent, 0.22, scale)
                    .on_click(cx.listener(move |v, _: &ClickEvent, _, cx| {
                        v.open_file_in_deck_preview(rp.clone(), None, cx);
                    }));
                left_items.push(back_doc.into_any_element());
            }
            let is_edit = surf.editable_mode;
            let writable = wb.is_writable();
            let read_btn = chip(
                "wb-code-mode-read",
                "阅读",
                if !is_edit {
                    pal.text_primary
                } else {
                    pal.text_muted
                },
                if !is_edit {
                    pal.row_active_bg
                } else {
                    pal.card_bg
                },
                if !is_edit { 0.95 } else { 0.65 },
                scale,
            )
            .on_click(cx.listener(|v, _: &ClickEvent, _, cx| {
                v.workbench.set_editable_mode(false);
                if v.active_input_surface == Some(InputSurfaceId::DeckMarkdownEditor) {
                    v.active_input_surface = None;
                }
                cx.notify();
            }));
            let edit_btn = chip(
                "wb-code-mode-edit",
                if writable { "编辑" } else { "只读" },
                if is_edit { pal.accent } else { pal.text_muted },
                if is_edit { pal.accent } else { pal.card_bg },
                if is_edit { 0.22 } else { 0.65 },
                scale,
            )
            .on_click(cx.listener(|v, _: &ClickEvent, w, cx| {
                if !v.workbench.is_writable() {
                    v.toast_n("该文件处于只读保护状态，无法编辑", cx);
                    return;
                }
                v.workbench.set_editable_mode(true);
                v.focus_input_surface(InputSurfaceId::DeckMarkdownEditor);
                w.focus(&v.focus_handle);
                cx.notify();
            }));
            left_items.push(read_btn.into_any_element());
            left_items.push(edit_btn.into_any_element());

            let lang_lbl = format!("{} ▾", surf.language.display_name());
            let lang_btn = chip(
                "wb-code-lang-btn",
                lang_lbl,
                pal.info,
                pal.info,
                0.15,
                scale,
            )
            .on_click(cx.listener(|v, _: &ClickEvent, _, cx| {
                v.workbench.show_language_picker = !v.workbench.show_language_picker;
                cx.notify();
            }));
            left_items.push(lang_btn.into_any_element());

            let sem_lbl = semantic_status_short_label(&surf.semantic_status);
            let sem_col = match surf.semantic_status {
                SemanticStatus::Ready { .. } => pal.ready,
                SemanticStatus::UntrustedWorkspace => pal.warning,
                _ => pal.text_muted,
            };
            let def_btn = chip(
                "wb-code-goto-def",
                format!("F12 定义 · {sem_lbl}"),
                sem_col,
                sem_col,
                0.14,
                scale,
            )
            .on_click(cx.listener(|v, _: &ClickEvent, _, cx| {
                v.trigger_workbench_goto_definition(cx);
            }));
            left_items.push(def_btn.into_any_element());

            let br_btn = chip(
                "wb-code-match-bracket",
                "括号%",
                pal.text_secondary,
                pal.card_bg,
                0.8,
                scale,
            )
            .on_click(cx.listener(|v, _: &ClickEvent, _, cx| {
                if let Some(ref mut s) = v.workbench.code_surface {
                    if s.jump_to_matching_bracket().is_none() {
                        v.toast_n("光标处无配对括号", cx);
                    }
                }
                cx.notify();
            }));
            left_items.push(br_btn.into_any_element());

            let lang_caps = LanguageRegistry::builtin().capabilities_for(&surf.language);
            if lang_caps.outline && !surf.analysis.symbols.symbols().is_empty() {
                let prev_sym = chip(
                    "wb-code-prev-sym",
                    "↑定义",
                    pal.text_secondary,
                    pal.card_bg,
                    0.8,
                    scale,
                )
                .on_click(cx.listener(|v, _: &ClickEvent, _, cx| {
                    if let Some(ref mut s) = v.workbench.code_surface {
                        let _ = s.jump_to_adjacent_symbol(false);
                    }
                    cx.notify();
                }));
                let next_sym = chip(
                    "wb-code-next-sym",
                    "↓定义",
                    pal.text_secondary,
                    pal.card_bg,
                    0.8,
                    scale,
                )
                .on_click(cx.listener(|v, _: &ClickEvent, _, cx| {
                    if let Some(ref mut s) = v.workbench.code_surface {
                        let _ = s.jump_to_adjacent_symbol(true);
                    }
                    cx.notify();
                }));
                let sym_jump = chip(
                    "wb-code-sym-jump",
                    "符号跳转",
                    if wb.show_symbol_jump_picker {
                        pal.accent
                    } else {
                        pal.text_secondary
                    },
                    if wb.show_symbol_jump_picker {
                        pal.accent
                    } else {
                        pal.card_bg
                    },
                    if wb.show_symbol_jump_picker { 0.22 } else { 0.8 },
                    scale,
                )
                .on_click(cx.listener(|v, _: &ClickEvent, _, cx| {
                    v.workbench.show_symbol_jump_picker = !v.workbench.show_symbol_jump_picker;
                    cx.notify();
                }));
                left_items.push(prev_sym.into_any_element());
                left_items.push(next_sym.into_any_element());
                left_items.push(sym_jump.into_any_element());
            }

            if let Some((sym_name, _)) = surf.enclosing_symbol_source_text() {
                let cp_fn = chip(
                    "wb-code-copy-enclosing",
                    format!("复制 {sym_name}"),
                    pal.text_secondary,
                    pal.card_bg,
                    0.8,
                    scale,
                )
                .on_click(cx.listener(|v, _: &ClickEvent, _, cx| {
                    if let Some((name, src)) = v
                        .workbench
                        .code_surface
                        .as_ref()
                        .and_then(|s| s.enclosing_symbol_source_text())
                    {
                        cx.write_to_clipboard(ClipboardItem::new_string(src));
                        v.toast_n(format!("✓ 已复制符号源码 {name}"), cx);
                    }
                }));
                left_items.push(cp_fn.into_any_element());
            }

            if wb.navigation_history.can_go_back() || wb.navigation_history.can_go_forward() {
                let back_btn = chip(
                    "wb-nav-back",
                    "←",
                    if wb.navigation_history.can_go_back() {
                        pal.text_primary
                    } else {
                        pal.text_muted
                    },
                    pal.card_bg,
                    0.8,
                    scale,
                )
                .on_click(cx.listener(|v, _: &ClickEvent, _, cx| {
                    v.navigate_workbench_history(true, cx);
                }));
                let fwd_btn = chip(
                    "wb-nav-fwd",
                    "→",
                    if wb.navigation_history.can_go_forward() {
                        pal.text_primary
                    } else {
                        pal.text_muted
                    },
                    pal.card_bg,
                    0.8,
                    scale,
                )
                .on_click(cx.listener(|v, _: &ClickEvent, _, cx| {
                    v.navigate_workbench_history(false, cx);
                }));
                left_items.push(back_btn.into_any_element());
                left_items.push(fwd_btn.into_any_element());
            }
        }
        WorkbenchKind::Json => {
            let tab = surf.json_tab;
            for (id, label, target) in [
                ("wb-json-tab-raw", "Raw", JsonViewTab::Raw),
                ("wb-json-tab-pretty", "Pretty", JsonViewTab::Pretty),
                ("wb-json-tab-tree", "Tree", JsonViewTab::Tree),
            ] {
                let active = tab == target;
                let btn = chip(
                    id,
                    label,
                    if active {
                        pal.text_primary
                    } else {
                        pal.text_muted
                    },
                    if active {
                        pal.row_active_bg
                    } else {
                        pal.card_bg
                    },
                    if active { 0.95 } else { 0.65 },
                    scale,
                )
                .on_click(cx.listener(move |v, _: &ClickEvent, _, cx| {
                    if let Some(ref mut s) = v.workbench.code_surface {
                        if target != JsonViewTab::Raw && s.json_error.is_some() {
                            v.toast_n("JSON 存在语法错误，已保留 Raw 视图以定位错误", cx);
                            return;
                        }
                        s.json_tab = target;
                        if target != JsonViewTab::Raw {
                            s.editable_mode = false;
                        }
                    }
                    cx.notify();
                }));
                left_items.push(btn.into_any_element());
            }

            let ind_lbl = match surf.json_indent {
                IndentStyle::Spaces(2) => "2sp",
                IndentStyle::Spaces(4) => "4sp",
                IndentStyle::Spaces(_) => "2sp",
                IndentStyle::Tab => "Tab",
            };
            let ind_btn = chip(
                "wb-json-indent",
                format!("缩进 {ind_lbl}"),
                pal.text_secondary,
                pal.card_bg,
                0.8,
                scale,
            )
            .on_click(cx.listener(|v, _: &ClickEvent, _, cx| {
                let budget = DocumentSessionStore::global().budget();
                if let Some(ref mut s) = v.workbench.code_surface {
                    s.json_indent = match s.json_indent {
                        IndentStyle::Spaces(2) => IndentStyle::Spaces(4),
                        IndentStyle::Spaces(4) => IndentStyle::Tab,
                        _ => IndentStyle::Spaces(2),
                    };
                    s.recompute_json_state(&budget);
                }
                cx.notify();
            }));
            left_items.push(ind_btn.into_any_element());

            if let Some(ref err) = surf.json_error {
                let (err_line, err_col, err_lbl) = match err {
                    snaildock_code::JsonParseError::Syntax { line, col, .. } => {
                        (*line, *col, format!("✕ JSON 语法错误 L{line}:{col}"))
                    }
                    other => (1, 1, format!("✕ JSON 错误: {other}")),
                };
                let err_btn = chip(
                    "wb-json-error-jump",
                    err_lbl,
                    pal.danger,
                    pal.danger,
                    0.20,
                    scale,
                )
                .on_click(cx.listener(move |v, _: &ClickEvent, _, cx| {
                    if let Some(ref mut s) = v.workbench.code_surface {
                        s.json_tab = JsonViewTab::Raw;
                        s.reveal_line_col(err_line, err_col);
                    }
                    cx.notify();
                }));
                left_items.push(err_btn.into_any_element());
            } else {
                let dup_count = surf
                    .json_doc
                    .as_ref()
                    .map(|d| d.warnings.len())
                    .unwrap_or(0);
                let ok_lbl = if dup_count > 0 {
                    format!("✓ RFC 8259 · {dup_count} 个重复键")
                } else {
                    "✓ RFC 8259".into()
                };
                let ok_col = if dup_count > 0 {
                    pal.warning
                } else {
                    pal.ready
                };
                left_items.push(
                    chip("wb-json-valid-badge", ok_lbl, ok_col, ok_col, 0.16, scale)
                        .into_any_element(),
                );

                if let Some(ref prop) = surf.json_proposal {
                    let cp_pretty = chip(
                        "wb-json-copy-pretty",
                        "复制 Pretty",
                        pal.text_secondary,
                        pal.card_bg,
                        0.85,
                        scale,
                    )
                    .on_click(cx.listener(|v, _: &ClickEvent, _, cx| {
                        if let Some(txt) = v
                            .workbench
                            .code_surface
                            .as_ref()
                            .and_then(|s| s.json_proposal.as_ref())
                            .map(|p| p.formatted_text.clone())
                        {
                            cx.write_to_clipboard(ClipboardItem::new_string(txt));
                            v.toast_n("✓ 已复制美化后的 JSON", cx);
                        }
                    }));
                    left_items.push(cp_pretty.into_any_element());

                    let save_pretty_as = chip(
                        "wb-json-save-pretty-as",
                        "另存 Pretty",
                        pal.info,
                        pal.card_bg,
                        0.85,
                        scale,
                    )
                    .on_click(cx.listener(|v, _: &ClickEvent, _, cx| {
                        match v.workbench.save_pretty_json_as() {
                            Ok(p) => {
                                v.refresh_deck_files();
                                v.toast_n(
                                    format!(
                                        "✓ 已另存 Pretty JSON：{}",
                                        p.file_name()
                                            .map(|n| n.to_string_lossy().into_owned())
                                            .unwrap_or_default()
                                    ),
                                    cx,
                                );
                            }
                            Err(e) => v.toast_n(e.user_message(), cx),
                        }
                        cx.notify();
                    }));
                    left_items.push(save_pretty_as.into_any_element());

                    if wb.is_writable() && !wb.has_conflict() && !prop.is_noop {
                        let apply_btn = chip(
                            "wb-json-apply-pretty",
                            "应用 Pretty 到草稿",
                            pal.accent,
                            pal.accent,
                            0.18,
                            scale,
                        )
                        .on_click(cx.listener(|v, _: &ClickEvent, _, cx| {
                            let w = v.embedded_stage_width();
                            match v.workbench.apply_json_pretty_to_draft(w) {
                                Ok(msg) => {
                                    v.sync_legacy_deck_fields_from_workbench();
                                    v.toast_n(msg, cx);
                                }
                                Err(err) => v.toast_n(err, cx),
                            }
                            cx.notify();
                        }));
                        left_items.push(apply_btn.into_any_element());
                    }
                }

                if let Some(node_id) = surf.json_tree_state.selected_node {
                    let cp_ptr = chip(
                        "wb-json-copy-ptr",
                        "复制 Pointer",
                        pal.info,
                        pal.card_bg,
                        0.85,
                        scale,
                    )
                    .on_click(cx.listener(move |v, _: &ClickEvent, _, cx| {
                        if let Some((ptr, ambiguous)) = v
                            .workbench
                            .code_surface
                            .as_ref()
                            .and_then(|s| s.copy_json_node_pointer(node_id))
                        {
                            cx.write_to_clipboard(ClipboardItem::new_string(ptr.clone()));
                            let note = if ambiguous {
                                format!("✓ 已复制唯一路径（含重复键序号）: {ptr}")
                            } else {
                                format!("✓ 已复制 JSON Pointer: {ptr}")
                            };
                            v.toast_n(note, cx);
                        }
                    }));
                    let cp_dec = chip(
                        "wb-json-copy-dec",
                        "复制解码值",
                        pal.text_secondary,
                        pal.card_bg,
                        0.85,
                        scale,
                    )
                    .on_click(cx.listener(move |v, _: &ClickEvent, _, cx| {
                        if let Some(val) = v
                            .workbench
                            .code_surface
                            .as_ref()
                            .and_then(|s| s.copy_json_node_value(node_id, true))
                        {
                            cx.write_to_clipboard(ClipboardItem::new_string(val));
                            v.toast_n("✓ 已复制解码值", cx);
                        }
                    }));
                    left_items.push(cp_ptr.into_any_element());
                    left_items.push(cp_dec.into_any_element());
                }

                if tab == JsonViewTab::Raw && wb.is_writable() {
                    let is_ed = surf.editable_mode;
                    let ed_btn = chip(
                        "wb-json-edit-toggle",
                        if is_ed { "编辑中" } else { "编辑 Raw" },
                        if is_ed {
                            pal.accent
                        } else {
                            pal.text_secondary
                        },
                        if is_ed { pal.accent } else { pal.card_bg },
                        if is_ed { 0.22 } else { 0.8 },
                        scale,
                    )
                    .on_click(cx.listener(|v, _: &ClickEvent, w, cx| {
                        let next = !v
                            .workbench
                            .code_surface
                            .as_ref()
                            .is_some_and(|s| s.editable_mode);
                        v.workbench.set_editable_mode(next);
                        if next {
                            v.focus_input_surface(InputSurfaceId::DeckMarkdownEditor);
                            w.focus(&v.focus_handle);
                        }
                        cx.notify();
                    }));
                    left_items.push(ed_btn.into_any_element());
                }
            }
        }
        WorkbenchKind::Markdown => {
            if wb.navigation_history.can_go_back() || wb.navigation_history.can_go_forward() {
                let back_btn = chip(
                    "wb-md-nav-back",
                    "←",
                    if wb.navigation_history.can_go_back() {
                        pal.text_primary
                    } else {
                        pal.text_muted
                    },
                    pal.card_bg,
                    0.8,
                    scale,
                )
                .on_click(cx.listener(|v, _: &ClickEvent, _, cx| {
                    v.navigate_workbench_history(true, cx);
                }));
                let fwd_btn = chip(
                    "wb-md-nav-fwd",
                    "→",
                    if wb.navigation_history.can_go_forward() {
                        pal.text_primary
                    } else {
                        pal.text_muted
                    },
                    pal.card_bg,
                    0.8,
                    scale,
                )
                .on_click(cx.listener(|v, _: &ClickEvent, _, cx| {
                    v.navigate_workbench_history(false, cx);
                }));
                left_items.push(back_btn.into_any_element());
                left_items.push(fwd_btn.into_any_element());
            }

            if deck.deck_preview_mode != DeckPreviewMode::Rendered {
                // Allow explicit Read vs Edit toggle inside Markdown Source / Split too!
                let is_ed = surf.editable_mode;
                let writable = wb.is_writable();
                let ed_toggle = chip(
                    "wb-md-src-edit-toggle",
                    if is_ed {
                        "源码:编辑"
                    } else if writable {
                        "源码:阅读"
                    } else {
                        "源码:只读"
                    },
                    if is_ed { pal.accent } else { pal.text_secondary },
                    if is_ed { pal.accent } else { pal.card_bg },
                    if is_ed { 0.22 } else { 0.8 },
                    scale,
                )
                .on_click(cx.listener(|v, _: &ClickEvent, w, cx| {
                    if !v.workbench.is_writable() {
                        v.toast_n("该 Markdown 文件处于只读保护状态", cx);
                        return;
                    }
                    let next = !v
                        .workbench
                        .code_surface
                        .as_ref()
                        .is_some_and(|s| s.editable_mode);
                    v.workbench.set_editable_mode(next);
                    if next {
                        v.focus_input_surface(InputSurfaceId::DeckMarkdownEditor);
                        w.focus(&v.focus_handle);
                    } else if v.active_input_surface == Some(InputSurfaceId::DeckMarkdownEditor) {
                        v.active_input_surface = None;
                    }
                    cx.notify();
                }));
                left_items.push(ed_toggle.into_any_element());

                if is_ed && writable {
                    for (i, (lbl_txt, snip)) in [
                        ("粗体", "**bold**"),
                        ("斜体", "*italic*"),
                        ("代码", "`code`"),
                        ("链接", "[title](https://)"),
                    ]
                    .into_iter()
                    .enumerate()
                    {
                        let b = chip(
                            format!("wb-md-snip-{i}"),
                            lbl_txt,
                            pal.text_secondary,
                            pal.card_bg,
                            0.85,
                            scale,
                        )
                        .on_click(cx.listener(move |v, _: &ClickEvent, _, cx| {
                            let w = v.embedded_stage_width();
                            let _ = v.workbench.insert_text_at_selection(snip, w);
                            v.sync_legacy_deck_fields_from_workbench();
                            cx.notify();
                        }));
                        left_items.push(b.into_any_element());
                    }
                }
                if deck.deck_preview_mode == DeckPreviewMode::Split {
                    let sync_on = wb.split_sync_enabled;
                    let sync_btn = chip(
                        "wb-md-split-sync",
                        if sync_on { "同步滚动:开" } else { "同步滚动:关" },
                        if sync_on { pal.accent } else { pal.text_muted },
                        if sync_on { pal.accent } else { pal.card_bg },
                        if sync_on { 0.20 } else { 0.8 },
                        scale,
                    )
                    .on_click(cx.listener(|v, _: &ClickEvent, _, cx| {
                        v.workbench.split_sync_enabled = !v.workbench.split_sync_enabled;
                        cx.notify();
                    }));
                    left_items.push(sync_btn.into_any_element());
                }
            } else {
                let has_md_sel = wb
                    .markdown_view
                    .as_ref()
                    .is_some_and(|m| !m.selection.is_empty());
                if has_md_sel {
                    let cp_vis = chip(
                        "wb-md-copy-vis-sel",
                        "复制选中文本",
                        pal.accent,
                        pal.accent,
                        0.20,
                        scale,
                    )
                    .on_click(cx.listener(|v, _: &ClickEvent, _, cx| {
                        if let Some(txt) = v
                            .workbench
                            .markdown_view
                            .as_ref()
                            .and_then(|m| m.copy_selection(false))
                        {
                            cx.write_to_clipboard(ClipboardItem::new_string(txt));
                            v.toast_n("✓ 已复制选中可见文本", cx);
                        }
                    }));
                    let cp_md_sel = chip(
                        "wb-md-copy-md-sel",
                        "复制选中 Markdown",
                        pal.text_secondary,
                        pal.card_bg,
                        0.85,
                        scale,
                    )
                    .on_click(cx.listener(|v, _: &ClickEvent, _, cx| {
                        if let Some(txt) = v
                            .workbench
                            .markdown_view
                            .as_ref()
                            .and_then(|m| m.copy_selection(true))
                        {
                            cx.write_to_clipboard(ClipboardItem::new_string(txt));
                            v.toast_n("✓ 已复制选中 Markdown 源码", cx);
                        }
                    }));
                    left_items.push(cp_vis.into_any_element());
                    left_items.push(cp_md_sel.into_any_element());
                }
                let cp_src = chip(
                    "wb-md-copy-src",
                    "复制全文源码",
                    pal.text_secondary,
                    pal.card_bg,
                    0.85,
                    scale,
                )
                .on_click(cx.listener(|v, _: &ClickEvent, _, cx| {
                    let s = v.workbench.current_text_string();
                    cx.write_to_clipboard(ClipboardItem::new_string(s));
                    v.toast_n("✓ 已复制 Markdown 源码", cx);
                }));
                left_items.push(cp_src.into_any_element());
            }
        }
        WorkbenchKind::None => return None,
    }

    let find_btn = chip(
        "wb-tool-find",
        "查找 ⌘F",
        if wb.find_open {
            pal.accent
        } else {
            pal.text_secondary
        },
        if wb.find_open {
            pal.accent
        } else {
            pal.card_bg
        },
        if wb.find_open { 0.20 } else { 0.8 },
        scale,
    )
    .on_click(cx.listener(|v, _: &ClickEvent, _, cx| {
        v.toggle_md_find(cx);
    }));
    right_items.push(find_btn.into_any_element());

    if wb.kind != WorkbenchKind::Markdown || deck.deck_preview_mode != DeckPreviewMode::Rendered {
        let goto_btn = chip(
            "wb-tool-goto",
            "跳行",
            if wb.goto_line_open {
                pal.accent
            } else {
                pal.text_secondary
            },
            if wb.goto_line_open {
                pal.accent
            } else {
                pal.card_bg
            },
            if wb.goto_line_open { 0.20 } else { 0.8 },
            scale,
        )
        .on_click(cx.listener(|v, _: &ClickEvent, _, cx| {
            v.toggle_workbench_goto_line(cx);
        }));
        right_items.push(goto_btn.into_any_element());
    }

    if wb.kind == WorkbenchKind::Code {
        let lang_caps = LanguageRegistry::builtin().capabilities_for(&surf.language);
        if lang_caps.outline {
            let sym_count = surf.analysis.symbols.symbols().len();
            let ol_btn = chip(
                "wb-tool-outline",
                format!("大纲({sym_count})"),
                if wb.show_outline {
                    pal.accent
                } else {
                    pal.text_secondary
                },
                if wb.show_outline {
                    pal.accent
                } else {
                    pal.card_bg
                },
                if wb.show_outline { 0.20 } else { 0.8 },
                scale,
            )
            .on_click(cx.listener(|v, _: &ClickEvent, _, cx| {
                v.workbench.show_outline = !v.workbench.show_outline;
                if let Some(ref mut s) = v.workbench.code_surface {
                    s.show_outline = v.workbench.show_outline;
                }
                cx.notify();
            }));
            right_items.push(ol_btn.into_any_element());
        }

        if lang_caps.folds {
            let fold_btn = chip(
                "wb-tool-fold-all",
                if surf.fold_map.folded_keys().is_empty() {
                    "全部折叠"
                } else {
                    "全部展开"
                },
                pal.text_secondary,
                pal.card_bg,
                0.8,
                scale,
            )
            .on_click(cx.listener(|v, _: &ClickEvent, _, cx| {
                if let Some(ref mut s) = v.workbench.code_surface {
                    if s.fold_map.folded_keys().is_empty() {
                        s.fold_all();
                    } else {
                        s.unfold_all();
                    }
                }
                cx.notify();
            }));
            let fold_l1 = chip(
                "wb-tool-fold-l1",
                "折1级",
                pal.text_secondary,
                pal.card_bg,
                0.8,
                scale,
            )
            .on_click(cx.listener(|v, _: &ClickEvent, _, cx| {
                if let Some(ref mut s) = v.workbench.code_surface {
                    s.fold_to_level(1);
                }
                cx.notify();
            }));
            right_items.push(fold_btn.into_any_element());
            right_items.push(fold_l1.into_any_element());
        }

        let ws_btn = chip(
            "wb-tool-ws",
            "空白符",
            if surf.show_whitespace {
                pal.accent
            } else {
                pal.text_muted
            },
            if surf.show_whitespace {
                pal.accent
            } else {
                pal.card_bg
            },
            if surf.show_whitespace { 0.20 } else { 0.8 },
            scale,
        )
        .on_click(cx.listener(|v, _: &ClickEvent, _, cx| {
            if let Some(ref mut s) = v.workbench.code_surface {
                s.show_whitespace = !s.show_whitespace;
                s.rebuild_display_map();
            }
            cx.notify();
        }));
        right_items.push(ws_btn.into_any_element());

        let cp_all = chip(
            "wb-tool-copy-full",
            "复制全文",
            pal.text_secondary,
            pal.card_bg,
            0.8,
            scale,
        )
        .on_click(cx.listener(|v, _: &ClickEvent, _, cx| {
            if let Some(txt) = v
                .workbench
                .code_surface
                .as_ref()
                .map(|s| s.active_full_text())
            {
                cx.write_to_clipboard(ClipboardItem::new_string(txt));
                v.toast_n("✓ 已复制文件全文", cx);
            }
        }));
        right_items.push(cp_all.into_any_element());
    }

    // Font size controls `[A- / % / A+]` (Doc 05 §6 & §8)
    let font_pct = (deck.cfg().preview_font_scale.clamp(0.80, 1.50) * 100.0).round() as u32;
    let f_dec = chip("wb-font-dec", "A−", pal.text_secondary, pal.card_bg, 0.8, scale).on_click(
        cx.listener(|v, _: &ClickEvent, _, cx| {
            v.adjust_preview_font_scale(-0.1);
            cx.notify();
        }),
    );
    let f_rst = chip(
        "wb-font-rst",
        format!("{font_pct}%"),
        pal.text_muted,
        pal.card_bg,
        0.7,
        scale,
    )
    .on_click(cx.listener(|v, _: &ClickEvent, _, cx| {
        v.reset_preview_font_scale();
        cx.notify();
    }));
    let f_inc = chip("wb-font-inc", "A+", pal.text_secondary, pal.card_bg, 0.8, scale).on_click(
        cx.listener(|v, _: &ClickEvent, _, cx| {
            v.adjust_preview_font_scale(0.1);
            cx.notify();
        }),
    );
    right_items.push(f_dec.into_any_element());
    right_items.push(f_rst.into_any_element());
    right_items.push(f_inc.into_any_element());

    let wrap_btn = chip(
        "wb-tool-wrap",
        if deck.deck_code_wrap {
            "折行:开"
        } else {
            "折行:关"
        },
        if deck.deck_code_wrap {
            pal.accent
        } else {
            pal.text_muted
        },
        if deck.deck_code_wrap {
            pal.accent
        } else {
            pal.card_bg
        },
        if deck.deck_code_wrap { 0.20 } else { 0.8 },
        scale,
    )
    .on_click(cx.listener(|v, _: &ClickEvent, _, cx| {
        v.deck_code_wrap = !v.deck_code_wrap;
        v.workbench.set_wrap(v.deck_code_wrap);
        cx.notify();
    }));
    right_items.push(wrap_btn.into_any_element());

    if let Some(full_p) = deck.deck_selected_full_path.clone() {
        let rev_btn = chip(
            "wb-tool-reveal-dir",
            "所在目录",
            pal.text_secondary,
            pal.card_bg,
            0.8,
            scale,
        )
        .on_click(cx.listener(move |_, _: &ClickEvent, _, _| {
            snaildock_platform::reveal_in_finder(&full_p);
        }));
        right_items.push(rev_btn.into_any_element());
    }

    let rel_c = rel.clone();
    let cite_btn = chip(
        "wb-tool-copy-ref",
        "复制引用",
        pal.text_secondary,
        pal.card_bg,
        0.8,
        scale,
    )
    .on_click(cx.listener(move |v, _: &ClickEvent, _, cx| {
        let r = v.workbench.copy_file_line_reference(&rel_c);
        cx.write_to_clipboard(ClipboardItem::new_string(r.clone()));
        v.toast_n(format!("✓ 已复制引用 {r}"), cx);
    }));
    right_items.push(cite_btn.into_any_element());

    let is_dirty = wb.is_dirty();

    if is_dirty && wb.is_writable() {
        let undo_btn = chip(
            "wb-tool-undo",
            "撤销",
            pal.text_secondary,
            pal.card_bg,
            0.8,
            scale,
        )
        .on_click(cx.listener(|v, _: &ClickEvent, _, cx| {
            let w = v.embedded_stage_width();
            if v.workbench.undo(w) {
                v.sync_legacy_deck_fields_from_workbench();
                cx.notify();
            }
        }));
        let save_btn = chip("wb-tool-save", "保存 ⌘S", pal.ready, pal.ready, 0.22, scale).on_click(
            cx.listener(|v, _: &ClickEvent, _, cx| {
                let _ = v.save_deck_markdown_file();
                cx.notify();
            }),
        );
        right_items.push(undo_btn.into_any_element());
        right_items.push(save_btn.into_any_element());
    }

    let bar = div()
        .id("wb-subtoolbar")
        .w_full()
        .px(px(10.0 * scale))
        .py(px(5.0 * scale))
        .bg(ha(pal.topbar_bg, 0.78))
        .border_b_1()
        .border_color(ha(pal.border_subtle, 0.65))
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(px(6.0 * scale))
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(5.0 * scale))
                .children(left_items),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(5.0 * scale))
                .children(right_items),
        );

    Some(bar.into_any_element())
}

/// Render Find bar, Go-to-Line bar, Language picker, and ReadOnly banner.
pub fn render_workbench_bars(
    deck: &ProjectDeckView,
    pal: &ThemePalette,
    cx: &mut Context<ProjectDeckView>,
) -> Vec<AnyElement> {
    let wb = &deck.workbench;
    if !wb.is_active() {
        return Vec::new();
    }
    let scale = deck.cfg().ui_scale.max(0.75);
    let mut out = Vec::new();

    if let Some(tb) = render_workbench_subtoolbar(deck, pal, cx) {
        out.push(tb);
    }

    if wb.show_language_picker {
        let choices = LanguageRegistry::builtin().selectable_languages();
        let cur_lang = wb.code_surface.as_ref().map(|s| &s.language);
        let strip = div()
            .id("wb-lang-picker-strip")
            .w_full()
            .px(px(10.0 * scale))
            .py(px(5.0 * scale))
            .bg(rgb(pal.card_bg))
            .border_b_1()
            .border_color(ha(pal.border_subtle, 0.7))
            .flex()
            .flex_row()
            .flex_wrap()
            .gap(px(4.0 * scale))
            .children(choices.iter().enumerate().map(|(i, lang)| {
                let lang = lang.clone();
                let on = cur_lang == Some(&lang);
                let name = lang.display_name().to_string();
                chip(
                    format!("wb-lang-opt-{i}"),
                    name,
                    if on { pal.accent } else { pal.text_secondary },
                    if on { pal.accent } else { pal.drawer_bg },
                    if on { 0.24 } else { 0.85 },
                    scale,
                )
                .on_click(cx.listener(move |v, _: &ClickEvent, _, cx| {
                    v.workbench.set_language_override(lang.clone());
                    cx.notify();
                }))
            }));
        out.push(strip.into_any_element());
    }

    // Symbol quick-jump picker strip (Cmd+Shift+O or toolbar "符号跳转")
    if wb.show_symbol_jump_picker {
        if let Some(ref surf) = wb.code_surface {
            let syms: Vec<(String, &'static str, usize, usize)> = surf
                .analysis
                .symbols
                .symbols()
                .iter()
                .take(40)
                .map(|s| (s.name.clone(), s.kind.badge(), s.start_line + 1, s.selection.start))
                .collect();
            let strip = div()
                .id("wb-symbol-jump-strip")
                .w_full()
                .px(px(10.0 * scale))
                .py(px(5.0 * scale))
                .bg(rgb(pal.card_bg))
                .border_b_1()
                .border_color(ha(pal.border_subtle, 0.7))
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(4.0 * scale))
                .child(
                    div()
                        .text_size(px(10.0 * scale))
                        .font_weight(FontWeight::BOLD)
                        .text_color(rgb(pal.text_muted))
                        .child("符号快跳:"),
                )
                .children(syms.into_iter().enumerate().map(|(i, (name, kind, ln, byte))| {
                    chip(
                        format!("wb-sym-jump-item-{i}"),
                        format!("{kind} {name} :L{ln}"),
                        pal.text_primary,
                        pal.drawer_bg,
                        0.85,
                        scale,
                    )
                    .on_click(cx.listener(move |v, _: &ClickEvent, _, cx| {
                        v.workbench.push_current_nav_entry_public("sym_jump");
                        if let Some(ref mut s) = v.workbench.code_surface {
                            s.reveal_source_byte(byte);
                        }
                        v.workbench.show_symbol_jump_picker = false;
                        cx.notify();
                    }))
                }))
                .child(
                    chip("wb-sym-jump-close", "✕", pal.text_muted, pal.drawer_bg, 0.7, scale)
                        .on_click(cx.listener(|v, _: &ClickEvent, _, cx| {
                            v.workbench.show_symbol_jump_picker = false;
                            cx.notify();
                        })),
                );
            out.push(strip.into_any_element());
        }
    }

    // Multi-target LSP Go-to-Definition Location Picker (Doc 05 §6 & Doc 06 §4.2)
    if wb.show_lsp_target_picker && wb.last_lsp_targets.len() > 1 {
        let targets = wb.last_lsp_targets.clone();
        let strip = div()
            .id("wb-lsp-target-picker")
            .w_full()
            .px(px(10.0 * scale))
            .py(px(5.0 * scale))
            .bg(ha(pal.accent, 0.10))
            .border_b_1()
            .border_color(ha(pal.accent, 0.45))
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(5.0 * scale))
            .child(
                div()
                    .text_size(px(10.5 * scale))
                    .font_weight(FontWeight::BOLD)
                    .text_color(rgb(pal.accent))
                    .child(format!("选择定义目标 ({}):", targets.len())),
            )
            .children(targets.into_iter().enumerate().map(|(i, tgt)| {
                let fname = tgt
                    .path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| tgt.path.display().to_string());
                let conf = match tgt.confidence {
                    NavigationConfidence::SemanticLsp => "LSP",
                    NavigationConfidence::SyntaxCandidate => "语法",
                };
                let label = format!("{fname}:L{}:{} ({conf})", tgt.line + 1, tgt.col + 1);
                chip(
                    format!("wb-lsp-pick-{i}"),
                    label,
                    pal.text_primary,
                    pal.card_bg,
                    0.92,
                    scale,
                )
                .on_click(cx.listener(move |v, _: &ClickEvent, _, cx| {
                    v.jump_to_workbench_navigation_target(tgt.clone(), false, cx);
                }))
            }))
            .child(
                chip("wb-lsp-pick-close", "✕", pal.text_muted, pal.card_bg, 0.7, scale).on_click(
                    cx.listener(|v, _: &ClickEvent, _, cx| {
                        v.workbench.show_lsp_target_picker = false;
                        cx.notify();
                    }),
                ),
            );
        out.push(strip.into_any_element());
    }

    // External path read-only confirmation gate (Doc 05 §10 / Doc 06 §4.2)
    if let Some((ref ext_path, ext_ln, ext_col)) = wb.pending_external_jump {
        let ep = ext_path.clone();
        let display = ep.display().to_string();
        let confirm = chip(
            "wb-ext-jump-confirm",
            "以只读打开",
            pal.accent,
            pal.accent,
            0.22,
            scale,
        )
        .on_click(cx.listener(move |v, _: &ClickEvent, _, cx| {
            v.workbench.pending_external_jump = None;
            v.open_file_in_deck_preview(ep.clone(), Some((ext_ln, ext_ln)), cx);
            if let Some(ref mut surf) = v.workbench.code_surface {
                surf.reveal_line_col(ext_ln, ext_col);
            }
            cx.notify();
        }));
        let cancel = chip("wb-ext-jump-cancel", "取消", pal.text_muted, pal.card_bg, 0.8, scale)
            .on_click(cx.listener(|v, _: &ClickEvent, _, cx| {
                v.workbench.pending_external_jump = None;
                cx.notify();
            }));
        out.push(
            div()
                .id("wb-ext-jump-banner")
                .w_full()
                .px(px(10.0 * scale))
                .py(px(5.0 * scale))
                .bg(ha(pal.warning, 0.16))
                .border_b_1()
                .border_color(ha(pal.warning, 0.45))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    div()
                        .text_size(px(10.5 * scale))
                        .text_color(rgb(pal.warning))
                        .child(format!(
                            "⚠ 目标位于当前工作区外：{display}:L{ext_ln}:{ext_col}"
                        )),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(5.0))
                        .child(confirm)
                        .child(cancel),
                )
                .into_any_element(),
        );
    }

    // Hardlink pre-save warning banner (Doc 05 §10 / Doc 06 §5.1)
    if wb.hardlink_warning && wb.is_writable() {
        let save_copy_btn = chip(
            "wb-hardlink-save-as",
            "另存副本",
            pal.info,
            pal.card_bg,
            0.85,
            scale,
        )
        .on_click(cx.listener(|v, _: &ClickEvent, _, cx| {
            match v.workbench.save_as_copy("copy") {
                Ok(p) => {
                    v.refresh_deck_files();
                    v.toast_n(
                        format!(
                            "✓ 已另存副本：{}",
                            p.file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_default()
                        ),
                        cx,
                    );
                }
                Err(e) => v.toast_n(e.user_message(), cx),
            }
            cx.notify();
        }));
        out.push(
            div()
                .id("wb-hardlink-warning-banner")
                .w_full()
                .px(px(10.0 * scale))
                .py(px(4.0 * scale))
                .bg(ha(pal.warning, 0.14))
                .border_b_1()
                .border_color(ha(pal.warning, 0.35))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    div()
                        .text_size(px(10.5 * scale))
                        .text_color(rgb(pal.warning))
                        .child("⚠ 该文件存在多个硬链接（nlink > 1）：原子保存将替换目标并断开旧硬链接"),
                )
                .child(save_copy_btn)
                .into_any_element(),
        );
    }

    // Shared multi-window live session indicator (replaces legacy DraftLockTable read-only block!)
    if wb.attached_view_count() > 1 {
        out.push(
            div()
                .id("wb-shared-session-banner")
                .w_full()
                .px(px(10.0 * scale))
                .py(px(3.5 * scale))
                .bg(ha(pal.info, 0.12))
                .border_b_1()
                .border_color(ha(pal.info, 0.30))
                .text_size(px(10.0 * scale))
                .text_color(rgb(pal.info))
                .child(format!(
                    "⇄ 共享文档会话已同步（当前 {} 个窗口共同查看/编辑同一快照）",
                    wb.attached_view_count()
                ))
                .into_any_element(),
        );
    }

    if wb.access_mode() == AccessMode::ReadOnly {
        if wb.kind != WorkbenchKind::Markdown || deck.deck_preview_mode != DeckPreviewMode::Rendered
        {
            let reason = wb
                .readonly_reason()
                .unwrap_or_else(|| "read_only".to_string());
            let msg = format!("只读模式：{reason}（禁止落盘覆盖）");
            out.push(
                div()
                    .w_full()
                    .px(px(10.0 * scale))
                    .py(px(4.0 * scale))
                    .bg(ha(pal.warning, 0.14))
                    .border_b_1()
                    .border_color(ha(pal.warning, 0.35))
                    .text_size(px(10.5 * scale))
                    .text_color(rgb(pal.warning))
                    .child(msg)
                    .into_any_element(),
            );
        }
    }

    if wb.find_open {
        let in_md_prev = wb.kind == WorkbenchKind::Markdown
            && deck.deck_preview_mode == DeckPreviewMode::Rendered;
        let status = wb.find_status_label(in_md_prev);
        let sf = InputSurfaceId::DeckMarkdownFind;
        let foc = deck.effective_input_surface() == sf;
        let inp = render_single_line_input(
            "wb-find-input",
            sf,
            &wb.find_buf,
            "查找文本…",
            foc,
            deck.cursor_blink_on,
            &deck.ime_marked_text,
            11.5 * scale,
            pal,
            cx,
        );
        let case_btn = chip(
            "wb-find-case",
            "Aa",
            if wb.find_options.case_sensitive {
                pal.accent
            } else {
                pal.text_muted
            },
            if wb.find_options.case_sensitive {
                pal.accent
            } else {
                pal.drawer_bg
            },
            if wb.find_options.case_sensitive {
                0.24
            } else {
                0.85
            },
            scale,
        )
        .on_click(cx.listener(|v, _: &ClickEvent, _, cx| {
            v.workbench.find_options.case_sensitive = !v.workbench.find_options.case_sensitive;
            v.workbench.run_find();
            cx.notify();
        }));
        let word_btn = chip(
            "wb-find-word",
            "W",
            if wb.find_options.whole_word {
                pal.accent
            } else {
                pal.text_muted
            },
            if wb.find_options.whole_word {
                pal.accent
            } else {
                pal.drawer_bg
            },
            if wb.find_options.whole_word {
                0.24
            } else {
                0.85
            },
            scale,
        )
        .on_click(cx.listener(|v, _: &ClickEvent, _, cx| {
            v.workbench.find_options.whole_word = !v.workbench.find_options.whole_word;
            v.workbench.run_find();
            cx.notify();
        }));
        let regex_btn = chip(
            "wb-find-regex",
            ".*",
            if wb.find_options.regex {
                pal.accent
            } else {
                pal.text_muted
            },
            if wb.find_options.regex {
                pal.accent
            } else {
                pal.drawer_bg
            },
            if wb.find_options.regex { 0.24 } else { 0.85 },
            scale,
        )
        .on_click(cx.listener(|v, _: &ClickEvent, _, cx| {
            v.workbench.find_options.regex = !v.workbench.find_options.regex;
            v.workbench.run_find();
            cx.notify();
        }));
        let prev_btn = chip(
            "wb-find-prev",
            "↑",
            pal.text_primary,
            pal.drawer_bg,
            0.85,
            scale,
        )
        .on_click(cx.listener(move |v, _: &ClickEvent, _, cx| {
            v.workbench.step_find(false, in_md_prev);
            cx.notify();
        }));
        let next_btn = chip(
            "wb-find-next",
            "↓",
            pal.text_primary,
            pal.drawer_bg,
            0.85,
            scale,
        )
        .on_click(cx.listener(move |v, _: &ClickEvent, _, cx| {
            v.workbench.step_find(true, in_md_prev);
            cx.notify();
        }));
        let close_btn = chip(
            "wb-find-close",
            "✕",
            pal.text_muted,
            pal.drawer_bg,
            0.7,
            scale,
        )
        .on_click(cx.listener(|v, _: &ClickEvent, _, cx| {
            v.workbench.find_open = false;
            v.deck_md_find_open = false;
            if v.active_input_surface == Some(InputSurfaceId::DeckMarkdownFind) {
                v.active_input_surface = None;
            }
            cx.notify();
        }));

        let fb = div()
            .id("wb-find-bar")
            .w_full()
            .px(px(10.0 * scale))
            .py(px(5.0 * scale))
            .bg(rgb(pal.card_bg))
            .border_b_1()
            .border_color(ha(pal.border_subtle, 0.65))
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(8.0 * scale))
            .child(
                div()
                    .flex_1()
                    .max_w(px(360.0 * scale))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(4.0 * scale))
                    .child(div().flex_1().child(inp))
                    .child(case_btn)
                    .child(word_btn)
                    .child(regex_btn),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.0 * scale))
                    .child(
                        div()
                            .text_size(px(10.5 * scale))
                            .text_color(rgb(pal.text_muted))
                            .child(status),
                    )
                    .child(prev_btn)
                    .child(next_btn)
                    .child(close_btn),
            );
        out.push(fb.into_any_element());
    }

    if wb.goto_line_open {
        let sf = InputSurfaceId::DeckGotoLine;
        let foc = deck.effective_input_surface() == sf;
        let inp = render_single_line_input(
            "wb-goto-input",
            sf,
            &wb.goto_line_buf,
            "输入行号或 行:列 后回车…",
            foc,
            deck.cursor_blink_on,
            &deck.ime_marked_text,
            11.5 * scale,
            pal,
            cx,
        );
        let go_btn = chip(
            "wb-goto-submit",
            "跳转",
            pal.accent,
            pal.accent,
            0.22,
            scale,
        )
        .on_click(cx.listener(|v, _: &ClickEvent, _, cx| {
            v.workbench.submit_goto_line();
            if v.active_input_surface == Some(InputSurfaceId::DeckGotoLine) {
                v.active_input_surface = None;
            }
            cx.notify();
        }));
        let close_btn = chip(
            "wb-goto-close",
            "✕",
            pal.text_muted,
            pal.drawer_bg,
            0.7,
            scale,
        )
        .on_click(cx.listener(|v, _: &ClickEvent, _, cx| {
            v.workbench.goto_line_open = false;
            if v.active_input_surface == Some(InputSurfaceId::DeckGotoLine) {
                v.active_input_surface = None;
            }
            cx.notify();
        }));
        let gb = div()
            .id("wb-goto-bar")
            .w_full()
            .px(px(10.0 * scale))
            .py(px(5.0 * scale))
            .bg(rgb(pal.card_bg))
            .border_b_1()
            .border_color(ha(pal.border_subtle, 0.65))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0 * scale))
            .child(div().w(px(260.0 * scale)).child(inp))
            .child(go_btn)
            .child(close_btn);
        out.push(gb.into_any_element());
    }

    out
}

/// Render the main viewport body for Markdown, Code, or JSON via the native GPUI surfaces.
pub fn render_workbench_body(
    deck: &ProjectDeckView,
    pal: &ThemePalette,
    max_col_width: Option<f32>,
    cx: &Context<ProjectDeckView>,
) -> Option<AnyElement> {
    let wb = &deck.workbench;
    if !wb.is_active() {
        return None;
    }
    let cfg = deck.cfg();
    let code_theme = code_theme_from_palette(pal, cfg);
    let md_theme = markdown_theme_from_palette(pal, cfg);

    match wb.kind {
        WorkbenchKind::Markdown => match deck.deck_preview_mode {
            DeckPreviewMode::Rendered => {
                let mv = wb.markdown_view.as_ref()?;
                Some(render_markdown_pane(mv, &md_theme, max_col_width, cx))
            }
            DeckPreviewMode::Split => {
                let surf = wb.code_surface.as_ref()?;
                let mv = wb.markdown_view.as_ref()?;
                let left = div()
                    .flex_1()
                    .min_w(px(0.0))
                    .h_full()
                    .border_r_1()
                    .border_color(ha(pal.border_subtle, 0.7))
                    .child(render_code_list_pane(
                        "wb-md-split-src",
                        surf,
                        &code_theme,
                        cx,
                    ));
                let right = div()
                    .flex_1()
                    .min_w(px(0.0))
                    .h_full()
                    .child(render_markdown_pane(mv, &md_theme, None, cx));
                Some(
                    div()
                        .id("wb-md-split-stage")
                        .flex_1()
                        .min_w(px(0.0))
                        .min_h(px(0.0))
                        .size_full()
                        .flex()
                        .flex_row()
                        .child(left)
                        .child(right)
                        .into_any_element(),
                )
            }
            DeckPreviewMode::Edit | DeckPreviewMode::Raw => {
                let surf = wb.code_surface.as_ref()?;
                Some(render_code_list_pane(
                    "wb-md-src-list",
                    surf,
                    &code_theme,
                    cx,
                ))
            }
        },
        WorkbenchKind::Code => {
            let surf = wb.code_surface.as_ref()?;
            let code_el = render_code_list_pane("wb-code-list", surf, &code_theme, cx);
            if wb.show_outline && !surf.analysis.symbols.symbols().is_empty() {
                let outline = render_outline_panel(surf, &code_theme, cx, |v, target_byte, cx| {
                    if let Some(ref mut s) = v.workbench.code_surface {
                        s.reveal_source_byte(target_byte);
                    }
                    cx.notify();
                });
                let ol_w = px((220.0 * cfg.ui_scale.max(0.75)).round());
                let side = div()
                    .id("wb-code-outline-side")
                    .w(ol_w)
                    .h_full()
                    .flex_shrink_0()
                    .bg(rgb(pal.drawer_bg))
                    .border_l_1()
                    .border_color(ha(pal.border_subtle, 0.65))
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .px(px(10.0))
                            .py(px(6.0))
                            .border_b_1()
                            .border_color(ha(pal.border_subtle, 0.5))
                            .text_size(px(10.5 * cfg.ui_scale.max(0.75)))
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(pal.text_muted))
                            .child("符号大纲"),
                    )
                    .child(div().flex_1().min_h(px(0.0)).child(outline));
                Some(
                    div()
                        .id("wb-code-with-outline")
                        .flex_1()
                        .min_w(px(0.0))
                        .min_h(px(0.0))
                        .size_full()
                        .flex()
                        .flex_row()
                        .child(div().flex_1().min_w(px(0.0)).h_full().child(code_el))
                        .child(side)
                        .into_any_element(),
                )
            } else {
                Some(code_el)
            }
        }
        WorkbenchKind::Json => {
            let surf = wb.code_surface.as_ref()?;
            match surf.json_tab {
                JsonViewTab::Tree if surf.json_doc.is_some() => {
                    let tree = render_json_tree_panel(
                        surf,
                        &code_theme,
                        cx,
                        |v, node_id: JsonNodeId, cx| {
                            if let Some(ref mut s) = v.workbench.code_surface {
                                s.select_json_node(node_id);
                            }
                            cx.notify();
                        },
                        |v, node_id: JsonNodeId, cx| {
                            if let Some(ref mut s) = v.workbench.code_surface {
                                s.json_tree_state.toggle_expand(node_id);
                                s.refresh_json_tree_rows();
                            }
                            cx.notify();
                        },
                        |v, arr_id: JsonNodeId, next_lim: usize, cx| {
                            if let Some(ref mut s) = v.workbench.code_surface {
                                s.json_tree_state.load_more_array_items(arr_id, next_lim);
                                s.refresh_json_tree_rows();
                            }
                            cx.notify();
                        },
                        |v, node_id: JsonNodeId, decoded: bool, cx| {
                            if let Some(val) = v
                                .workbench
                                .code_surface
                                .as_ref()
                                .and_then(|s| s.copy_json_node_value(node_id, decoded))
                            {
                                cx.write_to_clipboard(ClipboardItem::new_string(val));
                                v.toast_n("✓ 已复制 JSON 节点值", cx);
                            }
                        },
                    );
                    let raw_side = render_code_list_pane("wb-json-tree-src", surf, &code_theme, cx);
                    Some(
                        div()
                            .id("wb-json-tree-split")
                            .flex_1()
                            .min_w(px(0.0))
                            .min_h(px(0.0))
                            .size_full()
                            .flex()
                            .flex_row()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .h_full()
                                    .border_r_1()
                                    .border_color(ha(pal.border_subtle, 0.7))
                                    .child(tree),
                            )
                            .child(div().flex_1().min_w(px(0.0)).h_full().child(raw_side))
                            .into_any_element(),
                    )
                }
                _ => Some(render_code_list_pane(
                    "wb-json-code-list",
                    surf,
                    &code_theme,
                    cx,
                )),
            }
        }
        WorkbenchKind::None => None,
    }
}

/// Render the bottom status bar for Code, JSON, and Markdown views (Doc 05 §6 & §8):
/// displays Ln/Col, Encoding/BOM, EOL, Indent/Tab, Worktree/Scope, Edit/ReadOnly/Dirty status,
/// and for Markdown also word count, reading time, and rendering diagnostics.
pub fn render_workbench_status_bar(
    deck: &ProjectDeckView,
    pal: &ThemePalette,
) -> Option<AnyElement> {
    let wb = &deck.workbench;
    if !wb.is_active() {
        return None;
    }
    let surf = wb.code_surface.as_ref()?;
    let scale = deck.cfg().ui_scale.max(0.75);
    let (line_1b, col_1b) = surf.active_char_line_col();
    let total_lines = surf.snapshot.line_count();
    let enc = &surf.snapshot.encoding;
    let enc_lbl = match enc.encoding {
        SourceEncoding::Utf8 => "UTF-8",
        SourceEncoding::Utf8Bom => "UTF-8 BOM",
        SourceEncoding::Utf16Le => "UTF-16 LE (RO)",
        SourceEncoding::Utf16Be => "UTF-16 BE (RO)",
        SourceEncoding::InvalidUtf8 => "非 UTF-8 (RO)",
        SourceEncoding::Binary => "Binary (RO)",
    };
    let eol_lbl = match enc.newline {
        NewlineStyle::Lf => "LF",
        NewlineStyle::Crlf => "CRLF",
        NewlineStyle::Cr => "CR",
        NewlineStyle::Mixed => "Mixed EOL",
        NewlineStyle::None => "LF",
    };
    let wt_lbl = deck
        .current_deck_root()
        .and_then(|r| r.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "独立文件".into());
    let save_lbl = if wb.has_conflict() {
        "冲突"
    } else if wb.is_dirty() {
        "未保存"
    } else if !wb.is_writable() {
        "只读"
    } else if surf.editable_mode {
        "可编辑"
    } else {
        "阅读"
    };

    let (left_text, right_text) = if wb.kind == WorkbenchKind::Markdown {
        let (words, mins, diags) = wb
            .markdown_view
            .as_ref()
            .map(MarkdownViewState::document_stats)
            .unwrap_or((0, 0, 0));
        let diag_lbl = if diags == 0 {
            "渲染正常".to_string()
        } else {
            format!("{diags} 项渲染诊断")
        };
        (
            format!("{words} 字 · 约 {mins} 分钟阅读 · 源码 L{line_1b}:{col_1b} ({total_lines}行)"),
            format!("{enc_lbl} · {eol_lbl} · {wt_lbl} · {save_lbl} · {diag_lbl}"),
        )
    } else {
        let ind_lbl = if wb.kind == WorkbenchKind::Json {
            match surf.json_indent {
                IndentStyle::Spaces(n) => format!("{n} Spaces"),
                IndentStyle::Tab => "Tab".to_string(),
            }
        } else {
            format!("Tab {}", surf.tab_size)
        };
        let sem_lbl = semantic_status_short_label(&surf.semantic_status);
        (
            format!(
                "Ln {line_1b}, Col {col_1b} · {total_lines} 行 · {}",
                surf.language.display_name()
            ),
            format!("{enc_lbl} · {eol_lbl} · {ind_lbl} · {wt_lbl} · {save_lbl} · {sem_lbl}"),
        )
    };

    Some(
        div()
            .id("wb-bottom-status-bar")
            .w_full()
            .px(px(12.0 * scale))
            .py(px(3.5 * scale))
            .bg(ha(pal.topbar_bg, 0.85))
            .border_t_1()
            .border_color(ha(pal.border_subtle, 0.65))
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .child(
                div()
                    .text_size(px(10.0 * scale))
                    .text_color(rgb(pal.text_secondary))
                    .child(left_text),
            )
            .child(
                div()
                    .text_size(px(10.0 * scale))
                    .text_color(rgb(pal.text_muted))
                    .child(right_text),
            )
            .into_any_element(),
    )
}

fn render_code_list_pane(
    id: &'static str,
    surf: &CodeSurfaceState,
    theme: &CodeTheme,
    cx: &Context<ProjectDeckView>,
) -> AnyElement {
    let char_w = (theme.font_size_px * 0.62).max(6.0);
    render_virtualized_code_list_with_hscroll(
        id,
        surf,
        theme,
        cx,
        |v: &mut ProjectDeckView,
         disp_idx: usize,
         ev: &MouseDownEvent,
         w: &mut Window,
         cx: &mut Context<ProjectDeckView>| {
            w.focus(&v.focus_handle);
            let cmd_click = ev.modifiers.platform;
            let mut should_sync_split = false;
            if let Some(ref mut s) = v.workbench.code_surface {
                s.handle_row_mouse_down(disp_idx, ev);
                if s.editable_mode {
                    v.focus_input_surface(InputSurfaceId::DeckMarkdownEditor);
                }
                should_sync_split = v.workbench.kind == WorkbenchKind::Markdown
                    && v.deck_preview_mode == DeckPreviewMode::Split;
            }
            if cmd_click && v.workbench.kind == WorkbenchKind::Code {
                v.trigger_workbench_goto_definition(cx);
                return;
            }
            if should_sync_split {
                v.workbench.sync_split_preview_to_editor();
            }
            cx.notify();
        },
        |v: &mut ProjectDeckView,
         disp_idx: usize,
         ev: &MouseMoveEvent,
         cx: &mut Context<ProjectDeckView>| {
            if let Some(ref mut s) = v.workbench.code_surface {
                if s.handle_row_mouse_move(disp_idx, ev) {
                    cx.notify();
                }
            }
        },
        |v: &mut ProjectDeckView, src_line: usize, cx: &mut Context<ProjectDeckView>| {
            if let Some(ref mut s) = v.workbench.code_surface {
                s.toggle_fold_at_source_line(src_line);
                cx.notify();
            }
        },
        move |v: &mut ProjectDeckView, delta_x: f32, cx: &mut Context<ProjectDeckView>| {
            if let Some(ref mut s) = v.workbench.code_surface {
                if s.scroll_horizontal_by(delta_x, char_w) {
                    cx.notify();
                }
            }
        },
    )
}

fn render_markdown_pane(
    mv: &MarkdownViewState,
    theme: &MarkdownTheme,
    max_col_width: Option<f32>,
    cx: &Context<ProjectDeckView>,
) -> AnyElement {
    render_markdown_virtual_body(mv, theme, max_col_width, cx, |v, action, cx| {
        handle_markdown_action(v, action, cx);
    })
}

pub fn handle_markdown_action(
    v: &mut ProjectDeckView,
    action: MarkdownAction,
    cx: &mut Context<ProjectDeckView>,
) {
    if let Some(ref mut mv) = v.workbench.markdown_view {
        if mv.handle_local_action(&action) {
            if matches!(action, MarkdownAction::ToggleCodeWrap) {
                v.deck_code_wrap = mv.code_wrap;
            }
            cx.notify();
            return;
        }
    }

    match action {
        MarkdownAction::CopyText { text, label } => {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
            v.toast_n(label, cx);
        }
        MarkdownAction::OpenLink(target) => match target {
            LinkTarget::Anchor(frag) => {
                v.workbench.push_current_nav_entry_public("md_anchor");
                if let Some(ref mut mv) = v.workbench.markdown_view {
                    if !mv.scroll_to_anchor(&frag) {
                        v.toast_n(format!("未找到锚点 #{frag}"), cx);
                    }
                    cx.notify();
                }
            }
            LinkTarget::ExternalUrl(url) => {
                let lower = url.to_ascii_lowercase();
                if lower.starts_with("http://")
                    || lower.starts_with("https://")
                    || lower.starts_with("mailto:")
                {
                    let _ = std::process::Command::new("open").arg(&url).spawn();
                    v.toast_n(format!("已在默认浏览器打开 {url}"), cx);
                } else {
                    v.toast_n("出于安全限制，已阻止非 HTTP(S) 链接协议", cx);
                }
            }
            LinkTarget::RelativeFile {
                path,
                fragment,
                line,
                ..
            } => {
                v.workbench.push_current_nav_entry_public("md_rel_link");
                let md_path = v.deck_selected_full_path.as_deref();
                let auth_root = v.current_deck_root();
                match snaildock_markdown::resolve_safe_local_resource(
                    &path,
                    md_path,
                    auth_root.as_deref(),
                ) {
                    Ok((resolved, resolved_frag)) => {
                        let lr = line.map(|l| (l, l));
                        v.open_file_in_deck_preview(resolved, lr, cx);
                        if let Some(frag) = fragment.or(resolved_frag) {
                            if let Some(ref mut mv) = v.workbench.markdown_view {
                                mv.scroll_to_anchor(&frag);
                            }
                        }
                    }
                    Err(err) => {
                        v.toast_n(format!("已阻止越界链接：{err}"), cx);
                    }
                }
            }
        },
        MarkdownAction::OpenImageLightbox { path, caption } => {
            v.lightbox_request_gen = v.lightbox_request_gen.wrapping_add(1);
            match ImageLightboxState::try_open(path, caption) {
                Ok(lb) => {
                    v.image_lightbox = Some(lb);
                    v.notify_host_if_embedded(cx);
                    cx.notify();
                }
                Err(e) => v.toast_n(e, cx),
            }
        }
        MarkdownAction::RequestRemoteImage { url, caption } => {
            if !is_allowed_remote_image_url(&url) {
                v.toast_n("出于 SSRF 安全策略，已阻止加载该远端图片地址", cx);
                return;
            }
            v.lightbox_request_gen = v.lightbox_request_gen.wrapping_add(1);
            let req_gen = v.lightbox_request_gen;
            v.lightbox_remote_loading_url = Some(url.clone());
            v.toast_n("正在下载远端图片…", cx);
            let wk = cx.entity().downgrade();
            cx.spawn(async move |_, cx| {
                let url_c = url.clone();
                let res = cx
                    .background_executor()
                    .spawn(async move { fetch_remote_image_to_cache(&url_c) })
                    .await;
                let _ = wk.update(cx, |v, cx| {
                    if v.lightbox_request_gen != req_gen {
                        return;
                    }
                    v.lightbox_remote_loading_url = None;
                    match res {
                        Ok(path) => match ImageLightboxState::try_open(path, caption) {
                            Ok(lb) => {
                                v.image_lightbox = Some(lb);
                                v.notify_host_if_embedded(cx);
                            }
                            Err(e) => v.toast_n(e, cx),
                        },
                        Err(e) => v.toast_n(e, cx),
                    }
                    cx.notify();
                });
            })
            .detach();
        }
        MarkdownAction::ToggleTaskCheckbox {
            item_span,
            currently_checked,
        } => {
            let w = v.embedded_stage_width();
            match v
                .workbench
                .toggle_markdown_task_checkbox(item_span, currently_checked, w)
            {
                Ok(()) => {
                    v.sync_legacy_deck_fields_from_workbench();
                    cx.notify();
                }
                Err(e) => v.toast_n(e, cx),
            }
        }
        MarkdownAction::OpenStandaloneCode {
            language,
            content,
            title,
        } => {
            let ret_path = v.deck_selected_full_path.clone();
            let wrap = v.deck_code_wrap;
            v.workbench
                .open_virtual_snippet(language.clone(), content, title.clone(), ret_path, wrap);
            v.deck_selected_kind = if language.is_json() {
                FilePreviewKind::Json
            } else {
                FilePreviewKind::Code
            };
            v.deck_preview_mode = DeckPreviewMode::Raw;
            v.toast_n(
                format!("已在独立只读代码视图打开 {title}（可点击“← 返回原文档”）"),
                cx,
            );
            cx.notify();
        }
        _ => {}
    }
}
