use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use snaildock_domain::UpdatePhase;

use crate::bundle::BundleAdapter;
use crate::contract::{compute_bundle_tree_seal, ReleaseChannel, ReleaseId};
use crate::errors::{ErrorStage, UpdateError, UpdateErrorCode, UpdateResult};
use crate::journal::{
    is_lease_live_at, AttemptStatus, BootReceiptRow, InstallRecoveryStateRow,
    InstalledBundleIdentity, LeaseGuard, LeaseRow, UpdateJournal,
};
use crate::store::{ReleaseStore, VerifiedRelease};
use crate::transport::check_disk_space_preflight;
use crate::trust::TrustRoot;

fn default_channel() -> ReleaseChannel {
    ReleaseChannel::Stable
}

/// Handshake message sent by the restricted `_install-tx` helper over a private `0600` Unix
/// socket AFTER validating its own identity and the authorized `InstallRequest`, BEFORE the old
/// Shell exits and BEFORE the helper waits for `engine.lock` (R03, Doc 07 §10.3 step 3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallerReadyAck {
    pub tx_id: String,
    pub nonce: String,
    pub helper_pid: u32,
    pub helper_pid_start_identity: String,
    pub helper_sha256: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallMode {
    SyncWhileShellAlive,
    InstallAfterShellExit,
}

/// Authorized install transaction persisted in SQLite journal before invoking installer (Doc 07 §10.2).
/// Independent installer ONLY consumes this persisted request; arbitrary CLI paths are rejected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallRequest {
    pub tx_id: String,
    pub nonce: String,
    pub verified_release_id: ReleaseId,
    pub expected_target_tree_sha256: Option<String>,
    #[serde(default)]
    pub expected_new_tree_sha256: Option<String>,
    pub recorded_target_path: PathBuf,
    #[serde(default = "default_channel")]
    pub channel: ReleaseChannel,
    pub mode: InstallMode,
    pub expected_shell_pid: Option<u32>,
    pub expected_shell_pid_start_identity: Option<String>,
    #[serde(default)]
    pub expected_helper_sha256: Option<String>,
    #[serde(default)]
    pub ready_ack_socket: Option<PathBuf>,
    pub silent_relaunch: bool,
    pub created_at_epoch: i64,
    #[serde(default)]
    pub expires_at_epoch: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SupersededInstallRecord {
    pub tx_id: String,
    pub release_id: ReleaseId,
    pub tree_sha256: String,
    #[serde(default)]
    pub expected_build: Option<u64>,
    pub superseded_at_epoch: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplacedUnconfirmedSnapshot {
    pub tx_id: String,
    pub nonce: String,
    pub release_id: ReleaseId,
    pub tree_sha256: String,
    #[serde(default)]
    pub expected_build: Option<u64>,
    pub mode: InstallMode,
    pub silent_relaunch: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkedRestartAuthorization {
    pub restart_tx_id: String,
    pub restart_nonce: String,
    pub silent: bool,
    pub linked_at_epoch: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallArtifactEntry {
    pub file_name: String,
    pub kind: String,
    pub bytes: u64,
    pub modified_at_epoch: Option<i64>,
    pub referenced_by_tx_id: Option<String>,
    pub has_live_lease: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetInstallArtifactDiagnostics {
    pub target_path: String,
    pub tracked_count: usize,
    pub tracked_bytes: u64,
    pub tracked_artifacts: Vec<InstallArtifactEntry>,
    pub orphan_count: usize,
    pub orphan_bytes: u64,
    pub orphan_artifacts: Vec<InstallArtifactEntry>,
}

/// Durable intent written BEFORE mutating `target_path` so crash recovery between swap/renames
/// reconciles idempotently without double-swapping (Doc 07 §10.2 I2 & §11.2, P0-01).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DurableInstallIntent {
    pub tx_id: String,
    pub nonce: String,
    pub release_id: ReleaseId,
    pub new_tree_sha256: String,
    pub old_tree_sha256: Option<String>,
    #[serde(default)]
    pub baseline_release_id: Option<ReleaseId>,
    #[serde(default)]
    pub expected_build: Option<u64>,
    pub target_path: PathBuf,
    pub staged_install_path: PathBuf,
    pub backup_path: PathBuf,
    #[serde(default)]
    pub backup_owner_tx_id: Option<String>,
    #[serde(default)]
    pub superseded_temp_path: Option<PathBuf>,
    #[serde(default)]
    pub superseded_installs: Vec<SupersededInstallRecord>,
    #[serde(default)]
    pub replaced_unconfirmed: Option<ReplacedUnconfirmedSnapshot>,
    #[serde(default)]
    pub linked_restart: Option<LinkedRestartAuthorization>,
    pub mode: InstallMode,
    pub silent_relaunch: bool,
    pub used_apfs_swap: bool,
    pub state: InstallIntentState,
    #[serde(default)]
    pub cleanup_pending: bool,
    #[serde(default)]
    pub cleanup_error: Option<String>,
    pub updated_at_epoch: i64,
}

impl DurableInstallIntent {
    pub fn effective_backup_owner_tx_id(&self) -> &str {
        self.backup_owner_tx_id.as_deref().unwrap_or(&self.tx_id)
    }

    pub fn is_authorized_backup_owner(&self) -> bool {
        let owner = self.effective_backup_owner_tx_id();
        owner == self.tx_id || self.superseded_installs.iter().any(|s| s.tx_id == owner)
    }

    pub fn validate_controlled_artifact_paths(&self) -> bool {
        self.is_authorized_backup_owner()
            && is_controlled_install_artifact_path(
                &self.target_path,
                &self.backup_path,
                self.effective_backup_owner_tx_id(),
                "backup",
            )
            && is_controlled_install_artifact_path(
                &self.target_path,
                &self.staged_install_path,
                &self.tx_id,
                "install",
            )
            && self.superseded_temp_path.as_ref().is_none_or(|p| {
                is_controlled_install_artifact_path(&self.target_path, p, &self.tx_id, "superseded")
            })
    }

    fn restore_replaced_unconfirmed_intent(&self, now: i64) -> Option<Self> {
        let rep = self.replaced_unconfirmed.as_ref()?;
        let app_name = self
            .target_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("SnailDock.app");
        let parent = self.target_path.parent()?;
        let safe_rep_tx = sanitize_tx_for_filename(&rep.tx_id);
        let mut prior_superseded = self.superseded_installs.clone();
        if prior_superseded
            .last()
            .is_some_and(|last| last.tx_id == rep.tx_id)
        {
            prior_superseded.pop();
        }
        let owner = self.effective_backup_owner_tx_id().to_string();
        Some(Self {
            tx_id: rep.tx_id.clone(),
            nonce: rep.nonce.clone(),
            release_id: rep.release_id,
            new_tree_sha256: rep.tree_sha256.clone(),
            old_tree_sha256: self.old_tree_sha256.clone(),
            baseline_release_id: self.baseline_release_id,
            expected_build: rep.expected_build,
            target_path: self.target_path.clone(),
            staged_install_path: parent.join(format!(".{app_name}.install-{safe_rep_tx}")),
            backup_path: self.backup_path.clone(),
            backup_owner_tx_id: Some(owner),
            superseded_temp_path: None,
            superseded_installs: prior_superseded,
            replaced_unconfirmed: None,
            linked_restart: None,
            mode: rep.mode,
            silent_relaunch: rep.silent_relaunch,
            used_apfs_swap: self.used_apfs_swap,
            state: InstallIntentState::InstalledAwaitingBootReady,
            cleanup_pending: false,
            cleanup_error: None,
            updated_at_epoch: now,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallIntentState {
    Staged,
    Swapping,
    MovedOldToBackup,
    InstalledAwaitingBootReady,
    RolledBack,
    Completed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallOutcome {
    pub tx_id: String,
    pub target_path: PathBuf,
    pub backup_path: Option<PathBuf>,
    pub installed_version: String,
    pub installed_build: u64,
    pub installed_tree_sha256: String,
    pub used_apfs_swap: bool,
}

/// Fault-injection hook for testing crash boundaries I0..I7 (DISK-01, DISK-02, R03).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallFaultPoint {
    AfterIntentWriteBeforeSwap,
    ForceNonSwapFallback,
    BetweenNonSwapRenames,
    AfterSwapBeforeFsync,
    AfterSwapBeforeJournalCommit,
    AfterJournalCommitBeforeBackupCleanup,
    DuringBackupCleanup,
}

/// Measured runtime and bundle identity presented by a newly started Shell before confirming
/// `BootReady` and cleaning up the transaction's preserved backup (R03, Doc 07 §10.3 step 4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BootVerificationEvidence {
    pub running_bundle_path: PathBuf,
    pub running_version: String,
    pub running_build: u64,
    pub running_shell_pid: u32,
    pub running_shell_pid_start_identity: String,
    pub relaunch_tx_id: Option<String>,
    pub relaunch_nonce: Option<String>,
    pub worker_first_frame_ok: bool,
    pub worker_main_thread_ok: bool,
    pub window_and_drafts_restored: bool,
    pub muxd_healthy: bool,
    pub cored_healthy: bool,
    pub cored_authority_ok: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BootReadyOutcome {
    NoPendingInstall,
    Confirmed {
        receipt: BootReceiptRow,
        cleanup_pending: bool,
    },
    AlreadyConfirmed {
        receipt: BootReceiptRow,
    },
}

/// Return a stable process start identity (`<pid>:<start_sec>.<start_usec>`) to prevent PID reuse bugs
/// (Doc 07 §9.3, §10.3, BOOT-02).
pub fn read_pid_start_identity(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    #[cfg(target_os = "macos")]
    {
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        let rc = unsafe {
            libc::proc_pidinfo(
                pid as libc::c_int,
                libc::PROC_PIDTBSDINFO,
                0,
                (&mut info as *mut libc::proc_bsdinfo).cast(),
                size,
            )
        };
        if rc == size {
            return Some(format!(
                "{pid}:{}.{}",
                info.pbi_start_tvsec, info.pbi_start_tvusec
            ));
        }
        None
    }
    #[cfg(not(target_os = "macos"))]
    {
        snaildock_sys::is_pid_alive(pid).then(|| format!("{pid}:alive"))
    }
}

pub fn current_pid_start_identity() -> String {
    read_pid_start_identity(std::process::id())
        .unwrap_or_else(|| format!("{}:self", std::process::id()))
}

/// Wait for an exact process `(pid, start_identity)` to exit without killing it (Doc 07 §10.3 step 3).
pub fn wait_for_process_exit_by_identity(
    pid: u32,
    expected_start_identity: Option<&str>,
    timeout: Duration,
) -> UpdateResult<()> {
    let dl = Instant::now() + timeout;
    loop {
        if !snaildock_sys::is_pid_alive(pid) {
            return Ok(());
        }
        if let Some(exp) = expected_start_identity {
            match read_pid_start_identity(pid) {
                None => return Ok(()),
                Some(cur) if cur != exp => {
                    // PID was reused by a different process -> original Shell has exited!
                    return Ok(());
                }
                Some(_) => {}
            }
        }
        if Instant::now() >= dl {
            return Err(UpdateError::new(
                ErrorStage::Restart,
                UpdateErrorCode::Timeout,
                format!("timed out waiting for Shell process {pid} to exit cleanly"),
            ));
        }
        std::thread::sleep(Duration::from_millis(30));
    }
}

/// Check if a path is running under macOS App Translocation (`/AppTranslocation/`).
pub fn is_app_translocated(path: &Path) -> bool {
    path.to_string_lossy().contains("/AppTranslocation/")
}

/// Check if the directory containing `target_app` is writable by the current user.
pub fn is_target_parent_writable(target_app: &Path) -> bool {
    let Some(parent) = target_app.parent() else {
        return false;
    };
    if !parent.is_dir() {
        return false;
    }
    let probe = parent.join(format!(".snaildock-write-probe-{}", uuid::Uuid::new_v4()));
    match File::create(&probe) {
        Ok(_) => {
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// Execute the single unified `.app` bundle installation primitive (I0-I7, Doc 07 §10.2).
///
/// Key guarantees:
/// - NEVER moves or deletes the `ReleaseStore` slot `.app`! Always clones/copies to a same-volume
///   sibling staging path first so running processes referencing the slot stay intact.
/// - Re-verifies staged copy tree + signature before mutating `target_path`.
/// - Persists durable intent BEFORE swap/rename.
/// - Preserves the swapped-out old `.app` at `backup_path` (named with `tx_id`) until the next
///   Shell `BootReady` confirms health.
/// - Supports both APFS `renamex_np(RENAME_SWAP)` and journaled two-step non-swap fallback.
#[allow(clippy::too_many_arguments)]
pub fn execute_install_request(
    req: &InstallRequest,
    release: &VerifiedRelease,
    trust: &TrustRoot,
    adapter: &dyn BundleAdapter,
    journal: &UpdateJournal,
    fault: Option<InstallFaultPoint>,
) -> UpdateResult<InstallOutcome> {
    if release.id() != req.verified_release_id {
        return Err(UpdateError::new(
            ErrorStage::Install,
            UpdateErrorCode::InvalidEnvelope,
            "VerifiedRelease id does not match InstallRequest.verified_release_id",
        ));
    }
    if req.channel != trust.channel || release.payload().channel != trust.channel {
        return Err(UpdateError::new(
            ErrorStage::Install,
            UpdateErrorCode::ChannelMismatch,
            format!(
                "InstallRequest channel ({}) or release channel ({}) does not match TrustRoot ({})",
                req.channel.as_str(),
                release.payload().channel.as_str(),
                trust.channel.as_str()
            ),
        ));
    }
    if let Some(exp_new_tree) = req.expected_new_tree_sha256.as_deref() {
        if exp_new_tree != release.payload().bundle.tree_sha256 {
            return Err(UpdateError::new(
                ErrorStage::Install,
                UpdateErrorCode::BundleTreeMismatch,
                "InstallRequest expected_new_tree_sha256 does not match VerifiedRelease tree_sha256",
            ));
        }
    }
    if let Some(exp) = req.expires_at_epoch {
        let now = chrono::Utc::now().timestamp();
        if now > exp {
            return Err(UpdateError::new(
                ErrorStage::Install,
                UpdateErrorCode::Timeout,
                format!("InstallRequest tx {} expired at {exp} (now={now})", req.tx_id),
            ));
        }
    }

    let target = &req.recorded_target_path;
    if is_app_translocated(target) {
        return Err(UpdateError::new(
            ErrorStage::Install,
            UpdateErrorCode::AppTranslocated,
            "cannot auto-install over an App Translocated bundle; move app to /Applications",
        ));
    }

    let parent = target.parent().ok_or_else(|| {
        UpdateError::new(
            ErrorStage::Install,
            UpdateErrorCode::PermissionDenied,
            format!("install target {} has no parent directory", target.display()),
        )
    })?;
    if !parent.is_dir() {
        fs::create_dir_all(parent).map_err(|e| {
            UpdateError::with_source(
                ErrorStage::Install,
                UpdateErrorCode::PermissionDenied,
                format!("create install parent {}", parent.display()),
                e,
            )
        })?;
    }
    if !is_target_parent_writable(target) {
        return Err(UpdateError::new(
            ErrorStage::Install,
            UpdateErrorCode::PermissionDenied,
            format!("install directory {} is not writable", parent.display()),
        ));
    }

    // Serialize all calls into the single unified install entrypoint (`install-entrypoint.lock`)
    // and acquire exclusive install leases (`PID + start_identity`) on release + archive (R09, P0-01).
    with_install_entrypoint_lock(journal, || {
        let lease_id = format!("install-{}", req.tx_id);
        let archive_lease_id = format!("install-pkg-{}", req.tx_id);
        let owner_pid = std::process::id();
        let owner_start_identity = current_pid_start_identity();
        let now_lease = chrono::Utc::now().timestamp();
        journal.acquire_leases_atomic(&[
            LeaseRow {
                lease_id: lease_id.clone(),
                tx_id: Some(req.tx_id.clone()),
                role: "installer".into(),
                target_id: release.id().to_hex(),
                owner_pid,
                owner_start_identity: owner_start_identity.clone(),
                heartbeat_epoch: now_lease,
                kind: "bundle_install".into(),
            },
            LeaseRow {
                lease_id: archive_lease_id.clone(),
                tx_id: Some(req.tx_id.clone()),
                role: "installer".into(),
                target_id: release.payload().archive.sha256.clone(),
                owner_pid,
                owner_start_identity,
                heartbeat_epoch: now_lease,
                kind: "bundle_install_archive".into(),
            },
        ])?;
        let _install_lease_guard = LeaseGuard::new(journal, vec![lease_id, archive_lease_id]);

        check_disk_space_preflight(
            parent,
            release.payload().archive.size,
            release.payload().bundle.total_file_bytes,
        )?;

        // P0-01: Inspect and reconcile any existing `pending_install_json` FIRST — NEVER delete
        // `staged_path` or `backup_path` before reconciling same-tx re-entry or preserving an
        // unconfirmed baseline backup!
        let prev_unconfirmed = reconcile_existing_intent_before_install(
            req, release, trust, adapter, journal, target,
        )?;
        if let PreInstallResolution::AlreadyInstalled(outcome) = prev_unconfirmed {
            return Ok(outcome);
        }
        let prev_unconfirmed = match prev_unconfirmed {
            PreInstallResolution::Proceed { prev_unconfirmed } => prev_unconfirmed,
            PreInstallResolution::AlreadyInstalled(_) => unreachable!(),
        };

        let dep_before = journal.load_deployment()?;
        let (old_tree_sha256, baseline_release_id) = if let Some(ref prev) = prev_unconfirmed {
            // Preserve the ORIGINAL confirmed healthy baseline A across consecutive replacements!
            (prev.old_tree_sha256.clone(), prev.baseline_release_id)
        } else if target.is_dir() {
            let cur_seal = compute_bundle_tree_seal(target)?;
            if let Some(ref exp_old) = req.expected_target_tree_sha256 {
                if cur_seal.tree_sha256 != *exp_old {
                    // Check if target is already the exact desired new bundle (idempotent retry!).
                    if cur_seal.tree_sha256 == release.payload().bundle.tree_sha256 {
                        adapter.verify_staged_bundle(target, release.payload(), trust)?;
                        return Ok(InstallOutcome {
                            tx_id: req.tx_id.clone(),
                            target_path: target.clone(),
                            backup_path: None,
                            installed_version: release.version().to_string(),
                            installed_build: release.build(),
                            installed_tree_sha256: cur_seal.tree_sha256,
                            used_apfs_swap: false,
                        });
                    }
                    return Err(UpdateError::new(
                        ErrorStage::Install,
                        UpdateErrorCode::TargetIdentityChanged,
                        format!(
                            "target bundle {} changed externally (expected tree {}, actual {})",
                            target.display(),
                            exp_old,
                            cur_seal.tree_sha256
                        ),
                    ));
                }
            }
            let base_rid = dep_before
                .installed_bundle_identity
                .as_ref()
                .filter(|inst| inst.tree_sha256 == cur_seal.tree_sha256)
                .and_then(|inst| inst.release_id);
            (Some(cur_seal.tree_sha256), base_rid)
        } else {
            (None, None)
        };

        // I1: Copy complete verified `.app` to same-volume sibling staging path (NEVER move the slot!).
        let app_name = target
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("SnailDock.app");
        let safe_tx = sanitize_tx_for_filename(&req.tx_id);
        let staged_path = parent.join(format!(".{app_name}.install-{safe_tx}"));
        let own_backup_path = parent.join(format!(".{app_name}.backup-{safe_tx}"));
        let superseded_path = parent.join(format!(".{app_name}.superseded-{safe_tx}"));

        let (backup_path, backup_owner_tx_id) = if let Some(ref prev) = prev_unconfirmed {
            (
                prev.backup_path.clone(),
                prev.effective_backup_owner_tx_id().to_string(),
            )
        } else {
            (own_backup_path.clone(), req.tx_id.clone())
        };

        remove_controlled_unreferenced_dir(
            journal,
            target,
            &staged_path,
            &req.tx_id,
            "install",
            Some(&backup_path),
        )?;
        remove_controlled_unreferenced_dir(
            journal,
            target,
            &superseded_path,
            &req.tx_id,
            "superseded",
            Some(&backup_path),
        )?;
        if prev_unconfirmed.is_none() {
            remove_controlled_unreferenced_dir(
                journal,
                target,
                &own_backup_path,
                &req.tx_id,
                "backup",
                None,
            )?;
        }

        adapter.copy_verified_bundle(release.app_bundle_path(), &staged_path)?;
        // Re-verify full tree + signature on the same-volume copy before touching target!
        if let Err(err) = adapter.verify_staged_bundle(&staged_path, release.payload(), trust) {
            let _ = remove_controlled_unreferenced_dir(
                journal,
                target,
                &staged_path,
                &req.tx_id,
                "install",
                Some(&backup_path),
            );
            return Err(err);
        }

        let now_intent = chrono::Utc::now().timestamp();
        let (superseded_installs, replaced_unconfirmed) = if let Some(ref prev) = prev_unconfirmed {
            let mut list = prev.superseded_installs.clone();
            list.push(SupersededInstallRecord {
                tx_id: prev.tx_id.clone(),
                release_id: prev.release_id,
                tree_sha256: prev.new_tree_sha256.clone(),
                expected_build: prev.expected_build,
                superseded_at_epoch: now_intent,
            });
            let snap = ReplacedUnconfirmedSnapshot {
                tx_id: prev.tx_id.clone(),
                nonce: prev.nonce.clone(),
                release_id: prev.release_id,
                tree_sha256: prev.new_tree_sha256.clone(),
                expected_build: prev.expected_build,
                mode: prev.mode,
                silent_relaunch: prev.silent_relaunch,
            };
            (list, Some(snap))
        } else {
            (Vec::new(), None)
        };

        // I2: Durably record intent BEFORE any target mutation!
        let mut intent = DurableInstallIntent {
            tx_id: req.tx_id.clone(),
            nonce: req.nonce.clone(),
            release_id: release.id(),
            new_tree_sha256: release.payload().bundle.tree_sha256.clone(),
            old_tree_sha256: old_tree_sha256.clone(),
            baseline_release_id,
            expected_build: Some(release.build()),
            target_path: target.clone(),
            staged_install_path: staged_path.clone(),
            backup_path: backup_path.clone(),
            backup_owner_tx_id: Some(backup_owner_tx_id),
            superseded_temp_path: prev_unconfirmed.is_some().then(|| superseded_path.clone()),
            superseded_installs,
            replaced_unconfirmed,
            linked_restart: None,
            mode: req.mode,
            silent_relaunch: req.silent_relaunch,
            used_apfs_swap: false,
            state: InstallIntentState::Staged,
            cleanup_pending: false,
            cleanup_error: None,
            updated_at_epoch: now_intent,
        };
        save_pending_install_intent(journal, &intent)?;

        if fault == Some(InstallFaultPoint::AfterIntentWriteBeforeSwap) {
            return Err(UpdateError::new(
                ErrorStage::Install,
                UpdateErrorCode::DiskInstallFailed,
                "injected fault: crash after intent write before swap",
            ));
        }

        // I3 / I4: Execute swap or fresh install while preserving confirmed healthy baseline at `backup_path`.
        let mut used_apfs_swap = false;
        let final_backup: Option<PathBuf>;
        let mut superseded_discard_dir: Option<(&Path, &str)> = None;

        if !target.exists() {
            // Fresh bootstrap install (no existing target): single atomic rename on same volume.
            intent.state = InstallIntentState::Swapping;
            save_pending_install_intent(journal, &intent)?;
            fs::rename(&staged_path, target).map_err(|e| {
                UpdateError::with_source(
                    ErrorStage::Install,
                    UpdateErrorCode::DiskInstallFailed,
                    format!("rename fresh bundle into {}", target.display()),
                    e,
                )
            })?;
            final_backup = None;
        } else {
            intent.state = InstallIntentState::Swapping;
            save_pending_install_intent(journal, &intent)?;

            let swapped = if fault == Some(InstallFaultPoint::ForceNonSwapFallback)
                || fault == Some(InstallFaultPoint::BetweenNonSwapRenames)
            {
                false
            } else {
                snaildock_sys::atomic_swap_paths_apfs(&staged_path, target).map_err(|e| {
                    UpdateError::with_source(
                        ErrorStage::Install,
                        UpdateErrorCode::DiskInstallFailed,
                        "APFS renamex_np(RENAME_SWAP) failed",
                        e,
                    )
                })?
            };

            if swapped {
                used_apfs_swap = true;
                if prev_unconfirmed.is_some() {
                    // `backup_path` ALREADY holds confirmed healthy baseline A untouched!
                    // `staged_path` now holds the swapped-out unconfirmed intermediate bundle B,
                    // which will be safely cleaned after C is verified and committed in SQLite.
                    final_backup = old_tree_sha256.is_some().then(|| backup_path.clone());
                    superseded_discard_dir = Some((&staged_path, "install"));
                } else if fs::rename(&staged_path, &backup_path).is_ok() {
                    final_backup = Some(backup_path.clone());
                } else {
                    final_backup = Some(staged_path.clone());
                }
            } else if prev_unconfirmed.is_some() {
                // Consecutive replacement non-swap fallback: move unconfirmed B to `superseded_path`
                // so confirmed healthy baseline A at `backup_path` is NEVER overwritten!
                fs::rename(target, &superseded_path).map_err(|e| {
                    UpdateError::with_source(
                        ErrorStage::Install,
                        UpdateErrorCode::DiskInstallFailed,
                        format!(
                            "move unconfirmed target {} -> superseded {}",
                            target.display(),
                            superseded_path.display()
                        ),
                        e,
                    )
                })?;
                intent.state = InstallIntentState::MovedOldToBackup;
                intent.updated_at_epoch = chrono::Utc::now().timestamp();
                save_pending_install_intent(journal, &intent)?;

                if fault == Some(InstallFaultPoint::BetweenNonSwapRenames) {
                    return Err(UpdateError::new(
                        ErrorStage::Install,
                        UpdateErrorCode::DiskInstallFailed,
                        "injected fault: crash between non-swap renames during consecutive replacement",
                    ));
                }

                if let Err(err) = fs::rename(&staged_path, target) {
                    let _ = fs::rename(&superseded_path, target);
                    if let Some(restored_prev) =
                        intent.restore_replaced_unconfirmed_intent(chrono::Utc::now().timestamp())
                    {
                        let _ = save_pending_install_intent(journal, &restored_prev);
                    }
                    let _ = remove_controlled_unreferenced_dir(
                        journal,
                        target,
                        &staged_path,
                        &req.tx_id,
                        "install",
                        Some(&backup_path),
                    );
                    return Err(UpdateError::with_source(
                        ErrorStage::Install,
                        UpdateErrorCode::DiskInstallFailed,
                        "rename staged bundle into target failed (restored previous bundle)",
                        err,
                    ));
                }
                final_backup = old_tree_sha256.is_some().then(|| backup_path.clone());
                superseded_discard_dir = Some((&superseded_path, "superseded"));
            } else {
                // I4: Journaled non-swap two-step rename fallback (never overwrites live bundle!).
                fs::rename(target, &backup_path).map_err(|e| {
                    UpdateError::with_source(
                        ErrorStage::Install,
                        UpdateErrorCode::DiskInstallFailed,
                        format!(
                            "move existing target {} -> backup {}",
                            target.display(),
                            backup_path.display()
                        ),
                        e,
                    )
                })?;
                intent.state = InstallIntentState::MovedOldToBackup;
                intent.updated_at_epoch = chrono::Utc::now().timestamp();
                save_pending_install_intent(journal, &intent)?;

                if fault == Some(InstallFaultPoint::BetweenNonSwapRenames) {
                    return Err(UpdateError::new(
                        ErrorStage::Install,
                        UpdateErrorCode::DiskInstallFailed,
                        "injected fault: crash between non-swap renames (old at backup, new at staged)",
                    ));
                }

                if let Err(err) = fs::rename(&staged_path, target) {
                    // Compensate immediately: restore backup -> target!
                    let _ = fs::rename(&backup_path, target);
                    intent.state = InstallIntentState::RolledBack;
                    let _ = save_pending_install_intent(journal, &intent);
                    return Err(UpdateError::with_source(
                        ErrorStage::Install,
                        UpdateErrorCode::DiskInstallFailed,
                        "rename staged bundle into target failed (restored previous bundle from backup)",
                        err,
                    ));
                }
                final_backup = Some(backup_path.clone());
            }
        }

        if fault == Some(InstallFaultPoint::AfterSwapBeforeFsync) {
            return Err(UpdateError::new(
                ErrorStage::Install,
                UpdateErrorCode::DiskInstallFailed,
                "injected fault: crash after swap before parent directory fsync",
            ));
        }

        // Sync parent directory entry so rename visibility is durable across power loss.
        if let Ok(dir_fd) = File::open(parent) {
            let _ = dir_fd.sync_all();
        }

        if fault == Some(InstallFaultPoint::AfterSwapBeforeJournalCommit) {
            return Err(UpdateError::new(
                ErrorStage::Install,
                UpdateErrorCode::DiskInstallFailed,
                "injected fault: crash after swap before SQLite commit",
            ));
        }

        // I5: Post-install FULL verification (tree + signature + Bundle ID + build — never just plist!).
        adapter.verify_staged_bundle(target, release.payload(), trust)?;

        intent.used_apfs_swap = used_apfs_swap;
        intent.state = InstallIntentState::InstalledAwaitingBootReady;
        intent.updated_at_epoch = chrono::Utc::now().timestamp();
        save_pending_install_intent(journal, &intent)?;

        let mut dep = journal.load_deployment()?;
        dep.installed_bundle_identity = Some(InstalledBundleIdentity {
            path: target.to_string_lossy().into_owned(),
            bundle_id: release.payload().bundle_id.clone(),
            version: release.version().to_string(),
            build: release.build(),
            tree_sha256: release.payload().bundle.tree_sha256.clone(),
            release_id: Some(release.id()),
            bootstrap_id: None,
            verified_at: chrono::Utc::now().timestamp(),
        });
        journal.save_deployment(&dep)?;

        if let Some(ref prev) = prev_unconfirmed {
            mark_superseded_install_attempt(journal, &prev.tx_id, &req.tx_id);
        }

        // Safely remove ONLY the unreferenced intermediate copy of unconfirmed B (never touching
        // confirmed baseline A at `backup_path`!).
        if let Some((discard_path, kind)) = superseded_discard_dir {
            let _ = remove_controlled_unreferenced_dir(
                journal,
                target,
                discard_path,
                &req.tx_id,
                kind,
                Some(&backup_path),
            );
        }

        Ok(InstallOutcome {
            tx_id: req.tx_id.clone(),
            target_path: target.clone(),
            backup_path: final_backup,
            installed_version: release.version().to_string(),
            installed_build: release.build(),
            installed_tree_sha256: release.payload().bundle.tree_sha256.clone(),
            used_apfs_swap,
        })
    })
}

/// Reconcile an interrupted `.app` bundle installation on startup (Doc 07 §11.2 / DISK-02).
/// Idempotent: NEVER re-swaps an already-succeeded installation back to the old version!
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallReconciliation {
    NonePending,
    ConfirmedInstalled {
        tx_id: String,
        release_id: ReleaseId,
    },
    RestoredOldBackup {
        tx_id: String,
        reason: String,
    },
    CleanedUnusedStaging {
        tx_id: String,
    },
    RecoveryRequired {
        tx_id: String,
        reason: String,
    },
}

pub fn reconcile_interrupted_install(
    store: &ReleaseStore,
    trust: &TrustRoot,
    adapter: &dyn BundleAdapter,
    journal: &UpdateJournal,
) -> UpdateResult<InstallReconciliation> {
    with_install_entrypoint_lock(journal, || {
        let dep = journal.load_deployment()?;
        let Some(ref raw) = dep.pending_install_json else {
            return Ok(InstallReconciliation::NonePending);
        };
        let mut intent: DurableInstallIntent = serde_json::from_str(raw).map_err(|e| {
            UpdateError::with_source(
                ErrorStage::Recover,
                UpdateErrorCode::JournalCorrupted,
                "corrupted pending_install_json in deployment table",
                e,
            )
        })?;

        if intent.state == InstallIntentState::Completed {
            if intent.cleanup_pending {
                // Post-BootReady cleanup failed or crashed previously -> idempotently retry cleanup ONLY
                // for this tx's controlled, unreferenced artifacts; NEVER re-swap or clear on failure!
                let cleaned = try_cleanup_controlled_install_artifacts(journal, &intent, None)?;
                if cleaned {
                    mark_install_attempt_boot_confirmed(journal, &intent.tx_id, false);
                    if let Some(ref linked) = intent.linked_restart {
                        mark_install_attempt_boot_confirmed(journal, &linked.restart_tx_id, false);
                    }
                    clear_pending_install_intent(journal)?;
                    return Ok(InstallReconciliation::NonePending);
                }
                return Ok(InstallReconciliation::ConfirmedInstalled {
                    tx_id: intent.tx_id,
                    release_id: intent.release_id,
                });
            }
            mark_install_attempt_boot_confirmed(journal, &intent.tx_id, false);
            if let Some(ref linked) = intent.linked_restart {
                mark_install_attempt_boot_confirmed(journal, &linked.restart_tx_id, false);
            }
            clear_pending_install_intent(journal)?;
            return Ok(InstallReconciliation::NonePending);
        }

        if intent.state == InstallIntentState::RolledBack {
            clear_pending_install_intent(journal)?;
            return Ok(InstallReconciliation::NonePending);
        }

        let target_tree = intent
            .target_path
            .is_dir()
            .then(|| compute_bundle_tree_seal(&intent.target_path).ok())
            .flatten()
            .map(|s| s.tree_sha256);
        let mut backup_tree_cache: Option<Option<String>> = None;
        let mut get_backup_tree = || -> Option<String> {
            backup_tree_cache
                .get_or_insert_with(|| {
                    intent
                        .backup_path
                        .is_dir()
                        .then(|| compute_bundle_tree_seal(&intent.backup_path).ok())
                        .flatten()
                        .map(|s| s.tree_sha256)
                })
                .clone()
        };
        let mut staged_tree_cache: Option<Option<String>> = None;
        let mut get_staged_tree = || -> Option<String> {
            staged_tree_cache
                .get_or_insert_with(|| {
                    intent
                        .staged_install_path
                        .is_dir()
                        .then(|| compute_bundle_tree_seal(&intent.staged_install_path).ok())
                        .flatten()
                        .map(|s| s.tree_sha256)
                })
                .clone()
        };

        // Case 1: Target ALREADY holds the verified new bundle -> confirm Installed (DO NOT re-swap!).
        if target_tree.as_deref() == Some(intent.new_tree_sha256.as_str()) {
            if let Ok(verified) = store.open_verified(intent.release_id, trust, adapter) {
                if adapter
                    .verify_staged_bundle(&intent.target_path, verified.payload(), trust)
                    .is_ok()
                {
                    let owns_backup = intent.effective_backup_owner_tx_id() == intent.tx_id;
                    let staged_tree = if intent.staged_install_path.exists() {
                        get_staged_tree()
                    } else {
                        None
                    };
                    if owns_backup
                        && staged_tree.as_deref() == intent.old_tree_sha256.as_deref()
                        && intent.old_tree_sha256.is_some()
                        && !intent.backup_path.exists()
                    {
                        let _ = fs::rename(&intent.staged_install_path, &intent.backup_path);
                    } else {
                        let replaced_tree = intent
                            .replaced_unconfirmed
                            .as_ref()
                            .map(|r| r.tree_sha256.as_str());
                        if intent.staged_install_path.exists()
                            && intent.staged_install_path != intent.backup_path
                            && (staged_tree.as_deref() == Some(intent.new_tree_sha256.as_str())
                                || (replaced_tree.is_some() && staged_tree.as_deref() == replaced_tree))
                        {
                            let _ = remove_controlled_unreferenced_dir(
                                journal,
                                &intent.target_path,
                                &intent.staged_install_path,
                                &intent.tx_id,
                                "install",
                                Some(&intent.backup_path),
                            );
                        }
                    }
                    if let Some(ref sup_path) = intent.superseded_temp_path {
                        let _ = remove_controlled_unreferenced_dir(
                            journal,
                            &intent.target_path,
                            sup_path,
                            &intent.tx_id,
                            "superseded",
                            Some(&intent.backup_path),
                        );
                    }
                    if let Some(ref rep) = intent.replaced_unconfirmed {
                        mark_superseded_install_attempt(journal, &rep.tx_id, &intent.tx_id);
                    }
                    intent.state = InstallIntentState::InstalledAwaitingBootReady;
                    intent.updated_at_epoch = chrono::Utc::now().timestamp();
                    save_pending_install_intent(journal, &intent)?;

                    let mut dep = journal.load_deployment()?;
                    dep.installed_bundle_identity = Some(InstalledBundleIdentity {
                        path: intent.target_path.to_string_lossy().into_owned(),
                        bundle_id: verified.payload().bundle_id.clone(),
                        version: verified.version().to_string(),
                        build: verified.build(),
                        tree_sha256: verified.payload().bundle.tree_sha256.clone(),
                        release_id: Some(verified.id()),
                        bootstrap_id: None,
                        verified_at: chrono::Utc::now().timestamp(),
                    });
                    journal.save_deployment(&dep)?;
                    return Ok(InstallReconciliation::ConfirmedInstalled {
                        tx_id: intent.tx_id,
                        release_id: intent.release_id,
                    });
                }
            }
        }

        // Case 2: Crash happened between non-swap renames (`target` missing, `backup` holds confirmed healthy A).
        if !intent.target_path.exists()
            && intent.backup_path.is_dir()
            && intent.is_authorized_backup_owner()
            && is_controlled_install_artifact_path(
                &intent.target_path,
                &intent.backup_path,
                intent.effective_backup_owner_tx_id(),
                "backup",
            )
            && (intent.old_tree_sha256.is_none()
                || get_backup_tree().as_deref() == intent.old_tree_sha256.as_deref())
        {
            if let Ok(backup_check) = adapter.inspect_installed_bundle(&intent.backup_path, trust) {
                fs::rename(&intent.backup_path, &intent.target_path).map_err(|e| {
                    UpdateError::with_source(
                        ErrorStage::Recover,
                        UpdateErrorCode::RecoveryRequired,
                        "failed restoring backup bundle to missing target path",
                        e,
                    )
                })?;
                let _ = remove_controlled_unreferenced_dir(
                    journal,
                    &intent.target_path,
                    &intent.staged_install_path,
                    &intent.tx_id,
                    "install",
                    None,
                );
                if let Some(ref sup_path) = intent.superseded_temp_path {
                    let _ = remove_controlled_unreferenced_dir(
                        journal,
                        &intent.target_path,
                        sup_path,
                        &intent.tx_id,
                        "superseded",
                        None,
                    );
                }
                let now = chrono::Utc::now().timestamp();
                let mut dep_mut = journal.load_deployment()?;
                dep_mut.pending_install_json = None;
                if dep_mut.pending_shell_release_id == Some(intent.release_id)
                    || intent
                        .replaced_unconfirmed
                        .as_ref()
                        .is_some_and(|r| dep_mut.pending_shell_release_id == Some(r.release_id))
                {
                    dep_mut.pending_shell_release_id = None;
                }
                dep_mut.installed_bundle_identity = Some(InstalledBundleIdentity {
                    path: intent.target_path.to_string_lossy().into_owned(),
                    bundle_id: backup_check.bundle_id,
                    version: backup_check.version,
                    build: backup_check.build,
                    tree_sha256: backup_check.tree_seal.tree_sha256,
                    release_id: intent.baseline_release_id,
                    bootstrap_id: dep_mut
                        .bootstrap_anchor
                        .as_ref()
                        .map(|b| b.bootstrap_id.clone()),
                    verified_at: now,
                });
                journal.save_deployment(&dep_mut)?;
                return Ok(InstallReconciliation::RestoredOldBackup {
                    tx_id: intent.tx_id,
                    reason: "target was missing after crash between non-swap renames; restored verified baseline backup"
                        .into(),
                });
            }
        }

        // Case 3a: Consecutive replacement B -> C crashed BEFORE swap (`target` still holds B,
        // `backup_path` still holds confirmed healthy A, `staged` holds unused C).
        if let Some(ref rep) = intent.replaced_unconfirmed {
            let baseline_ok = intent
                .old_tree_sha256
                .as_deref()
                .is_none_or(|exp| get_backup_tree().as_deref() == Some(exp));
            if target_tree.as_deref() == Some(rep.tree_sha256.as_str()) && baseline_ok {
                let _ = remove_controlled_unreferenced_dir(
                    journal,
                    &intent.target_path,
                    &intent.staged_install_path,
                    &intent.tx_id,
                    "install",
                    Some(&intent.backup_path),
                );
                if let Some(ref sup_path) = intent.superseded_temp_path {
                    let _ = remove_controlled_unreferenced_dir(
                        journal,
                        &intent.target_path,
                        sup_path,
                        &intent.tx_id,
                        "superseded",
                        Some(&intent.backup_path),
                    );
                }
                if let Some(restored_prev) =
                    intent.restore_replaced_unconfirmed_intent(chrono::Utc::now().timestamp())
                {
                    save_pending_install_intent(journal, &restored_prev)?;
                    return Ok(InstallReconciliation::CleanedUnusedStaging {
                        tx_id: intent.tx_id,
                    });
                }
            }
        }

        // Case 3b: First install A -> B crashed before swap (`target` still holds A, `staged` holds unused B).
        if intent.old_tree_sha256.is_some()
            && target_tree.as_deref() == intent.old_tree_sha256.as_deref()
        {
            let _ = remove_controlled_unreferenced_dir(
                journal,
                &intent.target_path,
                &intent.staged_install_path,
                &intent.tx_id,
                "install",
                None,
            );
            if intent.effective_backup_owner_tx_id() == intent.tx_id {
                let _ = remove_controlled_unreferenced_dir(
                    journal,
                    &intent.target_path,
                    &intent.backup_path,
                    &intent.tx_id,
                    "backup",
                    None,
                );
            }
            if let Some(ref sup_path) = intent.superseded_temp_path {
                let _ = remove_controlled_unreferenced_dir(
                    journal,
                    &intent.target_path,
                    sup_path,
                    &intent.tx_id,
                    "superseded",
                    None,
                );
            }
            clear_pending_install_intent(journal)?;
            return Ok(InstallReconciliation::CleanedUnusedStaging {
                tx_id: intent.tx_id,
            });
        }

        // Case 4: Ambiguous or damaged state -> RecoveryRequired without destroying evidence!
        let backup_tree = get_backup_tree();
        let staged_tree = get_staged_tree();
        Ok(InstallReconciliation::RecoveryRequired {
            tx_id: intent.tx_id,
            reason: format!(
                "ambiguous disk state for {}: target_tree={target_tree:?}, backup_tree={backup_tree:?}, staged_tree={staged_tree:?}",
                intent.target_path.display()
            ),
        })
    })
}

/// Roll back an installed target `.app` to its preserved `backup_path` when candidate Shell fails
/// BootReady (Doc 07 §10.3 step 5). Only called after verifying candidate Shell has exited!
pub fn rollback_installed_bundle_to_backup(
    journal: &UpdateJournal,
    adapter: &dyn BundleAdapter,
    trust: &TrustRoot,
) -> UpdateResult<PathBuf> {
    let dep = journal.load_deployment()?;
    let raw = dep.pending_install_json.ok_or_else(|| {
        UpdateError::new(
            ErrorStage::Recover,
            UpdateErrorCode::RecoveryRequired,
            "no pending install backup available for rollback",
        )
    })?;
    let mut intent: DurableInstallIntent = serde_json::from_str(&raw).map_err(|e| {
        UpdateError::with_source(
            ErrorStage::Recover,
            UpdateErrorCode::JournalCorrupted,
            "parse pending install intent for rollback",
            e,
        )
    })?;
    if !intent.backup_path.is_dir() {
        return Err(UpdateError::new(
            ErrorStage::Recover,
            UpdateErrorCode::RecoveryRequired,
            format!("backup bundle {} does not exist", intent.backup_path.display()),
        ));
    }
    // Hold atomic rollback leases (`PID + start_identity`) on release + source/LKG set during
    // backup verification and swap (R09).
    let _rollback_leases = journal.acquire_source_and_candidate_leases_atomic(
        &format!("rollback-{}", intent.tx_id),
        Some(intent.release_id),
        &[intent.backup_path.to_string_lossy().into_owned()],
        "rollback",
        "rollback",
    )?;

    // Verify backup matches recorded old_tree_sha256 and passes Apple signature check!
    let backup_check = adapter.inspect_installed_bundle(&intent.backup_path, trust)?;
    if let Some(ref exp_old) = intent.old_tree_sha256 {
        if backup_check.tree_seal.tree_sha256 != *exp_old {
            return Err(UpdateError::new(
                ErrorStage::Recover,
                UpdateErrorCode::RecoveryRequired,
                "backup bundle tree hash no longer matches original LKG bundle",
            ));
        }
    }

    let target = intent.target_path.clone();
    if target.is_dir() {
        let swapped = snaildock_sys::atomic_swap_paths_apfs(&intent.backup_path, &target)
            .unwrap_or(false);
        if swapped {
            let _ = fs::remove_dir_all(&intent.backup_path);
        } else {
            let failed_trash = target.with_file_name(format!(
                ".failed-rollback-{}",
                sanitize_tx_for_filename(&intent.tx_id)
            ));
            let _ = fs::remove_dir_all(&failed_trash);
            fs::rename(&target, &failed_trash).map_err(|e| {
                UpdateError::with_source(
                    ErrorStage::Recover,
                    UpdateErrorCode::RecoveryRequired,
                    "move failed candidate bundle aside during rollback",
                    e,
                )
            })?;
            fs::rename(&intent.backup_path, &target).map_err(|e| {
                UpdateError::with_source(
                    ErrorStage::Recover,
                    UpdateErrorCode::RecoveryRequired,
                    "restore backup bundle during rollback",
                    e,
                )
            })?;
            let _ = fs::remove_dir_all(&failed_trash);
        }
    } else {
        fs::rename(&intent.backup_path, &target).map_err(|e| {
            UpdateError::with_source(
                ErrorStage::Recover,
                UpdateErrorCode::RecoveryRequired,
                "restore backup bundle to missing target",
                e,
            )
        })?;
    }

    if let Some(Ok(dir)) = target.parent().map(File::open) {
        let _ = dir.sync_all();
    }
    let _ = remove_controlled_unreferenced_dir(
        journal,
        &target,
        &intent.staged_install_path,
        &intent.tx_id,
        "install",
        None,
    );
    if let Some(ref sup_path) = intent.superseded_temp_path {
        let _ = remove_controlled_unreferenced_dir(
            journal,
            &target,
            sup_path,
            &intent.tx_id,
            "superseded",
            None,
        );
    }

    let now = chrono::Utc::now().timestamp();
    intent.state = InstallIntentState::RolledBack;
    intent.cleanup_pending = false;
    intent.updated_at_epoch = now;
    let mut dep = journal.load_deployment()?;
    dep.pending_install_json = Some(serde_json::to_string(&intent).map_err(|e| {
        UpdateError::with_source(
            ErrorStage::Journal,
            UpdateErrorCode::Internal,
            "serialize rolled-back DurableInstallIntent",
            e,
        )
    })?);
    if dep.pending_shell_release_id == Some(intent.release_id)
        || intent
            .superseded_installs
            .iter()
            .any(|s| dep.pending_shell_release_id == Some(s.release_id))
    {
        dep.pending_shell_release_id = None;
    }
    dep.installed_bundle_identity = Some(InstalledBundleIdentity {
        path: target.to_string_lossy().into_owned(),
        bundle_id: backup_check.bundle_id,
        version: backup_check.version,
        build: backup_check.build,
        tree_sha256: backup_check.tree_seal.tree_sha256,
        release_id: intent.baseline_release_id,
        bootstrap_id: dep.bootstrap_anchor.as_ref().map(|b| b.bootstrap_id.clone()),
        verified_at: now,
    });
    let cand_hex = intent.release_id.to_hex();
    if let Some(ref lkg) = dep.last_known_good_set {
        let touches_cand = dep.current_runtime_set.as_ref().is_some_and(|cur| {
            cur.shell_release.as_deref() == Some(cand_hex.as_str())
                || cur.worker_release.as_deref() == Some(cand_hex.as_str())
                || cur.muxd_release.as_deref() == Some(cand_hex.as_str())
                || cur.cored_release.as_deref() == Some(cand_hex.as_str())
        });
        if touches_cand {
            dep.current_runtime_set = Some(lkg.clone());
        }
    }
    if dep.desired_release_id == Some(intent.release_id) {
        dep.desired_release_id = intent.baseline_release_id;
    }
    journal.save_deployment(&dep)?;

    let mark_rolled_back = |tx: &str| {
        if let Ok(Some(mut att)) = journal.load_attempt(tx) {
            att.phase = snaildock_domain::UpdatePhase::Idle;
            att.status = AttemptStatus::Rejected;
            att.error_code = Some(UpdateErrorCode::RecoveryRequired.as_str().to_string());
            att.error_context = Some("rolled_back_to_lkg_backup".to_string());
            att.updated_at = now;
            let _ = journal.save_attempt(&att);
        }
    };
    mark_rolled_back(&intent.tx_id);
    if let Some(ref linked) = intent.linked_restart {
        mark_rolled_back(&linked.restart_tx_id);
    }
    Ok(target)
}

/// Strictly verify that `artifact_path` is a non-symlink controlled sibling directory belonging
/// ONLY to `tx_id` under `target_path.parent()` (R03: refuse arbitrary/escaped/corrupted paths!).
pub fn is_controlled_install_artifact_path(
    target_path: &Path,
    artifact_path: &Path,
    tx_id: &str,
    kind: &str,
) -> bool {
    let Some(target_parent) = target_path.parent() else {
        return false;
    };
    let Some(art_parent) = artifact_path.parent() else {
        return false;
    };
    let canon_target_parent = fs::canonicalize(target_parent).unwrap_or_else(|_| target_parent.to_path_buf());
    let canon_art_parent = fs::canonicalize(art_parent).unwrap_or_else(|_| art_parent.to_path_buf());
    if canon_target_parent != canon_art_parent {
        return false;
    }
    let Some(app_name) = target_path.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    let safe_tx = sanitize_tx_for_filename(tx_id);
    let expected_name = format!(".{app_name}.{kind}-{safe_tx}");
    if artifact_path.file_name().and_then(|s| s.to_str()) != Some(expected_name.as_str()) {
        return false;
    }
    if let Ok(meta) = fs::symlink_metadata(artifact_path) {
        if meta.file_type().is_symlink() {
            return false;
        }
    }
    true
}

fn has_live_external_lease_for_install_artifact(
    journal: &UpdateJournal,
    intent: &DurableInstallIntent,
) -> UpdateResult<bool> {
    let my_pid = std::process::id();
    let backup_str = intent.backup_path.to_string_lossy();
    let staged_str = intent.staged_install_path.to_string_lossy();
    let sup_str = intent
        .superseded_temp_path
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned());
    let backup_owner = intent.effective_backup_owner_tx_id();
    let now = chrono::Utc::now().timestamp();
    for lease in journal.list_leases()? {
        let refs_artifact = lease.target_id == backup_str.as_ref()
            || lease.target_id == staged_str.as_ref()
            || sup_str.as_deref() == Some(lease.target_id.as_str())
            || ((lease.tx_id.as_deref() == Some(intent.tx_id.as_str())
                || lease.tx_id.as_deref() == Some(backup_owner))
                && lease.kind == "bundle_install");
        if !refs_artifact {
            continue;
        }
        if lease.owner_pid == my_pid {
            continue;
        }
        if is_lease_live_at(&lease, now) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn try_cleanup_controlled_install_artifacts(
    journal: &UpdateJournal,
    intent: &DurableInstallIntent,
    fault: Option<InstallFaultPoint>,
) -> UpdateResult<bool> {
    if !intent.validate_controlled_artifact_paths() {
        return Err(UpdateError::new(
            ErrorStage::Recover,
            UpdateErrorCode::PathEscape,
            format!(
                "refusing to delete uncontrolled install artifact paths for tx {} (backup={}, staged={})",
                intent.tx_id,
                intent.backup_path.display(),
                intent.staged_install_path.display()
            ),
        ));
    }

    if has_live_external_lease_for_install_artifact(journal, intent)? {
        return Ok(false);
    }

    if fault == Some(InstallFaultPoint::DuringBackupCleanup) {
        let mut updated = intent.clone();
        updated.cleanup_pending = true;
        updated.cleanup_error = Some("injected fault during backup cleanup".into());
        updated.updated_at_epoch = chrono::Utc::now().timestamp();
        save_pending_install_intent(journal, &updated)?;
        return Ok(false);
    }

    if intent.backup_path.exists() {
        if let Err(e) = fs::remove_dir_all(&intent.backup_path) {
            let mut updated = intent.clone();
            updated.cleanup_pending = true;
            updated.cleanup_error = Some(format!("remove backup failed: {e}"));
            updated.updated_at_epoch = chrono::Utc::now().timestamp();
            save_pending_install_intent(journal, &updated)?;
            return Ok(false);
        }
    }
    if intent.staged_install_path.exists() {
        if let Err(e) = fs::remove_dir_all(&intent.staged_install_path) {
            let mut updated = intent.clone();
            updated.cleanup_pending = true;
            updated.cleanup_error = Some(format!("remove staged copy failed: {e}"));
            updated.updated_at_epoch = chrono::Utc::now().timestamp();
            save_pending_install_intent(journal, &updated)?;
            return Ok(false);
        }
    }
    if let Some(ref sup_path) = intent.superseded_temp_path {
        if sup_path.exists() {
            if let Err(e) = fs::remove_dir_all(sup_path) {
                let mut updated = intent.clone();
                updated.cleanup_pending = true;
                updated.cleanup_error = Some(format!("remove superseded copy failed: {e}"));
                updated.updated_at_epoch = chrono::Utc::now().timestamp();
                save_pending_install_intent(journal, &updated)?;
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// Bounded cross-process LKG rollback invoked when a newly installed candidate fails BootReady
/// (R03, Doc 07 §10.3 step 5). Allows AT MOST ONE automatic rollback per `tx_id`, persisted in
/// `install_recovery_state` BEFORE mutating disk, and refuses untrusted/corrupted backups!
pub fn attempt_bounded_rollback_to_backup(
    journal: &UpdateJournal,
    adapter: &dyn BundleAdapter,
    trust: &TrustRoot,
    tx_id: &str,
    reason: &str,
) -> UpdateResult<PathBuf> {
    let now = chrono::Utc::now().timestamp();
    let mut rec_state = journal
        .load_install_recovery_state(tx_id)?
        .unwrap_or(InstallRecoveryStateRow {
            tx_id: tx_id.to_string(),
            rollback_attempts: 0,
            relaunch_attempts: 0,
            last_error: None,
            updated_at: now,
        });
    if rec_state.rollback_attempts >= 1 {
        return Err(UpdateError::new(
            ErrorStage::Recover,
            UpdateErrorCode::RecoveryRequired,
            format!(
                "automatic LKG rollback already attempted {} time(s) for tx {tx_id}; refusing rollback loop",
                rec_state.rollback_attempts
            ),
        ));
    }

    // Validate intent & controlled backup path BEFORE consuming rollback budget or mutating disk!
    let dep = journal.load_deployment()?;
    let raw = dep.pending_install_json.ok_or_else(|| {
        UpdateError::new(
            ErrorStage::Recover,
            UpdateErrorCode::RecoveryRequired,
            "no pending install intent available for rollback",
        )
    })?;
    let intent: DurableInstallIntent = serde_json::from_str(&raw).map_err(|e| {
        UpdateError::with_source(
            ErrorStage::Recover,
            UpdateErrorCode::JournalCorrupted,
            "corrupted pending_install_json during rollback",
            e,
        )
    })?;
    if intent.tx_id != tx_id {
        return Err(UpdateError::new(
            ErrorStage::Recover,
            UpdateErrorCode::RecoveryRequired,
            format!(
                "pending install tx {} does not match rollback tx {tx_id}",
                intent.tx_id
            ),
        ));
    }
    if !intent.validate_controlled_artifact_paths() {
        return Err(UpdateError::new(
            ErrorStage::Recover,
            UpdateErrorCode::PathEscape,
            format!(
                "refusing rollback from uncontrolled backup path {}",
                intent.backup_path.display()
            ),
        ));
    }

    // Persist rollback attempt count BEFORE mutating disk so even a crash prevents loops!
    rec_state.rollback_attempts = rec_state.rollback_attempts.saturating_add(1);
    rec_state.relaunch_attempts = rec_state.relaunch_attempts.saturating_add(1);
    rec_state.last_error = Some(reason.to_string());
    rec_state.updated_at = now;
    journal.save_install_recovery_state(&rec_state)?;

    rollback_installed_bundle_to_backup(journal, adapter, trust)
}

/// Strictly verify the newly launched Shell's measured bundle identity, signature, tree seal,
/// tx/nonce binding (for restart transactions), worker health, and daemon health BEFORE persisting
/// the durable `BootReceiptRow` and cleaning up ONLY this tx's controlled backup (R03, Doc 07 §10.3).
pub fn verify_and_confirm_boot_ready(
    store: &ReleaseStore,
    trust: &TrustRoot,
    adapter: &dyn BundleAdapter,
    journal: &UpdateJournal,
    evidence: &BootVerificationEvidence,
    fault: Option<InstallFaultPoint>,
) -> UpdateResult<BootReadyOutcome> {
    with_install_entrypoint_lock(journal, || {
        let dep = journal.load_deployment()?;
        let Some(ref raw) = dep.pending_install_json else {
            // When `pending_install_json` is already cleared:
            // - A duplicate ACK for an already-confirmed `(install_tx, install_nonce)` or
            //   `(restart_tx, restart_nonce)` returns `AlreadyConfirmed` ONLY when nonce, build,
            //   and running bundle path match the persisted `BootReceiptRow`!
            // - Any mismatched nonce or replayed unconfirmed upgrade `tx_id` MUST be rejected!
            // - Pure non-upgrade `RestartShell` (`target_release_id == None`) or normal startup
            //   (`relaunch_tx_id == None && relaunch_nonce == None`) returns `NoPendingInstall`.
            if evidence.relaunch_tx_id.is_none() && evidence.relaunch_nonce.is_none() {
                return Ok(BootReadyOutcome::NoPendingInstall);
            }
            let Some(ref rtx) = evidence.relaunch_tx_id else {
                return Err(UpdateError::new(
                    ErrorStage::Restart,
                    UpdateErrorCode::InvalidSignature,
                    "BootReady relaunch_nonce provided without relaunch_tx_id",
                ));
            };
            if let Some(existing) = journal.load_boot_receipt(rtx)? {
                let canon_run = fs::canonicalize(&evidence.running_bundle_path)
                    .unwrap_or_else(|_| evidence.running_bundle_path.clone());
                let canon_rec = fs::canonicalize(&existing.bundle_path)
                    .unwrap_or_else(|_| PathBuf::from(&existing.bundle_path));
                if evidence.relaunch_nonce.as_deref() != Some(existing.nonce.as_str())
                    || evidence.running_build != existing.build
                    || canon_run != canon_rec
                {
                    return Err(UpdateError::new(
                        ErrorStage::Restart,
                        UpdateErrorCode::InvalidSignature,
                        format!(
                            "BootReady duplicate/replay proof mismatch for confirmed tx '{rtx}'"
                        ),
                    ));
                }
                return Ok(BootReadyOutcome::NoPendingInstall);
            }
            if let Some(att) = journal.load_attempt(rtx)? {
                if att.operation == snaildock_domain::UpdateOperation::RestartShell
                    && att.target_release_id.is_none()
                    && evidence.relaunch_nonce.is_some()
                {
                    mark_install_attempt_boot_confirmed(journal, rtx, false);
                    return Ok(BootReadyOutcome::NoPendingInstall);
                }
            }
            return Err(UpdateError::new(
                ErrorStage::Restart,
                UpdateErrorCode::InvalidSignature,
                format!(
                    "BootReady rejected unknown or replayed relaunch tx '{rtx}' with no pending install"
                ),
            ));
        };

        // Corrupted pending_install_json MUST return Err and NEVER silently clear pending!
        let mut intent: DurableInstallIntent = serde_json::from_str(raw).map_err(|e| {
            UpdateError::with_source(
                ErrorStage::Recover,
                UpdateErrorCode::JournalCorrupted,
                "corrupted pending_install_json; refusing to clear or delete backups",
                e,
            )
        })?;

        // 1. Validate tx/nonce binding FIRST (even before idempotent duplicate-ACK shortcut so a
        //    wrong nonce NEVER receives `AlreadyConfirmed`!):
        // - `InstallAfterShellExit` (restricted installer after Shell exit) REQUIRES exact
        //   `(intent.tx_id, intent.nonce)`.
        // - `SyncWhileShellAlive`:
        //   - Natural launch (`relaunch_tx_id == None && relaunch_nonce == None`) binds to durable
        //     intent and verifies bundle identity + tree + signature + live health.
        //   - Controlled restart (`relaunch_tx_id.is_some()` or `relaunch_nonce.is_some()`) REQUIRES
        //     both `tx_id` and `nonce` to match EITHER `(intent.tx_id, intent.nonce)` OR the
        //     durably linked `(linked.restart_tx_id, linked.restart_nonce)` (P0-02)!
        validate_boot_ready_tx_and_nonce(&intent, evidence)?;

        // Idempotent duplicate ACK: if already confirmed and cleanup done, return existing receipt!
        if intent.state == InstallIntentState::Completed && !intent.cleanup_pending {
            let lookup_tx = evidence
                .relaunch_tx_id
                .as_deref()
                .unwrap_or(intent.tx_id.as_str());
            if let Some(existing) = journal
                .load_boot_receipt(lookup_tx)?
                .or(journal.load_boot_receipt(&intent.tx_id)?)
            {
                return Ok(BootReadyOutcome::AlreadyConfirmed { receipt: existing });
            }
        }

        if intent.state != InstallIntentState::InstalledAwaitingBootReady
            && !(intent.state == InstallIntentState::Completed && intent.cleanup_pending)
        {
            return Err(UpdateError::new(
                ErrorStage::Recover,
                UpdateErrorCode::RecoveryRequired,
                format!(
                    "cannot confirm BootReady for tx {} in state {:?}",
                    intent.tx_id, intent.state
                ),
            ));
        }

        // 2. Verify live runtime health (active Worker first frame + main queue, windows/drafts, daemons).
        if !evidence.worker_first_frame_ok
            || !evidence.worker_main_thread_ok
            || !evidence.window_and_drafts_restored
            || !evidence.muxd_healthy
            || !evidence.cored_healthy
            || !evidence.cored_authority_ok
        {
            return Err(UpdateError::new(
                ErrorStage::Observe,
                UpdateErrorCode::RecoveryRequired,
                format!(
                    "BootReady health checks incomplete (worker_frame={}, worker_main={}, drafts={}, muxd={}, cored={}, cored_auth={})",
                    evidence.worker_first_frame_ok,
                    evidence.worker_main_thread_ok,
                    evidence.window_and_drafts_restored,
                    evidence.muxd_healthy,
                    evidence.cored_healthy,
                    evidence.cored_authority_ok
                ),
            ));
        }

        // 3. Verify running bundle path matches installed target_path (rejects old/other instance!).
        let canon_running = fs::canonicalize(&evidence.running_bundle_path).map_err(|e| {
            UpdateError::with_source(
                ErrorStage::Verify,
                UpdateErrorCode::NotFound,
                format!(
                    "canonicalize running bundle {}",
                    evidence.running_bundle_path.display()
                ),
                e,
            )
        })?;
        let canon_target = fs::canonicalize(&intent.target_path).map_err(|e| {
            UpdateError::with_source(
                ErrorStage::Verify,
                UpdateErrorCode::NotFound,
                format!("canonicalize target bundle {}", intent.target_path.display()),
                e,
            )
        })?;
        if canon_running != canon_target {
            return Err(UpdateError::new(
                ErrorStage::Verify,
                UpdateErrorCode::TargetIdentityChanged,
                format!(
                    "running bundle {} != installed target {}",
                    canon_running.display(),
                    canon_target.display()
                ),
            ));
        }

        // 4. Verify target ReleaseId from ReleaseStore, build number, Apple signature, and full tree seal!
        let verified = store.open_verified(intent.release_id, trust, adapter)?;
        if evidence.running_build != verified.build()
            || intent
                .expected_build
                .is_some_and(|exp| evidence.running_build != exp)
        {
            return Err(UpdateError::new(
                ErrorStage::Verify,
                UpdateErrorCode::TargetIdentityChanged,
                format!(
                    "running Shell build {} != target verified build {}",
                    evidence.running_build,
                    verified.build()
                ),
            ));
        }
        let report = adapter.verify_staged_bundle(&canon_running, verified.payload(), trust)?;
        if report.tree_seal.tree_sha256 != intent.new_tree_sha256 {
            return Err(UpdateError::new(
                ErrorStage::Verify,
                UpdateErrorCode::BundleTreeMismatch,
                format!(
                    "running bundle tree {} != expected installed tree {}",
                    report.tree_seal.tree_sha256, intent.new_tree_sha256
                ),
            ));
        }

        // 5. Validate artifact paths BEFORE committing receipt & attempting cleanup!
        if !intent.validate_controlled_artifact_paths() {
            return Err(UpdateError::new(
                ErrorStage::Recover,
                UpdateErrorCode::PathEscape,
                format!(
                    "refusing BootReady cleanup for uncontrolled artifact path in tx {}",
                    intent.tx_id
                ),
            ));
        }

        // 6. Persist durable BootReceiptRow (and linked restart receipt when bound, P0-02) +
        //    mark Completed with cleanup_pending=true FIRST!
        let now = chrono::Utc::now().timestamp();
        let receipt = BootReceiptRow {
            tx_id: intent.tx_id.clone(),
            nonce: intent.nonce.clone(),
            release_id: Some(intent.release_id),
            bundle_path: canon_running.to_string_lossy().into_owned(),
            build: evidence.running_build,
            tree_sha256: report.tree_seal.tree_sha256.clone(),
            shell_pid: evidence.running_shell_pid,
            shell_pid_start_identity: evidence.running_shell_pid_start_identity.clone(),
            verified_at: now,
            details_json: serde_json::to_string(&serde_json::json!({
                "version": evidence.running_version,
                "mode": intent.mode,
                "bundle_id": report.bundle_id,
                "team_id": report.team_id,
                "notarization_status": report.notarization_status,
                "superseded_install_count": intent.superseded_installs.len(),
                "linked_restart_tx_id": intent.linked_restart.as_ref().map(|l| &l.restart_tx_id),
                "confirmed_by_relaunch_tx_id": evidence.relaunch_tx_id,
            }))
            .unwrap_or_else(|_| "{}".into()),
        };
        journal.save_boot_receipt(&receipt)?;

        if let Some(ref linked) = intent.linked_restart {
            if linked.restart_tx_id != intent.tx_id {
                let linked_receipt = BootReceiptRow {
                    tx_id: linked.restart_tx_id.clone(),
                    nonce: linked.restart_nonce.clone(),
                    release_id: Some(intent.release_id),
                    bundle_path: canon_running.to_string_lossy().into_owned(),
                    build: evidence.running_build,
                    tree_sha256: report.tree_seal.tree_sha256.clone(),
                    shell_pid: evidence.running_shell_pid,
                    shell_pid_start_identity: evidence.running_shell_pid_start_identity.clone(),
                    verified_at: now,
                    details_json: serde_json::to_string(&serde_json::json!({
                        "version": evidence.running_version,
                        "mode": intent.mode,
                        "linked_install_tx_id": intent.tx_id,
                        "silent": linked.silent,
                        "bundle_id": report.bundle_id,
                        "team_id": report.team_id,
                        "notarization_status": report.notarization_status,
                    }))
                    .unwrap_or_else(|_| "{}".into()),
                };
                journal.save_boot_receipt(&linked_receipt)?;
            }
        }

        intent.state = InstallIntentState::Completed;
        intent.cleanup_pending = true;
        intent.cleanup_error = None;
        intent.updated_at_epoch = now;
        if let Some(shell_spec) = verified.payload().component( crate::contract::ComponentId::Shell ) {
            let _ = journal.upsert_component_instance(&crate::journal::ComponentInstanceRow {
                role: crate::contract::ComponentId::Shell,
                release_id: Some(verified.id()),
                bootstrap_id: None,
                component_hash: shell_spec.sha256.clone(),
                build_id: shell_spec.build_id.clone(),
                pid: evidence.running_shell_pid,
                pid_start_identity: evidence.running_shell_pid_start_identity.clone(),
                exec_generation: 0,
                protocol_json: serde_json::to_string(&shell_spec.protocols)
                    .unwrap_or_else(|_| "{}".into()),
                writer_epoch: 0,
                health: "healthy".into(),
                tx_id: Some(intent.tx_id.clone()),
                updated_at: now,
            });
        }
        if let Some(hook_spec) = verified.payload().component(crate::contract::ComponentId::Hook) {
            let _ = journal.upsert_component_instance(&crate::journal::ComponentInstanceRow {
                role: crate::contract::ComponentId::Hook,
                release_id: Some(verified.id()),
                bootstrap_id: None,
                component_hash: hook_spec.sha256.clone(),
                build_id: hook_spec.build_id.clone(),
                pid: 0,
                pid_start_identity: String::new(),
                exec_generation: 0,
                protocol_json: serde_json::to_string(&hook_spec.protocols)
                    .unwrap_or_else(|_| "{}".into()),
                writer_epoch: 0,
                health: "disk_entry_verified".into(),
                tx_id: Some(intent.tx_id.clone()),
                updated_at: now,
            });
        }
        {
            let mut dep_mut = journal.load_deployment()?;
            dep_mut.pending_install_json = Some(serde_json::to_string(&intent).map_err(|e| {
                UpdateError::with_source(
                    ErrorStage::Journal,
                    UpdateErrorCode::Internal,
                    "serialize completed DurableInstallIntent",
                    e,
                )
            })?);
            if dep_mut.pending_shell_release_id == Some(intent.release_id) {
                dep_mut.pending_shell_release_id = None;
            }
            dep_mut.status_meta.bundle_sync_pending = false;
            dep_mut.status_meta.bundle_sync_error = None;
            let ver_hex = verified.id().to_hex();
            if let Some(ref mut rt) = dep_mut.current_runtime_set {
                rt.shell_release = Some(ver_hex.clone());
                rt.hook_release = Some(ver_hex);
                rt.verified_healthy_at = Some(now);
                dep_mut.last_known_good_set = Some(rt.clone());
            }
            dep_mut.installed_bundle_identity = Some(InstalledBundleIdentity {
                path: canon_running.to_string_lossy().into_owned(),
                bundle_id: report.bundle_id,
                version: verified.version().to_string(),
                build: verified.build(),
                tree_sha256: report.tree_seal.tree_sha256,
                release_id: Some(verified.id()),
                bootstrap_id: None,
                verified_at: now,
            });
            journal.save_deployment(&dep_mut)?;
        }
        mark_install_attempt_boot_confirmed(journal, &intent.tx_id, true);
        if let Some(ref linked) = intent.linked_restart {
            mark_install_attempt_boot_confirmed(journal, &linked.restart_tx_id, true);
        }

        if fault == Some(InstallFaultPoint::AfterJournalCommitBeforeBackupCleanup) {
            return Ok(BootReadyOutcome::Confirmed {
                receipt,
                cleanup_pending: true,
            });
        }

        // 7. Idempotently clean ONLY this tx's controlled, unreferenced backup & staging!
        let cleaned = try_cleanup_controlled_install_artifacts(journal, &intent, fault)?;
        if cleaned {
            mark_install_attempt_boot_confirmed(journal, &intent.tx_id, false);
            if let Some(ref linked) = intent.linked_restart {
                mark_install_attempt_boot_confirmed(journal, &linked.restart_tx_id, false);
            }
            clear_pending_install_intent(journal)?;
            Ok(BootReadyOutcome::Confirmed {
                receipt,
                cleanup_pending: false,
            })
        } else {
            Ok(BootReadyOutcome::Confirmed {
                receipt,
                cleanup_pending: true,
            })
        }
    })
}

fn validate_boot_ready_tx_and_nonce(
    intent: &DurableInstallIntent,
    evidence: &BootVerificationEvidence,
) -> UpdateResult<()> {
    match intent.mode {
        InstallMode::InstallAfterShellExit => {
            if evidence.relaunch_tx_id.as_deref() != Some(intent.tx_id.as_str())
                || evidence.relaunch_nonce.as_deref() != Some(intent.nonce.as_str())
            {
                return Err(UpdateError::new(
                    ErrorStage::Restart,
                    UpdateErrorCode::InvalidSignature,
                    format!(
                        "BootReady tx/nonce mismatch for restart tx {} (got tx={:?}, nonce_present={})",
                        intent.tx_id,
                        evidence.relaunch_tx_id,
                        evidence.relaunch_nonce.is_some()
                    ),
                ));
            }
            Ok(())
        }
        InstallMode::SyncWhileShellAlive => {
            if evidence.relaunch_tx_id.is_none() && evidence.relaunch_nonce.is_none() {
                // Natural launch from Dock/Finder after hot disk sync.
                return Ok(());
            }
            let (Some(ref rtx), Some(ref rnonce)) =
                (&evidence.relaunch_tx_id, &evidence.relaunch_nonce)
            else {
                return Err(UpdateError::new(
                    ErrorStage::Restart,
                    UpdateErrorCode::InvalidSignature,
                    format!(
                        "BootReady partial relaunch credentials rejected for pending install tx '{}' (tx_present={}, nonce_present={})",
                        intent.tx_id,
                        evidence.relaunch_tx_id.is_some(),
                        evidence.relaunch_nonce.is_some()
                    ),
                ));
            };
            if rtx == &intent.tx_id && rnonce == &intent.nonce {
                return Ok(());
            }
            if let Some(ref linked) = intent.linked_restart {
                if rtx == &linked.restart_tx_id && rnonce == &linked.restart_nonce {
                    return Ok(());
                }
            }
            Err(UpdateError::new(
                ErrorStage::Restart,
                UpdateErrorCode::InvalidSignature,
                format!(
                    "BootReady relaunch tx '{rtx}' or nonce does not match pending install tx '{}' or its linked restart tx {:?}",
                    intent.tx_id,
                    intent.linked_restart.as_ref().map(|l| &l.restart_tx_id)
                ),
            ))
        }
    }
}

/// Durably associate an explicit or silent Shell restart transaction `(restart_tx_id, restart_nonce)`
/// with an already hot-synced (`SyncWhileShellAlive`, `InstalledAwaitingBootReady`) disk bundle
/// BEFORE skipping the external `_install-tx` helper (P0-02).
#[allow(clippy::too_many_arguments)]
pub fn bind_restart_tx_to_synced_install_intent(
    journal: &UpdateJournal,
    store: &ReleaseStore,
    trust: &TrustRoot,
    adapter: &dyn BundleAdapter,
    target_app: &Path,
    expected_release: Option<&VerifiedRelease>,
    restart_tx_id: &str,
    restart_nonce: &str,
    silent: bool,
) -> UpdateResult<Option<String>> {
    with_install_entrypoint_lock(journal, || {
        let dep = journal.load_deployment()?;
        let Some(ref raw) = dep.pending_install_json else {
            if let Some(rel) = expected_release {
                // Pending Shell release exists without an active `pending_install_json`: refuse to
                // skip the external installer unless a verified boot receipt ALREADY exists for
                // this exact release & target bundle!
                let cur_tree = compute_bundle_tree_seal(target_app)?.tree_sha256;
                if cur_tree != rel.payload().bundle.tree_sha256 {
                    return Err(UpdateError::new(
                        ErrorStage::Restart,
                        UpdateErrorCode::BundleTreeMismatch,
                        "target bundle tree does not match expected pending release",
                    ));
                }
                adapter.verify_staged_bundle(target_app, rel.payload(), trust)?;
                return Err(UpdateError::new(
                    ErrorStage::Restart,
                    UpdateErrorCode::RecoveryRequired,
                    format!(
                        "pending_shell_release_id {} has no pending_install_json to bind restart tx {restart_tx_id}",
                        rel.id().to_hex()
                    ),
                ));
            }
            return Ok(None);
        };

        let mut intent: DurableInstallIntent = serde_json::from_str(raw).map_err(|e| {
            UpdateError::with_source(
                ErrorStage::Restart,
                UpdateErrorCode::JournalCorrupted,
                "corrupted pending_install_json before Shell restart",
                e,
            )
        })?;
        if intent.state != InstallIntentState::InstalledAwaitingBootReady {
            return Err(UpdateError::new(
                ErrorStage::Restart,
                UpdateErrorCode::RecoveryRequired,
                format!(
                    "cannot bind Shell restart tx {restart_tx_id} to pending install tx {} in state {:?}",
                    intent.tx_id, intent.state
                ),
            ));
        }
        if intent.mode != InstallMode::SyncWhileShellAlive {
            return Err(UpdateError::new(
                ErrorStage::Restart,
                UpdateErrorCode::RecoveryRequired,
                format!(
                    "cannot skip external installer for pending install tx {} in mode {:?}",
                    intent.tx_id, intent.mode
                ),
            ));
        }
        let canon_intent_target =
            fs::canonicalize(&intent.target_path).unwrap_or_else(|_| intent.target_path.clone());
        let canon_target =
            fs::canonicalize(target_app).unwrap_or_else(|_| target_app.to_path_buf());
        if canon_intent_target != canon_target {
            return Err(UpdateError::new(
                ErrorStage::Restart,
                UpdateErrorCode::TargetIdentityChanged,
                format!(
                    "pending install target {} != restart target {}",
                    canon_intent_target.display(),
                    canon_target.display()
                ),
            ));
        }
        if let Some(rel) = expected_release {
            if intent.release_id != rel.id()
                || intent.new_tree_sha256 != rel.payload().bundle.tree_sha256
            {
                return Err(UpdateError::new(
                    ErrorStage::Restart,
                    UpdateErrorCode::TargetIdentityChanged,
                    format!(
                        "pending install release {} != expected pending_shell_release_id {}",
                        intent.release_id.to_hex(),
                        rel.id().to_hex()
                    ),
                ));
            }
        }
        if !intent.validate_controlled_artifact_paths() {
            return Err(UpdateError::new(
                ErrorStage::Restart,
                UpdateErrorCode::PathEscape,
                format!(
                    "pending install tx {} has uncontrolled artifact paths",
                    intent.tx_id
                ),
            ));
        }
        if intent.old_tree_sha256.is_some() && !intent.backup_path.is_dir() {
            return Err(UpdateError::new(
                ErrorStage::Restart,
                UpdateErrorCode::RecoveryRequired,
                format!(
                    "pending install tx {} baseline backup {} is missing before restart",
                    intent.tx_id,
                    intent.backup_path.display()
                ),
            ));
        }

        let owned_verified;
        let verified = match expected_release {
            Some(rel) => rel,
            None => {
                owned_verified = store.open_verified(intent.release_id, trust, adapter)?;
                &owned_verified
            }
        };
        let report = adapter.verify_staged_bundle(target_app, verified.payload(), trust)?;
        if report.tree_seal.tree_sha256 != intent.new_tree_sha256 {
            return Err(UpdateError::new(
                ErrorStage::Restart,
                UpdateErrorCode::BundleTreeMismatch,
                "target bundle tree mismatch during pre-restart verification",
            ));
        }

        let now = chrono::Utc::now().timestamp();
        intent.linked_restart = Some(LinkedRestartAuthorization {
            restart_tx_id: restart_tx_id.to_string(),
            restart_nonce: restart_nonce.to_string(),
            silent,
            linked_at_epoch: now,
        });
        intent.silent_relaunch = silent;
        intent.updated_at_epoch = now;
        save_pending_install_intent(journal, &intent)?;
        Ok(Some(intent.tx_id))
    })
}

pub fn revoke_linked_restart_tx_from_install_intent(
    journal: &UpdateJournal,
    restart_tx_id: &str,
) -> UpdateResult<()> {
    with_install_entrypoint_lock(journal, || {
        let dep = journal.load_deployment()?;
        let Some(ref raw) = dep.pending_install_json else {
            return Ok(());
        };
        let Ok(mut intent) = serde_json::from_str::<DurableInstallIntent>(raw) else {
            return Ok(());
        };
        if intent.state == InstallIntentState::InstalledAwaitingBootReady
            && intent
                .linked_restart
                .as_ref()
                .is_some_and(|l| l.restart_tx_id == restart_tx_id)
        {
            intent.linked_restart = None;
            intent.updated_at_epoch = chrono::Utc::now().timestamp();
            save_pending_install_intent(journal, &intent)?;
        }
        Ok(())
    })
}

pub fn record_relaunch_boot_verification_failure(
    journal: &UpdateJournal,
    relaunch_tx_id: Option<&str>,
    err: &UpdateError,
) {
    let Some(rtx) = relaunch_tx_id else {
        return;
    };
    if let Ok(Some(mut att)) = journal.load_attempt(rtx) {
        if att.operation == snaildock_domain::UpdateOperation::RestartShell
            && !matches!(att.status, AttemptStatus::Completed | AttemptStatus::Cancelled)
        {
            att.phase = if err.code == UpdateErrorCode::RecoveryRequired {
                UpdatePhase::RecoveryRequired
            } else {
                UpdatePhase::AwaitingShellRestart
            };
            att.status = AttemptStatus::RetryableFailed;
            att.error_code = Some(err.code.as_str().to_string());
            att.error_context = Some(err.message.clone());
            att.cleanup_pending = false;
            att.updated_at = chrono::Utc::now().timestamp();
            let _ = journal.save_attempt(&att);
        }
    }
}

/// Check whether a verified `BootReceiptRow` matching this exact install transaction was durably
/// persisted by the newly started Shell (R03: missing pending or another instance responding is
/// NEVER sufficient!).
pub fn has_verified_boot_receipt(
    journal: &UpdateJournal,
    tx_id: &str,
    expected_nonce: &str,
    expected_release_id: ReleaseId,
    expected_tree_sha256: &str,
    expected_target_path: &Path,
) -> UpdateResult<bool> {
    let Some(receipt) = journal.load_boot_receipt(tx_id)? else {
        return Ok(false);
    };
    let canon_expected =
        fs::canonicalize(expected_target_path).unwrap_or_else(|_| expected_target_path.to_path_buf());
    let canon_receipt =
        fs::canonicalize(&receipt.bundle_path).unwrap_or_else(|_| PathBuf::from(&receipt.bundle_path));
    Ok(receipt.tx_id == tx_id
        && receipt.nonce == expected_nonce
        && receipt.release_id == Some(expected_release_id)
        && receipt.tree_sha256 == expected_tree_sha256
        && canon_receipt == canon_expected
        && receipt.shell_pid > 0
        && !receipt.shell_pid_start_identity.is_empty())
}

pub fn save_pending_install_intent(
    journal: &UpdateJournal,
    intent: &DurableInstallIntent,
) -> UpdateResult<()> {
    let mut dep = journal.load_deployment()?;
    dep.pending_install_json = Some(serde_json::to_string(intent).map_err(|e| {
        UpdateError::with_source(
            ErrorStage::Journal,
            UpdateErrorCode::Internal,
            "serialize DurableInstallIntent",
            e,
        )
    })?);
    journal.save_deployment(&dep)
}

pub fn clear_pending_install_intent(journal: &UpdateJournal) -> UpdateResult<()> {
    let mut dep = journal.load_deployment()?;
    dep.pending_install_json = None;
    journal.save_deployment(&dep)
}

fn sanitize_tx_for_filename(tx_id: &str) -> String {
    let s: String = tx_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .take(64)
        .collect();
    if s.is_empty() {
        "tx".into()
    } else {
        s
    }
}

enum PreInstallResolution {
    AlreadyInstalled(InstallOutcome),
    Proceed {
        prev_unconfirmed: Option<DurableInstallIntent>,
    },
}

fn with_install_entrypoint_lock<T, F: FnOnce() -> UpdateResult<T>>(
    journal: &UpdateJournal,
    f: F,
) -> UpdateResult<T> {
    use std::os::unix::io::AsRawFd;

    let lock_path = journal.db_path().with_file_name("install-entrypoint.lock");
    if let Some(parent) = lock_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let lf = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|e| {
            UpdateError::with_source(
                ErrorStage::Install,
                UpdateErrorCode::PermissionDenied,
                format!("open install entrypoint lock {}", lock_path.display()),
                e,
            )
        })?;
    let dl = Instant::now() + Duration::from_secs(15);
    loop {
        match snaildock_sys::try_flock_exclusive(&lf) {
            Ok(true) => break,
            Ok(false) => {
                if Instant::now() >= dl {
                    return Err(UpdateError::new(
                        ErrorStage::Install,
                        UpdateErrorCode::LockContended,
                        format!(
                            "timed out waiting for install entrypoint lock {}",
                            lock_path.display()
                        ),
                    ));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                return Err(UpdateError::with_source(
                    ErrorStage::Install,
                    UpdateErrorCode::PermissionDenied,
                    format!("flock install entrypoint lock {}", lock_path.display()),
                    e,
                ));
            }
        }
    }
    let res = f();
    unsafe {
        let _ = libc::flock(lf.as_raw_fd(), libc::LOCK_UN);
    }
    res
}

fn has_live_external_lease_for_dir(
    journal: &UpdateJournal,
    dir_path: &Path,
    tx_id: &str,
) -> UpdateResult<bool> {
    let my_pid = std::process::id();
    let dir_str = dir_path.to_string_lossy();
    let now = chrono::Utc::now().timestamp();
    for lease in journal.list_leases()? {
        if lease.owner_pid == my_pid {
            continue;
        }
        let refs = lease.target_id == dir_str.as_ref()
            || (lease.tx_id.as_deref() == Some(tx_id) && lease.kind == "bundle_install");
        if refs && is_lease_live_at(&lease, now) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn remove_controlled_unreferenced_dir(
    journal: &UpdateJournal,
    target_path: &Path,
    artifact_path: &Path,
    tx_id: &str,
    kind: &str,
    protected_backup: Option<&Path>,
) -> UpdateResult<()> {
    if !artifact_path.exists() {
        return Ok(());
    }
    if let Some(prot) = protected_backup {
        if artifact_path == prot {
            return Ok(());
        }
    }
    if !is_controlled_install_artifact_path(target_path, artifact_path, tx_id, kind) {
        return Err(UpdateError::new(
            ErrorStage::Install,
            UpdateErrorCode::PathEscape,
            format!(
                "refusing to remove uncontrolled install artifact {} (tx={tx_id}, kind={kind})",
                artifact_path.display()
            ),
        ));
    }
    if has_live_external_lease_for_dir(journal, artifact_path, tx_id)? {
        return Err(UpdateError::new(
            ErrorStage::Install,
            UpdateErrorCode::LockContended,
            format!(
                "install artifact {} is still referenced by a live external lease",
                artifact_path.display()
            ),
        ));
    }
    fs::remove_dir_all(artifact_path).map_err(|e| {
        UpdateError::with_source(
            ErrorStage::Install,
            UpdateErrorCode::DiskInstallFailed,
            format!("remove controlled artifact {}", artifact_path.display()),
            e,
        )
    })
}

fn reconcile_existing_intent_before_install(
    req: &InstallRequest,
    release: &VerifiedRelease,
    trust: &TrustRoot,
    adapter: &dyn BundleAdapter,
    journal: &UpdateJournal,
    target: &Path,
) -> UpdateResult<PreInstallResolution> {
    let dep = journal.load_deployment()?;
    let Some(ref raw) = dep.pending_install_json else {
        return Ok(PreInstallResolution::Proceed {
            prev_unconfirmed: None,
        });
    };
    let mut existing: DurableInstallIntent = serde_json::from_str(raw).map_err(|e| {
        UpdateError::with_source(
            ErrorStage::Recover,
            UpdateErrorCode::JournalCorrupted,
            "corrupted pending_install_json before install",
            e,
        )
    })?;

    let canon_existing_target =
        fs::canonicalize(&existing.target_path).unwrap_or_else(|_| existing.target_path.clone());
    let canon_req_target = fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf());
    if canon_existing_target != canon_req_target {
        return Err(UpdateError::new(
            ErrorStage::Install,
            UpdateErrorCode::RecoveryRequired,
            format!(
                "pending install targets {} while new request targets {}",
                existing.target_path.display(),
                target.display()
            ),
        ));
    }

    match existing.state {
        InstallIntentState::Completed => {
            if existing.cleanup_pending {
                let cleaned = try_cleanup_controlled_install_artifacts(journal, &existing, None)?;
                if !cleaned {
                    return Err(UpdateError::new(
                        ErrorStage::Install,
                        UpdateErrorCode::LockContended,
                        format!(
                            "previous completed install tx {} backup cleanup still blocked by live lease",
                            existing.tx_id
                        ),
                    ));
                }
            }
            mark_install_attempt_boot_confirmed(journal, &existing.tx_id, false);
            clear_pending_install_intent(journal)?;
            return Ok(PreInstallResolution::Proceed {
                prev_unconfirmed: None,
            });
        }
        InstallIntentState::RolledBack => {
            clear_pending_install_intent(journal)?;
            return Ok(PreInstallResolution::Proceed {
                prev_unconfirmed: None,
            });
        }
        InstallIntentState::Staged
        | InstallIntentState::Swapping
        | InstallIntentState::MovedOldToBackup => {
            let t_tree = existing
                .target_path
                .is_dir()
                .then(|| compute_bundle_tree_seal(&existing.target_path).ok())
                .flatten()
                .map(|s| s.tree_sha256);
            let b_tree = existing
                .backup_path
                .is_dir()
                .then(|| compute_bundle_tree_seal(&existing.backup_path).ok())
                .flatten()
                .map(|s| s.tree_sha256);
            let s_tree = existing
                .staged_install_path
                .is_dir()
                .then(|| compute_bundle_tree_seal(&existing.staged_install_path).ok())
                .flatten()
                .map(|s| s.tree_sha256);

            if t_tree.as_deref() == Some(existing.new_tree_sha256.as_str())
                && adapter
                    .inspect_installed_bundle(&existing.target_path, trust)
                    .is_ok()
            {
                let owns_backup = existing.effective_backup_owner_tx_id() == existing.tx_id;
                if owns_backup
                    && s_tree.as_deref() == existing.old_tree_sha256.as_deref()
                    && existing.old_tree_sha256.is_some()
                    && !existing.backup_path.exists()
                {
                    let _ = fs::rename(&existing.staged_install_path, &existing.backup_path);
                } else if existing.staged_install_path.exists()
                    && existing.staged_install_path != existing.backup_path
                {
                    let _ = remove_controlled_unreferenced_dir(
                        journal,
                        &existing.target_path,
                        &existing.staged_install_path,
                        &existing.tx_id,
                        "install",
                        Some(&existing.backup_path),
                    );
                }
                if let Some(ref sup_path) = existing.superseded_temp_path {
                    let _ = remove_controlled_unreferenced_dir(
                        journal,
                        &existing.target_path,
                        sup_path,
                        &existing.tx_id,
                        "superseded",
                        Some(&existing.backup_path),
                    );
                }
                existing.state = InstallIntentState::InstalledAwaitingBootReady;
                existing.updated_at_epoch = chrono::Utc::now().timestamp();
                save_pending_install_intent(journal, &existing)?;
            } else if !existing.target_path.exists()
                && existing.backup_path.is_dir()
                && existing.is_authorized_backup_owner()
                && is_controlled_install_artifact_path(
                    &existing.target_path,
                    &existing.backup_path,
                    existing.effective_backup_owner_tx_id(),
                    "backup",
                )
                && (existing.old_tree_sha256.is_none()
                    || b_tree.as_deref() == existing.old_tree_sha256.as_deref())
            {
                adapter.inspect_installed_bundle(&existing.backup_path, trust)?;
                fs::rename(&existing.backup_path, &existing.target_path).map_err(|e| {
                    UpdateError::with_source(
                        ErrorStage::Recover,
                        UpdateErrorCode::RecoveryRequired,
                        "failed restoring baseline backup before install",
                        e,
                    )
                })?;
                let _ = remove_controlled_unreferenced_dir(
                    journal,
                    &existing.target_path,
                    &existing.staged_install_path,
                    &existing.tx_id,
                    "install",
                    None,
                );
                if let Some(ref sup_path) = existing.superseded_temp_path {
                    let _ = remove_controlled_unreferenced_dir(
                        journal,
                        &existing.target_path,
                        sup_path,
                        &existing.tx_id,
                        "superseded",
                        None,
                    );
                }
                clear_pending_install_intent(journal)?;
                return Ok(PreInstallResolution::Proceed {
                    prev_unconfirmed: None,
                });
            } else if existing
                .replaced_unconfirmed
                .as_ref()
                .is_some_and(|rep| t_tree.as_deref() == Some(rep.tree_sha256.as_str()))
                && existing
                    .old_tree_sha256
                    .as_deref()
                    .is_none_or(|exp| b_tree.as_deref() == Some(exp))
            {
                let _ = remove_controlled_unreferenced_dir(
                    journal,
                    &existing.target_path,
                    &existing.staged_install_path,
                    &existing.tx_id,
                    "install",
                    Some(&existing.backup_path),
                );
                if let Some(ref sup_path) = existing.superseded_temp_path {
                    let _ = remove_controlled_unreferenced_dir(
                        journal,
                        &existing.target_path,
                        sup_path,
                        &existing.tx_id,
                        "superseded",
                        Some(&existing.backup_path),
                    );
                }
                let restored = existing
                    .restore_replaced_unconfirmed_intent(chrono::Utc::now().timestamp())
                    .ok_or_else(|| {
                        UpdateError::new(
                            ErrorStage::Recover,
                            UpdateErrorCode::RecoveryRequired,
                            "missing replaced_unconfirmed snapshot during recovery",
                        )
                    })?;
                save_pending_install_intent(journal, &restored)?;
                existing = restored;
            } else if existing.old_tree_sha256.is_some()
                && t_tree.as_deref() == existing.old_tree_sha256.as_deref()
            {
                let _ = remove_controlled_unreferenced_dir(
                    journal,
                    &existing.target_path,
                    &existing.staged_install_path,
                    &existing.tx_id,
                    "install",
                    None,
                );
                if existing.effective_backup_owner_tx_id() == existing.tx_id {
                    let _ = remove_controlled_unreferenced_dir(
                        journal,
                        &existing.target_path,
                        &existing.backup_path,
                        &existing.tx_id,
                        "backup",
                        None,
                    );
                }
                clear_pending_install_intent(journal)?;
                return Ok(PreInstallResolution::Proceed {
                    prev_unconfirmed: None,
                });
            } else {
                return Err(UpdateError::new(
                    ErrorStage::Recover,
                    UpdateErrorCode::RecoveryRequired,
                    format!(
                        "ambiguous interrupted install tx {} prevents new install until recovered",
                        existing.tx_id
                    ),
                ));
            }
        }
        InstallIntentState::InstalledAwaitingBootReady => {}
    }

    // `existing` is now guaranteed to be in `InstalledAwaitingBootReady`.
    if existing.tx_id == req.tx_id {
        if existing.release_id != req.verified_release_id {
            return Err(UpdateError::new(
                ErrorStage::Install,
                UpdateErrorCode::InvalidEnvelope,
                format!(
                    "same-tx install re-entry release mismatch for tx {}",
                    req.tx_id
                ),
            ));
        }
        adapter.verify_staged_bundle(target, release.payload(), trust)?;
        return Ok(PreInstallResolution::AlreadyInstalled(InstallOutcome {
            tx_id: req.tx_id.clone(),
            target_path: target.to_path_buf(),
            backup_path: existing
                .backup_path
                .is_dir()
                .then(|| existing.backup_path.clone()),
            installed_version: release.version().to_string(),
            installed_build: release.build(),
            installed_tree_sha256: existing.new_tree_sha256,
            used_apfs_swap: existing.used_apfs_swap,
        }));
    }

    // Different tx arriving while `existing` is still unconfirmed on disk (P0-01):
    let cur_seal = compute_bundle_tree_seal(target)?;
    if cur_seal.tree_sha256 != existing.new_tree_sha256 {
        return Err(UpdateError::new(
            ErrorStage::Install,
            UpdateErrorCode::TargetIdentityChanged,
            format!(
                "unconfirmed target {} changed externally (expected {}, actual {})",
                target.display(),
                existing.new_tree_sha256,
                cur_seal.tree_sha256
            ),
        ));
    }
    if let Some(ref exp_old) = req.expected_target_tree_sha256 {
        if *exp_old != cur_seal.tree_sha256 {
            if cur_seal.tree_sha256 == release.payload().bundle.tree_sha256
                && existing.release_id == release.id()
            {
                adapter.verify_staged_bundle(target, release.payload(), trust)?;
                return Ok(PreInstallResolution::AlreadyInstalled(InstallOutcome {
                    tx_id: req.tx_id.clone(),
                    target_path: target.to_path_buf(),
                    backup_path: existing
                        .backup_path
                        .is_dir()
                        .then(|| existing.backup_path.clone()),
                    installed_version: release.version().to_string(),
                    installed_build: release.build(),
                    installed_tree_sha256: cur_seal.tree_sha256,
                    used_apfs_swap: existing.used_apfs_swap,
                }));
            }
            return Err(UpdateError::new(
                ErrorStage::Install,
                UpdateErrorCode::TargetIdentityChanged,
                format!(
                    "target bundle {} tree {} does not match expected {}",
                    target.display(),
                    cur_seal.tree_sha256,
                    exp_old
                ),
            ));
        }
    }

    // Verify original confirmed healthy baseline backup A is controlled and intact BEFORE superseding B!
    if !existing.is_authorized_backup_owner()
        || !is_controlled_install_artifact_path(
            target,
            &existing.backup_path,
            existing.effective_backup_owner_tx_id(),
            "backup",
        )
    {
        return Err(UpdateError::new(
            ErrorStage::Recover,
            UpdateErrorCode::PathEscape,
            format!(
                "existing pending install tx {} references uncontrolled backup path {}",
                existing.tx_id,
                existing.backup_path.display()
            ),
        ));
    }
    if let Some(ref baseline_tree) = existing.old_tree_sha256 {
        if !existing.backup_path.is_dir() {
            return Err(UpdateError::new(
                ErrorStage::Recover,
                UpdateErrorCode::RecoveryRequired,
                format!(
                    "confirmed baseline backup {} is missing before consecutive install",
                    existing.backup_path.display()
                ),
            ));
        }
        let b_check = adapter.inspect_installed_bundle(&existing.backup_path, trust)?;
        if b_check.tree_seal.tree_sha256 != *baseline_tree {
            return Err(UpdateError::new(
                ErrorStage::Recover,
                UpdateErrorCode::RecoveryRequired,
                "confirmed baseline backup tree hash mismatch before consecutive install",
            ));
        }
    }

    if existing.release_id == release.id()
        && existing.new_tree_sha256 == release.payload().bundle.tree_sha256
    {
        adapter.verify_staged_bundle(target, release.payload(), trust)?;
        return Ok(PreInstallResolution::AlreadyInstalled(InstallOutcome {
            tx_id: req.tx_id.clone(),
            target_path: target.to_path_buf(),
            backup_path: existing
                .backup_path
                .is_dir()
                .then(|| existing.backup_path.clone()),
            installed_version: release.version().to_string(),
            installed_build: release.build(),
            installed_tree_sha256: existing.new_tree_sha256,
            used_apfs_swap: existing.used_apfs_swap,
        }));
    }

    Ok(PreInstallResolution::Proceed {
        prev_unconfirmed: Some(existing),
    })
}

fn mark_superseded_install_attempt(journal: &UpdateJournal, old_tx_id: &str, new_tx_id: &str) {
    if let Ok(Some(mut att)) = journal.load_attempt(old_tx_id) {
        if att.phase == UpdatePhase::AwaitingShellRestart || att.status == AttemptStatus::Committed {
            if att.phase == UpdatePhase::AwaitingShellRestart {
                att.phase = UpdatePhase::RuntimeCommitted;
            }
            att.status = AttemptStatus::Completed;
            att.cleanup_pending = false;
            att.updated_at = chrono::Utc::now().timestamp();
            att.error_context = Some(format!("shell_install_superseded_by:{new_tx_id}"));
            let _ = journal.save_attempt(&att);
        }
    }
}

fn mark_install_attempt_boot_confirmed(
    journal: &UpdateJournal,
    tx_id: &str,
    cleanup_pending: bool,
) {
    if let Ok(Some(mut att)) = journal.load_attempt(tx_id) {
        att.phase = UpdatePhase::FullyApplied;
        att.status = if cleanup_pending {
            AttemptStatus::Committed
        } else {
            AttemptStatus::Completed
        };
        att.error_code = None;
        att.error_context = None;
        att.cleanup_pending = cleanup_pending;
        att.updated_at = chrono::Utc::now().timestamp();
        let _ = journal.save_attempt(&att);
    }
}

fn dir_size_bytes_readonly(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.is_file() || meta.file_type().is_symlink() {
        return meta.len();
    }
    let mut total = 0u64;
    if let Ok(rd) = fs::read_dir(path) {
        for ent in rd.flatten() {
            total = total.saturating_add(dir_size_bytes_readonly(&ent.path()));
        }
    }
    total
}

/// Read-only inspection of controlled install sibling directories (`.{app_name}.backup-*`,
/// `.{app_name}.install-*`, `.{app_name}.superseded-*`) next to `target_path` (P0-01).
/// Never mutates or deletes any directory; surfaces orphan historical backups for `doctor`.
pub fn inspect_target_install_artifacts(
    target_path: &Path,
    journal: &UpdateJournal,
) -> UpdateResult<TargetInstallArtifactDiagnostics> {
    let target_str = target_path.to_string_lossy().into_owned();
    let Some(parent) = target_path.parent() else {
        return Ok(TargetInstallArtifactDiagnostics {
            target_path: target_str,
            tracked_count: 0,
            tracked_bytes: 0,
            tracked_artifacts: Vec::new(),
            orphan_count: 0,
            orphan_bytes: 0,
            orphan_artifacts: Vec::new(),
        });
    };
    let Some(app_name) = target_path.file_name().and_then(|s| s.to_str()) else {
        return Ok(TargetInstallArtifactDiagnostics {
            target_path: target_str,
            tracked_count: 0,
            tracked_bytes: 0,
            tracked_artifacts: Vec::new(),
            orphan_count: 0,
            orphan_bytes: 0,
            orphan_artifacts: Vec::new(),
        });
    };

    let dep = journal.load_deployment()?;
    let active_intent = dep
        .pending_install_json
        .as_deref()
        .and_then(|raw| serde_json::from_str::<DurableInstallIntent>(raw).ok());
    let leases = journal.list_leases()?;
    let now = chrono::Utc::now().timestamp();

    let backup_prefix = format!(".{app_name}.backup-");
    let install_prefix = format!(".{app_name}.install-");
    let superseded_prefix = format!(".{app_name}.superseded-");

    let mut tracked_artifacts = Vec::new();
    let mut orphan_artifacts = Vec::new();
    let mut tracked_bytes = 0u64;
    let mut orphan_bytes = 0u64;

    if let Ok(rd) = fs::read_dir(parent) {
        let mut entries: Vec<_> = rd.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for ent in entries {
            let file_name = ent.file_name().to_string_lossy().into_owned();
            let (kind, tx_suffix) = if let Some(rest) = file_name.strip_prefix(&backup_prefix) {
                ("backup", rest)
            } else if let Some(rest) = file_name.strip_prefix(&install_prefix) {
                ("install", rest)
            } else if let Some(rest) = file_name.strip_prefix(&superseded_prefix) {
                ("superseded", rest)
            } else {
                continue;
            };
            let full_path = ent.path();
            let full_str = full_path.to_string_lossy();
            let bytes = dir_size_bytes_readonly(&full_path);
            let modified_at_epoch = ent
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64);

            let referenced_by_tx_id = active_intent.as_ref().and_then(|intent| {
                let matches_path = intent.backup_path == full_path
                    || intent.staged_install_path == full_path
                    || intent.superseded_temp_path.as_deref() == Some(full_path.as_path());
                matches_path.then(|| intent.tx_id.clone())
            });

            let has_live_lease = leases.iter().any(|l| {
                is_lease_live_at(l, now)
                    && (l.target_id == full_str.as_ref()
                        || l.tx_id
                            .as_deref()
                            .is_some_and(|tx| sanitize_tx_for_filename(tx) == tx_suffix))
            });

            let item = InstallArtifactEntry {
                file_name,
                kind: kind.to_string(),
                bytes,
                modified_at_epoch,
                referenced_by_tx_id,
                has_live_lease,
            };
            if item.referenced_by_tx_id.is_some() || item.has_live_lease {
                tracked_bytes = tracked_bytes.saturating_add(bytes);
                tracked_artifacts.push(item);
            } else {
                orphan_bytes = orphan_bytes.saturating_add(bytes);
                orphan_artifacts.push(item);
            }
        }
    }

    Ok(TargetInstallArtifactDiagnostics {
        target_path: target_str,
        tracked_count: tracked_artifacts.len(),
        tracked_bytes,
        tracked_artifacts,
        orphan_count: orphan_artifacts.len(),
        orphan_bytes,
        orphan_artifacts,
    })
}
