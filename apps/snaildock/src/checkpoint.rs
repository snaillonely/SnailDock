//! Durable `0600` Window/Draft Relaunch Checkpoint Helpers for 2-Phase Dual-Window Relay (`A4`).
//!
//! Persists `HandoffEnvelope` + `ShellRelaunchState` BEFORE `muxd` ownership transfer so window
//! layout, workspace selection, and unsaved drafts are never lost if a cutover is interrupted, and
//! deletes them only after the promoted App confirms `BootReady`.

use std::fs;
use std::path::{Path, PathBuf};

use snaildock_domain::{HandoffEnvelope, ShellRelaunchState};
use snaildock_update::{
    sha256_bytes_hex, sha256_file_hex, ErrorStage, UpdateError, UpdateErrorCode, UpdateResult,
};

/// Save user-readable-only (`0600`) short-lived `ShellRelaunchState` (retained until the new App
/// confirms restore via [`confirm_relaunch_checkpoint_restored`]).
pub fn save_relaunch_state(update_root: &Path, state: &ShellRelaunchState) -> UpdateResult<()> {
    let path = update_root.join("shell_relaunch_state.json");
    if let Ok(meta) = fs::symlink_metadata(&path) {
        if meta.file_type().is_symlink() {
            return Err(UpdateError::new(
                ErrorStage::Restart,
                UpdateErrorCode::PathEscape,
                "refusing symlinked shell_relaunch_state.json",
            ));
        }
    }
    snaildock_sys::write_json_durable(&path, state).map_err(|e| {
        UpdateError::with_source(
            ErrorStage::Restart,
            UpdateErrorCode::PermissionDenied,
            "save shell_relaunch_state.json",
            e,
        )
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// Save user-readable-only (`0600`) short-lived draft/layout checkpoint `HandoffEnvelope` inside
/// `update_root/locks/` (`0700`) and return `(path, sha256)`.
pub fn save_relaunch_handoff_checkpoint(
    update_root: &Path,
    tx_id: &str,
    env: &HandoffEnvelope,
) -> UpdateResult<(PathBuf, String)> {
    let dir = update_root.join("locks");
    fs::create_dir_all(&dir).map_err(|e| {
        UpdateError::with_source(
            ErrorStage::Restart,
            UpdateErrorCode::PermissionDenied,
            "create update locks directory for relaunch checkpoint",
            e,
        )
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
    }
    let path = dir.join(format!("relaunch-handoff-{tx_id}.json"));
    if let Ok(meta) = fs::symlink_metadata(&path) {
        if meta.file_type().is_symlink() {
            return Err(UpdateError::new(
                ErrorStage::Restart,
                UpdateErrorCode::PathEscape,
                "refusing symlinked relaunch handoff checkpoint path",
            ));
        }
    }
    snaildock_sys::write_json_durable(&path, env).map_err(|e| {
        UpdateError::with_source(
            ErrorStage::Restart,
            UpdateErrorCode::PermissionDenied,
            "persist relaunch handoff checkpoint",
            e,
        )
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    }
    let sha = sha256_file_hex(&path)?;
    Ok((path, sha))
}

/// Tri-state inspection of `shell_relaunch_state.json` and its declared `0600` draft/layout
/// checkpoint (`relaunch-handoff-<tx>.json`).
#[derive(Debug, Clone)]
pub enum RelaunchStateInspection {
    NotDeclared,
    Ready {
        state: ShellRelaunchState,
        checkpoint: Option<HandoffEnvelope>,
    },
    DeclaredButFailed {
        state: Option<ShellRelaunchState>,
        code: UpdateErrorCode,
        reason: String,
    },
}

fn has_orphan_relaunch_handoff_checkpoint(update_root: &Path) -> bool {
    let Ok(rd) = fs::read_dir(update_root.join("locks")) else {
        return false;
    };
    rd.flatten().any(|ent| {
        let name = ent.file_name();
        let s = name.to_string_lossy();
        s.starts_with("relaunch-handoff-") && s.ends_with(".json")
    })
}

pub fn inspect_relaunch_state_and_checkpoint(
    update_root: &Path,
    max_age_secs: i64,
) -> RelaunchStateInspection {
    use std::os::unix::fs::MetadataExt;

    let path = update_root.join("shell_relaunch_state.json");
    let meta = match fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if has_orphan_relaunch_handoff_checkpoint(update_root) {
                return RelaunchStateInspection::DeclaredButFailed {
                    state: None,
                    code: UpdateErrorCode::JournalCorrupted,
                    reason: "orphan relaunch-handoff checkpoint exists without shell_relaunch_state.json".into(),
                };
            }
            return RelaunchStateInspection::NotDeclared;
        }
        Err(e) => {
            let code = if e.kind() == std::io::ErrorKind::PermissionDenied {
                UpdateErrorCode::PermissionDenied
            } else {
                UpdateErrorCode::JournalCorrupted
            };
            return RelaunchStateInspection::DeclaredButFailed {
                state: None,
                code,
                reason: format!("inspect shell_relaunch_state.json failed ({})", e.kind()),
            };
        }
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return RelaunchStateInspection::DeclaredButFailed {
            state: None,
            code: UpdateErrorCode::PathEscape,
            reason: "shell_relaunch_state.json is a symlink or non-regular file".into(),
        };
    }
    let self_uid = unsafe { libc::geteuid() };
    if meta.uid() != self_uid {
        return RelaunchStateInspection::DeclaredButFailed {
            state: None,
            code: UpdateErrorCode::PermissionDenied,
            reason: "shell_relaunch_state.json is not owned by current user".into(),
        };
    }
    let raw = match fs::read(&path) {
        Ok(b) => b,
        Err(e) => {
            let code = if e.kind() == std::io::ErrorKind::PermissionDenied {
                UpdateErrorCode::PermissionDenied
            } else {
                UpdateErrorCode::JournalCorrupted
            };
            return RelaunchStateInspection::DeclaredButFailed {
                state: None,
                code,
                reason: format!("read shell_relaunch_state.json failed ({})", e.kind()),
            };
        }
    };
    let parsed: ShellRelaunchState = match serde_json::from_slice(&raw) {
        Ok(p) => p,
        Err(e) => {
            return RelaunchStateInspection::DeclaredButFailed {
                state: None,
                code: UpdateErrorCode::JournalCorrupted,
                reason: format!(
                    "shell_relaunch_state.json invalid JSON at line {}, column {}",
                    e.line(),
                    e.column()
                ),
            };
        }
    };
    let age = chrono::Utc::now()
        .timestamp()
        .saturating_sub(parsed.created_at_epoch);
    let max_age = max_age_secs.max(1);
    if age < -5 || age > max_age {
        return RelaunchStateInspection::DeclaredButFailed {
            state: Some(parsed),
            code: UpdateErrorCode::Timeout,
            reason: format!(
                "shell_relaunch_state.json expired or clock-skewed (age_secs={age}, max_age_secs={max_age})"
            ),
        };
    }
    match load_relaunch_handoff_checkpoint(update_root, &parsed) {
        Ok(checkpoint) => RelaunchStateInspection::Ready {
            state: parsed,
            checkpoint,
        },
        Err(err) => RelaunchStateInspection::DeclaredButFailed {
            state: Some(parsed),
            code: err.code,
            reason: err.message,
        },
    }
}

pub fn load_fresh_relaunch_state(
    update_root: &Path,
    max_age_secs: i64,
) -> Option<ShellRelaunchState> {
    let path = update_root.join("shell_relaunch_state.json");
    let meta = fs::symlink_metadata(&path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    let raw = fs::read(&path).ok()?;
    let parsed: ShellRelaunchState = serde_json::from_slice(&raw).ok()?;
    let age = chrono::Utc::now()
        .timestamp()
        .saturating_sub(parsed.created_at_epoch);
    (age >= -5 && age <= max_age_secs.max(1)).then_some(parsed)
}

pub fn load_relaunch_handoff_checkpoint(
    update_root: &Path,
    state: &ShellRelaunchState,
) -> UpdateResult<Option<HandoffEnvelope>> {
    use std::os::unix::fs::MetadataExt;

    let Some(ref ck_str) = state.handoff_checkpoint_path else {
        if state.handoff_checkpoint_sha256.is_some() {
            return Err(UpdateError::new(
                ErrorStage::Recover,
                UpdateErrorCode::JournalCorrupted,
                "shell_relaunch_state declares handoff_checkpoint_sha256 without handoff_checkpoint_path",
            ));
        }
        return Ok(None);
    };
    let ck_path = PathBuf::from(ck_str);
    if !ck_path.is_absolute()
        || ck_path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(UpdateError::new(
            ErrorStage::Recover,
            UpdateErrorCode::PathEscape,
            "relaunch handoff checkpoint path must be absolute without parent traversal",
        ));
    }
    let canon_root = fs::canonicalize(update_root).map_err(|e| {
        UpdateError::with_source(
            ErrorStage::Recover,
            UpdateErrorCode::PathEscape,
            "canonicalize controlled update root failed",
            e,
        )
    })?;
    if let Some(parent) = ck_path.parent() {
        match fs::canonicalize(parent) {
            Ok(canon_parent) if !canon_parent.starts_with(&canon_root) => {
                return Err(UpdateError::new(
                    ErrorStage::Recover,
                    UpdateErrorCode::PathEscape,
                    "relaunch handoff checkpoint parent escapes controlled update root",
                ));
            }
            Err(_) if !ck_path.starts_with(update_root) && !ck_path.starts_with(&canon_root) => {
                return Err(UpdateError::new(
                    ErrorStage::Recover,
                    UpdateErrorCode::PathEscape,
                    "relaunch handoff checkpoint escapes controlled update root",
                ));
            }
            _ => {}
        }
    }
    let meta = fs::symlink_metadata(&ck_path).map_err(|e| {
        let code = match e.kind() {
            std::io::ErrorKind::NotFound => UpdateErrorCode::NotFound,
            std::io::ErrorKind::PermissionDenied => UpdateErrorCode::PermissionDenied,
            _ => UpdateErrorCode::JournalCorrupted,
        };
        UpdateError::new(
            ErrorStage::Recover,
            code,
            format!("inspect relaunch handoff checkpoint failed ({})", e.kind()),
        )
    })?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(UpdateError::new(
            ErrorStage::Recover,
            UpdateErrorCode::PathEscape,
            "relaunch handoff checkpoint is a symlink or non-regular file",
        ));
    }
    let self_uid = unsafe { libc::geteuid() };
    if meta.uid() != self_uid {
        return Err(UpdateError::new(
            ErrorStage::Recover,
            UpdateErrorCode::PermissionDenied,
            "relaunch handoff checkpoint is not owned by current user",
        ));
    }
    let canon_ck = fs::canonicalize(&ck_path).map_err(|e| {
        UpdateError::with_source(
            ErrorStage::Recover,
            UpdateErrorCode::PathEscape,
            "canonicalize relaunch handoff checkpoint failed",
            e,
        )
    })?;
    if !canon_ck.starts_with(&canon_root) {
        return Err(UpdateError::new(
            ErrorStage::Recover,
            UpdateErrorCode::PathEscape,
            "relaunch handoff checkpoint escapes controlled update root",
        ));
    }
    let raw = fs::read(&ck_path).map_err(|e| {
        let code = if e.kind() == std::io::ErrorKind::PermissionDenied {
            UpdateErrorCode::PermissionDenied
        } else {
            UpdateErrorCode::JournalCorrupted
        };
        UpdateError::new(
            ErrorStage::Recover,
            code,
            format!("read relaunch handoff checkpoint failed ({})", e.kind()),
        )
    })?;
    if let Some(ref exp_sha) = state.handoff_checkpoint_sha256 {
        let actual_sha = sha256_bytes_hex(&raw);
        if actual_sha != *exp_sha {
            return Err(UpdateError::new(
                ErrorStage::Recover,
                UpdateErrorCode::HashMismatch,
                "relaunch handoff checkpoint digest mismatch",
            ));
        }
    }
    let env: HandoffEnvelope = serde_json::from_slice(&raw).map_err(|e| {
        UpdateError::new(
            ErrorStage::Recover,
            UpdateErrorCode::JournalCorrupted,
            format!(
                "parse relaunch handoff checkpoint invalid JSON at line {}, column {}",
                e.line(),
                e.column()
            ),
        )
    })?;
    Ok(Some(env))
}

/// Delete `shell_relaunch_state.json` and its `0600` draft checkpoint ONLY AFTER the promoted App
/// confirms that windows and drafts were restored cleanly.
pub fn confirm_relaunch_checkpoint_restored(update_root: &Path, state: &ShellRelaunchState) {
    if let Some(ref ck_str) = state.handoff_checkpoint_path {
        let ck_path = PathBuf::from(ck_str);
        if let (Ok(canon_root), Ok(canon_ck), Ok(meta)) = (
            fs::canonicalize(update_root),
            fs::canonicalize(&ck_path),
            fs::symlink_metadata(&ck_path),
        ) {
            if !meta.file_type().is_symlink() && canon_ck.starts_with(&canon_root) {
                let _ = fs::remove_file(&ck_path);
            }
        }
    }
    let state_path = update_root.join("shell_relaunch_state.json");
    if let Ok(meta) = fs::symlink_metadata(&state_path) {
        if !meta.file_type().is_symlink() {
            let _ = fs::remove_file(&state_path);
        }
    }
}
