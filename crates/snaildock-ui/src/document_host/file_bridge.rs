//! Single-writer atomic file bridge and safe bounded file loader for the native document workbench.
//! Also provides cached image-dimension helpers shared by the image preview & lightbox.

use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

use snaildock_document::{
    utf8_floor_char_boundary, Capabilities, ContentDigest, DiskVersion, DocumentId, DocumentScope,
    DocumentSession, DocumentSource, FileIdentity, ResourceBudget, Revision, SourceEncoding,
    SourceSnapshot,
};
use parking_lot::Mutex;

/// Maximum bytes read into memory when opening a file for read-only preview before safe truncation
/// (4 MiB; files between `ResourceBudget::max_edit_open_bytes` [2 MiB] and 4 MiB stay full
/// read-only without truncation, while files <= 2 MiB are editable).
pub const WORKBENCH_MAX_PREVIEW_READ_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct LoadedDocumentFile {
    pub identity: FileIdentity,
    pub disk_version: DiskVersion,
    pub capabilities: Capabilities,
    pub snapshot: SourceSnapshot,
    pub is_binary: bool,
    pub is_truncated: bool,
    pub hardlink_warning: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileSaveError {
    ShadowWorkerReadOnly,
    ReadOnly(String),
    NoBackingPath,
    InFlightSave,
    BufferTooLarge,
    FileDeleted,
    ExternalConflict,
    Io(String),
}

impl FileSaveError {
    pub fn user_message(&self) -> String {
        match self {
            Self::ShadowWorkerReadOnly => {
                "影子只读工作进程禁止落盘写入（等待热更新切换完成）".into()
            }
            Self::ReadOnly(r) => format!("文档处于只读模式，无法保存（{r}）"),
            Self::NoBackingPath => "当前文档无关联磁盘路径".into(),
            Self::InFlightSave => "已有保存任务正在写入磁盘，请稍候".into(),
            Self::BufferTooLarge => "文档大小超出安全保存上限".into(),
            Self::FileDeleted => "磁盘上的原文件已被删除，请确认覆盖或另存为".into(),
            Self::ExternalConflict => {
                "磁盘文件已被外部修改，已阻止覆盖（可选择强制覆盖、重新加载或查看 Diff）".into()
            }
            Self::Io(e) => format!("保存失败：{e}"),
        }
    }
}

pub fn file_mtime_ns(path: &Path) -> i64 {
    fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos() as i64)
}

/// Read current on-disk metadata + SHA-256 digest (bounded to preview/edit cap) to detect external changes.
pub fn read_disk_version(path: &Path) -> std::io::Result<DiskVersion> {
    let meta = fs::metadata(path)?;
    let byte_len = meta.len();
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos() as i64);

    let mut file = fs::File::open(path)?;
    let mut buf = Vec::with_capacity((byte_len as usize).min(WORKBENCH_MAX_PREVIEW_READ_BYTES + 1));
    file.by_ref()
        .take((WORKBENCH_MAX_PREVIEW_READ_BYTES + 1) as u64)
        .read_to_end(&mut buf)?;
    let identity = FileIdentity::from_path(path.to_path_buf());
    Ok(DiskVersion {
        mtime_ns,
        byte_len,
        digest: ContentDigest::from_bytes(&buf),
        physical_alias: identity.physical_alias,
    })
}

/// Safely load a file into an immutable `SourceSnapshot` with lossless encoding metadata and
/// strict read-only degradation for oversized, truncated, non-UTF-8, or outside-root files.
///
/// Note: Tier 2 Shadow worker write-fencing is enforced dynamically at edit/save/LSP time so
/// pre-warmed sessions immediately unlock editing upon Shadow→Active promotion!
pub fn load_file_for_session(
    doc_id: DocumentId,
    scope: DocumentScope,
    path: &Path,
    authorized_root: Option<&Path>,
    truncation_note: &str,
) -> LoadedDocumentFile {
    let budget = ResourceBudget::default();
    let max_edit_open = budget.max_edit_open_bytes;
    let max_preview = WORKBENCH_MAX_PREVIEW_READ_BYTES.max(max_edit_open);
    let identity = FileIdentity::from_path(path.to_path_buf());
    let hardlink_warning = identity.has_multiple_hardlinks();
    let can_lsp = scope.is_trusted();

    let Ok(meta) = fs::metadata(&identity.canonical_path).or_else(|_| fs::metadata(path)) else {
        let snap = SourceSnapshot::from_utf8(
            doc_id,
            scope,
            Revision::INITIAL,
            format!("无法读取文件: {}", path.display()),
        );
        return LoadedDocumentFile {
            identity,
            disk_version: DiskVersion::default(),
            capabilities: Capabilities::read_only("permission_denied"),
            snapshot: snap,
            is_binary: false,
            is_truncated: false,
            hardlink_warning,
        };
    };

    if !meta.is_file() {
        let snap = SourceSnapshot::from_utf8(
            doc_id,
            scope,
            Revision::INITIAL,
            format!("(非普通文件，跳过读取: {})", path.display()),
        );
        return LoadedDocumentFile {
            identity,
            disk_version: DiskVersion::default(),
            capabilities: Capabilities::read_only("not_regular_file"),
            snapshot: snap,
            is_binary: false,
            is_truncated: false,
            hardlink_warning,
        };
    }

    let len = meta.len() as usize;
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos() as i64);

    let outside_root = authorized_root
        .and_then(|r| fs::canonicalize(r).ok())
        .is_some_and(|canon_root| !identity.canonical_path.starts_with(&canon_root));

    let mut ro_reason: Option<&'static str> = None;
    if outside_root {
        ro_reason = Some("outside_authorized_root");
    } else if meta.permissions().readonly() {
        ro_reason = Some("permission_denied");
    } else if len > max_preview {
        ro_reason = Some("truncated_preview");
    } else if len > max_edit_open {
        ro_reason = Some("file_too_large");
    }

    let mut raw_bytes = Vec::with_capacity(len.min(8192));
    let mut is_binary = false;
    let mut is_truncated = false;

    let snapshot = match fs::File::open(path) {
        Ok(mut f) => {
            let _ = f.by_ref().take(8192).read_to_end(&mut raw_bytes);
            let is_utf16_bom =
                raw_bytes.starts_with(&[0xFF, 0xFE]) || raw_bytes.starts_with(&[0xFE, 0xFF]);
            if !is_utf16_bom && raw_bytes.contains(&0) {
                is_binary = true;
                ro_reason.get_or_insert("binary_file");
                SourceSnapshot::from_utf8(
                    doc_id,
                    scope,
                    Revision::INITIAL,
                    format!("(二进制文件: {})", path.display()),
                )
            } else {
                let rem = (max_preview + 1).saturating_sub(raw_bytes.len());
                if rem > 0 {
                    raw_bytes.reserve(
                        len.min(max_preview + 1).saturating_sub(raw_bytes.len()),
                    );
                    let _ = f.take(rem as u64).read_to_end(&mut raw_bytes);
                }
                is_truncated = raw_bytes.len() > max_preview;
                if is_truncated {
                    ro_reason = Some("truncated_preview");
                    let cut = utf8_floor_char_boundary(&raw_bytes, max_preview);
                    let mut snap = SourceSnapshot::from_bytes(
                        doc_id,
                        scope.clone(),
                        Revision::INITIAL,
                        &raw_bytes[..cut],
                        true,
                    );
                    let with_note = format!("{}\n\n{truncation_note}", snap.text.as_str());
                    let enc = snap.encoding;
                    snap = SourceSnapshot::from_utf8(doc_id, scope, Revision::INITIAL, with_note);
                    snap.encoding = enc;
                    snap
                } else {
                    let snap = SourceSnapshot::from_bytes(
                        doc_id,
                        scope,
                        Revision::INITIAL,
                        &raw_bytes,
                        false,
                    );
                    if !snap.encoding.is_losslessly_editable() {
                        ro_reason.get_or_insert(match snap.encoding.encoding {
                            SourceEncoding::Utf16Le | SourceEncoding::Utf16Be => "utf16_readonly",
                            SourceEncoding::InvalidUtf8 => "invalid_utf8_readonly",
                            _ => "non_utf8_readonly",
                        });
                    }
                    if raw_bytes.len() > max_edit_open {
                        ro_reason.get_or_insert("file_too_large");
                    }
                    snap
                }
            }
        }
        Err(err) => {
            ro_reason.get_or_insert("permission_denied");
            SourceSnapshot::from_utf8(
                doc_id,
                scope,
                Revision::INITIAL,
                format!("无法读取文件: {err}"),
            )
        }
    };

    let disk_version = DiskVersion {
        mtime_ns,
        byte_len: meta.len(),
        digest: ContentDigest::from_bytes(&raw_bytes),
        physical_alias: identity.physical_alias,
    };

    let capabilities = match ro_reason {
        Some(r) => Capabilities::read_only(r),
        None => Capabilities::editable(can_lsp),
    };

    LoadedDocumentFile {
        identity,
        disk_version,
        capabilities,
        snapshot,
        is_binary,
        is_truncated,
        hardlink_warning,
    }
}

/// Single-writer atomic save path for Markdown, Code, and JSON documents (Doc 05 §10, Doc 06 §5).
pub fn save_session_atomic(
    session: &mut DocumentSession,
    alias_lock: &Arc<Mutex<()>>,
    force_overwrite: bool,
) -> Result<(DiskVersion, bool), FileSaveError> {
    if snaildock_runtime::is_tier2_shadow_readonly() {
        return Err(FileSaveError::ShadowWorkerReadOnly);
    }
    if !session.can_edit() {
        return Err(FileSaveError::ReadOnly(
            session
                .capabilities
                .readonly_reason
                .clone()
                .unwrap_or_else(|| "read_only".into()),
        ));
    }
    let path = session
        .source
        .file_identity()
        .map(|id| id.canonical_path.clone())
        .ok_or(FileSaveError::NoBackingPath)?;

    let (op_id, saving_rev, snap) = session.begin_save(force_overwrite).map_err(|e| match e {
        snaildock_document::SessionError::ReadOnly(r)
        | snaildock_document::SessionError::CannotSaveSource(r) => FileSaveError::ReadOnly(r),
        snaildock_document::SessionError::SaveAlreadyInFlight { .. } => FileSaveError::InFlightSave,
        snaildock_document::SessionError::ExternalConflict => FileSaveError::ExternalConflict,
        other => FileSaveError::Io(other.to_string()),
    })?;

    let active_input_op = crate::remote_hooks::current_active_input_op().map(|(id, _, _)| id);
    let cored_save_op_key = active_input_op
        .as_deref()
        .map(|id| format!("doc-save:{id}:{}:{saving_rev:?}", path.display()));
    if let (Some(ref key), Some(cored)) = (
        cored_save_op_key.as_ref(),
        snaildock_runtime::active_cored_client(),
    ) {
        match cored.claim_side_effect_op(key) {
            Ok(false) => {
                // Deduplicated: this exact save op was already claimed & committed in cored!
                let cur_disk = read_disk_version(&path).unwrap_or(DiskVersion {
                    mtime_ns: file_mtime_ns(&path),
                    byte_len: 0,
                    digest: ContentDigest::from_bytes(b""),
                    physical_alias: FileIdentity::from_path(path.clone()).physical_alias,
                });
                let _ = session.confirm_save(op_id, cur_disk);
                if let Some(ref raw_id) = active_input_op {
                    crate::remote_hooks::record_active_input_op_outcome(
                        raw_id.clone(),
                        snaildock_domain::OpCommitStatus::Committed,
                        Some(format!("doc_save_deduplicated rev={saving_rev:?}")),
                    );
                }
                return Ok((cur_disk, false));
            }
            Ok(true) => {}
            Err(err) => {
                let msg = err.to_string();
                session.fail_save(op_id, msg.clone());
                if let Some(ref raw_id) = active_input_op {
                    crate::remote_hooks::record_active_input_op_outcome(
                        raw_id.clone(),
                        snaildock_domain::OpCommitStatus::ConfirmedNotExecuted,
                        Some(msg.clone()),
                    );
                }
                return Err(FileSaveError::Io(msg));
            }
        }
    }

    let disk_bytes = match snap.encode_for_disk() {
        Ok(b) => b,
        Err(e) => {
            session.fail_save(op_id, e.to_string());
            return Err(FileSaveError::ReadOnly(e.to_string()));
        }
    };
    let max_edit_buf = ResourceBudget::default().max_edit_buffer_bytes;
    if disk_bytes.len() > max_edit_buf {
        session.fail_save(op_id, "buffer limit exceeded");
        return Err(FileSaveError::BufferTooLarge);
    }
    let expected_disk = session.disk_base;

    let _guard = alias_lock.lock();

    // Conflict verification before overwriting disk unless user explicitly chose force overwrite.
    let mut hardlink_warning = false;
    let prev_perms = match fs::metadata(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if !force_overwrite {
                session.fail_save(op_id, "file deleted on disk");
                session.notify_external_deleted();
                return Err(FileSaveError::FileDeleted);
            }
            None
        }
        Err(e) => {
            session.fail_save(op_id, e.to_string());
            return Err(FileSaveError::Io(e.to_string()));
        }
        Ok(m) => {
            if !m.is_file() {
                session.fail_save(op_id, "target is not a regular file");
                return Err(FileSaveError::ReadOnly("not_regular_file".into()));
            }
            if m.permissions().readonly() {
                session.fail_save(op_id, "target file is read-only");
                return Err(FileSaveError::ReadOnly("permission_denied".into()));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                hardlink_warning = m.nlink() > 1;
            }
            if !force_overwrite {
                if let (Some(base), Ok(cur_disk)) = (expected_disk, read_disk_version(&path)) {
                    let changed = (base.mtime_ns > 0
                        && cur_disk.mtime_ns > 0
                        && cur_disk.mtime_ns != base.mtime_ns)
                        || cur_disk.digest != base.digest;
                    if changed {
                        session.fail_save(op_id, "external modification conflict");
                        session.notify_external_modified(cur_disk);
                        return Err(FileSaveError::ExternalConflict);
                    }
                }
            }
            Some(m.permissions())
        }
    };

    if let Err(err) = snaildock_platform::write_atomic(&path, &disk_bytes) {
        let msg = err.to_string();
        session.fail_save(op_id, msg.clone());
        return Err(FileSaveError::Io(msg));
    }

    if let Some(perms) = prev_perms {
        let _ = fs::set_permissions(&path, perms);
    }

    let identity = FileIdentity::from_path(path.clone());
    let new_disk = DiskVersion {
        mtime_ns: file_mtime_ns(&path),
        byte_len: disk_bytes.len() as u64,
        digest: ContentDigest::from_bytes(&disk_bytes),
        physical_alias: identity.physical_alias,
    };
    let _ = session.confirm_save(op_id, new_disk);
    if let Some(raw_id) = active_input_op {
        crate::remote_hooks::record_active_input_op_outcome(
            raw_id,
            snaildock_domain::OpCommitStatus::Committed,
            Some(format!("doc_save_committed rev={saving_rev:?}")),
        );
    }
    Ok((new_disk, hardlink_warning))
}

/// Explicit "Save As" write to a new target path without touching the original file.
/// Honors `ResourceBudget::max_save_as_bytes` (32 MiB) so oversized formatted exports succeed safely.
pub fn save_snapshot_as(
    snapshot: &SourceSnapshot,
    target_path: &Path,
) -> Result<DiskVersion, FileSaveError> {
    if snaildock_runtime::is_tier2_shadow_readonly() {
        return Err(FileSaveError::ShadowWorkerReadOnly);
    }
    let bytes = snapshot
        .encode_for_disk()
        .map_err(|e| FileSaveError::ReadOnly(e.to_string()))?;
    let max_save_as = ResourceBudget::default().max_save_as_bytes;
    if bytes.len() > max_save_as {
        return Err(FileSaveError::BufferTooLarge);
    }
    snaildock_platform::write_atomic(target_path, &bytes)
        .map_err(|e| FileSaveError::Io(e.to_string()))?;
    let identity = FileIdentity::from_path(target_path.to_path_buf());
    Ok(DiskVersion {
        mtime_ns: file_mtime_ns(target_path),
        byte_len: bytes.len() as u64,
        digest: ContentDigest::from_bytes(&bytes),
        physical_alias: identity.physical_alias,
    })
}

/// Bounded reload of a live `DocumentSession` from disk (NEVER performs an unbounded `fs::read`).
pub fn reload_session_from_disk(
    session: &mut DocumentSession,
    authorized_root: Option<&Path>,
    truncation_note: &str,
) -> Option<Arc<SourceSnapshot>> {
    let path = session
        .source
        .file_identity()
        .map(|id| id.canonical_path.clone())?;
    let loaded = load_file_for_session(
        session.id,
        session.scope.clone(),
        &path,
        authorized_root,
        truncation_note,
    );
    let next_rev = session.revision().next();
    let mut next_snap = loaded.snapshot;
    next_snap.revision = next_rev;
    session.current = Arc::new(next_snap);
    session.saved_revision = next_rev;
    session.disk_base = Some(loaded.disk_version);
    session.conflict = snaildock_document::ConflictState::None;
    session.capabilities = loaded.capabilities;
    session.access =
        if session.capabilities.can_edit && session.current.encoding.is_losslessly_editable() {
            snaildock_document::AccessMode::Editable
        } else {
            snaildock_document::AccessMode::ReadOnly
        };
    Some(Arc::clone(&session.current))
}

/// Poll external disk changes for a session: updates `ConflictState` (Modified / Deleted / Replaced)
/// if dirty or reloads cleanly if unmodified.
/// Returns `true` if session state changed.
pub fn poll_session_disk_change(session: &mut DocumentSession) -> bool {
    let Some(path) = session
        .source
        .file_identity()
        .map(|id| id.canonical_path.clone())
    else {
        return false;
    };

    if !path.exists() {
        if !matches!(session.conflict, snaildock_document::ConflictState::Deleted) {
            session.notify_external_deleted();
            return true;
        }
        return false;
    }

    let Some(base) = session.disk_base else {
        return false;
    };
    let cur_mtime = file_mtime_ns(&path);
    let cur_alias = FileIdentity::from_path(path.clone()).physical_alias;
    let alias_changed = base.physical_alias.is_some()
        && cur_alias.is_some()
        && base.physical_alias != cur_alias;
    if !alias_changed && (base.mtime_ns <= 0 || cur_mtime <= 0 || cur_mtime == base.mtime_ns) {
        return false;
    }

    let Ok(new_disk) = read_disk_version(&path) else {
        return false;
    };
    if !alias_changed && new_disk.digest == base.digest {
        return false;
    }

    if session.is_dirty() {
        if alias_changed {
            session.notify_external_replaced();
        } else {
            session.notify_external_modified(new_disk);
        }
        return true;
    }

    let Ok(mut file) = fs::File::open(&path) else {
        return false;
    };
    let mut raw = Vec::new();
    if file
        .by_ref()
        .take((WORKBENCH_MAX_PREVIEW_READ_BYTES + 1) as u64)
        .read_to_end(&mut raw)
        .is_err()
    {
        return false;
    }
    let truncated = raw.len() > WORKBENCH_MAX_PREVIEW_READ_BYTES;
    let slice = if truncated {
        let cut = utf8_floor_char_boundary(&raw, WORKBENCH_MAX_PREVIEW_READ_BYTES);
        &raw[..cut]
    } else {
        raw.as_slice()
    };
    session.reload_from_disk(slice, truncated, new_disk);
    true
}

/// Helper to build a `DocumentSession` directly from a `LoadedDocumentFile`.
pub fn build_session_from_loaded(loaded: LoadedDocumentFile) -> DocumentSession {
    DocumentSession::new(
        DocumentSource::File(loaded.identity),
        loaded.snapshot,
        Some(loaded.disk_version),
        loaded.capabilities,
    )
}

// ============================================================================
// Image Dimension Cache & Aspect-Ratio Helpers (migrated from legacy markdown_ast)
// ============================================================================

type ImgEntry = (Instant, u64, i64, Option<(u32, u32)>);
type ImgCache = HashMap<PathBuf, ImgEntry>;

fn image_dims_cache() -> &'static Mutex<ImgCache> {
    static C: OnceLock<Mutex<ImgCache>> = OnceLock::new();
    C.get_or_init(Default::default)
}

pub fn invalidate_image_dimensions_cache(path: &Path) {
    image_dims_cache().lock().remove(path);
}

pub fn read_image_dimensions(path: &Path) -> Option<(u32, u32)> {
    read_image_dimensions_and_size(path).and_then(|(_, d)| d)
}

pub fn read_image_dimensions_and_size(path: &Path) -> Option<(u64, Option<(u32, u32)>)> {
    let now = Instant::now();
    let fresh = |e: &&ImgEntry| now.duration_since(e.0) < Duration::from_secs(2);
    if let Some(&(_, len, _, dims)) = image_dims_cache().lock().get(path).filter(fresh) {
        return Some((len, dims));
    }
    let meta = fs::metadata(path).ok()?;
    let (len, mod_t) = (meta.len(), meta.modified().ok());
    let mt = mod_t.and_then(|t| t.duration_since(UNIX_EPOCH).ok());
    let mtime = mt.map_or(0, |d| d.as_nanos() as i64);
    let mut g = image_dims_cache().lock();
    if let Some(e) = g.get_mut(path).filter(|e| e.1 == len && e.2 == mtime) {
        e.0 = now;
        return Some((len, e.3));
    }
    drop(g);
    let raw = imagesize::size(path).ok();
    let ok = raw.filter(|s| s.width > 0 && s.height > 0);
    let dims = ok.map(|s| (s.width as u32, s.height as u32));
    let mut g = image_dims_cache().lock();
    if g.len() >= 256 && !g.contains_key(path) {
        g.clear();
    }
    g.insert(path.to_path_buf(), (now, len, mtime, dims));
    Some((len, dims))
}

pub fn fit_image_size(nat_w: u32, nat_h: u32, max_w: f32, max_h: f32) -> (f32, f32) {
    let (w, h) = (nat_w.max(1) as f32, nat_h.max(1) as f32);
    let s = (max_w / w).min(max_h / h).min(1.0);
    ((w * s).max(48.0).round(), (h * s).max(32.0).round())
}

#[cfg(test)]
pub(crate) fn fit_markdown_image_size(nat_w: u32, nat_h: u32, avail_w: f32) -> (f32, f32) {
    let mw = avail_w.max(48.0);
    fit_image_size(nat_w, nat_h, mw, (mw * 2.5).max(1400.0))
}
