use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::Mutex;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use snaildock_domain::{DeferredComponentDto, UpdateOperation, UpdatePhase};

use crate::contract::{ComponentId, ReleaseChannel, ReleaseId};
use crate::errors::{ErrorStage, UpdateError, UpdateErrorCode, UpdateResult};

pub const JOURNAL_SCHEMA_VERSION: u32 = 2;
/// Maximum age of an unrefreshed transaction lease before GC treats it as expired (30m, matches
/// maximum transfer/install timeout; R09).
pub const DEFAULT_LEASE_TTL_SECS: i64 = 1800;
const MAX_JSONL_LOG_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttemptStatus {
    Running,
    Waiting,
    RetryableFailed,
    Rejected,
    Recovering,
    Committed,
    Completed,
    Cancelled,
}

impl AttemptStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Waiting => "waiting",
            Self::RetryableFailed => "retryable_failed",
            Self::Rejected => "rejected",
            Self::Recovering => "recovering",
            Self::Committed => "committed",
            Self::Completed => "completed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "running" => Self::Running,
            "waiting" => Self::Waiting,
            "retryable_failed" => Self::RetryableFailed,
            "rejected" => Self::Rejected,
            "recovering" => Self::Recovering,
            "committed" => Self::Committed,
            "completed" => Self::Completed,
            "cancelled" => Self::Cancelled,
            _ => Self::Waiting,
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::RetryableFailed | Self::Rejected | Self::Completed | Self::Cancelled
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StoredReleaseState {
    Discovered,
    Downloading,
    Verified,
    Quarantined,
    Rejected,
}

impl StoredReleaseState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Discovered => "discovered",
            Self::Downloading => "downloading",
            Self::Verified => "verified",
            Self::Quarantined => "quarantined",
            Self::Rejected => "rejected",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "discovered" => Self::Discovered,
            "downloading" => Self::Downloading,
            "verified" => Self::Verified,
            "quarantined" => Self::Quarantined,
            "rejected" => Self::Rejected,
            _ => Self::Discovered,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredReleaseRow {
    pub release_id: ReleaseId,
    pub channel: ReleaseChannel,
    pub version: String,
    pub build: u64,
    pub release_tag: String,
    pub payload_digest: String,
    pub archive_digest: String,
    pub tree_sha256: String,
    pub state: StoredReleaseState,
    pub verified_at: Option<i64>,
    /// Timestamp when this release was proven truly healthy (durable runtime commit after
    /// probation OR verified Shell `BootReady` receipt). Merely `verified` staged releases have
    /// `None` and NEVER evict truly healthy releases in GC (R09).
    #[serde(default)]
    pub last_healthy_at: Option<i64>,
    pub last_error_code: Option<String>,
    pub last_error_message: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttemptRow {
    pub tx_id: String,
    pub target_release_id: Option<ReleaseId>,
    pub source_runtime_set_id: Option<String>,
    pub operation: UpdateOperation,
    pub phase: UpdatePhase,
    pub status: AttemptStatus,
    pub retry_after: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
    pub error_code: Option<String>,
    pub error_context: Option<String>,
    #[serde(default)]
    pub cleanup_pending: bool,
}

/// Durable BootReady receipt persisted after a newly booted Shell proves its identity & health (R03).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BootReceiptRow {
    pub tx_id: String,
    pub nonce: String,
    pub release_id: Option<ReleaseId>,
    pub bundle_path: String,
    pub build: u64,
    pub tree_sha256: String,
    pub shell_pid: u32,
    pub shell_pid_start_identity: String,
    pub verified_at: i64,
    pub details_json: String,
}

/// Cross-process bounded retry counters for post-install launch/LKG rollback recovery (R03).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallRecoveryStateRow {
    pub tx_id: String,
    pub rollback_attempts: u32,
    pub relaunch_attempts: u32,
    pub last_error: Option<String>,
    pub updated_at: i64,
}

/// Single-SQLite-transaction batch committing measured runtime components, active runtime set,
/// previous healthy LKG set, step outcome, and attempt status atomically BEFORE releasing standby (R02).
#[derive(Debug, Clone)]
pub struct RuntimeCommitBatch {
    pub tx_id: String,
    pub step_no: Option<u32>,
    pub step_outcome: Option<serde_json::Value>,
    pub step_observed_identity: Option<serde_json::Value>,
    pub component_instances: Vec<ComponentInstanceRow>,
    pub new_runtime_set: RuntimeSetRecord,
    pub new_phase: UpdatePhase,
    pub new_attempt_status: AttemptStatus,
    pub pending_shell_release_id: Option<ReleaseId>,
    pub clear_inflight_tx: bool,
    pub cleanup_pending: bool,
    pub note: Option<String>,
    pub committed_at: i64,
    /// Optional status metadata persisted atomically alongside `current_runtime_set` (R07).
    pub status_meta: Option<DeploymentStatusMeta>,
}

/// Programmatic test-only fault boundaries for journal durability & crash-recovery testing (R02).
/// Never populated from environment variables or CLI flags.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JournalFaultPoint {
    BeforeStepIntent { step_kind: String },
    AfterStepIntentBeforeAction { step_kind: String },
    BeforeStepOutcome { step_kind: String },
    DuringComponentRowWrite { after_rows: usize },
    BeforeRuntimeCommit,
    AfterRuntimeCommit,
    BeforeDiskSync,
}

pub type JournalFaultHook = Arc<dyn Fn(&JournalFaultPoint) -> UpdateResult<()> + Send + Sync>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StepRow {
    pub tx_id: String,
    pub step_no: u32,
    pub step_kind: String,
    pub intent_json: String,
    pub outcome_json: Option<String>,
    pub observed_identity_json: Option<String>,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ComponentInstanceRow {
    pub role: ComponentId,
    pub release_id: Option<ReleaseId>,
    pub bootstrap_id: Option<String>,
    pub component_hash: String,
    pub build_id: String,
    pub pid: u32,
    pub pid_start_identity: String,
    pub exec_generation: u64,
    pub protocol_json: String,
    pub writer_epoch: u64,
    pub health: String,
    pub tx_id: Option<String>,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeSetRecord {
    pub set_id: String,
    pub shell_release: Option<String>,
    pub worker_release: Option<String>,
    pub muxd_release: Option<String>,
    pub cored_release: Option<String>,
    pub hook_release: Option<String>,
    pub verified_healthy_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledBundleIdentity {
    pub path: String,
    pub bundle_id: String,
    pub version: String,
    pub build: u64,
    pub tree_sha256: String,
    pub release_id: Option<ReleaseId>,
    pub bootstrap_id: Option<String>,
    pub verified_at: i64,
}

/// First-boot trust anchor imported from an existing signed `.app` bundle (Doc 07 §6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BootstrapAnchor {
    pub bootstrap_id: String,
    pub bundle_path: String,
    pub bundle_id: String,
    pub version: String,
    pub build: u64,
    pub tree_sha256: String,
    pub team_id: Option<String>,
    pub imported_at: i64,
    /// Measured SHA-256 of each component binary (`shell`, `ui_worker`, `muxd`, `cored`, `hook`)
    /// inside the verified bootstrap bundle so provenance resolves accurately without faking (R07).
    #[serde(default)]
    pub component_hashes: BTreeMap<String, String>,
}

/// Persisted deployment status metadata ensuring offline `snapshot_from_journal`, `doctor_report`,
/// and online `UpgradeCoordinator` evaluate the exact same outcome (R07).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DeploymentStatusMeta {
    pub deferred_components: Vec<DeferredComponentDto>,
    pub bundle_sync_pending: bool,
    pub bundle_sync_error: Option<String>,
    pub waiting_safe_reason: Option<String>,
    pub recovery_required_reason: Option<String>,
    pub has_managed_disk_bundle: bool,
    /// Set when the running Tier 1 Shell's embedded source code fingerprint (`SHELL_CODE_FP_V1`)
    /// matched the desired release's Shell binary (so only build metadata / bundle signature
    /// differed and no Shell restart is required). Used by offline journal evaluation for parity.
    pub shell_code_matched_release_id: Option<ReleaseId>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DeploymentRecord {
    pub current_runtime_set: Option<RuntimeSetRecord>,
    pub last_known_good_set: Option<RuntimeSetRecord>,
    pub installed_bundle_identity: Option<InstalledBundleIdentity>,
    pub desired_release_id: Option<ReleaseId>,
    pub pending_shell_release_id: Option<ReleaseId>,
    pub inflight_tx_id: Option<String>,
    pub boot_epoch: u64,
    pub high_water_build: u64,
    pub high_water_release_id: Option<ReleaseId>,
    pub bootstrap_anchor: Option<BootstrapAnchor>,
    pub pending_install_json: Option<String>,
    #[serde(default)]
    pub status_meta: DeploymentStatusMeta,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LeaseRow {
    pub lease_id: String,
    pub tx_id: Option<String>,
    pub role: String,
    pub target_id: String,
    pub owner_pid: u32,
    pub owner_start_identity: String,
    pub heartbeat_epoch: i64,
    pub kind: String,
}

/// Point-in-time consistent journal snapshot loaded inside a single SQLite read transaction for
/// reference-closure GC (R09).
#[derive(Debug, Clone)]
pub struct GcJournalSnapshot {
    pub deployment: DeploymentRecord,
    pub component_instances: Vec<ComponentInstanceRow>,
    pub leases: Vec<LeaseRow>,
    pub all_releases: Vec<StoredReleaseRow>,
    pub open_attempts: Vec<AttemptRow>,
    pub open_steps: Vec<StepRow>,
    pub boot_receipts: Vec<BootReceiptRow>,
}

/// Verify whether a persisted lease is genuinely alive at `now_epoch` using BOTH `PID + start_identity`
/// (defending against OS PID reuse) AND heartbeat TTL expiry (R09).
pub fn is_lease_live_at(lease: &LeaseRow, now_epoch: i64) -> bool {
    if lease.owner_pid == 0 {
        return false;
    }
    if lease.heartbeat_epoch > 0
        && now_epoch.saturating_sub(lease.heartbeat_epoch) > DEFAULT_LEASE_TTL_SECS
    {
        return false;
    }
    let Some(actual_start_id) = crate::install::read_pid_start_identity(lease.owner_pid) else {
        return false;
    };
    if lease.owner_start_identity.is_empty() {
        return false;
    }
    actual_start_id == lease.owner_start_identity
}

/// RAII guard holding one or more active transaction leases (`PID + start_identity`) in SQLite.
/// Automatically releases those leases when dropped unless already released via [`Self::release`].
pub struct LeaseGuard<'a> {
    journal: &'a UpdateJournal,
    lease_ids: Vec<String>,
    released: bool,
}

impl<'a> LeaseGuard<'a> {
    pub fn new(journal: &'a UpdateJournal, lease_ids: Vec<String>) -> Self {
        Self {
            journal,
            lease_ids,
            released: false,
        }
    }

    pub fn lease_ids(&self) -> &[String] {
        &self.lease_ids
    }

    pub fn refresh_heartbeat(&self) -> UpdateResult<()> {
        if self.released || self.lease_ids.is_empty() {
            return Ok(());
        }
        self.journal
            .refresh_leases_heartbeat(&self.lease_ids, chrono::Utc::now().timestamp())
    }

    pub fn release(mut self) -> UpdateResult<usize> {
        self.released = true;
        if self.lease_ids.is_empty() {
            return Ok(0);
        }
        self.journal.release_leases_by_ids(&self.lease_ids)
    }
}

impl Drop for LeaseGuard<'_> {
    fn drop(&mut self) {
        if !self.released && !self.lease_ids.is_empty() {
            let _ = self.journal.release_leases_by_ids(&self.lease_ids);
            self.released = true;
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuarantineRow {
    pub target_key: String,
    pub target_kind: String,
    pub stage: String,
    pub reason: String,
    pub failure_count: u32,
    pub last_failure_epoch: i64,
    pub retry_policy: String,
    pub reviewed_at: Option<i64>,
}

/// Authoritative SQLite WAL state journal for `snaildock-update` (Doc 07 §6.1).
pub struct UpdateJournal {
    db_path: PathBuf,
    log_path: PathBuf,
    conn: Mutex<Connection>,
    log_lock: Mutex<()>,
    fault_hook: Mutex<Option<JournalFaultHook>>,
}

impl UpdateJournal {
    pub fn open(update_root: &Path) -> UpdateResult<Self> {
        fs::create_dir_all(update_root).map_err(|e| {
            UpdateError::with_source(
                ErrorStage::Journal,
                UpdateErrorCode::PermissionDenied,
                format!("create update root {}", update_root.display()),
                e,
            )
        })?;
        let logs_dir = update_root.join("logs");
        let _ = fs::create_dir_all(&logs_dir);
        let db_path = update_root.join("state.db");
        let log_path = logs_dir.join("update.jsonl");

        let conn = Connection::open(&db_path).map_err(|e| {
            UpdateError::with_source(
                ErrorStage::Journal,
                UpdateErrorCode::JournalCorrupted,
                format!("open update journal {}", db_path.display()),
                e,
            )
        })?;

        conn.pragma_update(None, "journal_mode", "WAL")
            .and_then(|_| conn.pragma_update(None, "synchronous", "FULL"))
            .and_then(|_| conn.pragma_update(None, "foreign_keys", "ON"))
            .and_then(|_| conn.busy_timeout(std::time::Duration::from_secs(5)))
            .map_err(|e| {
                UpdateError::with_source(
                    ErrorStage::Journal,
                    UpdateErrorCode::JournalCorrupted,
                    "configure SQLite WAL/synchronous=FULL on update journal",
                    e,
                )
            })?;

        // Conservative corruption detection: never silently default() on corrupt ledger!
        let check: String = conn
            .query_row("PRAGMA quick_check(1)", [], |r| r.get(0))
            .map_err(|e| {
                UpdateError::with_source(
                    ErrorStage::Journal,
                    UpdateErrorCode::JournalCorrupted,
                    "PRAGMA quick_check failed on update state.db",
                    e,
                )
            })?;
        if check != "ok" {
            return Err(UpdateError::new(
                ErrorStage::Journal,
                UpdateErrorCode::JournalCorrupted,
                format!("update state.db integrity check failed: {check}"),
            ));
        }

        migrate_schema(&conn)?;
        let _ = fs::set_permissions(&db_path, fs::Permissions::from_mode(0o600));

        Ok(Self {
            db_path,
            log_path,
            conn: Mutex::new(conn),
            log_lock: Mutex::new(()),
            fault_hook: Mutex::new(None),
        })
    }

    #[doc(hidden)]
    pub fn set_fault_hook_for_tests(&self, hook: Option<JournalFaultHook>) {
        *self.fault_hook.lock() = hook;
    }

    pub fn check_fault(&self, point: &JournalFaultPoint) -> UpdateResult<()> {
        let hook = self.fault_hook.lock().clone();
        if let Some(h) = hook {
            h(point)?;
        }
        Ok(())
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    pub fn log_path(&self) -> &Path {
        &self.log_path
    }

    /// Append a redacted structured audit event to `update/logs/update.jsonl` (Doc 07 §6, §11.2).
    pub fn append_audit_event(&self, event: &serde_json::Value) {
        let _g = self.log_lock.lock();
        if let Some(parent) = self.log_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if fs::metadata(&self.log_path).is_ok_and(|m| m.len() >= MAX_JSONL_LOG_BYTES) {
            let rotated = self.log_path.with_extension("jsonl.1");
            let _ = fs::rename(&self.log_path, rotated);
        }
        if let Ok(mut line) = serde_json::to_string(event) {
            line.push('\n');
            if let Ok(mut f) = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.log_path)
            {
                let _ = f.write_all(line.as_bytes());
            }
        }
    }

    pub fn upsert_release(&self, row: &StoredReleaseRow) -> UpdateResult<()> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO releases (
                release_id, channel, version, build, release_tag, payload_digest, archive_digest,
                tree_sha256, state, verified_at, last_healthy_at, last_error_code, last_error_message
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
             ON CONFLICT(release_id) DO UPDATE SET
                state = excluded.state,
                verified_at = COALESCE(excluded.verified_at, releases.verified_at),
                last_healthy_at = CASE
                    WHEN excluded.last_healthy_at IS NOT NULL AND releases.last_healthy_at IS NOT NULL
                        THEN MAX(excluded.last_healthy_at, releases.last_healthy_at)
                    ELSE COALESCE(excluded.last_healthy_at, releases.last_healthy_at)
                END,
                last_error_code = excluded.last_error_code,
                last_error_message = excluded.last_error_message",
            params![
                row.release_id.to_hex(),
                row.channel.as_str(),
                row.version,
                row.build as i64,
                row.release_tag,
                row.payload_digest,
                row.archive_digest,
                row.tree_sha256,
                row.state.as_str(),
                row.verified_at,
                row.last_healthy_at,
                row.last_error_code,
                row.last_error_message,
            ],
        )
        .map_err(db_err("upsert_release"))?;
        Ok(())
    }

    /// Record a proven healthy timestamp for a verified release (only called after real probation
    /// commit or verified Shell `BootReady` — never merely on download/staging; R09).
    pub fn mark_release_healthy(&self, release_id: ReleaseId, healthy_at: i64) -> UpdateResult<()> {
        let conn = self.conn.lock();
        mark_release_healthy_in_tx(&conn, release_id, healthy_at)
    }

    pub fn get_release(&self, id: ReleaseId) -> UpdateResult<Option<StoredReleaseRow>> {
        let conn = self.conn.lock();
        conn.query_row(
            "SELECT release_id, channel, version, build, release_tag, payload_digest,
                    archive_digest, tree_sha256, state, verified_at, last_healthy_at,
                    last_error_code, last_error_message
             FROM releases WHERE release_id = ?1",
            params![id.to_hex()],
            |r| {
                let rid_str: String = r.get(0)?;
                let ch_str: String = r.get(1)?;
                let st_str: String = r.get(8)?;
                Ok(StoredReleaseRow {
                    release_id: ReleaseId::from_hex(&rid_str).unwrap_or(id),
                    channel: ReleaseChannel::parse(&ch_str).unwrap_or(ReleaseChannel::Stable),
                    version: r.get(2)?,
                    build: r.get::<_, i64>(3)?.max(0) as u64,
                    release_tag: r.get(4)?,
                    payload_digest: r.get(5)?,
                    archive_digest: r.get(6)?,
                    tree_sha256: r.get(7)?,
                    state: StoredReleaseState::parse(&st_str),
                    verified_at: r.get(9)?,
                    last_healthy_at: r.get(10)?,
                    last_error_code: r.get(11)?,
                    last_error_message: r.get(12)?,
                })
            },
        )
        .optional()
        .map_err(db_err("get_release"))
    }

    pub fn list_verified_releases(&self) -> UpdateResult<Vec<StoredReleaseRow>> {
        let conn = self.conn.lock();
        query_releases_in_tx(
            &conn,
            "SELECT release_id, channel, version, build, release_tag, payload_digest,
                    archive_digest, tree_sha256, state, verified_at, last_healthy_at,
                    last_error_code, last_error_message
             FROM releases WHERE state = 'verified' ORDER BY build DESC, verified_at DESC",
        )
    }

    /// List verified releases proven truly healthy, ordered newest-healthy first (R09).
    pub fn list_healthy_releases(&self) -> UpdateResult<Vec<StoredReleaseRow>> {
        let conn = self.conn.lock();
        query_releases_in_tx(
            &conn,
            "SELECT release_id, channel, version, build, release_tag, payload_digest,
                    archive_digest, tree_sha256, state, verified_at, last_healthy_at,
                    last_error_code, last_error_message
             FROM releases
             WHERE state = 'verified' AND last_healthy_at IS NOT NULL
             ORDER BY last_healthy_at DESC, build DESC",
        )
    }

    pub fn list_all_releases(&self) -> UpdateResult<Vec<StoredReleaseRow>> {
        let conn = self.conn.lock();
        query_releases_in_tx(
            &conn,
            "SELECT release_id, channel, version, build, release_tag, payload_digest,
                    archive_digest, tree_sha256, state, verified_at, last_healthy_at,
                    last_error_code, last_error_message
             FROM releases ORDER BY build DESC, verified_at DESC",
        )
    }

    pub fn save_attempt(&self, attempt: &AttemptRow) -> UpdateResult<()> {
        let conn = self.conn.lock();
        let op_json = serde_json::to_string(&attempt.operation).unwrap_or_else(|_| "\"apply\"".into());
        let phase_json = serde_json::to_string(&attempt.phase).unwrap_or_else(|_| "\"idle\"".into());
        conn.execute(
            "INSERT INTO attempts (
                tx_id, target_release_id, source_runtime_set_id, operation, phase, status,
                retry_after, created_at, updated_at, error_code, error_context, cleanup_pending
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
             ON CONFLICT(tx_id) DO UPDATE SET
                target_release_id = excluded.target_release_id,
                phase = excluded.phase,
                status = excluded.status,
                retry_after = excluded.retry_after,
                updated_at = excluded.updated_at,
                error_code = excluded.error_code,
                error_context = excluded.error_context,
                cleanup_pending = excluded.cleanup_pending",
            params![
                attempt.tx_id,
                attempt.target_release_id.map(|r| r.to_hex()),
                attempt.source_runtime_set_id,
                op_json,
                phase_json,
                attempt.status.as_str(),
                attempt.retry_after,
                attempt.created_at,
                attempt.updated_at,
                attempt.error_code,
                attempt.error_context,
                i64::from(attempt.cleanup_pending),
            ],
        )
        .map_err(db_err("save_attempt"))?;
        Ok(())
    }

    pub fn load_attempt(&self, tx_id: &str) -> UpdateResult<Option<AttemptRow>> {
        let conn = self.conn.lock();
        conn.query_row(
            "SELECT tx_id, target_release_id, source_runtime_set_id, operation, phase, status,
                    retry_after, created_at, updated_at, error_code, error_context, cleanup_pending
             FROM attempts WHERE tx_id = ?1",
            params![tx_id],
            parse_attempt_row,
        )
        .optional()
        .map_err(db_err("load_attempt"))
    }

    pub fn load_latest_attempt(&self) -> UpdateResult<Option<AttemptRow>> {
        let conn = self.conn.lock();
        conn.query_row(
            "SELECT tx_id, target_release_id, source_runtime_set_id, operation, phase, status,
                    retry_after, created_at, updated_at, error_code, error_context, cleanup_pending
             FROM attempts ORDER BY updated_at DESC, rowid DESC LIMIT 1",
            [],
            parse_attempt_row,
        )
        .optional()
        .map_err(db_err("load_latest_attempt"))
    }

    /// Load the latest attempt excluding read-only discovery polls (`UpdateOperation::Check`),
    /// so periodic background `check` attempts never shadow or corrupt deployment outcome evaluation.
    pub fn load_latest_deployment_attempt(&self) -> UpdateResult<Option<AttemptRow>> {
        let conn = self.conn.lock();
        conn.query_row(
            "SELECT tx_id, target_release_id, source_runtime_set_id, operation, phase, status,
                    retry_after, created_at, updated_at, error_code, error_context, cleanup_pending
             FROM attempts
             WHERE operation != '\"check\"'
             ORDER BY updated_at DESC, rowid DESC LIMIT 1",
            [],
            parse_attempt_row,
        )
        .optional()
        .map_err(db_err("load_latest_deployment_attempt"))
    }

    /// Find the most recent open `Waiting` attempt targeting `target_release_id` so safe-point
    /// resumption continues the original transaction (e.g. `local-<uuid>`) rather than stranding it.
    pub fn find_resumable_waiting_attempt(
        &self,
        target_release_id: ReleaseId,
    ) -> UpdateResult<Option<AttemptRow>> {
        let conn = self.conn.lock();
        conn.query_row(
            "SELECT tx_id, target_release_id, source_runtime_set_id, operation, phase, status,
                    retry_after, created_at, updated_at, error_code, error_context, cleanup_pending
             FROM attempts
             WHERE status = 'waiting' AND target_release_id = ?1
             ORDER BY updated_at DESC, rowid DESC LIMIT 1",
            params![target_release_id.to_hex()],
            parse_attempt_row,
        )
        .optional()
        .map_err(db_err("find_resumable_waiting_attempt"))
    }

    /// Converge related and superseded open attempts once `applied_release_id` reaches confirmed
    /// `FullyApplied` (`P02`):
    /// - Any open attempt targeting `applied_release_id` (such as an earlier `import_local` that
    ///   deferred at `WaitingSafe` before an `apply` completed) transitions to `FullyApplied / Completed`.
    /// - Any older `Waiting` attempt targeting a superseded release transitions to `Idle / Cancelled`.
    /// - Any older `Committed` (`AwaitingShellRestart`) attempt targeting a superseded release
    ///   transitions to `RuntimeCommitted / Completed` with `shell_install_superseded_by_release:<hex>`.
    pub fn converge_open_attempts_for_applied_release(
        &self,
        applied_release_id: ReleaseId,
        winning_tx_id: Option<&str>,
        winning_note: Option<&str>,
    ) -> UpdateResult<usize> {
        let mut conn = self.conn.lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_err("begin_converge_open_attempts_tx"))?;
        let open = query_open_attempts_in_tx(&tx)?;
        let now = chrono::Utc::now().timestamp();
        let applied_hex = applied_release_id.to_hex();
        let fully_applied_json =
            serde_json::to_string(&UpdatePhase::FullyApplied).unwrap_or_else(|_| "\"fully_applied\"".into());
        let idle_json =
            serde_json::to_string(&UpdatePhase::Idle).unwrap_or_else(|_| "\"idle\"".into());
        let rt_committed_json = serde_json::to_string(&UpdatePhase::RuntimeCommitted)
            .unwrap_or_else(|_| "\"runtime_committed\"".into());

        let mut converged = 0usize;
        for att in open {
            if att.operation == UpdateOperation::Check
                || att.status == AttemptStatus::Recovering
                || att.phase == UpdatePhase::RecoveryRequired
            {
                continue;
            }
            if winning_tx_id.is_some_and(|w| att.tx_id == w) {
                let ctx = winning_note
                    .map(str::to_string)
                    .or(att.error_context.clone());
                converged += tx
                    .execute(
                        "UPDATE attempts
                         SET phase = ?2, status = 'completed', retry_after = NULL,
                             error_code = NULL, error_context = ?3, cleanup_pending = 0, updated_at = ?4
                         WHERE tx_id = ?1",
                        params![att.tx_id, fully_applied_json, ctx, now],
                    )
                    .map_err(db_err("converge_winning_attempt"))?;
            } else if att.target_release_id == Some(applied_release_id) {
                let ctx = match winning_tx_id {
                    Some(w) => format!("converged_with:{w}"),
                    None => format!("converged_on_applied_release:{applied_hex}"),
                };
                converged += tx
                    .execute(
                        "UPDATE attempts
                         SET phase = ?2, status = 'completed', retry_after = NULL,
                             error_code = NULL, error_context = ?3, cleanup_pending = 0, updated_at = ?4
                         WHERE tx_id = ?1",
                        params![att.tx_id, fully_applied_json, ctx, now],
                    )
                    .map_err(db_err("converge_sibling_attempt"))?;
            } else if att.status == AttemptStatus::Waiting {
                let ctx = format!("superseded_by_release:{applied_hex}");
                converged += tx
                    .execute(
                        "UPDATE attempts
                         SET phase = ?2, status = 'cancelled', retry_after = NULL,
                             error_context = ?3, cleanup_pending = 0, updated_at = ?4
                         WHERE tx_id = ?1",
                        params![att.tx_id, idle_json, ctx, now],
                    )
                    .map_err(db_err("cancel_superseded_waiting_attempt"))?;
            } else if att.status == AttemptStatus::Committed {
                let phase_json = if att.phase == UpdatePhase::AwaitingShellRestart {
                    rt_committed_json.clone()
                } else {
                    serde_json::to_string(&att.phase).unwrap_or_else(|_| rt_committed_json.clone())
                };
                let ctx = format!("shell_install_superseded_by_release:{applied_hex}");
                converged += tx
                    .execute(
                        "UPDATE attempts
                         SET phase = ?2, status = 'completed', retry_after = NULL,
                             error_context = ?3, cleanup_pending = 0, updated_at = ?4
                         WHERE tx_id = ?1",
                        params![att.tx_id, phase_json, ctx, now],
                    )
                    .map_err(db_err("complete_superseded_committed_attempt"))?;
            }
        }
        tx.commit().map_err(db_err("commit_converge_open_attempts_tx"))?;
        Ok(converged)
    }

    pub fn list_open_attempts(&self) -> UpdateResult<Vec<AttemptRow>> {
        let conn = self.conn.lock();
        let mut stmt = conn
            .prepare(
                "SELECT tx_id, target_release_id, source_runtime_set_id, operation, phase, status,
                        retry_after, created_at, updated_at, error_code, error_context, cleanup_pending
                 FROM attempts
                 WHERE status IN ('running', 'waiting', 'recovering', 'committed')
                    OR cleanup_pending = 1
                 ORDER BY created_at ASC",
            )
            .map_err(db_err("list_open_attempts"))?;
        let rows = stmt
            .query_map([], parse_attempt_row)
            .map_err(db_err("list_open_attempts"))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(db_err("list_open_attempts_row"))?);
        }
        Ok(out)
    }

    /// Read-only listing of all recorded attempts in `state.db` (`09` §4, `P1-07`).
    pub fn list_all_attempts(&self) -> UpdateResult<Vec<AttemptRow>> {
        let conn = self.conn.lock();
        let mut stmt = conn
            .prepare(
                "SELECT tx_id, target_release_id, source_runtime_set_id, operation, phase, status,
                        retry_after, created_at, updated_at, error_code, error_context, cleanup_pending
                 FROM attempts
                 ORDER BY created_at ASC, rowid ASC",
            )
            .map_err(db_err("list_all_attempts"))?;
        let rows = stmt
            .query_map([], parse_attempt_row)
            .map_err(db_err("list_all_attempts"))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(db_err("list_all_attempts_row"))?);
        }
        Ok(out)
    }

    /// Read-only count of durably verified `boot_receipts` rows in `state.db` (`09` §4, `P1-07`).
    pub fn count_boot_receipts(&self) -> UpdateResult<usize> {
        let conn = self.conn.lock();
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM boot_receipts", [], |r| r.get(0))
            .map_err(db_err("count_boot_receipts"))?;
        Ok(n.max(0) as usize)
    }

    pub fn mark_attempt_cleanup_done(&self, tx_id: &str) -> UpdateResult<()> {
        let conn = self.conn.lock();
        let now = chrono::Utc::now().timestamp();
        conn.execute(
            "UPDATE attempts SET cleanup_pending = 0, updated_at = ?2 WHERE tx_id = ?1",
            params![tx_id, now],
        )
        .map_err(db_err("mark_attempt_cleanup_done"))?;
        Ok(())
    }

    /// Record a durable step intent BEFORE executing an irreversible side effect (Doc 07 §6.1, R02).
    /// Callers MUST NOT execute the external action if this returns `Err`.
    pub fn record_step_intent(
        &self,
        tx_id: &str,
        step_no: u32,
        step_kind: &str,
        intent: &serde_json::Value,
    ) -> UpdateResult<()> {
        self.check_fault(&JournalFaultPoint::BeforeStepIntent {
            step_kind: step_kind.to_string(),
        })?;
        let conn = self.conn.lock();
        let now = chrono::Utc::now().timestamp();
        let intent_json = serde_json::to_string(intent).unwrap_or_else(|_| "{}".into());
        conn.execute(
            "INSERT INTO steps (tx_id, step_no, step_kind, intent_json, outcome_json, observed_identity_json, created_at)
             VALUES (?1, ?2, ?3, ?4, NULL, NULL, ?5)",
            params![tx_id, step_no as i64, step_kind, intent_json, now],
        )
        .map_err(db_err("record_step_intent"))?;
        Ok(())
    }

    /// Record the observed outcome of an already-recorded step intent (never overwrites completed facts).
    pub fn record_step_outcome(
        &self,
        tx_id: &str,
        step_no: u32,
        outcome: &serde_json::Value,
        observed_identity: Option<&serde_json::Value>,
    ) -> UpdateResult<()> {
        let step_kind: String = {
            let conn = self.conn.lock();
            conn.query_row(
                "SELECT step_kind FROM steps WHERE tx_id = ?1 AND step_no = ?2",
                params![tx_id, step_no as i64],
                |r| r.get(0),
            )
            .optional()
            .map_err(db_err("lookup_step_kind"))?
            .unwrap_or_default()
        };
        self.check_fault(&JournalFaultPoint::BeforeStepOutcome { step_kind })?;
        let conn = self.conn.lock();
        let outcome_json = serde_json::to_string(outcome).unwrap_or_else(|_| "{}".into());
        let obs_json = observed_identity.and_then(|v| serde_json::to_string(v).ok());
        conn.execute(
            "UPDATE steps
             SET outcome_json = ?3, observed_identity_json = ?4
             WHERE tx_id = ?1 AND step_no = ?2 AND outcome_json IS NULL",
            params![tx_id, step_no as i64, outcome_json, obs_json],
        )
        .map_err(db_err("record_step_outcome"))?;
        Ok(())
    }

    /// Atomically record a step outcome together with an observed component instance row (used by
    /// daemon handoffs and startup probe backfill so steps & component_instances never diverge).
    pub fn record_step_outcome_with_component(
        &self,
        tx_id: &str,
        step_no: u32,
        outcome: &serde_json::Value,
        observed_identity: Option<&serde_json::Value>,
        component: Option<&ComponentInstanceRow>,
    ) -> UpdateResult<()> {
        let step_kind: String = {
            let conn = self.conn.lock();
            conn.query_row(
                "SELECT step_kind FROM steps WHERE tx_id = ?1 AND step_no = ?2",
                params![tx_id, step_no as i64],
                |r| r.get(0),
            )
            .optional()
            .map_err(db_err("lookup_step_kind"))?
            .unwrap_or_default()
        };
        self.check_fault(&JournalFaultPoint::BeforeStepOutcome { step_kind })?;
        let mut conn = self.conn.lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_err("begin_step_outcome_tx"))?;
        let outcome_json = serde_json::to_string(outcome).unwrap_or_else(|_| "{}".into());
        let obs_json = observed_identity.and_then(|v| serde_json::to_string(v).ok());
        tx.execute(
            "UPDATE steps
             SET outcome_json = ?3, observed_identity_json = ?4
             WHERE tx_id = ?1 AND step_no = ?2 AND outcome_json IS NULL",
            params![tx_id, step_no as i64, outcome_json, obs_json],
        )
        .map_err(db_err("record_step_outcome_tx"))?;
        if let Some(inst) = component {
            upsert_component_instance_in_tx(&tx, inst)?;
        }
        tx.commit().map_err(db_err("commit_step_outcome_tx"))?;
        Ok(())
    }

    /// Atomically commit measured component instances, active runtime set, previous healthy LKG,
    /// step outcome, and attempt state in ONE SQLite transaction (R02).
    /// Must NEVER include disk `.app` swap or child process operations inside the DB transaction!
    pub fn commit_runtime_transaction(&self, batch: &RuntimeCommitBatch) -> UpdateResult<()> {
        {
            let mut conn = self.conn.lock();
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db_err("begin_runtime_commit"))?;

            for (idx, inst) in batch.component_instances.iter().enumerate() {
                upsert_component_instance_in_tx(&tx, inst)?;
                self.check_fault(&JournalFaultPoint::DuringComponentRowWrite {
                    after_rows: idx + 1,
                })?;
            }

            let mut dep = load_deployment_in_tx(&tx)?;
            if let Some(prev) = dep.current_runtime_set.take() {
                if let Some(prev_ts) = prev.verified_healthy_at {
                    mark_runtime_set_releases_healthy_in_tx(&tx, &prev, prev_ts)?;
                }
                if prev.set_id != batch.new_runtime_set.set_id {
                    dep.last_known_good_set = Some(prev);
                }
            }
            if batch.new_phase != UpdatePhase::RecoveryRequired {
                if let Some(healthy_ts) = batch.new_runtime_set.verified_healthy_at {
                    mark_runtime_set_releases_healthy_in_tx(&tx, &batch.new_runtime_set, healthy_ts)?;
                }
            }
            dep.current_runtime_set = Some(batch.new_runtime_set.clone());
            if let Some(pending_shell) = batch.pending_shell_release_id {
                dep.pending_shell_release_id = Some(pending_shell);
            }
            if batch.clear_inflight_tx {
                dep.inflight_tx_id = None;
            }
            if let Some(ref meta) = batch.status_meta {
                dep.status_meta = meta.clone();
            }
            save_deployment_in_tx(&tx, &dep)?;

            if let Some(step_no) = batch.step_no {
                let outcome_json = batch
                    .step_outcome
                    .as_ref()
                    .and_then(|v| serde_json::to_string(v).ok())
                    .unwrap_or_else(|| "{\"ok\":true}".into());
                let obs_json = batch
                    .step_observed_identity
                    .as_ref()
                    .and_then(|v| serde_json::to_string(v).ok());
                tx.execute(
                    "UPDATE steps
                     SET outcome_json = ?3, observed_identity_json = ?4
                     WHERE tx_id = ?1 AND step_no = ?2 AND outcome_json IS NULL",
                    params![batch.tx_id, step_no as i64, outcome_json, obs_json],
                )
                .map_err(db_err("runtime_commit_step_outcome"))?;
            }

            let phase_json =
                serde_json::to_string(&batch.new_phase).unwrap_or_else(|_| "\"runtime_committed\"".into());
            tx.execute(
                "UPDATE attempts
                 SET phase = ?2,
                     status = ?3,
                     cleanup_pending = ?4,
                     updated_at = ?5,
                     error_context = COALESCE(?6, error_context)
                 WHERE tx_id = ?1",
                params![
                    batch.tx_id,
                    phase_json,
                    batch.new_attempt_status.as_str(),
                    i64::from(batch.cleanup_pending),
                    batch.committed_at,
                    batch.note,
                ],
            )
            .map_err(db_err("runtime_commit_attempt"))?;

            self.check_fault(&JournalFaultPoint::BeforeRuntimeCommit)?;
            tx.commit().map_err(db_err("commit_runtime_transaction"))?;
        }
        Ok(())
    }

    pub fn release_leases_for_tx(&self, tx_id: &str) -> UpdateResult<usize> {
        let conn = self.conn.lock();
        let n = conn
            .execute("DELETE FROM leases WHERE tx_id = ?1", params![tx_id])
            .map_err(db_err("release_leases_for_tx"))?;
        Ok(n)
    }

    pub fn save_boot_receipt(&self, receipt: &BootReceiptRow) -> UpdateResult<()> {
        let mut conn = self.conn.lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_err("begin_boot_receipt_tx"))?;
        tx.execute(
            "INSERT INTO boot_receipts (
                tx_id, nonce, release_id, bundle_path, build, tree_sha256,
                shell_pid, shell_pid_start_identity, verified_at, details_json
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(tx_id) DO UPDATE SET
                nonce = excluded.nonce,
                release_id = excluded.release_id,
                bundle_path = excluded.bundle_path,
                build = excluded.build,
                tree_sha256 = excluded.tree_sha256,
                shell_pid = excluded.shell_pid,
                shell_pid_start_identity = excluded.shell_pid_start_identity,
                verified_at = excluded.verified_at,
                details_json = excluded.details_json",
            params![
                receipt.tx_id,
                receipt.nonce,
                receipt.release_id.map(|r| r.to_hex()),
                receipt.bundle_path,
                receipt.build as i64,
                receipt.tree_sha256,
                receipt.shell_pid as i64,
                receipt.shell_pid_start_identity,
                receipt.verified_at,
                receipt.details_json,
            ],
        )
        .map_err(db_err("save_boot_receipt"))?;
        if let Some(rid) = receipt.release_id {
            mark_release_healthy_in_tx(&tx, rid, receipt.verified_at)?;
        }
        tx.commit().map_err(db_err("commit_boot_receipt_tx"))?;
        Ok(())
    }

    pub fn load_boot_receipt(&self, tx_id: &str) -> UpdateResult<Option<BootReceiptRow>> {
        let conn = self.conn.lock();
        conn.query_row(
            "SELECT tx_id, nonce, release_id, bundle_path, build, tree_sha256,
                    shell_pid, shell_pid_start_identity, verified_at, details_json
             FROM boot_receipts WHERE tx_id = ?1",
            params![tx_id],
            |r| {
                let rid_s: Option<String> = r.get(2)?;
                Ok(BootReceiptRow {
                    tx_id: r.get(0)?,
                    nonce: r.get(1)?,
                    release_id: rid_s.and_then(|s| ReleaseId::from_hex(&s).ok()),
                    bundle_path: r.get(3)?,
                    build: r.get::<_, i64>(4)?.max(0) as u64,
                    tree_sha256: r.get(5)?,
                    shell_pid: r.get::<_, i64>(6)?.max(0) as u32,
                    shell_pid_start_identity: r.get(7)?,
                    verified_at: r.get(8)?,
                    details_json: r.get(9)?,
                })
            },
        )
        .optional()
        .map_err(db_err("load_boot_receipt"))
    }

    pub fn load_install_recovery_state(
        &self,
        tx_id: &str,
    ) -> UpdateResult<Option<InstallRecoveryStateRow>> {
        let conn = self.conn.lock();
        conn.query_row(
            "SELECT tx_id, rollback_attempts, relaunch_attempts, last_error, updated_at
             FROM install_recovery_state WHERE tx_id = ?1",
            params![tx_id],
            |r| {
                Ok(InstallRecoveryStateRow {
                    tx_id: r.get(0)?,
                    rollback_attempts: r.get::<_, i64>(1)?.max(0) as u32,
                    relaunch_attempts: r.get::<_, i64>(2)?.max(0) as u32,
                    last_error: r.get(3)?,
                    updated_at: r.get(4)?,
                })
            },
        )
        .optional()
        .map_err(db_err("load_install_recovery_state"))
    }

    pub fn save_install_recovery_state(&self, row: &InstallRecoveryStateRow) -> UpdateResult<()> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO install_recovery_state (
                tx_id, rollback_attempts, relaunch_attempts, last_error, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(tx_id) DO UPDATE SET
                rollback_attempts = excluded.rollback_attempts,
                relaunch_attempts = excluded.relaunch_attempts,
                last_error = excluded.last_error,
                updated_at = excluded.updated_at",
            params![
                row.tx_id,
                row.rollback_attempts as i64,
                row.relaunch_attempts as i64,
                row.last_error,
                row.updated_at,
            ],
        )
        .map_err(db_err("save_install_recovery_state"))?;
        Ok(())
    }

    pub fn list_steps(&self, tx_id: &str) -> UpdateResult<Vec<StepRow>> {
        let conn = self.conn.lock();
        let mut stmt = conn
            .prepare(
                "SELECT tx_id, step_no, step_kind, intent_json, outcome_json, observed_identity_json, created_at
                 FROM steps WHERE tx_id = ?1 ORDER BY step_no ASC",
            )
            .map_err(db_err("list_steps"))?;
        let rows = stmt
            .query_map(params![tx_id], |r| {
                Ok(StepRow {
                    tx_id: r.get(0)?,
                    step_no: r.get::<_, i64>(1)?.max(0) as u32,
                    step_kind: r.get(2)?,
                    intent_json: r.get(3)?,
                    outcome_json: r.get(4)?,
                    observed_identity_json: r.get(5)?,
                    created_at: r.get(6)?,
                })
            })
            .map_err(db_err("list_steps"))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(db_err("list_steps_row"))?);
        }
        Ok(out)
    }

    pub fn upsert_component_instance(&self, inst: &ComponentInstanceRow) -> UpdateResult<()> {
        let conn = self.conn.lock();
        upsert_component_instance_in_tx(&conn, inst)
    }

    pub fn delete_component_instance(&self, role: ComponentId) -> UpdateResult<()> {
        let conn = self.conn.lock();
        conn.execute(
            "DELETE FROM component_instances WHERE role = ?1",
            params![role.as_str()],
        )
        .map_err(db_err("delete_component_instance"))?;
        Ok(())
    }

    /// Prune defunct legacy 4-process rows (`ui_worker`, `cored`) when running in unified
    /// 2-process (`App + muxd`) mode so journal status and doctor reflect only real live roles.
    pub fn retain_two_process_component_instances(&self) -> UpdateResult<usize> {
        let conn = self.conn.lock();
        conn.execute(
            "DELETE FROM component_instances WHERE role IN ('ui_worker', 'cored')",
            [],
        )
        .map_err(db_err("retain_two_process_component_instances"))
    }

    pub fn list_component_instances(&self) -> UpdateResult<Vec<ComponentInstanceRow>> {
        let conn = self.conn.lock();
        let mut stmt = conn
            .prepare(
                "SELECT role, release_id, bootstrap_id, component_hash, build_id, pid, pid_start_identity,
                        exec_generation, protocol_json, writer_epoch, health, tx_id, updated_at
                 FROM component_instances",
            )
            .map_err(db_err("list_component_instances"))?;
        let rows = stmt
            .query_map([], |r| {
                let role_s: String = r.get(0)?;
                let rid_s: Option<String> = r.get(1)?;
                let role = match role_s.as_str() {
                    "shell" => ComponentId::Shell,
                    "ui_worker" => ComponentId::UiWorker,
                    "muxd" => ComponentId::Muxd,
                    "cored" => ComponentId::Cored,
                    _ => ComponentId::Hook,
                };
                Ok(ComponentInstanceRow {
                    role,
                    release_id: rid_s.and_then(|s| ReleaseId::from_hex(&s).ok()),
                    bootstrap_id: r.get(2)?,
                    component_hash: r.get(3)?,
                    build_id: r.get(4)?,
                    pid: r.get::<_, i64>(5)?.max(0) as u32,
                    pid_start_identity: r.get(6)?,
                    exec_generation: r.get::<_, i64>(7)?.max(0) as u64,
                    protocol_json: r.get(8)?,
                    writer_epoch: r.get::<_, i64>(9)?.max(0) as u64,
                    health: r.get(10)?,
                    tx_id: r.get(11)?,
                    updated_at: r.get(12)?,
                })
            })
            .map_err(db_err("list_component_instances"))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(db_err("list_component_instances_row"))?);
        }
        Ok(out)
    }

    pub fn load_deployment(&self) -> UpdateResult<DeploymentRecord> {
        let conn = self.conn.lock();
        load_deployment_in_tx(&conn)
    }

    pub fn save_deployment(&self, dep: &DeploymentRecord) -> UpdateResult<()> {
        let conn = self.conn.lock();
        save_deployment_in_tx(&conn, dep)
    }

    pub fn acquire_lease(&self, lease: &LeaseRow) -> UpdateResult<()> {
        let conn = self.conn.lock();
        upsert_lease_in_tx(&conn, lease)
    }

    pub fn acquire_leases_atomic(&self, leases: &[LeaseRow]) -> UpdateResult<()> {
        if leases.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn.lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_err("begin_acquire_leases_tx"))?;
        for lease in leases {
            upsert_lease_in_tx(&tx, lease)?;
        }
        tx.commit().map_err(db_err("commit_acquire_leases_tx"))?;
        Ok(())
    }

    /// Atomically read the current deployment + live component instances and acquire `PID + start_identity`
    /// leases covering ALL active source runtime-set releases (including mixed components), LKG,
    /// desired/pending releases, `candidate_id`, `extra_target_ids`, and their known archive digests
    /// inside ONE SQLite `BEGIN IMMEDIATE` transaction (R09).
    pub fn acquire_source_and_candidate_leases_atomic(
        &self,
        tx_id: &str,
        candidate_id: Option<ReleaseId>,
        extra_target_ids: &[String],
        role: &str,
        kind: &str,
    ) -> UpdateResult<LeaseGuard<'_>> {
        let mut conn = self.conn.lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_err("begin_source_cand_leases_tx"))?;
        let dep = load_deployment_in_tx(&tx)?;
        let instances = query_component_instances_in_tx(&tx)?;
        let all_releases = query_releases_in_tx(
            &tx,
            "SELECT release_id, channel, version, build, release_tag, payload_digest,
                    archive_digest, tree_sha256, state, verified_at, last_healthy_at,
                    last_error_code, last_error_message
             FROM releases",
        )?;

        let mut target_ids: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for set in [
            dep.current_runtime_set.as_ref(),
            dep.last_known_good_set.as_ref(),
        ]
        .into_iter()
        .flatten()
        {
            for r in [
                set.shell_release.as_deref(),
                set.worker_release.as_deref(),
                set.muxd_release.as_deref(),
                set.cored_release.as_deref(),
                set.hook_release.as_deref(),
            ]
            .into_iter()
            .flatten()
            {
                if ReleaseId::from_hex(r).is_ok() {
                    target_ids.insert(r.to_string());
                }
            }
        }
        if let Some(id) = dep.desired_release_id {
            target_ids.insert(id.to_hex());
        }
        if let Some(id) = dep.pending_shell_release_id {
            target_ids.insert(id.to_hex());
        }
        if let Some(id) = dep.status_meta.shell_code_matched_release_id {
            target_ids.insert(id.to_hex());
        }
        if let Some(ref inst) = dep.installed_bundle_identity {
            if let Some(id) = inst.release_id {
                target_ids.insert(id.to_hex());
            }
        }
        for ci in &instances {
            if let Some(id) = ci.release_id {
                target_ids.insert(id.to_hex());
            }
        }
        if let Some(cand) = candidate_id {
            target_ids.insert(cand.to_hex());
        }
        for extra in extra_target_ids {
            if !extra.trim().is_empty() {
                target_ids.insert(extra.clone());
            }
        }
        // Also pin the archive digests for every pinned ReleaseId so concurrent GC keeps archives too.
        let mut archive_ids: Vec<String> = Vec::new();
        for row in &all_releases {
            if target_ids.contains(&row.release_id.to_hex()) && !row.archive_digest.is_empty() {
                archive_ids.push(row.archive_digest.clone());
            }
        }
        for sha in archive_ids {
            target_ids.insert(sha);
        }

        let owner_pid = std::process::id();
        let owner_start_identity = crate::install::current_pid_start_identity();
        let now = chrono::Utc::now().timestamp();
        let batch_nonce = uuid::Uuid::new_v4();
        let mut lease_ids = Vec::with_capacity(target_ids.len());
        for (idx, target_id) in target_ids.into_iter().enumerate() {
            let lease_id = format!("{kind}-{tx_id}-{batch_nonce}-{idx}");
            upsert_lease_in_tx(
                &tx,
                &LeaseRow {
                    lease_id: lease_id.clone(),
                    tx_id: Some(tx_id.to_string()),
                    role: role.to_string(),
                    target_id,
                    owner_pid,
                    owner_start_identity: owner_start_identity.clone(),
                    heartbeat_epoch: now,
                    kind: kind.to_string(),
                },
            )?;
            lease_ids.push(lease_id);
        }
        tx.commit().map_err(db_err("commit_source_cand_leases_tx"))?;
        drop(conn);
        Ok(LeaseGuard::new(self, lease_ids))
    }

    pub fn release_lease(&self, lease_id: &str) -> UpdateResult<()> {
        let conn = self.conn.lock();
        conn.execute("DELETE FROM leases WHERE lease_id = ?1", params![lease_id])
            .map_err(db_err("release_lease"))?;
        Ok(())
    }

    pub fn release_leases_by_ids(&self, lease_ids: &[String]) -> UpdateResult<usize> {
        if lease_ids.is_empty() {
            return Ok(0);
        }
        let mut conn = self.conn.lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_err("begin_release_leases_tx"))?;
        let mut removed = 0usize;
        for id in lease_ids {
            removed += tx
                .execute("DELETE FROM leases WHERE lease_id = ?1", params![id])
                .map_err(db_err("release_leases_by_ids"))?;
        }
        tx.commit().map_err(db_err("commit_release_leases_tx"))?;
        Ok(removed)
    }

    pub fn refresh_leases_heartbeat(&self, lease_ids: &[String], now_epoch: i64) -> UpdateResult<()> {
        if lease_ids.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn.lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_err("begin_refresh_leases_tx"))?;
        for id in lease_ids {
            tx.execute(
                "UPDATE leases SET heartbeat_epoch = ?2 WHERE lease_id = ?1",
                params![id, now_epoch],
            )
            .map_err(db_err("refresh_leases_heartbeat"))?;
        }
        tx.commit().map_err(db_err("commit_refresh_leases_tx"))?;
        Ok(())
    }

    /// Load a single point-in-time consistent snapshot of all reference-closure roots inside ONE
    /// SQLite transaction for garbage collection (R09).
    pub fn load_gc_snapshot(&self) -> UpdateResult<GcJournalSnapshot> {
        let mut conn = self.conn.lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Deferred)
            .map_err(db_err("begin_gc_snapshot_tx"))?;
        let deployment = load_deployment_in_tx(&tx)?;
        let component_instances = query_component_instances_in_tx(&tx)?;
        let leases = query_leases_in_tx(&tx)?;
        let all_releases = query_releases_in_tx(
            &tx,
            "SELECT release_id, channel, version, build, release_tag, payload_digest,
                    archive_digest, tree_sha256, state, verified_at, last_healthy_at,
                    last_error_code, last_error_message
             FROM releases ORDER BY build DESC, verified_at DESC",
        )?;
        let open_attempts = query_open_attempts_in_tx(&tx)?;
        let mut open_steps = Vec::new();
        for att in &open_attempts {
            open_steps.extend(query_steps_in_tx(&tx, &att.tx_id)?);
        }
        let boot_receipts = query_boot_receipts_in_tx(&tx)?;
        tx.commit().map_err(db_err("commit_gc_snapshot_tx"))?;
        Ok(GcJournalSnapshot {
            deployment,
            component_instances,
            leases,
            all_releases,
            open_attempts,
            open_steps,
            boot_receipts,
        })
    }

    pub fn list_leases(&self) -> UpdateResult<Vec<LeaseRow>> {
        let conn = self.conn.lock();
        let mut stmt = conn
            .prepare(
                "SELECT lease_id, tx_id, role, target_id, owner_pid, owner_start_identity, heartbeat_epoch, kind
                 FROM leases",
            )
            .map_err(db_err("list_leases"))?;
        let rows = stmt
            .query_map([], |r| {
                Ok(LeaseRow {
                    lease_id: r.get(0)?,
                    tx_id: r.get(1)?,
                    role: r.get(2)?,
                    target_id: r.get(3)?,
                    owner_pid: r.get::<_, i64>(4)?.max(0) as u32,
                    owner_start_identity: r.get(5)?,
                    heartbeat_epoch: r.get(6)?,
                    kind: r.get(7)?,
                })
            })
            .map_err(db_err("list_leases"))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(db_err("list_leases_row"))?);
        }
        Ok(out)
    }

    pub fn record_quarantine(
        &self,
        target_key: &str,
        target_kind: &str,
        stage: ErrorStage,
        reason: &str,
        retry_policy: &str,
    ) -> UpdateResult<QuarantineRow> {
        let conn = self.conn.lock();
        let now = chrono::Utc::now().timestamp();
        conn.execute(
            "INSERT INTO quarantines (target_key, target_kind, stage, reason, failure_count, last_failure_epoch, retry_policy, reviewed_at)
             VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6, NULL)
             ON CONFLICT(target_key) DO UPDATE SET
                stage = excluded.stage,
                reason = excluded.reason,
                failure_count = quarantines.failure_count + 1,
                last_failure_epoch = excluded.last_failure_epoch,
                retry_policy = excluded.retry_policy",
            params![
                target_key,
                target_kind,
                stage.as_str(),
                reason,
                now,
                retry_policy
            ],
        )
        .map_err(db_err("record_quarantine"))?;
        drop(conn);
        self.get_quarantine(target_key)?.ok_or_else(|| {
            UpdateError::new(
                ErrorStage::Journal,
                UpdateErrorCode::Internal,
                "quarantine row missing after upsert",
            )
        })
    }

    pub fn get_quarantine(&self, target_key: &str) -> UpdateResult<Option<QuarantineRow>> {
        let conn = self.conn.lock();
        conn.query_row(
            "SELECT target_key, target_kind, stage, reason, failure_count, last_failure_epoch, retry_policy, reviewed_at
             FROM quarantines WHERE target_key = ?1",
            params![target_key],
            |r| {
                Ok(QuarantineRow {
                    target_key: r.get(0)?,
                    target_kind: r.get(1)?,
                    stage: r.get(2)?,
                    reason: r.get(3)?,
                    failure_count: r.get::<_, i64>(4)?.max(0) as u32,
                    last_failure_epoch: r.get(5)?,
                    retry_policy: r.get(6)?,
                    reviewed_at: r.get(7)?,
                })
            },
        )
        .optional()
        .map_err(db_err("get_quarantine"))
    }

    /// Clear ONLY health-type quarantine on manual retry; security rejections (`reject_digest`)
    /// are NEVER cleared (Doc 07 §11.1).
    pub fn clear_health_quarantine(&self, target_key: &str) -> UpdateResult<bool> {
        let conn = self.conn.lock();
        let n = conn
            .execute(
                "DELETE FROM quarantines WHERE target_key = ?1 AND retry_policy = 'health_retry_budget'",
                params![target_key],
            )
            .map_err(db_err("clear_health_quarantine"))?;
        Ok(n > 0)
    }

    pub fn list_quarantines(&self) -> UpdateResult<Vec<QuarantineRow>> {
        let conn = self.conn.lock();
        let mut stmt = conn
            .prepare(
                "SELECT target_key, target_kind, stage, reason, failure_count, last_failure_epoch, retry_policy, reviewed_at
                 FROM quarantines ORDER BY last_failure_epoch DESC",
            )
            .map_err(db_err("list_quarantines"))?;
        let rows = stmt
            .query_map([], |r| {
                Ok(QuarantineRow {
                    target_key: r.get(0)?,
                    target_kind: r.get(1)?,
                    stage: r.get(2)?,
                    reason: r.get(3)?,
                    failure_count: r.get::<_, i64>(4)?.max(0) as u32,
                    last_failure_epoch: r.get(5)?,
                    retry_policy: r.get(6)?,
                    reviewed_at: r.get(7)?,
                })
            })
            .map_err(db_err("list_quarantines"))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(db_err("list_quarantines_row"))?);
        }
        Ok(out)
    }
}

fn mark_release_healthy_in_tx(
    conn: &Connection,
    release_id: ReleaseId,
    healthy_at: i64,
) -> UpdateResult<()> {
    conn.execute(
        "UPDATE releases
         SET last_healthy_at = CASE
             WHEN last_healthy_at IS NOT NULL THEN MAX(last_healthy_at, ?2)
             ELSE ?2
         END
         WHERE release_id = ?1",
        params![release_id.to_hex(), healthy_at],
    )
    .map_err(db_err("mark_release_healthy"))?;
    Ok(())
}

fn mark_runtime_set_releases_healthy_in_tx(
    conn: &Connection,
    set: &RuntimeSetRecord,
    healthy_at: i64,
) -> UpdateResult<()> {
    for rel_str in [
        set.shell_release.as_deref(),
        set.worker_release.as_deref(),
        set.muxd_release.as_deref(),
        set.cored_release.as_deref(),
        set.hook_release.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        if let Ok(rid) = ReleaseId::from_hex(rel_str) {
            mark_release_healthy_in_tx(conn, rid, healthy_at)?;
        }
    }
    Ok(())
}

fn upsert_lease_in_tx(conn: &Connection, lease: &LeaseRow) -> UpdateResult<()> {
    conn.execute(
        "INSERT INTO leases (lease_id, tx_id, role, target_id, owner_pid, owner_start_identity, heartbeat_epoch, kind)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(lease_id) DO UPDATE SET
            tx_id = excluded.tx_id,
            owner_pid = excluded.owner_pid,
            owner_start_identity = excluded.owner_start_identity,
            heartbeat_epoch = excluded.heartbeat_epoch",
        params![
            lease.lease_id,
            lease.tx_id,
            lease.role,
            lease.target_id,
            lease.owner_pid as i64,
            lease.owner_start_identity,
            lease.heartbeat_epoch,
            lease.kind,
        ],
    )
    .map_err(db_err("acquire_lease"))?;
    Ok(())
}

fn query_releases_in_tx(conn: &Connection, sql: &str) -> UpdateResult<Vec<StoredReleaseRow>> {
    let mut stmt = conn.prepare(sql).map_err(db_err("query_releases"))?;
    let rows = stmt
        .query_map([], |r| {
            let rid_str: String = r.get(0)?;
            let ch_str: String = r.get(1)?;
            let st_str: String = r.get(8)?;
            Ok((
                rid_str,
                ch_str,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, String>(7)?,
                st_str,
                r.get::<_, Option<i64>>(9)?,
                r.get::<_, Option<i64>>(10)?,
                r.get::<_, Option<String>>(11)?,
                r.get::<_, Option<String>>(12)?,
            ))
        })
        .map_err(db_err("query_releases"))?;
    let mut out = Vec::new();
    for item in rows {
        let t = item.map_err(db_err("query_releases_row"))?;
        if let Ok(rid) = ReleaseId::from_hex(&t.0) {
            out.push(StoredReleaseRow {
                release_id: rid,
                channel: ReleaseChannel::parse(&t.1).unwrap_or(ReleaseChannel::Stable),
                version: t.2,
                build: t.3.max(0) as u64,
                release_tag: t.4,
                payload_digest: t.5,
                archive_digest: t.6,
                tree_sha256: t.7,
                state: StoredReleaseState::parse(&t.8),
                verified_at: t.9,
                last_healthy_at: t.10,
                last_error_code: t.11,
                last_error_message: t.12,
            });
        }
    }
    Ok(out)
}

fn query_component_instances_in_tx(conn: &Connection) -> UpdateResult<Vec<ComponentInstanceRow>> {
    let mut stmt = conn
        .prepare(
            "SELECT role, release_id, bootstrap_id, component_hash, build_id, pid, pid_start_identity,
                    exec_generation, protocol_json, writer_epoch, health, tx_id, updated_at
             FROM component_instances",
        )
        .map_err(db_err("list_component_instances"))?;
    let rows = stmt
        .query_map([], |r| {
            let role_s: String = r.get(0)?;
            let rid_s: Option<String> = r.get(1)?;
            let role = match role_s.as_str() {
                "shell" => ComponentId::Shell,
                "ui_worker" => ComponentId::UiWorker,
                "muxd" => ComponentId::Muxd,
                "cored" => ComponentId::Cored,
                _ => ComponentId::Hook,
            };
            Ok(ComponentInstanceRow {
                role,
                release_id: rid_s.and_then(|s| ReleaseId::from_hex(&s).ok()),
                bootstrap_id: r.get(2)?,
                component_hash: r.get(3)?,
                build_id: r.get(4)?,
                pid: r.get::<_, i64>(5)?.max(0) as u32,
                pid_start_identity: r.get(6)?,
                exec_generation: r.get::<_, i64>(7)?.max(0) as u64,
                protocol_json: r.get(8)?,
                writer_epoch: r.get::<_, i64>(9)?.max(0) as u64,
                health: r.get(10)?,
                tx_id: r.get(11)?,
                updated_at: r.get(12)?,
            })
        })
        .map_err(db_err("list_component_instances"))?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r.map_err(db_err("list_component_instances_row"))?);
    }
    Ok(out)
}

fn query_leases_in_tx(conn: &Connection) -> UpdateResult<Vec<LeaseRow>> {
    let mut stmt = conn
        .prepare(
            "SELECT lease_id, tx_id, role, target_id, owner_pid, owner_start_identity, heartbeat_epoch, kind
             FROM leases",
        )
        .map_err(db_err("list_leases"))?;
    let rows = stmt
        .query_map([], |r| {
            Ok(LeaseRow {
                lease_id: r.get(0)?,
                tx_id: r.get(1)?,
                role: r.get(2)?,
                target_id: r.get(3)?,
                owner_pid: r.get::<_, i64>(4)?.max(0) as u32,
                owner_start_identity: r.get(5)?,
                heartbeat_epoch: r.get(6)?,
                kind: r.get(7)?,
            })
        })
        .map_err(db_err("list_leases"))?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r.map_err(db_err("list_leases_row"))?);
    }
    Ok(out)
}

fn query_open_attempts_in_tx(conn: &Connection) -> UpdateResult<Vec<AttemptRow>> {
    let mut stmt = conn
        .prepare(
            "SELECT tx_id, target_release_id, source_runtime_set_id, operation, phase, status,
                    retry_after, created_at, updated_at, error_code, error_context, cleanup_pending
             FROM attempts
             WHERE status IN ('running', 'waiting', 'recovering', 'committed')
                OR cleanup_pending = 1
             ORDER BY created_at ASC",
        )
        .map_err(db_err("list_open_attempts"))?;
    let rows = stmt
        .query_map([], parse_attempt_row)
        .map_err(db_err("list_open_attempts"))?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r.map_err(db_err("list_open_attempts_row"))?);
    }
    Ok(out)
}

fn query_steps_in_tx(conn: &Connection, tx_id: &str) -> UpdateResult<Vec<StepRow>> {
    let mut stmt = conn
        .prepare(
            "SELECT tx_id, step_no, step_kind, intent_json, outcome_json, observed_identity_json, created_at
             FROM steps WHERE tx_id = ?1 ORDER BY step_no ASC",
        )
        .map_err(db_err("list_steps"))?;
    let rows = stmt
        .query_map(params![tx_id], |r| {
            Ok(StepRow {
                tx_id: r.get(0)?,
                step_no: r.get::<_, i64>(1)?.max(0) as u32,
                step_kind: r.get(2)?,
                intent_json: r.get(3)?,
                outcome_json: r.get(4)?,
                observed_identity_json: r.get(5)?,
                created_at: r.get(6)?,
            })
        })
        .map_err(db_err("list_steps"))?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r.map_err(db_err("list_steps_row"))?);
    }
    Ok(out)
}

fn query_boot_receipts_in_tx(conn: &Connection) -> UpdateResult<Vec<BootReceiptRow>> {
    let mut stmt = conn
        .prepare(
            "SELECT tx_id, nonce, release_id, bundle_path, build, tree_sha256,
                    shell_pid, shell_pid_start_identity, verified_at, details_json
             FROM boot_receipts ORDER BY verified_at DESC",
        )
        .map_err(db_err("list_boot_receipts"))?;
    let rows = stmt
        .query_map([], |r| {
            let rid_s: Option<String> = r.get(2)?;
            Ok(BootReceiptRow {
                tx_id: r.get(0)?,
                nonce: r.get(1)?,
                release_id: rid_s.and_then(|s| ReleaseId::from_hex(&s).ok()),
                bundle_path: r.get(3)?,
                build: r.get::<_, i64>(4)?.max(0) as u64,
                tree_sha256: r.get(5)?,
                shell_pid: r.get::<_, i64>(6)?.max(0) as u32,
                shell_pid_start_identity: r.get(7)?,
                verified_at: r.get(8)?,
                details_json: r.get(9)?,
            })
        })
        .map_err(db_err("list_boot_receipts"))?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r.map_err(db_err("list_boot_receipts_row"))?);
    }
    Ok(out)
}

fn upsert_component_instance_in_tx(
    conn: &Connection,
    inst: &ComponentInstanceRow,
) -> UpdateResult<()> {
    conn.execute(
        "INSERT INTO component_instances (
            role, release_id, bootstrap_id, component_hash, build_id, pid, pid_start_identity,
            exec_generation, protocol_json, writer_epoch, health, tx_id, updated_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
         ON CONFLICT(role) DO UPDATE SET
            release_id = excluded.release_id,
            bootstrap_id = excluded.bootstrap_id,
            component_hash = excluded.component_hash,
            build_id = excluded.build_id,
            pid = excluded.pid,
            pid_start_identity = excluded.pid_start_identity,
            exec_generation = excluded.exec_generation,
            protocol_json = excluded.protocol_json,
            writer_epoch = excluded.writer_epoch,
            health = excluded.health,
            tx_id = excluded.tx_id,
            updated_at = excluded.updated_at",
        params![
            inst.role.as_str(),
            inst.release_id.map(|r| r.to_hex()),
            inst.bootstrap_id,
            inst.component_hash,
            inst.build_id,
            inst.pid as i64,
            inst.pid_start_identity,
            inst.exec_generation as i64,
            inst.protocol_json,
            inst.writer_epoch as i64,
            inst.health,
            inst.tx_id,
            inst.updated_at,
        ],
    )
    .map_err(db_err("upsert_component_instance"))?;
    Ok(())
}

fn load_deployment_in_tx(conn: &Connection) -> UpdateResult<DeploymentRecord> {
    let row = conn
        .query_row(
            "SELECT current_runtime_set_json, last_known_good_set_json, installed_bundle_identity_json,
                    desired_release_id, pending_shell_release_id, inflight_tx_id, boot_epoch,
                    high_water_build, high_water_release_id, bootstrap_anchor_json, pending_install_json,
                    deployment_status_meta_json
             FROM deployment WHERE id = 1",
            [],
            |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, i64>(6)?,
                    r.get::<_, i64>(7)?,
                    r.get::<_, Option<String>>(8)?,
                    r.get::<_, Option<String>>(9)?,
                    r.get::<_, Option<String>>(10)?,
                    r.get::<_, Option<String>>(11)?,
                ))
            },
        )
        .optional()
        .map_err(db_err("load_deployment"))?;
    let Some(t) = row else {
        return Ok(DeploymentRecord::default());
    };
    Ok(DeploymentRecord {
        current_runtime_set: t.0.and_then(|s| serde_json::from_str(&s).ok()),
        last_known_good_set: t.1.and_then(|s| serde_json::from_str(&s).ok()),
        installed_bundle_identity: t.2.and_then(|s| serde_json::from_str(&s).ok()),
        desired_release_id: t.3.and_then(|s| ReleaseId::from_hex(&s).ok()),
        pending_shell_release_id: t.4.and_then(|s| ReleaseId::from_hex(&s).ok()),
        inflight_tx_id: t.5,
        boot_epoch: t.6.max(0) as u64,
        high_water_build: t.7.max(0) as u64,
        high_water_release_id: t.8.and_then(|s| ReleaseId::from_hex(&s).ok()),
        bootstrap_anchor: t.9.and_then(|s| serde_json::from_str(&s).ok()),
        pending_install_json: t.10,
        status_meta: t
            .11
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default(),
    })
}

fn save_deployment_in_tx(conn: &Connection, dep: &DeploymentRecord) -> UpdateResult<()> {
    let cur_json = dep
        .current_runtime_set
        .as_ref()
        .and_then(|v| serde_json::to_string(v).ok());
    let lkg_json = dep
        .last_known_good_set
        .as_ref()
        .and_then(|v| serde_json::to_string(v).ok());
    let inst_json = dep
        .installed_bundle_identity
        .as_ref()
        .and_then(|v| serde_json::to_string(v).ok());
    let boot_json = dep
        .bootstrap_anchor
        .as_ref()
        .and_then(|v| serde_json::to_string(v).ok());
    let meta_json = serde_json::to_string(&dep.status_meta).ok();
    conn.execute(
        "INSERT INTO deployment (
            id, current_runtime_set_json, last_known_good_set_json, installed_bundle_identity_json,
            desired_release_id, pending_shell_release_id, inflight_tx_id, boot_epoch,
            high_water_build, high_water_release_id, bootstrap_anchor_json, pending_install_json,
            deployment_status_meta_json
         ) VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
         ON CONFLICT(id) DO UPDATE SET
            current_runtime_set_json = excluded.current_runtime_set_json,
            last_known_good_set_json = excluded.last_known_good_set_json,
            installed_bundle_identity_json = excluded.installed_bundle_identity_json,
            desired_release_id = excluded.desired_release_id,
            pending_shell_release_id = excluded.pending_shell_release_id,
            inflight_tx_id = excluded.inflight_tx_id,
            boot_epoch = excluded.boot_epoch,
            high_water_build = excluded.high_water_build,
            high_water_release_id = excluded.high_water_release_id,
            bootstrap_anchor_json = excluded.bootstrap_anchor_json,
            pending_install_json = excluded.pending_install_json,
            deployment_status_meta_json = excluded.deployment_status_meta_json",
        params![
            cur_json,
            lkg_json,
            inst_json,
            dep.desired_release_id.map(|r| r.to_hex()),
            dep.pending_shell_release_id.map(|r| r.to_hex()),
            dep.inflight_tx_id,
            dep.boot_epoch as i64,
            dep.high_water_build as i64,
            dep.high_water_release_id.map(|r| r.to_hex()),
            boot_json,
            dep.pending_install_json,
            meta_json,
        ],
    )
    .map_err(db_err("save_deployment"))?;
    Ok(())
}

fn parse_attempt_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<AttemptRow> {
    let rid_s: Option<String> = r.get(1)?;
    let op_s: String = r.get(3)?;
    let phase_s: String = r.get(4)?;
    let status_s: String = r.get(5)?;
    let cleanup_pending: i64 = r.get::<_, Option<i64>>(11)?.unwrap_or(0);
    Ok(AttemptRow {
        tx_id: r.get(0)?,
        target_release_id: rid_s.and_then(|s| ReleaseId::from_hex(&s).ok()),
        source_runtime_set_id: r.get(2)?,
        operation: serde_json::from_str(&op_s).unwrap_or(UpdateOperation::Apply),
        phase: serde_json::from_str(&phase_s).unwrap_or(UpdatePhase::Idle),
        status: AttemptStatus::parse(&status_s),
        retry_after: r.get(6)?,
        created_at: r.get(7)?,
        updated_at: r.get(8)?,
        error_code: r.get(9)?,
        error_context: r.get(10)?,
        cleanup_pending: cleanup_pending != 0,
    })
}

fn db_err(op: &'static str) -> impl Fn(rusqlite::Error) -> UpdateError {
    move |e| {
        let code = match &e {
            rusqlite::Error::SqliteFailure(err, _)
                if err.code == rusqlite::ErrorCode::DiskFull =>
            {
                UpdateErrorCode::DiskInsufficient
            }
            rusqlite::Error::SqliteFailure(err, _)
                if err.code == rusqlite::ErrorCode::ReadOnly =>
            {
                UpdateErrorCode::PermissionDenied
            }
            _ => UpdateErrorCode::JournalCorrupted,
        };
        UpdateError::with_source(
            ErrorStage::Journal,
            code,
            format!("journal sqlite error during {op}"),
            e,
        )
    }
}

fn table_has_column(conn: &Connection, table: &str, column: &str) -> UpdateResult<bool> {
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .map_err(db_err("table_info"))?;
    let cols = stmt
        .query_map([], |r| r.get::<_, String>(1))
        .map_err(db_err("table_info_rows"))?;
    for c in cols {
        if c.map_err(db_err("table_info_col"))? == column {
            return Ok(true);
        }
    }
    Ok(false)
}

fn migrate_schema(conn: &Connection) -> UpdateResult<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS meta (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS releases (
            release_id TEXT PRIMARY KEY,
            channel TEXT NOT NULL,
            version TEXT NOT NULL,
            build INTEGER NOT NULL,
            release_tag TEXT NOT NULL,
            payload_digest TEXT NOT NULL,
            archive_digest TEXT NOT NULL,
            tree_sha256 TEXT NOT NULL,
            state TEXT NOT NULL,
            verified_at INTEGER,
            last_healthy_at INTEGER,
            last_error_code TEXT,
            last_error_message TEXT
        );
        CREATE TABLE IF NOT EXISTS attempts (
            tx_id TEXT PRIMARY KEY,
            target_release_id TEXT,
            source_runtime_set_id TEXT,
            operation TEXT NOT NULL,
            phase TEXT NOT NULL,
            status TEXT NOT NULL,
            retry_after INTEGER,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            error_code TEXT,
            error_context TEXT,
            cleanup_pending INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS steps (
            tx_id TEXT NOT NULL,
            step_no INTEGER NOT NULL,
            step_kind TEXT NOT NULL,
            intent_json TEXT NOT NULL,
            outcome_json TEXT,
            observed_identity_json TEXT,
            created_at INTEGER NOT NULL,
            UNIQUE(tx_id, step_no)
        );
        CREATE TABLE IF NOT EXISTS component_instances (
            role TEXT PRIMARY KEY,
            release_id TEXT,
            bootstrap_id TEXT,
            component_hash TEXT NOT NULL,
            build_id TEXT NOT NULL,
            pid INTEGER NOT NULL,
            pid_start_identity TEXT NOT NULL,
            exec_generation INTEGER NOT NULL,
            protocol_json TEXT NOT NULL,
            writer_epoch INTEGER NOT NULL,
            health TEXT NOT NULL,
            tx_id TEXT,
            updated_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS deployment (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            current_runtime_set_json TEXT,
            last_known_good_set_json TEXT,
            installed_bundle_identity_json TEXT,
            desired_release_id TEXT,
            pending_shell_release_id TEXT,
            inflight_tx_id TEXT,
            boot_epoch INTEGER NOT NULL DEFAULT 0,
            high_water_build INTEGER NOT NULL DEFAULT 0,
            high_water_release_id TEXT,
            bootstrap_anchor_json TEXT,
            pending_install_json TEXT,
            deployment_status_meta_json TEXT
        );
        CREATE TABLE IF NOT EXISTS leases (
            lease_id TEXT PRIMARY KEY,
            tx_id TEXT,
            role TEXT NOT NULL,
            target_id TEXT NOT NULL,
            owner_pid INTEGER NOT NULL,
            owner_start_identity TEXT NOT NULL,
            heartbeat_epoch INTEGER NOT NULL,
            kind TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS quarantines (
            target_key TEXT PRIMARY KEY,
            target_kind TEXT NOT NULL,
            stage TEXT NOT NULL,
            reason TEXT NOT NULL,
            failure_count INTEGER NOT NULL,
            last_failure_epoch INTEGER NOT NULL,
            retry_policy TEXT NOT NULL,
            reviewed_at INTEGER
        );
        CREATE TABLE IF NOT EXISTS boot_receipts (
            tx_id TEXT PRIMARY KEY,
            nonce TEXT NOT NULL,
            release_id TEXT,
            bundle_path TEXT NOT NULL,
            build INTEGER NOT NULL,
            tree_sha256 TEXT NOT NULL,
            shell_pid INTEGER NOT NULL,
            shell_pid_start_identity TEXT NOT NULL,
            verified_at INTEGER NOT NULL,
            details_json TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS install_recovery_state (
            tx_id TEXT PRIMARY KEY,
            rollback_attempts INTEGER NOT NULL DEFAULT 0,
            relaunch_attempts INTEGER NOT NULL DEFAULT 0,
            last_error TEXT,
            updated_at INTEGER NOT NULL
        );",
    )
    .map_err(db_err("migrate_schema"))?;

    // Idempotent v1 -> v2 column migrations.
    if !table_has_column(conn, "attempts", "cleanup_pending")? {
        conn.execute(
            "ALTER TABLE attempts ADD COLUMN cleanup_pending INTEGER NOT NULL DEFAULT 0",
            [],
        )
        .map_err(db_err("migrate_v2_attempts_cleanup_pending"))?;
    }
    if !table_has_column(conn, "deployment", "deployment_status_meta_json")? {
        conn.execute(
            "ALTER TABLE deployment ADD COLUMN deployment_status_meta_json TEXT",
            [],
        )
        .map_err(db_err("migrate_v2_deployment_status_meta"))?;
    }
    if !table_has_column(conn, "releases", "last_healthy_at")? {
        conn.execute(
            "ALTER TABLE releases ADD COLUMN last_healthy_at INTEGER",
            [],
        )
        .map_err(db_err("migrate_v2_releases_last_healthy_at"))?;
    }

    let existing_ver: Option<String> = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'schema_version'",
            [],
            |r| r.get(0),
        )
        .optional()
        .map_err(db_err("read_schema_version"))?;
    match existing_ver {
        None => {
            conn.execute(
                "INSERT INTO meta (key, value) VALUES ('schema_version', ?1)",
                params![JOURNAL_SCHEMA_VERSION.to_string()],
            )
            .map_err(db_err("write_schema_version"))?;
        }
        Some(v) => {
            let parsed = v.parse::<u32>().unwrap_or(0);
            if parsed == 0 || parsed > JOURNAL_SCHEMA_VERSION {
                return Err(UpdateError::new(
                    ErrorStage::Journal,
                    UpdateErrorCode::SchemaUnsupported,
                    format!(
                        "unsupported update journal schema version '{v}' (max supported: {JOURNAL_SCHEMA_VERSION})"
                    ),
                ));
            }
            if parsed < JOURNAL_SCHEMA_VERSION {
                conn.execute(
                    "UPDATE meta SET value = ?1 WHERE key = 'schema_version'",
                    params![JOURNAL_SCHEMA_VERSION.to_string()],
                )
                .map_err(db_err("upgrade_schema_version"))?;
            }
        }
    }
    Ok(())
}
