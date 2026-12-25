use std::{
    cell::RefCell,
    collections::HashMap,
    mem::{replace, take},
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use gpui::{
    div, point, prelude::*, px, rgb, size, App, Bounds, ClipboardItem, Context, EntityInputHandler,
    FocusHandle, Focusable, KeyDownEvent, MouseButton, MouseMoveEvent, MouseUpEvent, Pixels, Point,
    Render, Timer, UTF16Selection, WeakEntity, Window,
};
use snaildock_document::{ConflictState, TrustScope};
use snaildock_domain::{I18n, Settings, SplitWorkspaceLayout};
use snaildock_platform::{self as plat, LocalMediaServer, MediaViewerMode, PreviewThemeColors};
use snaildock_runtime::{
    self as rt, FilePreviewKind, FilePreviewKind as FK, GitChangeItem, SnailDockCoordinator,
    ProjectFileItem,
};
use parking_lot::Mutex;

use crate::{
    actions::{
        CopyFromTerminal, NavigateBackSession, NavigateForwardSession, PasteToTerminal,
        TerminalFindNext, TerminalFindPrevious, TerminalSelectAll, ToggleTerminalFind,
    },
    deck_editor::{self, DeckDocMut, DeckSaveError},
    diff_render::{DiffCacheSlot, DiffCacheSlots, DiffRenderHost, DiffViewMode},
    document_host::{
        markdown_theme_from_palette, DocumentSessionStore, DocumentWorkbench,
        RestoredHandoffDocument, WorkbenchJumpOutcome, WorkbenchKind,
    },
    drawers,
    files_window::{release_all_draft_locks_for_window, release_draft_lock},
    lightbox::{self, ImageLightboxState},
    split_workspace::SplitPaneFocus,
    text_input::{
        self as ti, InputSurfaceId, InputSurfaceId as IS, SingleLineInputHost, TextInputBuffer,
        TextInputDragState,
    },
    theme::ThemePalette,
    workspace::{
        cursor_blink_visible_at, resolve_palette_for_settings, step_preview_font_scale,
        DeckMode as DM, DeckPreviewMode as PM, SnailDockWorkspaceView, PendingUnsavedMdAction,
    },
};

enum DeckGitBgResult {
    Changes(u64, PathBuf, Vec<GitChangeItem>),
    LineMarks(u64, PathBuf, Arc<HashMap<usize, char>>),
    Diff(u64, PathBuf, String, String),
}

#[derive(Default)]
struct DeckGitBgState {
    changes_gen: u64,
    marks_gen: u64,
    diff_gen: u64,
    auto_open_first_diff: bool,
    results: Arc<Mutex<Vec<DeckGitBgResult>>>,
    changes_root: Option<PathBuf>,
}

/// Which host owns this `ProjectDeckView`.
#[derive(Clone)]
pub enum DeckHost {
    EmbeddedWorkspace(WeakEntity<SnailDockWorkspaceView>),
    PersistentFilesWindow {
        follow_active: bool,
        locked_root: Option<String>,
    },
    StandaloneFilePreview,
}

impl DeckHost {
    pub fn is_embedded(&self) -> bool {
        matches!(self, Self::EmbeddedWorkspace(_))
    }

    pub fn is_files_win(&self) -> bool {
        matches!(self, Self::PersistentFilesWindow { .. })
    }

    pub fn is_preview_win(&self) -> bool {
        matches!(self, Self::StandaloneFilePreview)
    }

    pub fn is_follow_active(&self) -> bool {
        matches!(
            self,
            Self::PersistentFilesWindow {
                follow_active: true,
                ..
            }
        )
    }
}

/// Full-window image lightbox overlay backed by `ProjectDeckView`.
pub struct DeckLightboxOverlay {
    deck: WeakEntity<ProjectDeckView>,
}

impl DeckLightboxOverlay {
    pub fn new(deck: WeakEntity<ProjectDeckView>) -> Self {
        Self { deck }
    }
}

impl Render for DeckLightboxOverlay {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.deck
            .update(cx, |deck, cx| {
                let pal = deck.effective_palette();
                let (vw, vh) = deck.viewport_dims(window);
                deck.image_lightbox.clone().map_or_else(
                    || div().into_any_element(),
                    |lb| {
                        lightbox::render_image_lightbox_overlay(&lb, vw, vh, &pal, cx)
                            .into_any_element()
                    },
                )
            })
            .unwrap_or_else(|_| div().into_any_element())
    }
}

/// Dedicated GPUI view owning Project Deck state (files tree, Git diff, Markdown AST reader/editor,
/// CSV/JSON/code viewer, WKWebView media preview, draft locking, and image lightbox).
///
/// Reused across:
/// - Main workspace `MainRoute::ProjectDeck` (`DeckHost::EmbeddedWorkspace`),
/// - Persistent independent Files Window (`FilesWindowView`),
/// - Standalone File Preview popup (`FilePreviewWindowView`).
pub struct ProjectDeckView {
    pub window_uid: u64,
    pub host: DeckHost,
    pub focus_handle: FocusHandle,
    pub needs_focus: bool,
    pub coordinator: SnailDockCoordinator,
    pub sidebar_offset_px: f32,
    pub sidebar_live_resizing: bool,
    pub embedded_webview_allowed: bool,
    pub embedded_stage_rect: Option<[f32; 4]>,
    pub embedded_in_split: bool,
    pub split_layout: SplitWorkspaceLayout,
    pub last_window_width: f32,
    pub last_window_height: f32,
    pub deck_image_zoom: f32,
    pub deck_mode: DM,
    pub deck_preview_mode: PM,
    pub deck_diff_view_mode: DiffViewMode,
    pub deck_nav_collapsed: bool,
    pub deck_show_hidden: bool,
    pub deck_show_toc: bool,
    pub dragging_deck_splitter: bool,
    pub dragging_toc_splitter: bool,
    pub deck_code_wrap: bool,
    pub deck_viewing_diff: bool,
    pub deck_dirty: bool,
    pub deck_external_conflict: bool,
    pub deck_md_find_open: bool,
    pub deck_project_override: Option<String>,
    pub deck_focus_dir: Option<String>,
    pub deck_selected_rel_path: Option<String>,
    pub deck_readonly_reason: Option<String>,
    pub deck_save_error: Option<String>,
    pub deck_live_url_override: Option<String>,
    pub deck_selected_full_path: Option<PathBuf>,
    pub deck_draft_path: Option<PathBuf>,
    pub deck_expanded_dirs: Vec<String>,
    pub deck_files: Vec<ProjectFileItem>,
    pub deck_changes: Vec<GitChangeItem>,
    pub deck_selected_kind: FilePreviewKind,
    pub deck_file_content: String,
    pub deck_editor_buf: TextInputBuffer,
    pub deck_content_rev: u64,
    pub deck_editor_rev: u64,
    deck_synced_rev: u64,
    pub deck_selected_lines: Option<(usize, usize)>,
    pub deck_last_dir_click: Option<(String, Instant, bool)>,
    pub deck_context_menu: Option<(ProjectFileItem, f32, f32)>,
    pub deck_disk_mtime_ns: i64,
    pub deck_disk_snapshot: Option<Vec<u8>>,
    pub pending_unsaved_md_action: Option<PendingUnsavedMdAction>,
    pub deck_git_line_marks: Arc<HashMap<usize, char>>,
    pub workbench: DocumentWorkbench,
    pub(crate) diff_cache: RefCell<DiffCacheSlots>,
    pub(crate) deck_csv_cache: RefCell<Option<Arc<drawers::ParsedCsvTable>>>,
    pub image_lightbox: Option<ImageLightboxState>,
    pub lightbox_request_gen: u64,
    pub lightbox_remote_loading_url: Option<String>,
    pub active_input_surface: Option<InputSurfaceId>,
    pub active_input_bounds: Bounds<Pixels>,
    pub input_bounds_map: HashMap<InputSurfaceId, (Bounds<Pixels>, f32, f32)>,
    pub dragging_text_input: Option<TextInputDragState>,
    pub ime_marked_text: String,
    pub ime_marked_selection_utf16: Option<Range<usize>>,
    pub cursor_blink_epoch: Instant,
    pub cursor_blink_on: bool,
    deck_git_bg: DeckGitBgState,
    pub window_active: bool,
    pub window_occluded: bool,
    last_occlusion_epoch: u64,
    last_display_env_epoch: u64,
    cached_display_key: Option<String>,
}

impl Focusable for ProjectDeckView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Drop for ProjectDeckView {
    fn drop(&mut self) {
        if !self.is_embedded() {
            let uid = self.window_uid;
            LocalMediaServer::release_window(uid);
            plat::destroy_preview_webview_for_window(uid);
            release_all_draft_locks_for_window(uid);
            plat::release_macos_window_uid_tracking(uid);
        }
        self.coordinator.release_window_slot();
    }
}

impl SingleLineInputHost for ProjectDeckView {
    fn input_focus_handle(&self) -> FocusHandle {
        self.focus_handle.clone()
    }
    fn focus_input_surface(&mut self, surface: InputSurfaceId) {
        ProjectDeckView::focus_input_surface(self, surface);
    }
    fn active_input_bounds_mut(&mut self) -> &mut Bounds<Pixels> {
        &mut self.active_input_bounds
    }
    fn input_bounds_map_mut(&mut self) -> &mut HashMap<InputSurfaceId, (Bounds<Pixels>, f32, f32)> {
        &mut self.input_bounds_map
    }
    fn dragging_text_input(&self) -> Option<TextInputDragState> {
        self.dragging_text_input
    }
    fn set_dragging_text_input(&mut self, drag: Option<TextInputDragState>) {
        self.dragging_text_input = drag;
    }
    fn reset_cursor_blink(&mut self) {
        ProjectDeckView::reset_cursor_blink(self);
    }
    fn input_buffer_mut(&mut self, surface: InputSurfaceId) -> Option<&mut TextInputBuffer> {
        ProjectDeckView::input_buffer_mut(self, surface)
    }
}

impl DiffRenderHost for ProjectDeckView {
    fn diff_ui_scale(&self) -> f32 {
        self.cfg().ui_scale.max(0.75)
    }
    fn diff_preview_font_scale(&self) -> f32 {
        self.cfg().preview_font_scale
    }
    fn diff_font_family(&self) -> &str {
        &self.cfg().font_family
    }
    fn diff_cache_slots(&self) -> &RefCell<DiffCacheSlots> {
        &self.diff_cache
    }
    fn diff_selected_full_path(&self) -> Option<PathBuf> {
        self.deck_selected_full_path.clone()
    }
    fn set_diff_view_mode(&mut self, _slot: DiffCacheSlot, mode: DiffViewMode) {
        self.deck_diff_view_mode = mode;
    }
    fn jump_to_diff_line(&mut self, full_path: PathBuf, line: usize, cx: &mut Context<Self>) {
        self.deck_mode = DM::Files;
        self.open_file_in_deck_preview(full_path, Some((line, line)), cx);
    }
}

impl ProjectDeckView {
    pub fn new(
        window_uid: u64,
        host: DeckHost,
        initial_file: Option<PathBuf>,
        win_dims: (f32, f32),
        cx: &mut Context<Self>,
    ) -> Self {
        let mut c = SnailDockCoordinator::initialize().expect("init deck coordinator");
        c.set_owns_terminal_stage(false);
        let wake_rx = c.take_ui_wake_receiver();
        let fh = cx.focus_handle();
        let mut ed_buf = TextInputBuffer::new_multiline("");
        ed_buf.set_max_bytes(Some(deck_editor::DECK_MAX_EDITOR_BUFFER_BYTES));
        let disp = plat::cached_window_display_snapshot(window_uid);
        let embedded = matches!(host, DeckHost::EmbeddedWorkspace(_));

        let mut this = Self {
            window_uid,
            host,
            focus_handle: fh,
            needs_focus: !embedded,
            coordinator: c,
            sidebar_offset_px: 0.0,
            sidebar_live_resizing: false,
            embedded_webview_allowed: !embedded,
            embedded_stage_rect: None,
            embedded_in_split: false,
            split_layout: SplitWorkspaceLayout::default(),
            last_window_width: win_dims.0.max(520.0),
            last_window_height: win_dims.1.max(420.0),
            deck_image_zoom: 0.0,
            deck_mode: DM::Files,
            deck_preview_mode: PM::Rendered,
            deck_diff_view_mode: DiffViewMode::Split,
            deck_nav_collapsed: false,
            deck_show_hidden: false,
            deck_show_toc: true,
            dragging_deck_splitter: false,
            dragging_toc_splitter: false,
            deck_code_wrap: false,
            deck_viewing_diff: false,
            deck_dirty: false,
            deck_external_conflict: false,
            deck_md_find_open: false,
            deck_project_override: None,
            deck_focus_dir: None,
            deck_selected_rel_path: None,
            deck_readonly_reason: None,
            deck_save_error: None,
            deck_live_url_override: None,
            deck_selected_full_path: None,
            deck_draft_path: None,
            deck_expanded_dirs: vec!["docs".into(), "src".into()],
            deck_files: Vec::new(),
            deck_changes: Vec::new(),
            deck_selected_kind: FK::Code,
            deck_file_content: String::new(),
            deck_editor_buf: ed_buf,
            deck_content_rev: 1,
            deck_editor_rev: 1,
            deck_synced_rev: 1,
            deck_selected_lines: None,
            deck_last_dir_click: None,
            deck_context_menu: None,
            deck_disk_mtime_ns: 0,
            deck_disk_snapshot: None,
            pending_unsaved_md_action: None,
            deck_git_line_marks: Default::default(),
            workbench: DocumentWorkbench::new(),
            diff_cache: Default::default(),
            deck_csv_cache: Default::default(),
            image_lightbox: None,
            lightbox_request_gen: 0,
            lightbox_remote_loading_url: None,
            active_input_surface: None,
            active_input_bounds: Bounds::default(),
            input_bounds_map: HashMap::new(),
            dragging_text_input: None,
            ime_marked_text: String::new(),
            ime_marked_selection_utf16: None,
            cursor_blink_epoch: Instant::now(),
            cursor_blink_on: true,
            deck_git_bg: DeckGitBgState::default(),
            window_active: true,
            window_occluded: false,
            last_occlusion_epoch: plat::macos_occlusion_epoch(),
            last_display_env_epoch: plat::macos_display_env_epoch(),
            cached_display_key: disp.display_key,
        };

        if let Some(fp) = initial_file {
            this.deck_project_override = fp.parent().map(|p| p.to_string_lossy().into_owned());
            this.open_file_in_deck(fp);
        } else {
            this.refresh_deck_files();
        }

        if let Some(rx) = wake_rx {
            cx.spawn(async move |wk, cx| {
                let mut last = Instant::now() - Duration::from_millis(16);
                while rx.recv().await.is_ok() {
                    let dt = last.elapsed();
                    if dt < Duration::from_millis(8) {
                        Timer::after(Duration::from_millis(8) - dt).await;
                        while rx.try_recv().is_ok() {}
                    }
                    last = Instant::now();
                    if wk.update(cx, |v, cx| v.handle_wake_tick(cx)).is_err() {
                        break;
                    }
                }
            })
            .detach();
        }

        cx.spawn(async move |wk, cx| {
            let mut n = 0u64;
            let mut sleep = Duration::from_millis(180);
            loop {
                Timer::after(sleep).await;
                n = n.wrapping_add(1);
                let Ok(next) = wk.update(cx, |v, cx| v.maint_tick(n, cx)) else {
                    break;
                };
                sleep = next;
            }
        })
        .detach();

        this
    }

    pub fn is_embedded(&self) -> bool {
        self.host.is_embedded()
    }

    pub fn is_preview_win(&self) -> bool {
        self.host.is_preview_win()
    }

    pub fn is_files_win(&self) -> bool {
        self.host.is_files_win()
    }

    pub fn is_follow_active(&self) -> bool {
        self.host.is_follow_active()
    }

    pub fn has_lightbox(&self) -> bool {
        self.image_lightbox.is_some()
    }

    pub fn active_toast(&self) -> Option<(String, Instant)> {
        self.coordinator
            .active_toast()
            .map(|(m, ts)| (m.to_string(), ts))
    }

    pub fn cfg(&self) -> &Settings {
        &self.coordinator.settings
    }

    pub fn cfg_mut(&mut self) -> &mut Settings {
        &mut self.coordinator.settings
    }

    pub fn tr(&self, k: &str) -> String {
        I18n::global().get(self.cfg().language, k).to_string()
    }

    pub fn toast(&mut self, msg: impl Into<String>) {
        self.coordinator.show_toast(msg);
    }

    pub fn toast_n(&mut self, msg: impl Into<String>, cx: &mut Context<Self>) {
        let msg = msg.into();
        if let DeckHost::EmbeddedWorkspace(ref ws) = self.host {
            // Forward to the host workspace coordinator asynchronously via `cx.defer` so calling
            // `toast_n` from inside a workspace-initiated `deck_view.update(...)` can never panic
            // with a re-entrant `SnailDockWorkspaceView` borrow.
            self.coordinator.last_toast = None;
            let ws = ws.clone();
            cx.defer(move |cx| {
                let _ = ws.update(cx, |v, cx| {
                    v.coordinator.show_toast(msg);
                    cx.notify();
                });
            });
        } else {
            self.toast(msg);
        }
        cx.notify();
    }

    pub fn save(&mut self) {
        self.coordinator.save_settings();
    }

    pub fn effective_palette(&self) -> ThemePalette {
        resolve_palette_for_settings(self.cfg(), None, self.cached_display_key.as_deref())
    }

    pub fn computed_sidebar_width(&self) -> f32 {
        if self.is_embedded() {
            self.sidebar_offset_px
        } else {
            0.0
        }
    }

    pub fn embedded_stage_origin_x(&self) -> f32 {
        if self.is_embedded() {
            self.embedded_stage_rect
                .map_or_else(|| self.computed_sidebar_width(), |r| r[0])
        } else {
            0.0
        }
    }

    pub fn embedded_stage_origin_y(&self) -> f32 {
        if self.is_embedded() {
            self.embedded_stage_rect
                .map_or_else(|| (36.0 * self.cfg().ui_scale.max(0.75)).round(), |r| r[1])
        } else {
            (38.0 * self.cfg().ui_scale.max(0.75)).round()
        }
    }

    pub fn embedded_stage_width(&self) -> f32 {
        if self.is_embedded() {
            if let Some([_, _, w, _]) = self.embedded_stage_rect {
                if w > 40.0 {
                    return w;
                }
            }
            let ww = if self.last_window_width > 100.0 {
                self.last_window_width
            } else {
                1280.0
            };
            (ww - self.computed_sidebar_width()).max(0.0)
        } else if self.last_window_width > 100.0 {
            self.last_window_width
        } else {
            1280.0
        }
    }

    pub fn computed_deck_nav_width(&self) -> f32 {
        let s = self.cfg().ui_scale.max(0.75);
        let raw = self.cfg().project_files_width.clamp(180.0, 460.0) * s;
        if self.embedded_in_split {
            let max_w = (self.embedded_stage_width() * 0.55).max(160.0 * s);
            raw.min(max_w)
        } else {
            raw
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn set_embedded_viewport(
        &mut self,
        sidebar_w: f32,
        win_w: f32,
        win_h: f32,
        stage_rect: Option<[f32; 4]>,
        in_split: bool,
        split_layout: SplitWorkspaceLayout,
        webview_allowed: bool,
        sidebar_live_resizing: bool,
    ) {
        self.embedded_webview_allowed = webview_allowed;
        self.sidebar_live_resizing = sidebar_live_resizing;
        self.embedded_in_split = in_split;
        self.split_layout = split_layout;
        let prev_stage_w = self.embedded_stage_rect.map(|r| r[2]);
        self.embedded_stage_rect = stage_rect;
        let mut need_md_reset = false;
        if !sidebar_live_resizing && (self.sidebar_offset_px - sidebar_w).abs() > 0.5 {
            self.sidebar_offset_px = sidebar_w;
            need_md_reset = true;
        }
        if !sidebar_live_resizing {
            match (prev_stage_w, stage_rect.map(|r| r[2])) {
                (Some(a), Some(b)) if (a - b).abs() > 2.0 => need_md_reset = true,
                (None, Some(_)) | (Some(_), None) => need_md_reset = true,
                _ => {}
            }
        }
        if win_w > 100.0 && (self.last_window_width - win_w).abs() > 2.0 {
            self.last_window_width = win_w;
            if !sidebar_live_resizing {
                need_md_reset = true;
            }
        }
        if need_md_reset {
            self.reset_deck_markdown_list_layout();
        }
        if win_h > 100.0 {
            self.last_window_height = win_h;
        }
    }

    pub fn clear_input_focus(&mut self) {
        self.active_input_surface = None;
        self.ime_marked_text.clear();
        self.ime_marked_selection_utf16 = None;
    }

    pub fn toggle_md_find(&mut self, cx: &mut Context<Self>) {
        if self.deck_mode != DM::Files || !self.workbench.is_active() {
            return;
        }
        self.workbench.find_open = !self.workbench.find_open;
        self.deck_md_find_open = self.workbench.find_open;
        if self.workbench.find_open {
            self.workbench.goto_line_open = false;
            self.focus_input_surface(IS::DeckMarkdownFind);
            if !self.workbench.find_buf.as_str().is_empty() {
                self.workbench.run_find();
            }
        } else if self.active_input_surface == Some(IS::DeckMarkdownFind) {
            self.active_input_surface = None;
        }
        cx.notify();
    }

    pub fn toggle_workbench_goto_line(&mut self, cx: &mut Context<Self>) {
        if self.deck_mode != DM::Files || !self.workbench.is_active() {
            return;
        }
        self.workbench.goto_line_open = !self.workbench.goto_line_open;
        if self.workbench.goto_line_open {
            self.workbench.find_open = false;
            self.deck_md_find_open = false;
            self.workbench.goto_line_buf.select_all();
            self.focus_input_surface(IS::DeckGotoLine);
        } else if self.active_input_surface == Some(IS::DeckGotoLine) {
            self.active_input_surface = None;
        }
        cx.notify();
    }

    pub fn step_workbench_find(&mut self, forward: bool, cx: &mut Context<Self>) {
        if !self.workbench.is_active() {
            return;
        }
        let in_md_prev = self.workbench.kind == WorkbenchKind::Markdown
            && self.deck_preview_mode == PM::Rendered;
        self.workbench.step_find(forward, in_md_prev);
        cx.notify();
    }

    pub fn trigger_workbench_goto_definition(&mut self, cx: &mut Context<Self>) {
        let outcome = self.workbench.goto_definition_at_cursor();
        self.apply_workbench_jump_outcome(outcome, cx);
    }

    pub fn jump_to_workbench_navigation_target(
        &mut self,
        target: snaildock_code::NavigationTarget,
        allow_external: bool,
        cx: &mut Context<Self>,
    ) {
        let outcome = self
            .workbench
            .jump_to_navigation_target(&target, allow_external);
        self.apply_workbench_jump_outcome(outcome, cx);
    }

    fn apply_workbench_jump_outcome(
        &mut self,
        outcome: WorkbenchJumpOutcome,
        cx: &mut Context<Self>,
    ) {
        match outcome {
            WorkbenchJumpOutcome::SameFile { label, .. } => {
                self.toast_n(label, cx);
            }
            WorkbenchJumpOutcome::OtherFile {
                path,
                line_1based,
                col_1based,
                label,
            } => {
                self.open_file_in_deck_preview(path, Some((line_1based, line_1based)), cx);
                if let Some(ref mut surf) = self.workbench.code_surface {
                    surf.reveal_line_col(line_1based, col_1based);
                }
                self.toast_n(label, cx);
            }
            WorkbenchJumpOutcome::MultipleTargets { label, .. }
            | WorkbenchJumpOutcome::ExternalPathNeedsApproval { label, .. } => {
                self.toast_n(label, cx);
                cx.notify();
            }
            WorkbenchJumpOutcome::NoneFound(msg) => {
                self.toast_n(msg, cx);
            }
        }
    }

    pub fn navigate_workbench_history(&mut self, back: bool, cx: &mut Context<Self>) {
        let Some(loc) = self.workbench.navigate_history(back) else {
            return;
        };
        let same = self.deck_selected_full_path.as_ref().is_some_and(|p| {
            p == &loc.path || std::fs::canonicalize(p).ok().as_ref() == Some(&loc.path)
        });
        if same {
            if let Some(byte) = loc.byte_offset {
                if let Some(ref mut surf) = self.workbench.code_surface {
                    surf.reveal_source_byte(byte);
                }
                if let Some(ref mut mv) = self.workbench.markdown_view {
                    mv.reveal_source_byte(byte);
                }
            } else {
                self.workbench.reveal_line_range(loc.line_1based);
            }
        } else {
            self.open_file_in_deck_preview(loc.path, Some((loc.line_1based, loc.line_1based)), cx);
            if let Some(byte) = loc.byte_offset {
                if let Some(ref mut surf) = self.workbench.code_surface {
                    surf.reveal_source_byte(byte);
                }
                if let Some(ref mut mv) = self.workbench.markdown_view {
                    mv.reveal_source_byte(byte);
                }
            }
        }
        cx.notify();
    }

    pub fn sync_legacy_deck_fields_from_workbench(&mut self) {
        if !self.workbench.is_active() {
            return;
        }
        self.deck_dirty = self.workbench.is_dirty();
        self.deck_external_conflict = self.workbench.has_conflict();
        self.deck_md_find_open = self.workbench.find_open;
        if self.workbench.has_conflict() {
            if matches!(self.workbench.conflict_state(), ConflictState::Deleted) {
                self.deck_save_error = Some("deck.editor.fileDeletedOnDisk".into());
            }
        }
        if !self.deck_dirty {
            if let Some(ref p) = self.deck_selected_full_path {
                release_draft_lock(self.window_uid, p);
            }
        }
    }

    fn resolve_trust_scope(&self, root: Option<&Path>) -> TrustScope {
        let Some(root) = root else {
            return TrustScope::Untrusted;
        };
        let canon_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let registered = self.coordinator.projects.iter().any(|p| {
            let p_path = Path::new(&p.path);
            let cp = std::fs::canonicalize(p_path).unwrap_or_else(|_| p_path.to_path_buf());
            cp == canon_root || canon_root.starts_with(&cp)
        });
        if registered {
            TrustScope::Trusted
        } else {
            TrustScope::Untrusted
        }
    }

    pub fn export_workbench_handoff(
        &self,
    ) -> (
        Option<snaildock_domain::DeckDraftSnapshot>,
        Option<snaildock_domain::DocumentWorkbenchHandoffV2>,
    ) {
        if self.workbench.is_active() {
            return self.workbench.export_handoff(
                self.window_uid,
                self.deck_preview_mode,
                self.deck_show_toc,
            );
        }
        let legacy = self
            .deck_dirty
            .then(|| snaildock_domain::DeckDraftSnapshot {
                window_id: self.window_uid,
                file_path: self
                    .deck_selected_full_path
                    .as_ref()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                unsaved_content: self.deck_editor_buf.as_str().to_string(),
                cursor_offset: self.deck_editor_buf.cursor,
                scroll_y: 0.0,
            });
        (legacy, None)
    }

    pub fn apply_workbench_handoff(&mut self, restored: &RestoredHandoffDocument) {
        let kind = rt::classify_file_kind(&restored.path);
        let root = restored
            .scope_root
            .clone()
            .or_else(|| self.current_deck_root());
        let trust = self.resolve_trust_scope(root.as_deref());
        let note = self.tr("files.textTruncated");
        let w = self.embedded_stage_width();
        self.deck_selected_full_path = Some(restored.path.clone());
        self.deck_selected_rel_path = root
            .as_deref()
            .and_then(|r| restored.path.strip_prefix(r).ok())
            .map(|p| p.to_string_lossy().into_owned())
            .or_else(|| {
                restored
                    .path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
            });
        self.deck_selected_kind = kind;
        self.deck_mode = DM::Files;
        self.deck_viewing_diff = false;
        if let Some(show_toc) = restored.show_toc {
            self.deck_show_toc = show_toc;
        }
        if let Some(wrap) = restored.wrap {
            self.deck_code_wrap = wrap;
        }
        if let Some(ref vm) = restored.view_mode {
            self.deck_preview_mode = match vm.as_str() {
                "preview" => PM::Rendered,
                "split" => PM::Split,
                "source" | "code_edit" => PM::Edit,
                _ => PM::Raw,
            };
        }
        if self
            .workbench
            .restore_handoff(restored, kind, trust, &note, w)
        {
            if matches!(
                restored.view_mode.as_deref(),
                Some("source" | "split" | "code_edit")
            ) {
                self.workbench.set_editable_mode(true);
            }
            self.sync_legacy_deck_fields_from_workbench();
            self.deck_file_content = self.workbench.current_text_string();
        }
    }

    pub fn notify_focused_in_split(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        w.focus(&self.focus_handle);
        if self.embedded_in_split {
            if let DeckHost::EmbeddedWorkspace(ref ws) = self.host {
                let ws = ws.clone();
                // Always defer cross-entity host update so `SnailDockWorkspaceView` can never
                // re-enter `ProjectDeckView::update` while `self` is borrowed.
                cx.defer(move |cx| {
                    let _ = ws.update(cx, |v, cx| {
                        v.mark_split_files_pane_focused_from_deck(cx);
                    });
                });
            }
        }
    }

    pub fn focus_agent_pane_if_split(&mut self, _w: Option<&mut Window>, cx: &mut Context<Self>) {
        self.clear_input_focus();
        if self.embedded_in_split {
            if let DeckHost::EmbeddedWorkspace(ref ws) = self.host {
                let ws = ws.clone();
                cx.defer(move |cx| {
                    let _ = ws.update(cx, |v, cx| {
                        v.focus_split_pane(SplitPaneFocus::Agent, None, cx);
                    });
                });
            }
        }
    }

    pub fn toggle_split_from_embedded_deck(&mut self, cx: &mut Context<Self>) {
        if let DeckHost::EmbeddedWorkspace(ref ws) = self.host {
            let ws = ws.clone();
            cx.defer(move |cx| {
                let _ = ws.update(cx, |v, cx| {
                    v.toggle_split_or_expand_files_from_deck(cx);
                });
            });
        }
    }

    pub fn sync_from_hub(&mut self) -> bool {
        self.coordinator.pull_from_hub_if_newer()
    }

    pub fn set_window_active(&mut self, active: bool) {
        self.window_active = active;
        if active {
            self.last_display_env_epoch = 0;
            self.last_occlusion_epoch = 0;
        }
        self.refresh_display_and_occlusion();
        self.reset_cursor_blink();
    }

    fn refresh_display_and_occlusion(&mut self) {
        let de = plat::macos_display_env_epoch();
        if self.last_display_env_epoch != de {
            self.last_display_env_epoch = de;
            self.cached_display_key =
                plat::cached_window_display_snapshot(self.window_uid).display_key;
        }
        let oe = plat::macos_occlusion_epoch();
        if self.last_occlusion_epoch != oe {
            self.last_occlusion_epoch = oe;
            self.window_occluded = plat::is_macos_window_occluded(self.window_uid);
        }
    }

    fn handle_wake_tick(&mut self, cx: &mut Context<Self>) {
        self.refresh_display_and_occlusion();
        let hub = self.coordinator.pull_from_hub_if_newer();
        let git = self.drain_deck_git_bg_results();
        if (hub || git) && !self.window_occluded {
            cx.notify();
        }
    }

    fn maint_tick(&mut self, n: u64, cx: &mut Context<Self>) -> Duration {
        let was_occ = self.window_occluded;
        self.refresh_display_and_occlusion();
        let occ = self.window_occluded;
        let mut chg = (was_occ && !occ) | self.drain_deck_git_bg_results();
        if self.is_embedded() {
            if self.coordinator.expire_toast_if_needed() {
                chg = true;
                if let DeckHost::EmbeddedWorkspace(ref ws) = self.host {
                    let ws = ws.clone();
                    cx.defer(move |cx| {
                        let _ = ws.update(cx, |_, cx| cx.notify());
                    });
                }
            }
        } else if self.coordinator.tick(false) {
            chg = true;
        }
        if self.is_follow_active() && !self.deck_dirty {
            if let Some(p) = self.coordinator.active_project_path() {
                if self.deck_project_override.as_deref() != Some(p.as_str()) {
                    self.deck_project_override = Some(p);
                    self.deck_focus_dir = None;
                    self.refresh_deck_files();
                    chg = true;
                }
            }
        }
        let poll_disk =
            n.is_multiple_of(6) && !occ && (!self.is_embedded() || self.embedded_webview_allowed);
        if poll_disk {
            let (root, note) = (self.current_deck_root(), self.tr("files.textTruncated"));
            if self.workbench.is_active() {
                let w = self.embedded_stage_width();
                if self.workbench.poll_disk_change(root.as_deref(), &note, w) {
                    self.sync_legacy_deck_fields_from_workbench();
                    self.deck_file_content = self.workbench.current_text_string();
                    self.mark_deck_content_replaced();
                    chg = true;
                }
            } else if self
                .deck_doc_mut()
                .poll_external_disk_change(root.as_deref(), &note)
            {
                self.mark_deck_content_replaced();
                chg = true;
            }
        }
        if self.workbench.is_active() {
            let w = self.embedded_stage_width();
            if self.workbench.sync_from_session_if_changed(w) {
                self.sync_legacy_deck_fields_from_workbench();
                chg = true;
            }
        }
        let next_b =
            !self.window_active || cursor_blink_visible_at(self.cursor_blink_epoch.elapsed());
        let blink_chg = replace(&mut self.cursor_blink_on, next_b) != next_b;
        let has_cur = !occ && self.window_active && self.effective_input_surface() != IS::Terminal;
        if !occ && (chg || (blink_chg && has_cur)) {
            cx.notify();
        }
        Duration::from_millis(if occ {
            500
        } else if !self.window_active {
            250
        } else {
            180
        })
    }

    pub fn effective_input_surface(&self) -> InputSurfaceId {
        if self.workbench.goto_line_open {
            return IS::DeckGotoLine;
        }
        if self.workbench.find_open || self.deck_md_find_open {
            return IS::DeckMarkdownFind;
        }
        if self.deck_mode == DM::Files && !self.deck_viewing_diff {
            if self
                .workbench
                .code_surface
                .as_ref()
                .is_some_and(|s| s.editable_mode)
            {
                return IS::DeckMarkdownEditor;
            }
            if self.deck_selected_kind == FK::Markdown
                && matches!(self.deck_preview_mode, PM::Raw | PM::Edit | PM::Split)
            {
                return IS::DeckMarkdownEditor;
            }
        }
        IS::Terminal
    }

    pub fn reset_cursor_blink(&mut self) {
        self.cursor_blink_epoch = Instant::now();
        self.cursor_blink_on = true;
    }

    pub fn focus_input_surface(&mut self, surface: InputSurfaceId) {
        self.ime_marked_text.clear();
        self.ime_marked_selection_utf16 = None;
        self.workbench.set_ime_preedit(String::new());
        self.reset_cursor_blink();
        self.active_input_surface = Some(surface);
    }

    pub fn input_buffer_mut(&mut self, surface: InputSurfaceId) -> Option<&mut TextInputBuffer> {
        match surface {
            IS::DeckMarkdownFind => Some(&mut self.workbench.find_buf),
            IS::DeckGotoLine => Some(&mut self.workbench.goto_line_buf),
            _ => None,
        }
    }

    fn on_input_surface_mutated(&mut self, s: InputSurfaceId) {
        if s == IS::DeckMarkdownFind {
            self.workbench.run_find();
        }
    }

    fn insert_into_input_surface(
        &mut self,
        surf: InputSurfaceId,
        text: &str,
        cx: &mut Context<Self>,
    ) {
        if surf == IS::DeckMarkdownEditor && self.workbench.is_active() {
            let w = self.embedded_stage_width();
            match self.workbench.insert_text_at_selection(text, w) {
                Ok(()) => {
                    self.sync_legacy_deck_fields_from_workbench();
                    if self.workbench.kind == WorkbenchKind::Markdown
                        && self.deck_preview_mode == PM::Split
                    {
                        self.workbench.sync_split_preview_to_editor();
                    }
                    cx.notify();
                }
                Err(e) => self.toast_n(e, cx),
            }
            return;
        }
        let (chg, lim) = self.input_buffer_mut(surf).map_or((false, false), |b| {
            (b.insert_str(text), b.take_limit_exceeded())
        });
        if lim {
            let m = self.tr("deck.editor.limitExceeded");
            self.toast_n(m, cx);
        } else if chg {
            self.on_input_surface_mutated(surf);
            cx.notify();
        }
    }

    pub fn return_to_workspace_if_embedded(
        &mut self,
        _w: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        self.active_input_surface = None;
        if let DeckHost::EmbeddedWorkspace(ref ws) = self.host {
            let ws = ws.clone();
            cx.defer(move |cx| {
                let _ = ws.update(cx, |v, cx| v.return_to_workspace_from_deck(None, cx));
            });
        }
    }

    pub fn notify_host_if_embedded(&self, cx: &mut Context<Self>) {
        if let DeckHost::EmbeddedWorkspace(ref ws) = self.host {
            let ws = ws.clone();
            cx.defer(move |cx| {
                let _ = ws.update(cx, |_, cx| cx.notify());
            });
        }
    }

    pub fn viewport_dims(&self, w: &Window) -> (f32, f32) {
        let b = w.bounds();
        let (bw, bh) = (f32::from(b.size.width), f32::from(b.size.height));
        (
            if bw > 100.0 {
                bw
            } else {
                self.last_window_width.max(320.0)
            },
            if bh > 100.0 {
                bh
            } else {
                self.last_window_height.max(240.0)
            },
        )
    }

    pub fn deck_doc_mut(&mut self) -> DeckDocMut<'_> {
        DeckDocMut {
            mode: &mut self.deck_mode,
            preview_mode: &mut self.deck_preview_mode,
            viewing_diff: &mut self.deck_viewing_diff,
            selected_rel_path: &mut self.deck_selected_rel_path,
            selected_full_path: &mut self.deck_selected_full_path,
            selected_kind: &mut self.deck_selected_kind,
            file_content: &mut self.deck_file_content,
            editor_buf: &mut self.deck_editor_buf,
            selected_lines: &mut self.deck_selected_lines,
            disk_mtime_ns: &mut self.deck_disk_mtime_ns,
            disk_snapshot: &mut self.deck_disk_snapshot,
            draft_path: &mut self.deck_draft_path,
            dirty: &mut self.deck_dirty,
            external_conflict: &mut self.deck_external_conflict,
            readonly_reason: &mut self.deck_readonly_reason,
            save_error: &mut self.deck_save_error,
            pending_unsaved_action: &mut self.pending_unsaved_md_action,
        }
    }

    pub fn bump_deck_content_rev(&mut self) {
        self.deck_content_rev = self.deck_content_rev.wrapping_add(1).max(1);
    }

    fn mark_deck_content_replaced(&mut self) {
        self.deck_editor_rev = self.deck_editor_rev.wrapping_add(1).max(1);
        self.deck_synced_rev = self.deck_editor_rev;
        self.bump_deck_content_rev();
    }

    pub fn ensure_workbench_ready_for_render(
        &mut self,
        window: &Window,
        pal: &ThemePalette,
        cx: &Context<Self>,
    ) {
        if !self.workbench.is_active() {
            return;
        }
        let avail_w = self.embedded_stage_width();
        let code_fs = (12.0 * self.cfg().ui_scale.max(0.75) * self.cfg().preview_font_scale.clamp(0.80, 1.50))
            .clamp(9.5, 26.0);
        let char_w = (code_fs * 0.62).max(6.0);
        let pane_w = if self.workbench.kind == WorkbenchKind::Markdown
            && self.deck_preview_mode == PM::Split
        {
            (avail_w * 0.5).max(240.0)
        } else {
            avail_w
        };
        self.workbench.sync_from_session_if_changed(avail_w);
        if let Some(ref mut surf) = self.workbench.code_surface {
            surf.set_viewport_width(pane_w, char_w);
        }
        self.sync_legacy_deck_fields_from_workbench();

        if self.workbench.kind == WorkbenchKind::Markdown {
            let md_theme = markdown_theme_from_palette(pal, self.cfg());
            let scale_factor = window.scale_factor().max(1.0);
            let budget = DocumentSessionStore::global().budget();
            if let Some(ref mut mv) = self.workbench.markdown_view {
                if !self.workbench.markdown_scroll_hook_attached {
                    let wk_toc = cx.entity().downgrade();
                    mv.list_state.set_scroll_handler(move |ev, _, app| {
                        let top = ev.visible_range.start;
                        let wk = wk_toc.clone();
                        app.defer(move |app| {
                            let _ = wk.update(app, |v, cx| {
                                let mut anchor_for_split: Option<usize> = None;
                                let mut toc_changed = false;
                                if let Some(ref mut mv) = v.workbench.markdown_view {
                                    if let Some(item) = mv.projection.get(top) {
                                        let blk = item.block_index;
                                        let byte = item.source_span.start;
                                        mv.scroll_anchor =
                                            snaildock_document::ScrollAnchor::at_byte(byte);
                                        anchor_for_split = Some(byte);
                                        let next = mv.doc.outline.active_index_for_block(blk);
                                        if next != mv.active_toc_idx {
                                            mv.active_toc_idx = next;
                                            toc_changed = true;
                                        }
                                    }
                                }
                                if v.deck_preview_mode == PM::Split {
                                    if let Some(byte) = anchor_for_split {
                                        if v.workbench.sync_split_editor_to_preview_byte(byte) {
                                            toc_changed = true;
                                        }
                                    }
                                }
                                if toc_changed {
                                    cx.notify();
                                }
                            });
                        });
                    });
                    self.workbench.markdown_scroll_hook_attached = true;
                }
                mv.ensure_artifacts_for_theme(&md_theme, scale_factor, &budget);
            }
        }
    }

    pub fn ensure_deck_markdown_cache(&mut self) {
        if self.workbench.is_active() {
            let w = self.embedded_stage_width();
            self.workbench.sync_from_session_if_changed(w);
            self.sync_legacy_deck_fields_from_workbench();
        }
    }

    pub fn adjust_preview_font_scale(&mut self, delta: f32) {
        let s = &mut self.cfg_mut().preview_font_scale;
        *s = step_preview_font_scale(*s, delta);
        self.save();
        self.reset_deck_markdown_list_layout();
    }

    pub fn reset_preview_font_scale(&mut self) {
        self.cfg_mut().preview_font_scale = 1.0;
        self.save();
        self.reset_deck_markdown_list_layout();
    }

    pub fn handle_zoom_action(&mut self, direction: i8) {
        if let Some(ref mut lb) = self.image_lightbox {
            if direction > 0 {
                lb.zoom_by_factor(1.25);
            } else if direction < 0 {
                lb.zoom_by_factor(0.8);
            } else {
                lb.reset_fit();
            }
            return;
        }
        if direction > 0 {
            self.adjust_preview_font_scale(0.1);
        } else if direction < 0 {
            self.adjust_preview_font_scale(-0.1);
        } else {
            self.reset_preview_font_scale();
        }
    }

    pub fn reset_deck_markdown_list_layout(&mut self) {
        let avail_w = self.embedded_stage_width();
        if let Some(ref mut mv) = self.workbench.markdown_view {
            mv.last_theme_tag = 0;
            mv.rebuild_projection_preserving_anchor(avail_w);
        }
        if let Some(ref mut surf) = self.workbench.code_surface {
            surf.rebuild_display_map();
        }
    }

    fn after_open_deck_file(
        &mut self,
        root: Option<PathBuf>,
        rel: String,
        full: PathBuf,
        kind: FilePreviewKind,
        _clr: bool,
    ) {
        self.mark_deck_content_replaced();
        self.deck_live_url_override = None;
        self.deck_git_line_marks = Default::default();

        if DocumentWorkbench::handles_kind(kind, self.deck_viewing_diff, self.deck_mode) {
            let trust = self.resolve_trust_scope(root.as_deref());
            let note = self.tr("files.textTruncated");
            let avail_w = self.embedded_stage_width();
            if self.workbench.open_file(
                &full,
                root.as_deref(),
                kind,
                trust,
                &note,
                self.deck_code_wrap,
                avail_w,
            ) {
                let edit_on =
                    kind == FK::Markdown && matches!(self.deck_preview_mode, PM::Edit | PM::Split);
                self.workbench.set_editable_mode(edit_on);
                self.sync_legacy_deck_fields_from_workbench();
            } else {
                self.workbench.detach_session();
            }
        } else {
            self.workbench.detach_session();
        }

        if matches!(
            kind,
            FK::Code | FK::Markdown | FK::Json | FK::Html | FK::Csv
        ) {
            if let Some(r) = root {
                self.spawn_deck_git_marks_bg(r, rel, full);
            }
        }
    }

    fn after_open_git_diff(&mut self, root: Option<PathBuf>, rel: String, _clr: bool) {
        self.workbench.detach_session();
        self.mark_deck_content_replaced();
        self.deck_live_url_override = None;
        self.deck_git_line_marks = Default::default();
        if self.active_input_surface == Some(IS::DeckMarkdownEditor) {
            self.active_input_surface = None;
        }
        if let Some(r) = root {
            self.spawn_deck_git_diff_bg(r, rel);
        }
    }

    fn enter_deck_changes_mode(&mut self) {
        self.deck_mode = DM::Changes;
        self.deck_git_bg.auto_open_first_diff = true;
        self.refresh_deck_files();
        if self.deck_git_bg.changes_root == self.current_deck_root() {
            if let Some(f) = self.deck_changes.first().cloned() {
                self.deck_git_bg.auto_open_first_diff = false;
                self.open_git_diff_in_deck(&f.rel_path);
            }
        }
    }

    fn deck_lock_path(&self) -> Option<PathBuf> {
        self.deck_draft_path
            .clone()
            .or_else(|| self.deck_selected_full_path.clone())
    }

    pub fn request_open_file_in_deck(&mut self, full_path: PathBuf, cx: &mut Context<Self>) {
        let (root, note) = (self.current_deck_root(), self.tr("files.textTruncated"));
        if let Some((rel, kind)) =
            self.deck_doc_mut()
                .request_open_file(root.as_deref(), full_path.clone(), &note)
        {
            self.after_open_deck_file(root, rel, full_path, kind, true);
        }
        cx.notify();
    }

    pub fn open_file_in_deck_preview(
        &mut self,
        full_path: PathBuf,
        line_range: Option<(usize, usize)>,
        cx: &mut Context<Self>,
    ) {
        self.request_open_file_in_deck(full_path.clone(), cx);
        if self.deck_selected_full_path.as_ref() == Some(&full_path) {
            if let Some((s, e)) = line_range {
                let tot = self.deck_file_content.lines().count().max(1);
                let sl = s.clamp(1, tot);
                self.deck_selected_lines = Some((sl, e.clamp(sl, tot)));
                if self.deck_selected_kind == FK::Markdown {
                    self.deck_preview_mode = PM::Edit;
                    self.workbench.set_editable_mode(true);
                    if self.workbench.is_writable() {
                        self.focus_input_surface(IS::DeckMarkdownEditor);
                    }
                } else {
                    match self.deck_selected_kind {
                        FK::Html | FK::Svg => self.deck_preview_mode = PM::Raw,
                        FK::Csv | FK::Json => self.deck_preview_mode = PM::Edit,
                        _ => {}
                    }
                }
                self.workbench.reveal_line_range(sl);
            } else {
                self.workbench.reveal_line_range(1);
            }
        }
        cx.notify();
    }

    pub fn request_open_git_diff_in_deck(
        &mut self,
        rel_path: String,
        switch_to_changes_tab: bool,
        cx: &mut Context<Self>,
    ) {
        let root = self.current_deck_root();
        if self.deck_doc_mut().request_open_git_diff(
            root.as_deref(),
            rel_path.clone(),
            switch_to_changes_tab,
            |_, _| "⏳ 正在后台加载 Git Diff…".into(),
        ) {
            self.after_open_git_diff(root, rel_path, true);
        }
        cx.notify();
    }

    pub fn request_switch_deck_to_changes(&mut self, cx: &mut Context<Self>) {
        if self.deck_dirty {
            self.pending_unsaved_md_action = Some(PendingUnsavedMdAction::SwitchToChanges);
            cx.notify();
            return;
        }
        self.enter_deck_changes_mode();
        cx.notify();
    }

    pub fn request_close_deck_drawer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.deck_dirty {
            self.pending_unsaved_md_action = Some(if self.is_preview_win() {
                PendingUnsavedMdAction::CloseWindow
            } else {
                PendingUnsavedMdAction::CloseDeck
            });
            cx.notify();
            return;
        }
        if self.is_preview_win() {
            window.remove_window();
        } else {
            self.return_to_workspace_if_embedded(Some(window), cx);
            cx.notify();
        }
    }

    pub fn resolve_unsaved_md_prompt(
        &mut self,
        save_first: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let saved = self.deck_lock_path();
        let next = if self.workbench.is_active() {
            if save_first {
                if self.save_deck_markdown_file().is_err() {
                    cx.notify();
                    return;
                }
            } else {
                self.reload_deck_file_from_disk();
                self.deck_dirty = false;
                if let Some(ref p) = saved {
                    release_draft_lock(self.window_uid, p);
                }
            }
            self.pending_unsaved_md_action.take()
        } else {
            self.deck_dirty = false;
            self.pending_unsaved_md_action.take()
        };
        if let Some(act) = next {
            use PendingUnsavedMdAction as PA;
            match act {
                PA::OpenFile(p) => self.open_file_in_deck(p),
                PA::OpenDiff {
                    rel_path,
                    switch_to_changes_tab,
                } => {
                    if switch_to_changes_tab {
                        self.deck_mode = DM::Changes;
                        self.refresh_deck_files();
                    }
                    self.open_git_diff_in_deck(&rel_path);
                }
                PA::SwitchToChanges => self.enter_deck_changes_mode(),
                PA::CloseDeck => self.return_to_workspace_if_embedded(Some(window), cx),
                PA::CloseWindow => return window.remove_window(),
                PA::SwitchToSession(sid) => {
                    if let Some(ref s) = sid {
                        self.coordinator.select_session(s);
                    }
                    if let DeckHost::EmbeddedWorkspace(ref ws) = self.host {
                        let ws = ws.clone();
                        let sid = sid.clone();
                        cx.defer(move |cx| {
                            let _ = ws.update(cx, |v, cx| {
                                if let Some(ref s) = sid {
                                    v.coordinator.select_session(s);
                                }
                                v.return_to_workspace_from_deck(None, cx);
                            });
                        });
                    }
                }
            }
        }
        cx.notify();
    }

    pub fn prepare_for_project_open(
        &mut self,
        project_path: Option<String>,
        preferred_mode: Option<DM>,
    ) {
        self.coordinator.pull_from_hub_if_newer();
        let prev = self.current_deck_root();
        if let Some(p) = project_path {
            self.deck_project_override = Some(p);
        } else if let Some(active) = self.coordinator.active_work_root() {
            self.deck_project_override = Some(active);
        }
        let changed = prev != self.current_deck_root();
        if changed {
            self.workbench.detach_session();
            self.deck_doc_mut().reset_for_project_switch();
            self.mark_deck_content_replaced();
            self.deck_changes.clear();
            self.deck_git_bg.changes_root = None;
            self.deck_focus_dir = None;
            self.deck_last_dir_click = None;
            self.deck_live_url_override = None;
        }
        self.refresh_deck_files();
        if let Some(m) = preferred_mode {
            self.deck_mode = m;
        } else if changed {
            self.deck_mode = DM::Files;
        }
        if self.deck_mode == DM::Changes {
            if self.deck_git_bg.changes_root == self.current_deck_root()
                && !self.deck_changes.is_empty()
            {
                let need = self
                    .deck_selected_rel_path
                    .as_ref()
                    .is_none_or(|cur| !self.deck_changes.iter().any(|c| &c.rel_path == cur));
                if need {
                    if let Some(f) = self.deck_changes.first().cloned() {
                        self.open_git_diff_in_deck(&f.rel_path);
                    }
                }
            } else {
                self.deck_git_bg.auto_open_first_diff = true;
            }
        } else if self.deck_selected_full_path.is_none() || self.deck_viewing_diff {
            if let Some(p) = self.deck_selected_full_path.clone().filter(|p| p.is_file()) {
                self.open_file_in_deck(p);
            } else if let Some(r) = self.current_deck_root() {
                let rd = r.join("README.md");
                if rd.is_file() {
                    self.open_file_in_deck(rd);
                } else if let Some(f) = self.deck_files.iter().find(|it| !it.is_dir).cloned() {
                    self.open_file_in_deck(f.full_path);
                }
            }
        }
        self.needs_focus = true;
    }

    pub fn apply_deck_state(&mut self, root: Option<String>, file: Option<PathBuf>, mode: DM) {
        if let Some(r) = root {
            self.deck_project_override = Some(r);
        }
        self.deck_mode = mode;
        self.refresh_deck_files();
        if let Some(fp) = file {
            self.open_file_in_deck(fp);
        }
        self.needs_focus = true;
    }

    pub fn apply_ui_restore_state(&mut self, ui: &snaildock_domain::WorkspaceUiRestoreState) {
        self.deck_nav_collapsed = ui.deck_nav_collapsed;
        self.deck_show_hidden = ui.deck_show_hidden;
        self.deck_show_toc = ui.deck_show_toc;
        self.deck_code_wrap = ui.deck_code_wrap;
        self.deck_diff_view_mode = if ui.deck_diff_view_mode == "unified" {
            DiffViewMode::Unified
        } else {
            DiffViewMode::Split
        };
        self.deck_mode = if ui.deck_mode == "changes" {
            DM::Changes
        } else {
            DM::Files
        };
        if let Some(ref d) = ui.deck_project_override {
            if Path::new(d).is_dir() {
                self.deck_project_override = Some(d.clone());
            }
        }
        if self.deck_mode == DM::Changes {
            self.enter_deck_changes_mode();
        } else {
            self.refresh_deck_files();
            if let Some(ref fs) = ui.deck_selected_file {
                let fp = PathBuf::from(fs);
                if fp.is_file() {
                    self.open_file_in_deck(fp);
                    let pm = match ui.deck_preview_mode.as_str() {
                        "rendered" => Some(PM::Rendered),
                        "raw" => Some(PM::Raw),
                        "edit" => Some(PM::Edit),
                        "split" => Some(PM::Split),
                        _ => None,
                    };
                    if let Some(pm) = pm {
                        let ok = match self.deck_selected_kind {
                            FK::Markdown => true,
                            FK::Json => matches!(pm, PM::Raw | PM::Edit),
                            FK::Csv => matches!(pm, PM::Rendered | PM::Edit),
                            FK::Html | FK::Svg => matches!(pm, PM::Rendered | PM::Raw),
                            _ => false,
                        };
                        if ok {
                            self.deck_preview_mode = pm;
                        }
                    }
                }
            }
        }
    }

    pub fn fill_ui_restore_state(&self, out: &mut snaildock_domain::WorkspaceUiRestoreState) {
        out.deck_mode = if self.deck_mode == DM::Changes {
            "changes"
        } else {
            "files"
        }
        .into();
        out.deck_project_override = self.deck_project_override.clone();
        out.deck_selected_file = self
            .deck_selected_full_path
            .as_ref()
            .filter(|_| !self.deck_viewing_diff)
            .map(|p| p.to_string_lossy().into_owned());
        out.deck_preview_mode = match self.deck_preview_mode {
            PM::Rendered => "rendered",
            PM::Raw => "raw",
            PM::Edit => "edit",
            PM::Split => "split",
        }
        .into();
        out.deck_diff_view_mode = if self.deck_diff_view_mode == DiffViewMode::Unified {
            "unified"
        } else {
            "split"
        }
        .into();
        out.deck_nav_collapsed = self.deck_nav_collapsed;
        out.deck_show_hidden = self.deck_show_hidden;
        out.deck_show_toc = self.deck_show_toc;
        out.deck_code_wrap = self.deck_code_wrap;
    }

    pub fn current_deck_root(&self) -> Option<PathBuf> {
        self.deck_project_override
            .clone()
            .or_else(|| self.coordinator.active_work_root())
            .map(PathBuf::from)
    }

    fn drain_deck_git_bg_results(&mut self) -> bool {
        let items = take(&mut *self.deck_git_bg.results.lock());
        if items.is_empty() {
            return false;
        }
        let (mut chg, cur) = (false, self.current_deck_root());
        for item in items {
            match item {
                DeckGitBgResult::Changes(g, root, changes)
                    if g == self.deck_git_bg.changes_gen && cur.as_ref() == Some(&root) =>
                {
                    self.deck_changes = changes;
                    self.deck_git_bg.changes_root = Some(root);
                    chg = true;
                    if self.deck_git_bg.auto_open_first_diff && self.deck_mode == DM::Changes {
                        self.deck_git_bg.auto_open_first_diff = false;
                        if let Some(f) = self.deck_changes.first().cloned() {
                            self.open_git_diff_in_deck(&f.rel_path);
                        }
                    }
                }
                DeckGitBgResult::LineMarks(g, fp, marks)
                    if g == self.deck_git_bg.marks_gen
                        && self.deck_selected_full_path.as_ref() == Some(&fp) =>
                {
                    self.workbench.set_git_line_marks(Arc::clone(&marks));
                    self.deck_git_line_marks = marks;
                    chg = true;
                }
                DeckGitBgResult::Diff(g, root, rel, diff)
                    if g == self.deck_git_bg.diff_gen
                        && self.deck_viewing_diff
                        && self.deck_selected_rel_path.as_deref() == Some(rel.as_str()) =>
                {
                    self.deck_doc_mut().open_git_diff(Some(&root), &rel, diff);
                    self.mark_deck_content_replaced();
                    chg = true;
                }
                _ => {}
            }
        }
        chg
    }

    fn spawn_deck_git_bg(
        &self,
        name: &str,
        work: impl FnOnce() -> DeckGitBgResult + Send + 'static,
    ) {
        let (res, tx) = (
            Arc::clone(&self.deck_git_bg.results),
            self.coordinator.ui_wake_sender(),
        );
        let _ = std::thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                res.lock().push(work());
                let _ = tx.try_send(());
            });
    }

    fn spawn_deck_git_marks_bg(&mut self, root: PathBuf, rel: String, fp: PathBuf) {
        self.deck_git_bg.marks_gen = self.deck_git_bg.marks_gen.wrapping_add(1);
        let g = self.deck_git_bg.marks_gen;
        self.spawn_deck_git_bg("snaildock-deck-git-marks", move || {
            DeckGitBgResult::LineMarks(
                g,
                fp,
                Arc::new(rt::inspect_git_line_gutter_marks(&root, &rel)),
            )
        });
    }

    fn spawn_deck_git_diff_bg(&mut self, root: PathBuf, rel: String) {
        self.deck_git_bg.diff_gen = self.deck_git_bg.diff_gen.wrapping_add(1);
        let g = self.deck_git_bg.diff_gen;
        self.spawn_deck_git_bg("snaildock-deck-git-diff", move || {
            let d = rt::read_git_diff(&root, &rel);
            DeckGitBgResult::Diff(g, root, rel, d)
        });
    }

    fn refresh_deck_tree(&mut self) {
        if let Some(r) = self.current_deck_root() {
            self.deck_focus_dir =
                drawers::resolve_existing_focus_dir(&r, self.deck_focus_dir.as_deref());
            self.deck_files = rt::list_project_files_in_subdir(
                &r,
                self.deck_focus_dir.as_deref(),
                &self.deck_expanded_dirs,
                self.deck_show_hidden,
            );
        }
    }

    pub fn refresh_deck_files(&mut self) {
        self.refresh_deck_tree();
        if let Some(root) = self.current_deck_root() {
            self.deck_git_bg.changes_gen = self.deck_git_bg.changes_gen.wrapping_add(1);
            let g = self.deck_git_bg.changes_gen;
            self.spawn_deck_git_bg("snaildock-deck-git-changes", move || {
                let c = rt::list_git_changes(&root);
                DeckGitBgResult::Changes(g, root, c)
            });
        }
    }

    pub fn enter_deck_dir(&mut self, focus_dir: Option<String>) {
        self.deck_context_menu = None;
        self.deck_last_dir_click = None;
        self.deck_focus_dir = focus_dir
            .map(|s| s.trim().trim_matches('/').to_string())
            .filter(|s| !s.is_empty());
        self.refresh_deck_tree();
    }

    pub fn handle_deck_dir_click(&mut self, rel_dir: &str, click_count: usize) {
        let (t, prev) = (Instant::now(), self.deck_last_dir_click.take());
        let dbl = match prev {
            Some((ref pd, pa, was))
                if pd == rel_dir
                    && (click_count >= 2 || t.duration_since(pa) <= Duration::from_millis(380)) =>
            {
                match (
                    was,
                    self.deck_expanded_dirs.iter().position(|x| x == rel_dir),
                ) {
                    (true, None) => self.deck_expanded_dirs.push(rel_dir.into()),
                    (false, Some(i)) => {
                        self.deck_expanded_dirs.remove(i);
                    }
                    _ => {}
                }
                true
            }
            _ => click_count >= 2,
        };
        if dbl {
            self.enter_deck_dir(Some(rel_dir.into()));
        } else {
            let was = self.deck_expanded_dirs.iter().any(|x| x == rel_dir);
            self.deck_last_dir_click = Some((rel_dir.into(), t, was));
            self.toggle_deck_dir(rel_dir);
        }
    }

    pub fn toggle_deck_dir(&mut self, rel_dir: &str) {
        if let Some(i) = self.deck_expanded_dirs.iter().position(|x| x == rel_dir) {
            self.deck_expanded_dirs.remove(i);
        } else {
            self.deck_expanded_dirs.push(rel_dir.into());
        }
        self.refresh_deck_tree();
    }

    pub fn open_file_in_deck(&mut self, full_path: PathBuf) {
        let (root, note) = (self.current_deck_root(), self.tr("files.textTruncated"));
        let (rel, kind) = self
            .deck_doc_mut()
            .open_file(root.as_deref(), full_path.clone(), &note);
        self.after_open_deck_file(root, rel, full_path, kind, false);
    }

    pub fn open_live_url_in_deck(&mut self, url: String) {
        self.workbench.detach_session();
        self.deck_live_url_override = Some(url.clone());
        self.deck_mode = DM::Files;
        self.deck_selected_rel_path = Some(url.clone());
        self.deck_selected_full_path = Some(PathBuf::from(url));
        self.deck_selected_kind = FK::Html;
        self.deck_preview_mode = PM::Rendered;
    }

    pub fn active_deck_webview_url(&self, palette: &ThemePalette) -> Option<String> {
        if (self.is_embedded() && !self.embedded_webview_allowed)
            || self.deck_mode != DM::Files
            || self.deck_preview_mode != PM::Rendered
            || self.image_lightbox.is_some()
        {
            return None;
        }
        if let Some(ref live) = self.deck_live_url_override {
            return Some(live.clone());
        }
        let fp = self.deck_selected_full_path.as_ref()?;
        let mode = match self.deck_selected_kind {
            FK::Image | FK::Svg => MediaViewerMode::Image,
            FK::Video => MediaViewerMode::Video,
            FK::Audio => MediaViewerMode::Audio,
            FK::Html | FK::Pdf => MediaViewerMode::RawDocument,
            _ => return None,
        };
        let col = PreviewThemeColors {
            bg: palette.drawer_bg,
            fg: palette.text_primary,
            card_bg: palette.card_bg,
            accent: palette.accent,
            muted: palette.text_muted,
        };
        LocalMediaServer::global().map_or_else(
            || (mode == MediaViewerMode::RawDocument).then(|| format!("file://{}", fp.display())),
            |srv| {
                Some(srv.build_preview_url(
                    self.window_uid,
                    self.current_deck_root().as_deref(),
                    fp,
                    mode,
                    col,
                ))
            },
        )
    }

    pub fn reload_deck_file_from_disk(&mut self) {
        if self.workbench.is_active() {
            let (root, note, w) = (
                self.current_deck_root(),
                self.tr("files.textTruncated"),
                self.embedded_stage_width(),
            );
            if self.workbench.reload_from_disk(root.as_deref(), &note, w) {
                self.sync_legacy_deck_fields_from_workbench();
                self.deck_file_content = self.workbench.current_text_string();
                self.mark_deck_content_replaced();
                return;
            }
        }
        if let Some(fp) = self.deck_selected_full_path.clone() {
            self.open_file_in_deck(fp);
        }
    }

    pub fn open_git_diff_in_deck(&mut self, rel_path: &str) {
        if let Some(root) = self.current_deck_root() {
            self.deck_doc_mut().open_git_diff(
                Some(&root),
                rel_path,
                "⏳ 正在后台加载 Git Diff…".into(),
            );
            self.after_open_git_diff(Some(root), rel_path.into(), false);
        }
    }

    pub fn save_deck_markdown_file(&mut self) -> Result<(), DeckSaveError> {
        self.save_deck_markdown_file_with_overwrite(false)
    }

    pub fn save_deck_markdown_file_with_overwrite(
        &mut self,
        force_overwrite: bool,
    ) -> Result<(), DeckSaveError> {
        if self.workbench.is_active() {
            let saved = self.deck_lock_path();
            match self.workbench.save(force_overwrite) {
                Ok(msg) => {
                    self.sync_legacy_deck_fields_from_workbench();
                    self.deck_file_content = self.workbench.current_text_string();
                    self.mark_deck_content_replaced();
                    if let Some(p) = saved.as_deref() {
                        release_draft_lock(self.window_uid, p);
                    }
                    self.toast(msg);
                    return Ok(());
                }
                Err(err) => {
                    self.sync_legacy_deck_fields_from_workbench();
                    self.toast(err.user_message());
                    return Err(match err {
                        crate::document_host::FileSaveError::ExternalConflict => {
                            DeckSaveError::ExternalConflict
                        }
                        crate::document_host::FileSaveError::FileDeleted => {
                            DeckSaveError::FileDeleted
                        }
                        crate::document_host::FileSaveError::BufferTooLarge => {
                            DeckSaveError::BufferLimitExceeded
                        }
                        crate::document_host::FileSaveError::ReadOnly(_)
                        | crate::document_host::FileSaveError::ShadowWorkerReadOnly => {
                            DeckSaveError::ReadOnly("deck.editor.statusReadOnly".into())
                        }
                        other => DeckSaveError::Io(other.user_message()),
                    });
                }
            }
        }
        // Single-writer discipline (Doc 05 §10 / §11.4): legacy `deck_editor::save_markdown`
        // bypass write path is retired; all writes must go through `DocumentWorkbench`.
        self.toast("当前视图不支持直接写入磁盘");
        Err(DeckSaveError::NoActiveDraft)
    }

    pub fn toggle_files_window_follow_mode(&mut self, cx: &mut Context<Self>) {
        let cur = self
            .current_deck_root()
            .map(|p| p.to_string_lossy().into_owned());
        let mut msg = None;
        let mut refresh_active = false;
        if let DeckHost::PersistentFilesWindow {
            follow_active,
            locked_root,
        } = &mut self.host
        {
            *follow_active = !*follow_active;
            if *follow_active {
                *locked_root = None;
                refresh_active = true;
                msg = Some("独立文件窗：已切换为跟随主窗");
            } else {
                *locked_root = cur.clone();
                msg = Some("独立文件窗：已锁定当前目录");
            }
        }
        if refresh_active {
            if !self.deck_dirty {
                if let Some(a) = self.coordinator.active_project_path() {
                    self.deck_project_override = Some(a);
                    self.deck_focus_dir = None;
                    self.refresh_deck_files();
                }
            }
        } else if let Some(r) = cur {
            self.deck_project_override = Some(r);
        }
        if let Some(m) = msg {
            self.toast(m);
        }
        cx.notify();
    }

    pub fn copy_selection(&mut self, cx: &mut Context<Self>) {
        let surf = self.effective_input_surface();
        if matches!(surf, IS::DeckMarkdownFind | IS::DeckGotoLine) {
            if let Some(s) = self.input_buffer_mut(surf).and_then(|b| b.selected_text()) {
                cx.write_to_clipboard(ClipboardItem::new_string(s));
            }
            return;
        }
        if self.workbench.is_active() {
            let prefer_source = self.workbench.kind != WorkbenchKind::Markdown
                || self.deck_preview_mode != PM::Rendered;
            if let Some(s) = self
                .workbench
                .copy_selected_text(prefer_source)
                .filter(|s| !s.is_empty())
            {
                cx.write_to_clipboard(ClipboardItem::new_string(s));
                self.toast_n("✓ 已复制选中内容", cx);
            }
        }
    }

    pub fn paste_into_input(&mut self, cx: &mut Context<Self>) {
        let surf = self.effective_input_surface();
        if surf == IS::Terminal {
            return;
        }
        if let Some(t) = cx
            .read_from_clipboard()
            .and_then(|i| i.text())
            .filter(|t| !t.is_empty())
        {
            self.insert_into_input_surface(surf, &t, cx);
        }
    }

    pub fn select_all(&mut self, cx: &mut Context<Self>) {
        let surf = self.effective_input_surface();
        if matches!(surf, IS::DeckMarkdownFind | IS::DeckGotoLine) {
            if let Some(b) = self.input_buffer_mut(surf) {
                b.select_all();
                cx.notify();
            }
            return;
        }
        if self.workbench.is_active() {
            let in_md_prev = self.workbench.kind == WorkbenchKind::Markdown
                && self.deck_preview_mode == PM::Rendered;
            self.workbench.select_all(in_md_prev);
            cx.notify();
        }
    }

    pub(crate) fn handle_lightbox_key(
        &mut self,
        key: &str,
        cmd: bool,
        w: &Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.image_lightbox.is_none() {
            return false;
        }
        let (vw, vh) = self.viewport_dims(w);
        let lb = self.image_lightbox.as_mut().unwrap();
        let mut handled = true;
        match key {
            "escape" | "space" => {
                self.image_lightbox = None;
                self.lightbox_request_gen = self.lightbox_request_gen.wrapping_add(1);
            }
            "+" | "=" => lb.zoom_by_factor(1.25),
            "-" | "_" => lb.zoom_by_factor(0.8),
            "0" => lb.reset_fit(),
            "1" => lb.toggle_native_or_2x(vw, vh),
            "left" | "right" | "up" | "down" => {
                let m = lightbox::compute_lightbox_layout(lb.natural_dims, vw, vh, lb.zoom);
                match key {
                    "left" => lb.pan_x = (lb.pan_x + 80.0).clamp(-m.max_pan_x, m.max_pan_x),
                    "right" => lb.pan_x = (lb.pan_x - 80.0).clamp(-m.max_pan_x, m.max_pan_x),
                    "up" => lb.pan_y = (lb.pan_y + 80.0).clamp(-m.max_pan_y, m.max_pan_y),
                    _ => lb.pan_y = (lb.pan_y - 80.0).clamp(-m.max_pan_y, m.max_pan_y),
                }
            }
            _ => handled = false,
        }
        if handled {
            self.notify_host_if_embedded(cx);
            cx.stop_propagation();
            cx.notify();
            return true;
        }
        if !cmd {
            cx.stop_propagation();
            return true;
        }
        false
    }

    pub(crate) fn try_cmd_s(&mut self, cx: &mut Context<Self>) -> bool {
        if self.workbench.is_active() {
            let _ = self.save_deck_markdown_file();
            self.notify_host_if_embedded(cx);
            cx.notify();
            return true;
        }
        false
    }

    fn handle_key_down(&mut self, ev: &KeyDownEvent, w: &mut Window, cx: &mut Context<Self>) {
        self.reset_cursor_blink();
        let (key, mods) = (ev.keystroke.key.as_str(), &ev.keystroke.modifiers);
        let cmd = mods.platform;
        if self.handle_lightbox_key(key, cmd, w, cx) {
            return;
        }
        // Guard active IME preedit composition: let macOS IME handle non-Command composition keys.
        if !self.ime_marked_text.is_empty() && !cmd {
            return;
        }
        if cmd && key.eq_ignore_ascii_case("s") && self.try_cmd_s(cx) {
            cx.stop_propagation();
            return;
        }
        if self.workbench.is_active() {
            // F12 Go-to-Definition
            if key == "f12" && self.workbench.kind == WorkbenchKind::Code {
                self.trigger_workbench_goto_definition(cx);
                cx.stop_propagation();
                return;
            }
            // Cmd+Shift+O Symbol Quick-Jump when Code workbench has focus
            if cmd
                && mods.shift
                && key.eq_ignore_ascii_case("o")
                && self.workbench.kind == WorkbenchKind::Code
            {
                self.workbench.show_symbol_jump_picker = !self.workbench.show_symbol_jump_picker;
                cx.stop_propagation();
                cx.notify();
                return;
            }
            // Ctrl+G Go-to-Line (doesn't conflict with Cmd+L prompt history)
            if mods.control && !cmd && key.eq_ignore_ascii_case("g") {
                self.toggle_workbench_goto_line(cx);
                cx.stop_propagation();
                return;
            }
            // Cmd+G / Shift+Cmd+G Find Next/Prev
            if cmd && key.eq_ignore_ascii_case("g") && self.workbench.find_open {
                self.step_workbench_find(!mods.shift, cx);
                cx.stop_propagation();
                return;
            }
        }
        let surf = self.effective_input_surface();
        if surf != IS::Terminal {
            if key == "escape" {
                match surf {
                    IS::DeckMarkdownFind => {
                        self.workbench.find_open = false;
                        self.deck_md_find_open = false;
                    }
                    IS::DeckGotoLine => {
                        self.workbench.goto_line_open = false;
                    }
                    IS::DeckMarkdownEditor => {
                        self.workbench.set_editable_mode(false);
                        if self.workbench.kind == WorkbenchKind::Markdown {
                            if !self.deck_dirty {
                                if let Some(ref p) = self.deck_selected_full_path {
                                    release_draft_lock(self.window_uid, p);
                                }
                            }
                            self.deck_preview_mode = PM::Rendered;
                        }
                    }
                    _ => {}
                }
                self.active_input_surface = None;
                cx.stop_propagation();
                cx.notify();
                return;
            }
            if surf == IS::DeckMarkdownFind && key == "enter" {
                self.step_workbench_find(!mods.shift, cx);
                cx.stop_propagation();
                return;
            }
            if surf == IS::DeckGotoLine && key == "enter" {
                self.workbench.submit_goto_line();
                self.active_input_surface = None;
                cx.stop_propagation();
                cx.notify();
                return;
            }
            if surf == IS::DeckMarkdownEditor && self.workbench.is_active() {
                let avail_w = self.embedded_stage_width();
                if self.workbench.handle_editor_key_down(ev, avail_w, cx) {
                    self.sync_legacy_deck_fields_from_workbench();
                    if self.workbench.kind == WorkbenchKind::Markdown
                        && self.deck_preview_mode == PM::Split
                    {
                        self.workbench.sync_split_preview_to_editor();
                    }
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
            }
            if let Some((true, mut_, lim)) = self.input_buffer_mut(surf).map(|b| {
                let (c, m) = b.handle_key_down(ev, cx);
                (c, m, c && b.take_limit_exceeded())
            }) {
                self.sync_surface_single_line_scroll(surf, w);
                if lim {
                    let m = self.tr("deck.editor.limitExceeded");
                    self.toast(m);
                } else if mut_ {
                    self.on_input_surface_mutated(surf);
                }
                cx.stop_propagation();
                cx.notify();
                return;
            }
        } else if self.workbench.is_active()
            && !(self.workbench.kind == WorkbenchKind::Markdown
                && self.deck_preview_mode == PM::Rendered)
        {
            // In Code/JSON/Source Read mode, allow caret navigation and copy without mutating hidden preview!
            let avail_w = self.embedded_stage_width();
            if self.workbench.handle_editor_key_down(ev, avail_w, cx) {
                self.sync_legacy_deck_fields_from_workbench();
                cx.stop_propagation();
                cx.notify();
                return;
            }
        }
        if key == "escape" {
            if self.deck_context_menu.take().is_some() {
                cx.stop_propagation();
                cx.notify();
                return;
            }
            if self.is_embedded() && !self.embedded_in_split {
                if self.deck_dirty {
                    self.pending_unsaved_md_action = Some(PendingUnsavedMdAction::CloseDeck);
                } else {
                    self.return_to_workspace_if_embedded(Some(w), cx);
                }
                cx.stop_propagation();
                cx.notify();
            }
        }
    }

    fn handle_mouse_move(&mut self, ev: &MouseMoveEvent, w: &mut Window, cx: &mut Context<Self>) {
        let ex = f32::from(ev.position.x);
        let ww = f32::from(w.bounds().size.width);
        if self.dragging_deck_splitter {
            let s = self.cfg().ui_scale.max(0.75);
            let ox = self.embedded_stage_origin_x();
            let max_logical = if self.embedded_in_split {
                ((self.embedded_stage_width() * 0.55) / s).clamp(180.0, 460.0)
            } else {
                460.0
            };
            self.cfg_mut().project_files_width = ((ex - ox) / s).clamp(180.0, max_logical);
            cx.notify();
        } else if self.dragging_toc_splitter {
            let s = self.cfg().ui_scale.max(0.75);
            let right_edge = if self.is_preview_win() {
                ww
            } else {
                self.embedded_stage_origin_x() + self.embedded_stage_width()
            };
            let avail = if self.is_preview_win() {
                ww
            } else {
                let nw = if self.deck_nav_collapsed {
                    0.0
                } else {
                    self.computed_deck_nav_width() + 4.0
                };
                (self.embedded_stage_width() - nw).max(0.0)
            };
            self.cfg_mut().preview_toc_width = ((right_edge - ex) / s)
                .clamp(160.0, drawers::compute_markdown_toc_max_width(avail, s));
            cx.notify();
        } else if self.dragging_text_input.is_some() {
            if ev.dragging() {
                self.extend_text_input_drag_selection(ev.position.x, w);
                cx.notify();
            } else {
                self.dragging_text_input = None;
            }
        }
    }

    fn handle_mouse_up(&mut self, cx: &mut Context<Self>) {
        let mut dirty = false;
        if take(&mut self.dragging_deck_splitter) | take(&mut self.dragging_toc_splitter) {
            self.save();
            self.reset_deck_markdown_list_layout();
            dirty = true;
        }
        dirty |= self.dragging_text_input.take().is_some();
        let finished_code_drag = self
            .workbench
            .code_surface
            .as_mut()
            .map(|s| std::mem::take(&mut s.dragging_selection))
            .unwrap_or(false);
        if finished_code_drag {
            if self.cfg().copy_on_select {
                if let Some(s) = self
                    .workbench
                    .copy_selected_text(true)
                    .filter(|s| !s.is_empty())
                {
                    cx.write_to_clipboard(ClipboardItem::new_string(s));
                    self.toast("✓ 已复制选中代码");
                }
            }
            dirty = true;
        }
        if dirty {
            cx.notify();
        }
    }

    pub fn sync_webview_visibility(&self, pal: &ThemePalette) {
        if self.sidebar_live_resizing {
            plat::suspend_preview_webview_for_transition(self.window_uid);
            return;
        }
        if self.active_deck_webview_url(pal).is_none() {
            crate::remote_hooks::sync_preview_webview_bridged(
                self.window_uid,
                false,
                0.0,
                0.0,
                0.0,
                0.0,
                None,
                !pal.is_light(),
            );
        } else if !crate::remote_hooks::is_remote_worker_mode() {
            plat::sync_preview_webview_theme(
                self.window_uid,
                !pal.is_light(),
                &format!("#{:06x}", pal.window_bg),
                &format!("#{:06x}", pal.text_primary),
            );
        }
    }
}

impl EntityInputHandler for ProjectDeckView {
    fn text_for_range(
        &mut self,
        r: Range<usize>,
        adj: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        ti::ime_text_for_range(&self.ime_marked_text, r, adj)
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        ti::ime_selected_text_range(
            &self.ime_marked_text,
            self.ime_marked_selection_utf16.as_ref(),
        )
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        ti::ime_marked_text_range(&self.ime_marked_text)
    }

    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        if !self.ime_marked_text.is_empty() || self.ime_marked_selection_utf16.is_some() {
            self.ime_marked_text.clear();
            self.ime_marked_selection_utf16 = None;
            self.workbench.set_ime_preedit(String::new());
            self.reset_cursor_blink();
            cx.notify();
        }
    }

    fn replace_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        txt: &str,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ime_marked_text.clear();
        self.ime_marked_selection_utf16 = None;
        self.workbench.set_ime_preedit(String::new());
        self.reset_cursor_blink();
        let surf = self.effective_input_surface();
        if surf != IS::Terminal && !txt.is_empty() {
            self.insert_into_input_surface(surf, txt, cx);
            if matches!(surf, IS::DeckMarkdownFind | IS::DeckGotoLine) {
                self.sync_surface_single_line_scroll(surf, w);
            }
        }
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        txt: &str,
        sel: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ime_marked_text = txt.to_string();
        if self.effective_input_surface() == IS::DeckMarkdownEditor {
            self.workbench.set_ime_preedit(txt.to_string());
        }
        let len = self.ime_marked_text.encode_utf16().count();
        self.ime_marked_selection_utf16 = sel.map(|r| ti::clamp_utf16_range(r, len));
        self.reset_cursor_blink();
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        eb: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let surf = self.effective_input_surface();
        let (ox, oy, ew) = (
            f32::from(eb.origin.x),
            f32::from(eb.origin.y),
            f32::from(eb.size.width),
        );
        let (dx, dy, bw, bh) = match surf {
            IS::DeckMarkdownEditor => {
                if let Some(ref cs) = self.workbench.code_surface {
                    let focus = cs.selection.focus;
                    let disp_idx = cs.active_display_map().source_byte_to_display_row(focus);
                    if let Some((row_bounds, layout)) = cs.row_geometry.borrow().get(&disp_idx) {
                        if let Some(row) = cs.active_display_map().row(disp_idx) {
                            let disp_b = row.source_byte_to_display_byte(focus);
                            let x_px = row_bounds.origin.x + layout.x_for_index(disp_b);
                            return Some(Bounds::new(
                                point(x_px, row_bounds.origin.y),
                                size(px(8.0), row_bounds.size.height.max(px(18.0))),
                            ));
                        }
                    }
                    let (ln_1b, col_1b) = cs.active_char_line_col();
                    let elh = (12.5f32 * 1.55).round().max(18.0);
                    (
                        54.0 + col_1b.saturating_sub(1) as f32 * 7.6,
                        8.0 + ln_1b.saturating_sub(1) as f32 * elh,
                        8.0,
                        elh,
                    )
                } else {
                    (54.0, 8.0, 8.0, 20.0)
                }
            }
            _ => (
                (10.0 + self.input_buffer_mut(surf).map_or(0, |b| b.cursor) as f32 * 7.8)
                    .min((ew - 16.0).max(10.0)),
                4.0,
                8.0,
                22.0,
            ),
        };
        Some(Bounds::new(
            point(px(ox + dx), px(oy + dy)),
            size(px(bw), px(bh)),
        ))
    }

    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        Some(0)
    }
}

impl Render for ProjectDeckView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if take(&mut self.needs_focus) {
            window.focus(&self.focus_handle);
        }
        self.refresh_display_and_occlusion();
        let b = window.bounds();
        let (bw, bh) = (f32::from(b.size.width), f32::from(b.size.height));
        if bw > 100.0 && (self.last_window_width - bw).abs() > 2.0 {
            self.last_window_width = bw;
            if !self.sidebar_live_resizing {
                self.reset_deck_markdown_list_layout();
            }
        }
        if bh > 100.0 {
            self.last_window_height = bh;
        }
        let pal = self.effective_palette();
        self.ensure_workbench_ready_for_render(window, &pal, cx);
        self.sync_webview_visibility(&pal);

        let body: gpui::AnyElement = if self.is_preview_win() {
            drawers::render_standalone_file_preview_surface(self, &pal, cx).into_any_element()
        } else {
            drawers::render_project_deck_stage(self, &pal, cx).into_any_element()
        };

        div()
            .id("snaildock-project-deck-host")
            .flex()
            .flex_col()
            .flex_1()
            .min_w(px(0.0))
            .min_h(px(0.0))
            .size_full()
            .overflow_hidden()
            .bg(rgb(pal.drawer_bg))
            .track_focus(&self.focus_handle)
            .key_context("SnailDockWorkspace")
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|t, _, w, cx| t.notify_focused_in_split(w, cx)),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|t, _, w, cx| t.notify_focused_in_split(w, cx)),
            )
            .on_key_down(cx.listener(Self::handle_key_down))
            .on_mouse_move(cx.listener(Self::handle_mouse_move))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|t, _: &MouseUpEvent, _, cx| t.handle_mouse_up(cx)),
            )
            .on_action(cx.listener(|t, _: &CopyFromTerminal, _, cx| t.copy_selection(cx)))
            .on_action(cx.listener(|t, _: &PasteToTerminal, _, cx| t.paste_into_input(cx)))
            .on_action(cx.listener(|t, _: &TerminalSelectAll, _, cx| t.select_all(cx)))
            .on_action(cx.listener(|t, _: &ToggleTerminalFind, _, cx| t.toggle_md_find(cx)))
            .on_action(
                cx.listener(|t, _: &TerminalFindNext, _, cx| t.step_workbench_find(true, cx)),
            )
            .on_action(
                cx.listener(|t, _: &TerminalFindPrevious, _, cx| t.step_workbench_find(false, cx)),
            )
            .on_action(cx.listener(|t, _: &NavigateBackSession, _, cx| {
                t.navigate_workbench_history(true, cx);
            }))
            .on_action(cx.listener(|t, _: &NavigateForwardSession, _, cx| {
                t.navigate_workbench_history(false, cx);
            }))
            .child(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deck_host_predicates_are_mutually_exclusive() {
        let preview = DeckHost::StandaloneFilePreview;
        assert!(preview.is_preview_win());
        assert!(!preview.is_files_win());
        assert!(!preview.is_embedded());
        assert!(!preview.is_follow_active());

        let follow = DeckHost::PersistentFilesWindow {
            follow_active: true,
            locked_root: None,
        };
        assert!(follow.is_files_win());
        assert!(follow.is_follow_active());
        assert!(!follow.is_preview_win());
        assert!(!follow.is_embedded());

        let locked = DeckHost::PersistentFilesWindow {
            follow_active: false,
            locked_root: Some("/tmp/repo".into()),
        };
        assert!(locked.is_files_win());
        assert!(!locked.is_follow_active());
        assert!(!locked.is_preview_win());
        assert!(!locked.is_embedded());
    }
}
