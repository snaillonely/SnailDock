//! Versioned Document Workbench handoff (`SECTION_DOCUMENT_WORKBENCH_V2`) with full
//! backwards compatibility for legacy `SECTION_DECK_DRAFTS` (`DeckDraftSnapshot`) during
//! seamless Tier 2 UI worker upgrades and rollbacks (Doc 06 §6).

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use snaildock_document::{
    ConflictState, ContentDigest, DiskVersion, DocumentSession, EncodingMetadata, NewlineStyle,
    OperationId, SourceEncoding, SourceSelection,
};
use snaildock_domain::{
    DeckDraftSnapshot, DiagramCameraHandoff, DocumentSessionHandoff, DocumentViewHandoff,
    DocumentWorkbenchHandoffV2, HandoffEnvelope, SECTION_DECK_DRAFTS,
    SECTION_DOCUMENT_WORKBENCH_V2,
};

/// Convert a legacy Unicode scalar (`char`) cursor offset into an exact UTF-8 byte offset.
pub fn char_offset_to_utf8_byte(text: &str, char_offset: usize) -> usize {
    text.char_indices()
        .nth(char_offset)
        .map(|(byte_idx, _)| byte_idx)
        .unwrap_or(text.len())
}

/// Convert a UTF-8 byte offset into a Unicode scalar (`char`) offset for legacy rollback compatibility.
pub fn utf8_byte_to_char_offset(text: &str, byte_offset: usize) -> usize {
    text[..text.floor_char_boundary(byte_offset)].chars().count()
}

pub fn newline_to_str(nl: NewlineStyle) -> &'static str {
    match nl {
        NewlineStyle::Crlf => "crlf",
        NewlineStyle::Cr => "cr",
        NewlineStyle::Mixed => "mixed",
        NewlineStyle::Lf | NewlineStyle::None => "lf",
    }
}

pub fn str_to_newline(s: &str) -> NewlineStyle {
    match s {
        "crlf" => NewlineStyle::Crlf,
        "cr" => NewlineStyle::Cr,
        "mixed" => NewlineStyle::Mixed,
        _ => NewlineStyle::Lf,
    }
}

/// Extended optional V2 handoff extras (language override, semantic FoldKeys, diagram cameras).
#[derive(Debug, Clone, Default)]
pub struct HandoffV2ViewExtras {
    pub language_override: Option<String>,
    pub folded_keys: Vec<String>,
    pub diagram_cameras: Vec<DiagramCameraHandoff>,
}

/// Snapshot both V2 (`SECTION_DOCUMENT_WORKBENCH_V2`) and legacy (`SECTION_DECK_DRAFTS`) state.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_handoff_payloads(
    window_id: u64,
    session: Option<&DocumentSession>,
    view_mode: &str,
    selection: SourceSelection,
    scroll_anchor_byte: usize,
    scroll_y: f32,
    wrap: bool,
    show_outline: bool,
    show_toc: bool,
    json_tab: Option<String>,
    folded_lines: Vec<usize>,
) -> (
    Option<DeckDraftSnapshot>,
    Option<DocumentWorkbenchHandoffV2>,
) {
    build_handoff_payloads_with_extras(
        window_id,
        session,
        view_mode,
        selection,
        scroll_anchor_byte,
        scroll_y,
        wrap,
        show_outline,
        show_toc,
        json_tab,
        folded_lines,
        HandoffV2ViewExtras::default(),
    )
}

/// Snapshot V2 + legacy handoff payloads including semantic FoldKeys, language override,
/// diagram cameras, conflict kind, draft digest, and last confirmed save op.
#[allow(clippy::too_many_arguments)]
pub fn build_handoff_payloads_with_extras(
    window_id: u64,
    session: Option<&DocumentSession>,
    view_mode: &str,
    selection: SourceSelection,
    scroll_anchor_byte: usize,
    scroll_y: f32,
    wrap: bool,
    show_outline: bool,
    show_toc: bool,
    json_tab: Option<String>,
    folded_lines: Vec<usize>,
    extras: HandoffV2ViewExtras,
) -> (
    Option<DeckDraftSnapshot>,
    Option<DocumentWorkbenchHandoffV2>,
) {
    let Some(sess) = session else {
        return (None, None);
    };
    let canonical_path = sess
        .source
        .file_identity()
        .map(|id| id.canonical_path.to_string_lossy().into_owned())
        .unwrap_or_default();
    if canonical_path.is_empty() {
        return (None, None);
    }

    let snap = &sess.current;
    let text_cow = snap.text.as_str();
    let is_dirty = sess.is_dirty();
    let base_disk = sess.disk_base.unwrap_or_default();
    let draft_digest_hex = ContentDigest::from_bytes(text_cow.as_bytes()).hex();
    let conflict_kind = match &sess.conflict {
        ConflictState::None => None,
        ConflictState::ExternalModified { .. } => Some("modified".to_string()),
        ConflictState::Deleted => Some("deleted".to_string()),
        ConflictState::Replaced => Some("replaced".to_string()),
    };

    let legacy = is_dirty.then(|| DeckDraftSnapshot {
        window_id,
        file_path: canonical_path.clone(),
        unsaved_content: text_cow.to_string(),
        cursor_offset: utf8_byte_to_char_offset(&text_cow, selection.focus),
        scroll_y,
    });

    let sess_handoff = DocumentSessionHandoff {
        window_id,
        scope_root: snap
            .scope
            .root_path()
            .map(|r| r.to_string_lossy().into_owned()),
        canonical_path: canonical_path.clone(),
        revision: snap.revision.0,
        base_disk_mtime_ns: base_disk.mtime_ns,
        base_disk_size: base_disk.byte_len,
        base_disk_digest_hex: base_disk.digest.hex(),
        draft_digest_hex,
        encoding_newline: newline_to_str(snap.encoding.newline).to_string(),
        has_bom: snap.encoding.encoding == SourceEncoding::Utf8Bom,
        has_trailing_newline: snap.encoding.has_trailing_newline,
        unsaved_content: is_dirty.then(|| text_cow.to_string()),
        is_dirty,
        has_conflict: sess.has_conflict(),
        conflict_kind,
        in_flight_save: sess.is_saving(),
        last_confirmed_save_op: sess.last_confirmed_save_op().map(|op| op.0),
        undo_snapshot_stack: Vec::new(),
    };

    let view_handoff = DocumentViewHandoff {
        window_id,
        canonical_path,
        view_mode: view_mode.to_string(),
        cursor_byte: selection.focus,
        selection_anchor_byte: (selection.anchor != selection.focus).then_some(selection.anchor),
        scroll_anchor_byte,
        scroll_y,
        wrap,
        show_outline,
        show_toc,
        json_tab,
        language_override: extras.language_override,
        folded_lines,
        folded_keys: extras.folded_keys,
        diagram_cameras: extras.diagram_cameras,
    };

    let v2 = DocumentWorkbenchHandoffV2 {
        schema_version: 2,
        sessions: vec![sess_handoff],
        views: vec![view_handoff],
    };

    (legacy, Some(v2))
}

#[derive(Debug, Clone)]
pub struct RestoredHandoffDocument {
    pub path: PathBuf,
    pub scope_root: Option<PathBuf>,
    pub unsaved_content: Option<String>,
    pub cursor_byte: usize,
    pub selection_anchor_byte: Option<usize>,
    pub scroll_anchor_byte: usize,
    pub scroll_y: f32,
    pub view_mode: Option<String>,
    pub wrap: Option<bool>,
    pub show_outline: Option<bool>,
    pub show_toc: Option<bool>,
    pub json_tab: Option<String>,
    pub language_override: Option<String>,
    pub folded_lines: Vec<usize>,
    pub folded_keys: Vec<String>,
    pub diagram_cameras: Vec<DiagramCameraHandoff>,
    pub encoding: Option<EncodingMetadata>,
    pub base_disk_version: Option<DiskVersion>,
    pub has_conflict: bool,
    pub conflict_kind: Option<String>,
    pub in_flight_save: bool,
    pub last_confirmed_save_op: Option<u64>,
}

/// Extract handoff state for a specific `window_id`, preferring `SECTION_DOCUMENT_WORKBENCH_V2`
/// and gracefully falling back to legacy `SECTION_DECK_DRAFTS` (Old → New upgrade).
///
/// Strictly isolates multi-window handoffs by `window_id` so Window 2 never steals Window 1's draft!
pub fn extract_window_handoff(
    env: &HandoffEnvelope,
    window_id: u64,
) -> Option<RestoredHandoffDocument> {
    if let Some(v2) = env.get_section::<DocumentWorkbenchHandoffV2>(SECTION_DOCUMENT_WORKBENCH_V2) {
        let sess = v2
            .sessions
            .iter()
            .find(|s| s.window_id == window_id)
            .or_else(|| (window_id == 0 && v2.sessions.len() == 1).then(|| &v2.sessions[0]));
        let view = v2
            .views
            .iter()
            .find(|v| v.window_id == window_id)
            .or_else(|| (window_id == 0 && v2.views.len() == 1).then(|| &v2.views[0]));
        if let Some(s) = sess {
            let path = PathBuf::from(&s.canonical_path);
            let encoding = EncodingMetadata {
                encoding: if s.has_bom {
                    SourceEncoding::Utf8Bom
                } else {
                    SourceEncoding::Utf8
                },
                newline: str_to_newline(&s.encoding_newline),
                has_trailing_newline: s.has_trailing_newline,
                raw_byte_len: s.base_disk_size as usize,
                truncated: false,
            };
            let base_disk_version = ContentDigest::from_hex(&s.base_disk_digest_hex).map(|digest| {
                DiskVersion {
                    mtime_ns: s.base_disk_mtime_ns,
                    byte_len: s.base_disk_size,
                    digest,
                    physical_alias: None,
                }
            });
            return Some(RestoredHandoffDocument {
                path,
                scope_root: s.scope_root.as_ref().map(PathBuf::from),
                unsaved_content: s.unsaved_content.clone(),
                cursor_byte: view.map_or(0, |v| v.cursor_byte),
                selection_anchor_byte: view.and_then(|v| v.selection_anchor_byte),
                scroll_anchor_byte: view.map_or(0, |v| v.scroll_anchor_byte),
                scroll_y: view.map_or(0.0, |v| v.scroll_y),
                view_mode: view.map(|v| v.view_mode.clone()),
                wrap: view.map(|v| v.wrap),
                show_outline: view.map(|v| v.show_outline),
                show_toc: view.map(|v| v.show_toc),
                json_tab: view.and_then(|v| v.json_tab.clone()),
                language_override: view.and_then(|v| v.language_override.clone()),
                folded_lines: view.map(|v| v.folded_lines.clone()).unwrap_or_default(),
                folded_keys: view.map(|v| v.folded_keys.clone()).unwrap_or_default(),
                diagram_cameras: view.map(|v| v.diagram_cameras.clone()).unwrap_or_default(),
                encoding: Some(encoding),
                base_disk_version,
                has_conflict: s.has_conflict,
                conflict_kind: s.conflict_kind.clone(),
                in_flight_save: s.in_flight_save,
                last_confirmed_save_op: s.last_confirmed_save_op,
            });
        }
    }

    if let Some(legacy_list) = env.get_section::<Vec<DeckDraftSnapshot>>(SECTION_DECK_DRAFTS) {
        if let Some(d) = legacy_list
            .iter()
            .find(|x| x.window_id == window_id)
            .or_else(|| (window_id == 0 && legacy_list.len() == 1).then(|| &legacy_list[0]))
        {
            let cursor_byte = char_offset_to_utf8_byte(&d.unsaved_content, d.cursor_offset);
            return Some(RestoredHandoffDocument {
                path: PathBuf::from(&d.file_path),
                scope_root: None,
                unsaved_content: Some(d.unsaved_content.clone()),
                cursor_byte,
                selection_anchor_byte: None,
                scroll_anchor_byte: cursor_byte,
                scroll_y: d.scroll_y,
                view_mode: Some("source".into()),
                wrap: None,
                show_outline: None,
                show_toc: None,
                json_tab: None,
                language_override: None,
                folded_lines: Vec::new(),
                folded_keys: Vec::new(),
                diagram_cameras: Vec::new(),
                encoding: None,
                base_disk_version: None,
                has_conflict: false,
                conflict_kind: None,
                in_flight_save: false,
                last_confirmed_save_op: None,
            });
        }
    }

    None
}

/// Durable `0600` conflict copy preserved when restoring a dirty draft detects an external
/// on-disk modification/deletion/replacement (Doc 08 R06 — never overwrites the source file).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoredConflictCopy {
    pub source_path: PathBuf,
    pub conflict_copy_path: PathBuf,
    pub conflict_kind: String,
    pub notice: String,
}

fn default_conflict_copies_root() -> PathBuf {
    let base = std::env::var_os("SNAILDOCK_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(snaildock_platform::app_data_dir);
    base.join("document-conflicts")
}

/// Atomically persist a user-readable-only (`0600`) conflict copy of a dirty draft without
/// touching or overwriting `source_path` on disk (R06).
pub fn write_conflict_copy_file(
    source_path: &Path,
    draft_content: &str,
    conflict_root: &Path,
    conflict_kind: &str,
) -> std::io::Result<RestoredConflictCopy> {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    fs::create_dir_all(conflict_root)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(conflict_root, fs::Permissions::from_mode(0o700));
    }
    let stem = source_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("document");
    let safe_stem: String = stem
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    let ext = source_path
        .extension()
        .and_then(|s| s.to_str())
        .filter(|s| s.chars().all(|c| c.is_ascii_alphanumeric()))
        .unwrap_or("txt");
    let ts = chrono::Utc::now().timestamp();
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let fname = format!("{safe_stem}.conflict-{ts}-{}-{seq}.{ext}", std::process::id());
    let dest = conflict_root.join(&fname);
    let tmp = conflict_root.join(format!(".{fname}.tmp"));
    if let Ok(meta) = fs::symlink_metadata(&dest) {
        if meta.file_type().is_symlink() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "refusing symlinked conflict copy path",
            ));
        }
    }
    {
        let mut f = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = f.set_permissions(fs::Permissions::from_mode(0o600));
        }
        f.write_all(draft_content.as_bytes())?;
        f.sync_all()?;
    }
    fs::rename(&tmp, &dest)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&dest, fs::Permissions::from_mode(0o600));
    }
    let notice = format!(
        "检测到磁盘文件在更新等待/重启期间发生外部变更（{conflict_kind}），未覆盖源文件 {}；未保存草稿已保留在编辑器并另存冲突副本：{}",
        source_path.display(),
        dest.display()
    );
    Ok(RestoredConflictCopy {
        source_path: source_path.to_path_buf(),
        conflict_copy_path: dest,
        conflict_kind: conflict_kind.to_string(),
        notice,
    })
}

/// Apply restored unsaved draft text, encoding metadata, base disk version, and conflict state
/// onto a live `DocumentSession` (Doc 06 §6, Doc 08 R06).
///
/// When external disk changes conflict with a restored dirty draft, preserves the draft in memory,
/// never overwrites the source file on disk, persists a `0600` conflict copy, and records a
/// user-visible recovery notice.
pub fn apply_restored_handoff_to_session(
    session: &mut DocumentSession,
    restored: &RestoredHandoffDocument,
) {
    let _ = apply_restored_handoff_to_session_with_conflict_root(session, restored, None);
}

/// Same as [`apply_restored_handoff_to_session`], with an optional override directory for the
/// `0600` conflict copy (used by isolated tests and custom data dirs).
pub fn apply_restored_handoff_to_session_with_conflict_root(
    session: &mut DocumentSession,
    restored: &RestoredHandoffDocument,
    conflict_root_override: Option<&Path>,
) -> Option<RestoredConflictCopy> {
    let cur_disk_before = session.disk_base;
    if let Some(ref unsaved) = restored.unsaved_content {
        session.restore_unsaved_draft(unsaved.clone());
    }
    if let Some(enc) = restored.encoding {
        let mut snap = (*session.current).clone();
        snap.encoding = enc;
        session.current = std::sync::Arc::new(snap);
    }
    if let Some(op) = restored.last_confirmed_save_op {
        session.set_last_confirmed_save_op(Some(OperationId(op)));
    }
    if let Some(base) = restored.base_disk_version {
        session.disk_base = Some(base);
        // Reconcile against live disk: if file changed while waiting/restarting, raise conflict immediately!
        if let Some(cur) = cur_disk_before {
            if cur.digest != base.digest && session.is_dirty() {
                session.notify_external_modified(cur);
            }
        }
    }
    if restored.has_conflict && !session.has_conflict() {
        match restored.conflict_kind.as_deref() {
            Some("deleted") => session.notify_external_deleted(),
            Some("replaced") => session.notify_external_replaced(),
            _ => {
                session.notify_external_modified(cur_disk_before.unwrap_or_default());
            }
        }
    }
    if session.is_dirty() && session.has_conflict() {
        let kind = match &session.conflict {
            ConflictState::ExternalModified { .. } => "modified",
            ConflictState::Deleted => "deleted",
            ConflictState::Replaced => "replaced",
            ConflictState::None => "modified",
        };
        let conflict_root = conflict_root_override
            .map(PathBuf::from)
            .unwrap_or_else(default_conflict_copies_root);
        let draft_text = session.current.text.as_str();
        if let Ok(copy) =
            write_conflict_copy_file(&restored.path, &draft_text, &conflict_root, kind)
        {
            crate::remote_hooks::record_conflict_recovery_notice(
                crate::remote_hooks::ConflictRecoveryNotice {
                    source_path: copy.source_path.to_string_lossy().into_owned(),
                    conflict_copy_path: copy.conflict_copy_path.to_string_lossy().into_owned(),
                    conflict_kind: copy.conflict_kind.clone(),
                    message: copy.notice.clone(),
                },
            );
            return Some(copy);
        }
    }
    None
}

#[cfg(test)]
pub(crate) fn make_test_session(path: &str, initial: &str, edited: Option<&str>) -> DocumentSession {
    use snaildock_document::{
        Capabilities, ContentDigest, DiskVersion, DocumentId, DocumentScope, DocumentSource,
        EditTransaction, FileIdentity, Revision, SourceSnapshot, TrustScope,
    };
    let snap = SourceSnapshot::from_utf8(
        DocumentId::next(),
        DocumentScope::standalone(None, TrustScope::Untrusted),
        Revision::INITIAL,
        initial,
    );
    let disk = DiskVersion {
        mtime_ns: 12345,
        byte_len: initial.len() as u64,
        digest: ContentDigest::from_bytes(initial.as_bytes()),
        physical_alias: None,
    };
    let mut sess = DocumentSession::new(
        DocumentSource::File(FileIdentity::from_path(PathBuf::from(path))),
        snap,
        Some(disk),
        Capabilities::editable(false),
    );
    if let Some(new_text) = edited {
        let rev = sess.revision();
        let _ = sess.apply_transaction(EditTransaction::replace_all(
            rev,
            initial.len(),
            new_text,
            "test_edit",
        ));
    }
    sess
}
