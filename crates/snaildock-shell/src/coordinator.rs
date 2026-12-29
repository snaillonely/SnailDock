//! Tier 1 Shell `UpgradeCoordinator` — the sole runtime upgrade coordinator (Doc 07 §0, §2.1, §7–10).
//!
//! Owns the single `UpdateEngine`, background discovery/download executor, deduplicated transaction
//! lifecycle, live `RuntimeInventory` collection, pure `ActivationPlan` execution, daemon handoffs
//! (`muxd` in-place `execv`, `cored` blue-green `SCM_RIGHTS`), Worker cutover delegation, safe disk
//! bundle sync, restricted installer handoff for ShellRequired restarts, and read-only
//! `UpdateSnapshotDto` push to GPUI Workers.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex as StdMutex};
use std::thread;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use snaildock_domain::{
    ComponentRuntimeDto, DeferredComponentDto, ReleaseSummaryDto, ShellControlRequest,
    ShellControlResponse, ShellRelaunchState, UpdateErrorDto, UpdateOperation, UpdatePhase,
    UpdatePolicyDto, UpdateSnapshotDto, WorkerUpdateAction, CORED_HANDOFF_SCHEMA_VERSION,
    CORED_PROTOCOL_VERSION, HANDOFF_ENVELOPE_SCHEMA_VERSION, HOST_SURFACE_PROTOCOL_VERSION,
    SHELL_ACTIVATION_EPOCH,
};
use snaildock_runtime::CoredClient;
use snaildock_terminal::{MuxClient, MUX_PROTOCOL_VERSION};
use snaildock_update::{
    check_shell_restart_safepoint, current_pid_start_identity, evaluate_deployment_outcome,
    execute_install_request, extract_shell_code_fingerprint, is_app_translocated,
    is_target_parent_writable, read_bundle_plist_meta, read_pid_start_identity, sha256_file_hex,
    shell_code_matches, ActivationPlan, ActivationStep, AttemptRow, AttemptStatus, Cancellation,
    ComponentId, ComponentInstanceRow, DeferredComponentReason, DeploymentStatusInput,
    DeploymentStatusMeta, DiskInventory, ErrorStage, EvaluatedDeploymentStatus, GitHubReleaseSource,
    InstallMode, InstallRequest, JournalFaultPoint, LiveComponentInventory, LocalFileSource,
    ObservedStepProbe, PlanOptions, ProtocolRange, ReleaseCandidate, ReleaseId, ReleaseSource,
    ReqwestTransport, RuntimeCommitBatch, RuntimeInventory, RuntimeSetRecord,
    SystemGitHubTokenProvider, UpdateEngine, UpdateError, UpdateErrorCode, UpdatePolicy,
    UpdateProxy, UpdateResult, VerifiedRelease, UPDATE_ENGINE_SCHEMA_V1,
};

use crate::orchestrator::{PendingWorkerCommitInfo, ShellOrchestrator, WorkerSwapOutcome};

struct CoordinatorState {
    policy: UpdatePolicy,
    proxy: UpdateProxy,
    snapshot: UpdateSnapshotDto,
    available_candidate: Option<ReleaseCandidate>,
    staged_release_id: Option<ReleaseId>,
    active_cancel: Option<Cancellation>,
    active_tx_id: Option<String>,
    active_op: Option<UpdateOperation>,
    active_target: Option<ReleaseId>,
    background_since: Option<Instant>,
    last_check_at: Option<Instant>,
    consecutive_transient_failures: u32,
    next_scheduled_retry_at: Option<Instant>,
}

pub type InstallerHelperSpawner =
    Arc<dyn Fn(&InstallRequest, &Path) -> UpdateResult<(std::process::Child, Option<String>)> + Send + Sync>;

pub type DetachedRelauncherSpawner =
    Arc<dyn Fn(&Path, u32, bool) -> UpdateResult<()> + Send + Sync>;

struct CoordinatorInner {
    engine: Arc<UpdateEngine>,
    orch: ShellOrchestrator,
    remote_source_override: Option<Arc<dyn ReleaseSource>>,
    state: Mutex<CoordinatorState>,
    op_lock: Mutex<()>,
    seq: AtomicU64,
    shutdown: AtomicBool,
    safe_point_retry_in_flight: AtomicBool,
    safe_point_retry_pending: AtomicBool,
    safe_point_retry_runs: AtomicU64,
    installer_helper_override: Mutex<Option<InstallerHelperSpawner>>,
    installer_ack_timeout: Mutex<Duration>,
    detached_relauncher_override: Mutex<Option<DetachedRelauncherSpawner>>,
    /// Programmatic test-only fault hook: simulates losing the RPC ACK immediately after sending
    /// a daemon handoff RPC so `handoff_muxd`/`handoff_cored` must INSPECT before deciding (R08).
    daemon_ack_loss_fault: Mutex<Option<ComponentId>>,
    /// Explicit startup recovery lock-out reason (`RecoveryBlocked` / `RecoveryRequired`, P1-05).
    /// When set (or when authoritative SQLite journal reports `RecoveryRequired`), only read-only
    /// status/doctor queries are permitted; automatic and manual update mutations fail closed.
    recovery_blocked_reason: Mutex<Option<String>>,
    /// Shared process-level `EngineOwnerLock` owned by `run_immortal_shell` so Dual-Window Overlap
    /// Relay can release `engine.lock` cleanly before spawning the replacement Shell while keeping
    /// Old Shell's frozen `NSWindow`s visible on screen (and re-acquire it on candidate failure).
    engine_owner_lock: Mutex<Option<Arc<Mutex<Option<snaildock_update::EngineOwnerLock>>>>>,
    scheduler_wake: (StdMutex<u64>, Condvar),
}

#[derive(Clone)]
pub struct UpgradeCoordinator {
    inner: Arc<CoordinatorInner>,
}

impl UpgradeCoordinator {
    pub fn new(
        engine: Arc<UpdateEngine>,
        orch: ShellOrchestrator,
        policy: UpdatePolicy,
        proxy: UpdateProxy,
    ) -> Self {
        Self::new_with_source(engine, orch, policy, proxy, None)
    }

    pub fn new_with_source(
        engine: Arc<UpdateEngine>,
        orch: ShellOrchestrator,
        policy: UpdatePolicy,
        proxy: UpdateProxy,
        remote_source_override: Option<Arc<dyn ReleaseSource>>,
    ) -> Self {
        let mut initial_snap = engine
            .snapshot_from_journal(1, true)
            .unwrap_or_else(|_| UpdateSnapshotDto {
                schema_version: UPDATE_ENGINE_SCHEMA_V1,
                seq: 1,
                live_probed: true,
                result: "idle".into(),
                ..Default::default()
            });
        if let Err(ref e) = proxy.validate() {
            initial_snap.error = Some(err_to_dto(e));
        }
        let staged_id = engine
            .journal()
            .load_deployment()
            .ok()
            .and_then(|d| d.desired_release_id)
            .filter(|&id| engine.store().release_dir(id).is_dir());

        Self {
            inner: Arc::new(CoordinatorInner {
                engine,
                orch,
                remote_source_override,
                state: Mutex::new(CoordinatorState {
                    policy,
                    proxy,
                    snapshot: initial_snap,
                    available_candidate: None,
                    staged_release_id: staged_id,
                    active_cancel: None,
                    active_tx_id: None,
                    active_op: None,
                    active_target: None,
                    background_since: None,
                    last_check_at: None,
                    consecutive_transient_failures: 0,
                    next_scheduled_retry_at: None,
                }),
                op_lock: Mutex::new(()),
                seq: AtomicU64::new(1),
                shutdown: AtomicBool::new(false),
                safe_point_retry_in_flight: AtomicBool::new(false),
                safe_point_retry_pending: AtomicBool::new(false),
                safe_point_retry_runs: AtomicU64::new(0),
                installer_helper_override: Mutex::new(None),
                installer_ack_timeout: Mutex::new(Duration::from_secs(5)),
                detached_relauncher_override: Mutex::new(None),
                daemon_ack_loss_fault: Mutex::new(None),
                recovery_blocked_reason: Mutex::new(None),
                engine_owner_lock: Mutex::new(None),
                scheduler_wake: (StdMutex::new(0), Condvar::new()),
            }),
        }
    }

    /// Attach the live process's `EngineOwnerLock` handle so Dual-Window Overlap Relay can
    /// hand off single-writer ownership cleanly while keeping Old Shell windows painted.
    pub fn attach_engine_owner_lock(
        &self,
        lock: Arc<Mutex<Option<snaildock_update::EngineOwnerLock>>>,
    ) {
        *self.inner.engine_owner_lock.lock() = Some(lock);
    }

    fn has_engine_owner_lock(&self) -> bool {
        self.inner
            .engine_owner_lock
            .lock()
            .as_ref()
            .is_some_and(|cell| cell.lock().is_some())
    }

    fn release_engine_owner_lock(&self) {
        if let Some(cell) = self.inner.engine_owner_lock.lock().as_ref() {
            let _ = cell.lock().take();
        }
    }

    fn reacquire_engine_owner_lock(&self) -> bool {
        if let Some(cell) = self.inner.engine_owner_lock.lock().as_ref() {
            if let Ok(new_lock) = self.inner.engine.try_acquire_owner_lock() {
                *cell.lock() = Some(new_lock);
                return true;
            }
        }
        false
    }

    /// Called reactively from AppKit (`NSApplicationDidResignActiveNotification`) when SnailDock
    /// moves to the background. Records the transition timestamp and wakes the scheduler so
    /// silent background Shell restart runs promptly (~3s settle instead of polling every 5s).
    pub fn on_app_resigned_active(&self) {
        let should_wake = {
            let mut st = self.inner.state.lock();
            if st.background_since.is_none() {
                st.background_since = Some(Instant::now());
            }
            st.policy.allow_background_shell_restart
                && (st.snapshot.shell_restart_required
                    || st.snapshot.phase == UpdatePhase::WaitingSafe)
        };
        if should_wake {
            self.wake_scheduler();
        }
    }

    /// Called reactively from AppKit (`NSApplicationDidBecomeActiveNotification`) when the user
    /// returns to SnailDock. Immediately cancels any pending background restart countdown.
    pub fn on_app_became_active(&self) {
        self.inner.state.lock().background_since = None;
    }

    #[doc(hidden)]
    pub fn set_installer_helper_override_for_tests(
        &self,
        spawner: Option<InstallerHelperSpawner>,
        ack_timeout: Duration,
    ) {
        *self.inner.installer_helper_override.lock() = spawner;
        *self.inner.installer_ack_timeout.lock() = ack_timeout;
    }

    #[doc(hidden)]
    pub fn set_detached_relauncher_override_for_tests(
        &self,
        spawner: Option<DetachedRelauncherSpawner>,
    ) {
        *self.inner.detached_relauncher_override.lock() = spawner;
    }

    #[doc(hidden)]
    pub fn set_daemon_ack_loss_fault_for_tests(&self, role: Option<ComponentId>) {
        *self.inner.daemon_ack_loss_fault.lock() = role;
    }

    /// Set or clear startup recovery lock-out mode (`P1-05`).
    /// While blocked, read-only diagnostics (`status`, `status_for_tx`, `doctor`) remain available,
    /// while scheduler ticks and manual update mutations fail closed without side effects.
    pub fn set_recovery_blocked(&self, reason: Option<String>) {
        *self.inner.recovery_blocked_reason.lock() = reason;
        let _ = self.refresh_snapshot_from_journal();
    }

    /// Return the active `RecoveryRequired` block reason if startup or authoritative SQLite journal
    /// state requires manual recovery before any update or authority mutation (`P1-05`).
    pub fn recovery_block_reason(&self) -> Option<String> {
        if let Some(explicit) = self.inner.recovery_blocked_reason.lock().clone() {
            return Some(explicit);
        }
        if let Ok(dep) = self.inner.engine.journal().load_deployment() {
            if let Some(reason) = dep.status_meta.recovery_required_reason {
                return Some(reason);
            }
            if let Some(ref raw_pending) = dep.pending_install_json {
                match serde_json::from_str::<snaildock_update::DurableInstallIntent>(raw_pending) {
                    Ok(intent) if !intent.validate_controlled_artifact_paths() => {
                        return Some(
                            "pending_install_json references uncontrolled or unauthorized artifact paths"
                                .into(),
                        );
                    }
                    Err(_) => {
                        return Some("corrupted pending_install_json in deployment journal".into());
                    }
                    _ => {}
                }
            }
        }
        if let Ok(open_rows) = self.inner.engine.journal().list_open_attempts() {
            if let Some(att) = open_rows.into_iter().find(|a| {
                a.status == AttemptStatus::Recovering || a.phase == UpdatePhase::RecoveryRequired
            }) {
                return Some(att.error_context.unwrap_or_else(|| {
                    format!("open attempt {} requires manual recovery", att.tx_id)
                }));
            }
        }
        None
    }

    fn ensure_not_recovery_blocked(&self) -> UpdateResult<()> {
        if let Some(reason) = self.recovery_block_reason() {
            return Err(UpdateError::new(
                ErrorStage::Recover,
                UpdateErrorCode::RecoveryRequired,
                format!("update mutations blocked while manual recovery is required: {reason}"),
            ));
        }
        Ok(())
    }

    pub fn engine(&self) -> &Arc<UpdateEngine> {
        &self.inner.engine
    }

    pub fn snapshot(&self) -> UpdateSnapshotDto {
        self.inner.state.lock().snapshot.clone()
    }

    /// Refresh the coordinator's in-memory snapshot from the authoritative SQLite journal (e.g.
    /// immediately after startup `BootReady` confirmation updates `deployment` and `attempts`).
    pub fn refresh_snapshot_from_journal(&self) -> UpdateSnapshotDto {
        if let Ok(fresh) = self.inner.engine.snapshot_from_journal(0, true) {
            {
                let mut st = self.inner.state.lock();
                if st.active_tx_id.is_none() {
                    st.snapshot.tx_id = fresh.tx_id;
                    st.snapshot.operation = fresh.operation;
                    st.snapshot.phase = fresh.phase;
                    st.snapshot.result = fresh.result;
                    st.snapshot.available_release = fresh.available_release;
                    st.snapshot.staged_release = fresh.staged_release;
                    st.snapshot.installed_release = fresh.installed_release;
                    st.snapshot.desired_release = fresh.desired_release;
                    st.snapshot.shell_restart_required = fresh.shell_restart_required;
                    st.snapshot.bundle_sync_pending = fresh.bundle_sync_pending;
                    st.snapshot.deferred_reason = fresh.deferred_reason;
                    st.snapshot.can_cancel = fresh.can_cancel;
                    st.snapshot.error = fresh.error;
                    st.snapshot.deferred_components = fresh.deferred_components;
                    st.snapshot.partial_compatible = fresh.partial_compatible;
                    st.snapshot.next_action = fresh.next_action;
                }
            }
            self.refresh_runtime_components_in_snapshot();
            return self.publish_snapshot();
        }
        self.snapshot()
    }

    /// Wake the long-term background update scheduler immediately (e.g., after sleep/wake,
    /// network recovery, or explicit user action; Doc 07 §5.1, R11).
    pub fn wake_scheduler(&self) {
        {
            let mut st = self.inner.state.lock();
            st.next_scheduled_retry_at = None;
            st.last_check_at = None;
        }
        let (lock, cvar) = &self.inner.scheduler_wake;
        if let Ok(mut seq) = lock.lock() {
            *seq = seq.wrapping_add(1);
            cvar.notify_all();
        }
    }

    pub fn consecutive_transient_failures(&self) -> u32 {
        self.inner.state.lock().consecutive_transient_failures
    }

    /// Start the periodic background check & safe-point scheduler thread (Doc 07 §5.1, R11).
    pub fn start_background_scheduler(&self) {
        let mut observed_seq = self
            .inner
            .scheduler_wake
            .0
            .lock()
            .map(|g| *g)
            .unwrap_or(0);
        let coord = self.clone();
        let _ = thread::Builder::new()
            .name("shell-update-scheduler".into())
            .spawn(move || {
                // Initial small delay after first window appears (wakes immediately on `wake_scheduler`).
                coord.wait_scheduler_tick(&mut observed_seq, Duration::from_secs(8));
                while !coord.inner.shutdown.load(Ordering::Acquire) {
                    let blocked = coord.recovery_block_reason().is_some()
                        || coord.inner.state.lock().snapshot.phase == UpdatePhase::RecoveryRequired;
                    if blocked {
                        coord.wait_scheduler_tick(&mut observed_seq, Duration::from_secs(5));
                        continue;
                    }
                    let (auto_check, auto_install, allow_bg_restart, interval, last_check, next_retry) = {
                        let st = coord.inner.state.lock();
                        (
                            st.policy.auto_check,
                            st.policy.auto_install,
                            st.policy.allow_background_shell_restart,
                            st.policy.check_interval_secs.max(60),
                            st.last_check_at,
                            st.next_scheduled_retry_at,
                        )
                    };
                    let now = Instant::now();
                    let due = match next_retry {
                        Some(retry_at) => now >= retry_at,
                        None => last_check
                            .is_none_or(|t| t.elapsed() >= Duration::from_secs(interval)),
                    };
                    if auto_check && due && coord.inner.state.lock().active_tx_id.is_none() {
                        match coord.check_sync() {
                            Ok(snap) => {
                                if auto_install && snap.available_release.is_some() {
                                    if coord.prepare_sync().is_ok() {
                                        let _ = coord.apply_sync(None, false);
                                    }
                                }
                            }
                            Err(_) => {}
                        }
                    }

                    // Silent background Shell restart when enabled (`allow_background_shell_restart`,
                    // enabled by default), app is inactive >= 3s, and live safe-point checks pass
                    // (allows background native fullscreen and verified 0600 draft checkpoints;
                    // still blocks active app, modal, IME, drag, fullscreen transition, or
                    // in-flight atomic save).
                    let mut short_poll = false;
                    if allow_bg_restart {
                        let is_active = coord.inner.orch.presenter().is_app_active();
                        let (candidate_due, waiting_safe_due, tracking_bg) = {
                            let mut st = coord.inner.state.lock();
                            if is_active {
                                st.background_since = None;
                                (false, false, false)
                            } else {
                                let since = *st.background_since.get_or_insert_with(Instant::now);
                                let settled = since.elapsed() >= Duration::from_secs(3);
                                let restart_pending =
                                    st.snapshot.shell_restart_required && st.active_tx_id.is_none();
                                let waiting_pending = st.snapshot.phase == UpdatePhase::WaitingSafe
                                    && st.active_tx_id.is_none();
                                (
                                    restart_pending && settled,
                                    waiting_pending && settled,
                                    restart_pending || waiting_pending,
                                )
                            }
                        };
                        if tracking_bg {
                            short_poll = true;
                        }
                        if waiting_safe_due {
                            let _ = coord.apply_sync_automatic();
                        }
                        let should_restart_now = candidate_due
                            || (!is_active
                                && coord.inner.state.lock().snapshot.shell_restart_required
                                && coord.inner.state.lock().active_tx_id.is_none()
                                && coord
                                    .inner
                                    .state
                                    .lock()
                                    .background_since
                                    .is_some_and(|t| t.elapsed() >= Duration::from_secs(3)));
                        if should_restart_now {
                            let act = coord.inner.orch.capture_activity_inventory_fresh(0);
                            if check_shell_restart_safepoint(&act, true).is_none() {
                                let _ = coord.restart_shell_sync(true);
                            }
                        }
                    }

                    let sleep_dur = if short_poll {
                        Duration::from_secs(1)
                    } else {
                        Duration::from_secs(5)
                    };
                    coord.wait_scheduler_tick(&mut observed_seq, sleep_dur);
                }
            });
    }

    fn wait_scheduler_tick(&self, observed_seq: &mut u64, dur: Duration) {
        let (lock, cvar) = &self.inner.scheduler_wake;
        if let Ok(guard) = lock.lock() {
            let (guard, _) = cvar
                .wait_timeout_while(guard, dur, |seq| {
                    *seq == *observed_seq && !self.inner.shutdown.load(Ordering::Acquire)
                })
                .unwrap_or_else(|e| e.into_inner());
            *observed_seq = *guard;
        }
    }

    pub fn shutdown(&self) {
        self.inner.shutdown.store(true, Ordering::SeqCst);
        let (lock, cvar) = &self.inner.scheduler_wake;
        if let Ok(mut seq) = lock.lock() {
            *seq = seq.wrapping_add(1);
            cvar.notify_all();
        }
        let cancel = self.inner.state.lock().active_cancel.clone();
        if let Some(c) = cancel {
            c.cancel();
        }
    }

    fn available_candidate(&self) -> Option<ReleaseCandidate> {
        self.inner.state.lock().available_candidate.clone()
    }

    fn staged_release_id_cached(&self) -> Option<ReleaseId> {
        self.inner.state.lock().staged_release_id
    }

    pub fn safe_point_retry_runs(&self) -> u64 {
        self.inner.safe_point_retry_runs.load(Ordering::Acquire)
    }

    /// Re-evaluate any deferred / pending update when a safe-point changes (e.g., modal dismissed,
    /// IME committed, drag ended, save finished, fullscreen exited). Deduplicates bursty/concurrent
    /// safe-point clears so clearing blockers triggers at most ONE retry run (R06).
    pub fn on_safe_point_changed(&self) {
        if self.recovery_block_reason().is_some() {
            return;
        }
        let should_retry = {
            let st = self.inner.state.lock();
            st.active_tx_id.is_none()
                && matches!(
                    st.snapshot.phase,
                    UpdatePhase::WaitingSafe
                        | UpdatePhase::RuntimeCommitted
                        | UpdatePhase::PartialCompatible
                )
        };
        if !should_retry {
            return;
        }
        if self
            .inner
            .safe_point_retry_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            self.inner
                .safe_point_retry_pending
                .store(true, Ordering::Release);
            return;
        }
        let c = self.clone();
        let _ = thread::Builder::new()
            .name("shell-update-safepoint".into())
            .spawn(move || {
                loop {
                    c.inner
                        .safe_point_retry_pending
                        .store(false, Ordering::Release);
                    // Short coalesce window so simultaneous blocker clears (e.g., modal + IME) merge into 1 retry.
                    thread::sleep(Duration::from_millis(25));
                    let still_eligible = {
                        let st = c.inner.state.lock();
                        st.active_tx_id.is_none()
                            && matches!(
                                st.snapshot.phase,
                                UpdatePhase::WaitingSafe
                                    | UpdatePhase::RuntimeCommitted
                                    | UpdatePhase::PartialCompatible
                            )
                    };
                    if still_eligible && !c.inner.shutdown.load(Ordering::Acquire) {
                        let act = c.inner.orch.capture_activity_inventory_fresh(0);
                        if snaildock_update::check_hot_activity_deferral(&act).is_none() {
                            c.inner
                                .safe_point_retry_runs
                                .fetch_add(1, Ordering::AcqRel);
                            let _ = c.apply_sync(None, false);
                        }
                    }
                    let another_pending = c
                        .inner
                        .safe_point_retry_pending
                        .swap(false, Ordering::AcqRel);
                    let still_waiting = matches!(
                        c.inner.state.lock().snapshot.phase,
                        UpdatePhase::WaitingSafe
                            | UpdatePhase::RuntimeCommitted
                            | UpdatePhase::PartialCompatible
                    );
                    if !another_pending || !still_waiting || c.inner.shutdown.load(Ordering::Acquire) {
                        c.inner
                            .safe_point_retry_in_flight
                            .store(false, Ordering::Release);
                        // Double-check race: if a new trigger arrived right before clearing in_flight, re-arm once.
                        if c.inner
                            .safe_point_retry_pending
                            .swap(false, Ordering::AcqRel)
                            && matches!(
                                c.inner.state.lock().snapshot.phase,
                                UpdatePhase::WaitingSafe
                                    | UpdatePhase::RuntimeCommitted
                                    | UpdatePhase::PartialCompatible
                            )
                            && c.inner
                                .safe_point_retry_in_flight
                                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                                .is_ok()
                        {
                            continue;
                        }
                        break;
                    }
                }
            });
    }

    /// Dispatch a UI Worker intent on a background thread (never blocking Worker RX or AppKit main!).
    pub fn dispatch_worker_action_async(&self, action: WorkerUpdateAction) {
        match action {
            WorkerUpdateAction::SyncPolicy(policy_dto) => {
                self.sync_policy(policy_dto);
                return;
            }
            WorkerUpdateAction::Cancel { tx_id } => {
                let _ = self.cancel(tx_id.as_deref());
                return;
            }
            _ => {}
        }
        let coord = self.clone();
        // Deduplicate rapid multi-window clicks before spawning redundant background threads (R10).
        if matches!(
            action,
            WorkerUpdateAction::Check | WorkerUpdateAction::Prepare | WorkerUpdateAction::Apply
        ) {
            let allowed: &[UpdateOperation] = match action {
                WorkerUpdateAction::Check => &[UpdateOperation::Check],
                WorkerUpdateAction::Prepare => &[UpdateOperation::Prepare, UpdateOperation::Apply],
                WorkerUpdateAction::Apply => &[
                    UpdateOperation::Apply,
                    UpdateOperation::Prepare,
                    UpdateOperation::ImportLocal,
                ],
                _ => &[],
            };
            if self.dedupe_inflight(allowed, None).is_some() {
                return;
            }
        }
        let _ = thread::Builder::new()
            .name("shell-update-action".into())
            .spawn(move || match action {
                WorkerUpdateAction::Check => {
                    let _ = coord.check_sync();
                }
                WorkerUpdateAction::Prepare => {
                    let _ = coord.prepare_sync();
                }
                WorkerUpdateAction::Apply => {
                    let _ = coord.apply_or_prepare_and_apply(false);
                }
                WorkerUpdateAction::Retry { tx_id } => {
                    if let Some(id) = tx_id {
                        let _ = coord.retry_sync(&id);
                    } else {
                        let _ = coord.apply_or_prepare_and_apply(false);
                    }
                }
                WorkerUpdateAction::ReloadUi => {
                    let _ = coord.reload_ui_sync(None);
                }
                WorkerUpdateAction::RestartShell { silent } => {
                    let _ = coord.restart_shell_sync(silent);
                }
                WorkerUpdateAction::Cancel { .. } | WorkerUpdateAction::SyncPolicy(_) => {}
            });
    }

    pub fn sync_policy(&self, dto: UpdatePolicyDto) {
        let should_publish = {
            let mut st = self.inner.state.lock();
            st.policy.auto_check = dto.auto_check;
            st.policy.auto_install = dto.auto_install;
            st.policy.allow_background_shell_restart = dto.allow_background_shell_restart;
            if dto.check_interval_secs >= 60 {
                st.policy.check_interval_secs = dto.check_interval_secs;
            }
            // R11: Never silently fall back an empty/invalid `"custom"` proxy to `System`!
            st.proxy = UpdateProxy::from_mode_and_url(&dto.proxy_mode, &dto.proxy_custom_url);
            match st.proxy.validate() {
                Ok(()) => {
                    if st
                        .snapshot
                        .error
                        .as_ref()
                        .is_some_and(|e| e.code == UpdateErrorCode::ProxyInvalid.as_str())
                    {
                        st.snapshot.error = None;
                    }
                    true
                }
                Err(e) => {
                    st.snapshot.error = Some(err_to_dto(&e));
                    true
                }
            }
        };
        if should_publish {
            self.publish_snapshot();
        }
    }

    /// Synchronous handler for Tier 1 `shell-ctl.sock` CLI requests (Doc 07 §12.2).
    pub fn handle_control_request(&self, req: ShellControlRequest) -> ShellControlResponse {
        match req {
            ShellControlRequest::Status => {
                self.refresh_runtime_components_in_snapshot();
                ShellControlResponse::Snapshot {
                    snapshot: self.snapshot(),
                }
            }
            ShellControlRequest::StatusForTx { tx_id } => match self.snapshot_for_tx(&tx_id) {
                Ok(snapshot) => ShellControlResponse::Snapshot { snapshot },
                Err(e) => err_to_ctl(e),
            },
            ShellControlRequest::UpdateCheck => {
                if let Some(existing) = self.dedupe_inflight(&[UpdateOperation::Check], None) {
                    return ShellControlResponse::Snapshot { snapshot: existing };
                }
                match self.check_sync() {
                    Ok(snapshot) => ShellControlResponse::Snapshot { snapshot },
                    Err(e) => err_to_ctl(e),
                }
            }
            ShellControlRequest::UpdatePrepare => {
                if let Some(existing) = self.dedupe_inflight(
                    &[UpdateOperation::Prepare, UpdateOperation::Apply],
                    self.available_candidate().map(|c| c.release_id),
                ) {
                    return ShellControlResponse::Snapshot { snapshot: existing };
                }
                match self.prepare_sync() {
                    Ok(snapshot) => ShellControlResponse::Snapshot { snapshot },
                    Err(e) => err_to_ctl(e),
                }
            }
            ShellControlRequest::UpdateImportLocal {
                dmg_path,
                envelope_path,
                stage_only,
                explicit_shell_restart,
            } => match self.import_local_sync(
                Path::new(&dmg_path),
                Path::new(&envelope_path),
                stage_only,
                explicit_shell_restart,
            ) {
                Ok(snapshot) => ShellControlResponse::Snapshot { snapshot },
                Err(e) => err_to_ctl(e),
            },
            ShellControlRequest::UpdateApply {
                tx_id,
                explicit_shell_restart,
            } => {
                let target = self
                    .resolve_staged_release_id()
                    .or_else(|| self.available_candidate().map(|c| c.release_id));
                if let Some(existing) = self.dedupe_inflight(
                    &[UpdateOperation::Apply, UpdateOperation::Prepare],
                    target,
                ) {
                    return ShellControlResponse::Snapshot { snapshot: existing };
                }
                match self.apply_or_prepare_and_apply_with_tx(tx_id, explicit_shell_restart) {
                    Ok(snapshot) => ShellControlResponse::Snapshot { snapshot },
                    Err(e) => err_to_ctl(e),
                }
            }
            ShellControlRequest::UpdateRetry { tx_id } => match self.retry_sync(&tx_id) {
                Ok(snapshot) => ShellControlResponse::Snapshot { snapshot },
                Err(e) => err_to_ctl(e),
            },
            ShellControlRequest::UpdateCancel { tx_id } => match self.cancel(tx_id.as_deref()) {
                Ok(snapshot) => ShellControlResponse::Snapshot { snapshot },
                Err(e) => err_to_ctl(e),
            },
            ShellControlRequest::UpdateRestartShell { silent } => {
                match self.restart_shell_sync(silent) {
                    Ok(snapshot) => ShellControlResponse::Snapshot { snapshot },
                    Err(e) => err_to_ctl(e),
                }
            }
            ShellControlRequest::UpdateDoctor => {
                let proxy = self.inner.state.lock().proxy.clone();
                let target = self.inner.orch.resolved_app_bundle();
                match self
                    .inner
                    .engine
                    .doctor_report(target.as_deref(), &proxy, true)
                {
                    Ok(report) => ShellControlResponse::Doctor { report },
                    Err(e) => err_to_ctl(e),
                }
            }
            ShellControlRequest::ReloadUi { tx_id } => match self.reload_ui_sync(tx_id) {
                Ok(snapshot) => ShellControlResponse::Snapshot { snapshot },
                Err(e) => err_to_ctl(e),
            },
        }
    }

    /// If an equivalent operation (and matching target when specified) is ALREADY actively running,
    /// return its in-flight snapshot with the SAME `tx_id` so concurrent CLI or multi-window clicks
    /// merge into ONE transaction instead of duplicating work (R10).
    fn dedupe_inflight(
        &self,
        allowed_ops: &[UpdateOperation],
        target: Option<ReleaseId>,
    ) -> Option<UpdateSnapshotDto> {
        let st = self.inner.state.lock();
        let active_tx = st.active_tx_id.as_ref()?;
        let active_op = st.active_op?;
        if !allowed_ops.contains(&active_op) {
            return None;
        }
        if let (Some(req_t), Some(cur_t)) = (target, st.active_target) {
            if req_t != cur_t {
                return None;
            }
        }
        let mut snap = st.snapshot.clone();
        snap.tx_id = Some(active_tx.clone());
        Some(snap)
    }

    /// Return a transaction-bound snapshot strictly for `tx_id` (R10).
    /// NEVER substitutes a later unrelated transaction's outcome for `tx_id`!
    pub fn snapshot_for_tx(&self, tx_id: &str) -> UpdateResult<UpdateSnapshotDto> {
        {
            let st = self.inner.state.lock();
            if st.active_tx_id.as_deref() == Some(tx_id) {
                let mut snap = st.snapshot.clone();
                snap.tx_id = Some(tx_id.to_string());
                return Ok(snap);
            }
        }
        let att = self
            .inner
            .engine
            .journal()
            .load_attempt(tx_id)?
            .ok_or_else(|| {
                UpdateError::new(
                    ErrorStage::Recover,
                    UpdateErrorCode::NotFound,
                    format!("unknown update tx_id '{tx_id}'"),
                )
            })?;
        let mut snap = self.snapshot();
        snap.tx_id = Some(att.tx_id.clone());
        snap.operation = Some(att.operation);
        snap.phase = att.phase;
        snap.result = att.status.as_str().to_string();
        snap.retry_after_epoch = att.retry_after;
        snap.can_cancel = false;
        snap.error = att.error_code.map(|code| UpdateErrorDto {
            retryable: att.status == AttemptStatus::RetryableFailed,
            code,
            stage: "journal".into(),
            display_message: att.error_context.clone().unwrap_or_default(),
        });
        if att.status == AttemptStatus::Waiting {
            snap.deferred_reason = att.error_context.clone();
        }
        if att.phase == UpdatePhase::FullyApplied && att.status == AttemptStatus::Completed {
            snap.shell_restart_required = false;
            snap.bundle_sync_pending = false;
            snap.partial_compatible = false;
            snap.available_release = None;
            snap.staged_release = None;
            snap.deferred_reason = None;
            snap.next_action = "none".into();
        }
        if let Some(rid) = att.target_release_id {
            if let Ok(Some(row)) = self.inner.engine.journal().get_release(rid) {
                let sum = ReleaseSummaryDto {
                    release_id: row.release_id.to_hex(),
                    channel: row.channel.as_str().to_string(),
                    version: row.version,
                    build: row.build,
                    release_tag: row.release_tag,
                    published_at: None,
                    archive_size: None,
                };
                snap.desired_release = Some(sum);
            }
        }
        Ok(snap)
    }

    pub fn check_sync(&self) -> UpdateResult<UpdateSnapshotDto> {
        let op = self.inner.op_lock.lock();
        self.check_locked(&op)
    }

    fn check_locked(
        &self,
        _op: &parking_lot::MutexGuard<'_, ()>,
    ) -> UpdateResult<UpdateSnapshotDto> {
        self.ensure_not_recovery_blocked()?;
        let tx_id = new_tx_id("chk");
        let cancel = Cancellation::new();
        self.begin_attempt(
            &tx_id,
            UpdateOperation::Check,
            UpdatePhase::Checking,
            None,
            Some(cancel.clone()),
        )?;

        let source = match self.build_remote_source() {
            Ok(s) => s,
            Err(err) => {
                self.fail_attempt(&tx_id, UpdatePhase::Idle, &err);
                return Err(err);
            }
        };
        if cancel.is_cancelled() {
            let err = UpdateError::new(
                ErrorStage::Discover,
                UpdateErrorCode::Cancelled,
                "update check cancelled",
            );
            self.fail_attempt(&tx_id, UpdatePhase::Idle, &err);
            return Err(err);
        }

        let res = self.inner.engine.discover(source.as_ref(), &cancel);
        self.inner.state.lock().last_check_at = Some(Instant::now());

        match res {
            Ok(Some(candidate)) => {
                let summary = candidate_to_summary(&candidate);
                let already_staged = self
                    .inner
                    .engine
                    .open_verified(candidate.release_id)
                    .is_ok();
                let inv = self.collect_runtime_inventory();
                let semver_ge = snaildock_update::compare_dotted_version(
                    &inv.shell.version,
                    &candidate.payload().version,
                )
                .is_ge();
                let already_current = semver_ge
                    && inv.shell.build >= candidate.payload().build
                    && inv
                        .worker
                        .as_ref()
                        .is_some_and(|w| w.build >= candidate.payload().build)
                    && inv
                        .disk
                        .installed_build
                        .is_some_and(|b| b >= candidate.payload().build);

                {
                    let mut st = self.inner.state.lock();
                    st.active_cancel = None;
                    st.active_tx_id = None;
                    st.snapshot.can_cancel = false;
                    if already_current {
                        let staged_superseded = st.snapshot.staged_release.as_ref().is_some_and(|s| {
                            snaildock_update::compare_dotted_version(&inv.shell.version, &s.version)
                                .is_ge()
                                && inv.shell.build >= s.build
                                && inv
                                    .worker
                                    .as_ref()
                                    .is_some_and(|w| w.build >= s.build)
                                && inv
                                    .disk
                                    .installed_build
                                    .is_some_and(|b| b >= s.build)
                        });
                        st.available_candidate = None;
                        st.snapshot.phase = UpdatePhase::Idle;
                        st.snapshot.result = "already_latest".into();
                        st.snapshot.available_release = None;
                        if staged_superseded {
                            st.staged_release_id = None;
                            st.snapshot.staged_release = None;
                        }
                        st.snapshot.error = None;
                    } else {
                        st.available_candidate = Some(candidate.clone());
                        if already_staged {
                            st.staged_release_id = Some(candidate.release_id);
                            st.snapshot.staged_release = Some(summary.clone());
                            st.snapshot.phase = UpdatePhase::Ready;
                            st.snapshot.result = "downloaded_waiting_activation".into();
                        } else {
                            st.snapshot.phase = UpdatePhase::Idle;
                            st.snapshot.result = "available".into();
                        }
                        st.snapshot.available_release = Some(summary);
                        st.snapshot.error = None;
                    }
                }
                self.finish_attempt(&tx_id, AttemptStatus::Completed, None)?;
                Ok(self.publish_snapshot())
            }
            Ok(None) => {
                let inv = self.collect_runtime_inventory();
                {
                    let mut st = self.inner.state.lock();
                    let staged_superseded = st.snapshot.staged_release.as_ref().is_some_and(|s| {
                        snaildock_update::compare_dotted_version(&inv.shell.version, &s.version)
                            .is_ge()
                            && inv.shell.build >= s.build
                            && inv.worker.as_ref().is_some_and(|w| w.build >= s.build)
                            && inv
                                .disk
                                .installed_build
                                .is_some_and(|b| b >= s.build)
                    });
                    st.active_cancel = None;
                    st.active_tx_id = None;
                    st.available_candidate = None;
                    st.snapshot.phase = UpdatePhase::Idle;
                    st.snapshot.result = "already_latest".into();
                    st.snapshot.available_release = None;
                    if staged_superseded {
                        st.staged_release_id = None;
                        st.snapshot.staged_release = None;
                    }
                    st.snapshot.can_cancel = false;
                    st.snapshot.error = None;
                }
                self.finish_attempt(&tx_id, AttemptStatus::Completed, None)?;
                Ok(self.publish_snapshot())
            }
            Err(err) => {
                // Doc 07 §5.1: check failure does NOT clear last-known candidate or active/installed!
                self.fail_attempt(&tx_id, UpdatePhase::Idle, &err);
                Err(err)
            }
        }
    }

    pub fn prepare_sync(&self) -> UpdateResult<UpdateSnapshotDto> {
        let op = self.inner.op_lock.lock();
        self.prepare_locked_with_tx(&op, None)
    }

    fn prepare_locked_with_tx(
        &self,
        op: &parking_lot::MutexGuard<'_, ()>,
        tx_id_opt: Option<&str>,
    ) -> UpdateResult<UpdateSnapshotDto> {
        self.ensure_not_recovery_blocked()?;
        let candidate = match self.available_candidate() {
            Some(c) => c,
            None => {
                let check_snap = self.check_locked(op)?;
                match self.available_candidate() {
                    Some(c) => c,
                    None => return Ok(check_snap),
                }
            }
        };

        // Deduplicate: if this exact candidate is already verified and staged, return Ready without
        // re-downloading or duplicating ReleaseStore writes.
        if self.staged_release_id_cached() == Some(candidate.release_id) {
            if let Ok(verified) = self.inner.engine.open_verified(candidate.release_id) {
                let summary = verified_to_summary(&verified);
                {
                    let mut st = self.inner.state.lock();
                    st.staged_release_id = Some(verified.id());
                    st.active_cancel = None;
                    st.active_tx_id = None;
                    st.snapshot.phase = UpdatePhase::Ready;
                    st.snapshot.result = "ready".into();
                    st.snapshot.staged_release = Some(summary.clone());
                    st.snapshot.desired_release = Some(summary);
                    st.snapshot.downloaded_bytes = verified.payload().archive.size;
                    st.snapshot.expected_bytes = verified.payload().archive.size;
                    st.snapshot.can_cancel = false;
                    st.snapshot.error = None;
                }
                return Ok(self.publish_snapshot());
            }
        }

        let tx_id = tx_id_opt
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| new_tx_id("prep"));
        let cancel = Cancellation::new();
        self.begin_attempt(
            &tx_id,
            UpdateOperation::Prepare,
            UpdatePhase::Downloading,
            Some(candidate.release_id),
            Some(cancel.clone()),
        )?;

        let source = match self.build_remote_source() {
            Ok(s) => s,
            Err(err) => {
                self.fail_attempt(&tx_id, UpdatePhase::Idle, &err);
                return Err(err);
            }
        };
        if cancel.is_cancelled() {
            let err = UpdateError::new(
                ErrorStage::Download,
                UpdateErrorCode::Cancelled,
                "release prepare cancelled",
            );
            self.fail_attempt(&tx_id, UpdatePhase::Idle, &err);
            return Err(err);
        }

        let expected_size = candidate.payload().archive.size;
        {
            let mut st = self.inner.state.lock();
            st.snapshot.downloaded_bytes = 0;
            st.snapshot.expected_bytes = expected_size;
            st.snapshot.can_cancel = true;
        }
        self.publish_snapshot();

        let coord_prog = self.clone();
        let mut last_push = Instant::now() - Duration::from_secs(1);
        let res = self.inner.engine.prepare(
            source.as_ref(),
            &candidate,
            &tx_id,
            &cancel,
            |prog| {
                let done = prog.downloaded_bytes >= prog.expected_bytes;
                if done || last_push.elapsed() >= Duration::from_millis(180) {
                    last_push = Instant::now();
                    {
                        let mut st = coord_prog.inner.state.lock();
                        st.snapshot.phase = if done {
                            UpdatePhase::Verifying
                        } else {
                            UpdatePhase::Downloading
                        };
                        st.snapshot.downloaded_bytes = prog.downloaded_bytes;
                        st.snapshot.expected_bytes = prog.expected_bytes;
                    }
                    coord_prog.publish_snapshot();
                }
            },
        );

        match res {
            Ok(verified) => {
                // Persist `desired_release_id` durably BEFORE prepare's download lease drops so
                // concurrent GC never collects the newly verified staged release (R09).
                if let Ok(mut dep) = self.inner.engine.journal().load_deployment() {
                    dep.desired_release_id = Some(verified.id());
                    let _ = self.inner.engine.journal().save_deployment(&dep);
                }
                let summary = verified_to_summary(&verified);
                {
                    let mut st = self.inner.state.lock();
                    st.staged_release_id = Some(verified.id());
                    st.active_cancel = None;
                    st.active_tx_id = None;
                    st.snapshot.phase = UpdatePhase::Ready;
                    st.snapshot.result = "ready".into();
                    st.snapshot.staged_release = Some(summary.clone());
                    st.snapshot.desired_release = Some(summary);
                    st.snapshot.downloaded_bytes = verified.payload().archive.size;
                    st.snapshot.expected_bytes = verified.payload().archive.size;
                    st.snapshot.can_cancel = false;
                    st.snapshot.error = None;
                }
                self.finish_attempt(&tx_id, AttemptStatus::Completed, None)?;
                Ok(self.publish_snapshot())
            }
            Err(err) => {
                self.fail_attempt(&tx_id, UpdatePhase::Idle, &err);
                Err(err)
            }
        }
    }

    /// Unified local import (`snaildock update import-local <dmg> <envelope>` / `hot_upgrade_macos.sh`).
    /// Runs the EXACT same `LocalFileSource` -> `UpdateEngine::prepare` -> `apply` path as GitHub!
    pub fn import_local_sync(
        &self,
        dmg_path: &Path,
        envelope_path: &Path,
        stage_only: bool,
        explicit_shell_restart: bool,
    ) -> UpdateResult<UpdateSnapshotDto> {
        let op = self.inner.op_lock.lock();
        self.ensure_not_recovery_blocked()?;
        let tx_id = new_tx_id("local");
        let cancel = Cancellation::new();
        let src = LocalFileSource::new(dmg_path, envelope_path);

        self.begin_attempt(
            &tx_id,
            UpdateOperation::ImportLocal,
            UpdatePhase::Verifying,
            None,
            Some(cancel.clone()),
        )?;
        let candidate = match self.inner.engine.discover(&src, &cancel) {
            Ok(Some(c)) => c,
            Ok(None) => {
                let err = UpdateError::new(
                    ErrorStage::Discover,
                    UpdateErrorCode::InvalidEnvelope,
                    "local source produced no candidate",
                );
                self.fail_attempt(&tx_id, UpdatePhase::Idle, &err);
                return Err(err);
            }
            Err(e) => {
                self.fail_attempt(&tx_id, UpdatePhase::Idle, &e);
                return Err(e);
            }
        };
        // Bind discovered candidate ReleaseId to this attempt immediately so `retry(tx_id)` and
        // `status_for_tx(tx_id)` remain strictly bound to the exact original target (R10)!
        if let Ok(Some(mut att)) = self.inner.engine.journal().load_attempt(&tx_id) {
            att.target_release_id = Some(candidate.release_id);
            att.updated_at = chrono::Utc::now().timestamp();
            let _ = self.inner.engine.journal().save_attempt(&att);
        }
        self.inner.state.lock().active_target = Some(candidate.release_id);
        let staged = match self
            .inner
            .engine
            .prepare(&src, &candidate, &tx_id, &cancel, |_| {})
        {
            Ok(v) => {
                // Durably pin `desired_release_id` before releasing prepare leases so `stage_only`
                // and GC never drop the newly staged local candidate (R09).
                if let Ok(mut dep) = self.inner.engine.journal().load_deployment() {
                    dep.desired_release_id = Some(v.id());
                    let _ = self.inner.engine.journal().save_deployment(&dep);
                }
                let summary = verified_to_summary(&v);
                {
                    let mut st = self.inner.state.lock();
                    st.staged_release_id = Some(v.id());
                    st.active_cancel = None;
                    st.active_tx_id = None;
                    st.snapshot.phase = UpdatePhase::Ready;
                    st.snapshot.result = "verified".into();
                    st.snapshot.staged_release = Some(summary.clone());
                    st.snapshot.desired_release = Some(summary);
                    st.snapshot.can_cancel = false;
                    st.snapshot.error = None;
                }
                self.finish_attempt(&tx_id, AttemptStatus::Completed, None)?;
                self.publish_snapshot();
                v
            }
            Err(e) => {
                self.fail_attempt(&tx_id, UpdatePhase::Idle, &e);
                return Err(e);
            }
        };

        if stage_only {
            return Ok(self.snapshot());
        }
        self.apply_verified_release_locked(&op, Some(tx_id), staged.id(), explicit_shell_restart)
    }

    pub fn apply_or_prepare_and_apply(&self, explicit_shell_restart: bool) -> UpdateResult<UpdateSnapshotDto> {
        self.apply_or_prepare_and_apply_with_tx(None, explicit_shell_restart)
    }

    pub fn apply_or_prepare_and_apply_with_tx(
        &self,
        tx_id_opt: Option<String>,
        explicit_shell_restart: bool,
    ) -> UpdateResult<UpdateSnapshotDto> {
        let op = self.inner.op_lock.lock();
        self.apply_or_prepare_and_apply_locked(&op, tx_id_opt, explicit_shell_restart)
    }

    fn apply_or_prepare_and_apply_locked(
        &self,
        op: &parking_lot::MutexGuard<'_, ()>,
        tx_id_opt: Option<String>,
        explicit_shell_restart: bool,
    ) -> UpdateResult<UpdateSnapshotDto> {
        // Use ONE stable `tx_id` across both `prepare` and `apply` so CLI/UI/journal track ONE
        // single user request end-to-end (R10)!
        let unified_tx_id = tx_id_opt
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| new_tx_id("apply"));
        if self.resolve_staged_release_id().is_none() {
            let prep_snap = self.prepare_locked_with_tx(op, Some(&unified_tx_id))?;
            if self.resolve_staged_release_id().is_none() {
                // Discovery completed cleanly with no newer release available.
                return Ok(prep_snap);
            }
        }
        self.apply_locked(op, Some(unified_tx_id), explicit_shell_restart)
    }

    pub fn apply_sync(
        &self,
        tx_id_opt: Option<String>,
        explicit_shell_restart: bool,
    ) -> UpdateResult<UpdateSnapshotDto> {
        let op = self.inner.op_lock.lock();
        self.apply_locked(&op, tx_id_opt, explicit_shell_restart)
    }

    fn apply_sync_automatic(&self) -> UpdateResult<UpdateSnapshotDto> {
        let op = self.inner.op_lock.lock();
        let Some(release_id) = self.resolve_staged_release_id() else {
            return Err(UpdateError::new(
                ErrorStage::Plan,
                UpdateErrorCode::NotFound,
                "no verified staged release available to apply",
            ));
        };
        self.apply_verified_release_locked_with_mode(&op, None, release_id, false, true)
    }

    fn apply_locked(
        &self,
        op: &parking_lot::MutexGuard<'_, ()>,
        tx_id_opt: Option<String>,
        explicit_shell_restart: bool,
    ) -> UpdateResult<UpdateSnapshotDto> {
        let Some(release_id) = self.resolve_staged_release_id() else {
            return Err(UpdateError::new(
                ErrorStage::Plan,
                UpdateErrorCode::NotFound,
                "no verified staged release available to apply",
            ));
        };
        self.apply_verified_release_locked_with_mode(
            op,
            tx_id_opt,
            release_id,
            explicit_shell_restart,
            false,
        )
    }

    fn apply_verified_release_locked(
        &self,
        op: &parking_lot::MutexGuard<'_, ()>,
        tx_id_opt: Option<String>,
        release_id: ReleaseId,
        explicit_shell_restart: bool,
    ) -> UpdateResult<UpdateSnapshotDto> {
        self.apply_verified_release_locked_with_mode(
            op,
            tx_id_opt,
            release_id,
            explicit_shell_restart,
            false,
        )
    }

    fn apply_verified_release_locked_with_mode(
        &self,
        op: &parking_lot::MutexGuard<'_, ()>,
        tx_id_opt: Option<String>,
        release_id: ReleaseId,
        explicit_shell_restart: bool,
        automatic: bool,
    ) -> UpdateResult<UpdateSnapshotDto> {
        self.ensure_not_recovery_blocked()?;
        let tx_id = tx_id_opt
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| new_tx_id("apply"));

        // Atomically acquire `PID + start_identity` leases covering candidate + ALL source
        // runtime-set releases (including mixed components & standby) + archives BEFORE opening
        // and verifying the candidate from `ReleaseStore` (R09).
        let (verified, tx_leases) = self.inner.engine.open_verified_with_lease(
            release_id,
            &tx_id,
            "coordinator",
            "activation",
        )?;

        // Check health quarantine budget (3 consecutive attributable crashes stops automatic retry).
        if let Some(q) = self
            .inner
            .engine
            .journal()
            .get_quarantine(&release_id.to_hex())?
        {
            if q.retry_policy == "reject_digest" {
                return Err(UpdateError::new(
                    ErrorStage::Trust,
                    UpdateErrorCode::InvalidSignature,
                    format!("release permanently rejected: {}", q.reason),
                ));
            }
            if q.retry_policy == "health_retry_budget" && q.failure_count >= 3 {
                return Err(UpdateError::new(
                    ErrorStage::Observe,
                    UpdateErrorCode::CandidateCrash,
                    format!(
                        "release paused after {} consecutive health failures ({}); run `snaildock update retry {tx_id}` to retry explicitly",
                        q.failure_count, q.reason
                    ),
                ));
            }
        }

        self.begin_attempt(
            &tx_id,
            UpdateOperation::Apply,
            UpdatePhase::Preparing,
            Some(release_id),
            None,
        )?;

        let inventory = self.collect_runtime_inventory();
        let plan = self.inner.engine.plan(
            &verified,
            &inventory,
            PlanOptions {
                explicit_shell_restart,
                automatic,
            },
        );

        if let Err(err) = self.inner.engine.journal().record_step_intent(
            &tx_id,
            1,
            "plan",
            &serde_json::to_value(&plan).unwrap_or_default(),
        ) {
            self.fail_attempt(&tx_id, UpdatePhase::Ready, &err);
            return Err(err);
        }
        let _ = self.inner.engine.journal().record_step_outcome(
            &tx_id,
            1,
            &serde_json::json!({"ok": true}),
            None,
        );

        match plan {
            ActivationPlan::Noop { reason } => {
                let status_meta = DeploymentStatusMeta {
                    deferred_components: Vec::new(),
                    bundle_sync_pending: false,
                    bundle_sync_error: None,
                    waiting_safe_reason: None,
                    recovery_required_reason: None,
                    has_managed_disk_bundle: inventory.disk.target_bundle_path.is_some(),
                    shell_code_matched_release_id: Some(verified.id()),
                };
                // Durably record measured component instances + runtime set + installed bundle
                // identity so offline `snapshot_from_journal` & `doctor_report` agree on FullyApplied!
                let _ = self.commit_runtime_set_atomic_with_status(
                    &tx_id,
                    &verified,
                    None,
                    false,
                    UpdatePhase::FullyApplied,
                    AttemptStatus::Completed,
                    Some(status_meta),
                    Some(reason.clone()),
                );
                if let Ok(mut dep) = self.inner.engine.journal().load_deployment() {
                    dep.pending_shell_release_id = None;
                    if let (Some(path), Some(tree)) = (
                        inventory.disk.target_bundle_path.as_ref(),
                        inventory.disk.installed_tree_sha256.as_ref(),
                    ) {
                        if tree == &verified.payload().bundle.tree_sha256 {
                            dep.installed_bundle_identity =
                                Some(snaildock_update::InstalledBundleIdentity {
                                    path: path.clone(),
                                    bundle_id: verified.payload().bundle_id.clone(),
                                    version: verified.version().to_string(),
                                    build: verified.build(),
                                    tree_sha256: tree.clone(),
                                    release_id: Some(verified.id()),
                                    bootstrap_id: None,
                                    verified_at: chrono::Utc::now().timestamp(),
                                });
                        }
                    }
                    let _ = self.inner.engine.journal().save_deployment(&dep);
                }
                {
                    let mut st = self.inner.state.lock();
                    st.active_tx_id = None;
                    st.active_cancel = None;
                    st.available_candidate = None;
                    st.staged_release_id = None;
                    st.snapshot.phase = UpdatePhase::FullyApplied;
                    st.snapshot.result = "noop".into();
                    st.snapshot.next_action = "none".into();
                    st.snapshot.available_release = None;
                    st.snapshot.staged_release = None;
                    st.snapshot.partial_compatible = false;
                    st.snapshot.bundle_sync_pending = false;
                    st.snapshot.shell_restart_required = false;
                    st.snapshot.deferred_components.clear();
                    st.snapshot.deferred_reason = Some(reason);
                    st.snapshot.can_cancel = false;
                    st.snapshot.error = None;
                }
                self.finish_attempt(&tx_id, AttemptStatus::Completed, None)?;
                self.refresh_runtime_components_in_snapshot();
                Ok(self.publish_snapshot())
            }
            ActivationPlan::Reject { reason } => {
                let err = UpdateError::new(
                    ErrorStage::Plan,
                    UpdateErrorCode::ProtocolIncompatible,
                    reason,
                );
                self.fail_attempt(&tx_id, UpdatePhase::Ready, &err);
                Err(err)
            }
            ActivationPlan::Deferred {
                reason,
                unblock_condition,
            } => {
                let msg = format!("{reason} ({unblock_condition})");
                if let Ok(mut dep) = self.inner.engine.journal().load_deployment() {
                    dep.status_meta.waiting_safe_reason = Some(msg.clone());
                    dep.status_meta.has_managed_disk_bundle =
                        inventory.disk.target_bundle_path.is_some();
                    let _ = self.inner.engine.journal().save_deployment(&dep);
                }
                let eval = self.evaluate_live_status(
                    &inventory,
                    &verified,
                    false,
                    false,
                    &[],
                    None,
                    Some(msg.clone()),
                    None,
                    false,
                    false,
                );
                {
                    let mut st = self.inner.state.lock();
                    st.active_tx_id = None;
                    st.active_cancel = None;
                    apply_evaluated_to_snapshot(&mut st.snapshot, &eval);
                    st.snapshot.can_cancel = false;
                    st.snapshot.error = None;
                }
                self.finish_attempt(&tx_id, AttemptStatus::Waiting, Some(&msg))?;
                self.refresh_runtime_components_in_snapshot();
                Ok(self.publish_snapshot())
            }
            ActivationPlan::RestartShell { reason, .. } => {
                // Persist pending_shell_release_id and enter AwaitingShellRestart.
                let mut dep = match self.inner.engine.journal().load_deployment() {
                    Ok(d) => d,
                    Err(e) => {
                        self.fail_attempt(&tx_id, UpdatePhase::Ready, &e);
                        return Err(e);
                    }
                };
                dep.pending_shell_release_id = Some(release_id);
                dep.status_meta.waiting_safe_reason = None;
                dep.status_meta.has_managed_disk_bundle =
                    inventory.disk.target_bundle_path.is_some();
                if let Err(e) = self.inner.engine.journal().save_deployment(&dep) {
                    self.fail_attempt(&tx_id, UpdatePhase::Ready, &e);
                    return Err(e);
                }
                {
                    let mut st = self.inner.state.lock();
                    st.active_tx_id = None;
                    st.active_cancel = None;
                    st.snapshot.phase = UpdatePhase::AwaitingShellRestart;
                    st.snapshot.result = "awaiting_shell_restart".into();
                    st.snapshot.next_action = "restart_shell".into();
                    st.snapshot.shell_restart_required = true;
                    st.snapshot.deferred_reason = Some(reason.clone());
                    st.snapshot.can_cancel = false;
                    st.snapshot.error = None;
                }
                self.finish_attempt(&tx_id, AttemptStatus::Waiting, Some(&reason))?;
                self.refresh_runtime_components_in_snapshot();
                let snap = self.publish_snapshot();
                if explicit_shell_restart {
                    return self.restart_shell_locked(op, false);
                }
                Ok(snap)
            }
            ActivationPlan::Hot {
                ordered_steps,
                deferred_components,
                deferred_reasons,
                shell_restart_after_sync,
                ..
            } => {
                let hot_snap = self.execute_hot_plan(
                    &tx_id,
                    &verified,
                    tx_leases,
                    &inventory,
                    &ordered_steps,
                    &deferred_components,
                    &deferred_reasons,
                    shell_restart_after_sync,
                    explicit_shell_restart,
                )?;
                if explicit_shell_restart
                    && !hot_snap.bundle_sync_pending
                    && hot_snap.phase != UpdatePhase::RecoveryRequired
                {
                    return self.restart_shell_locked(op, false);
                }
                Ok(hot_snap)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_hot_plan(
        &self,
        tx_id: &str,
        verified: &VerifiedRelease,
        tx_leases: snaildock_update::LeaseGuard<'_>,
        inventory: &RuntimeInventory,
        steps: &[ActivationStep],
        plan_deferred_components: &[ComponentId],
        plan_deferred_reasons: &[DeferredComponentReason],
        shell_restart_after_sync: bool,
        explicit_shell_restart: bool,
    ) -> UpdateResult<UpdateSnapshotDto> {
        let mut step_no = 2u32;
        let source_set_id = self
            .inner
            .engine
            .journal()
            .load_deployment()
            .ok()
            .and_then(|d| d.current_runtime_set.map(|s| s.set_id));

        // Propagate planner deferred non-Shell roles & reasons through execution & snapshot (R07).
        let mut deferred_non_shell: Vec<DeferredComponentDto> = plan_deferred_reasons
            .iter()
            .filter(|d| d.component != ComponentId::Shell)
            .map(|d| DeferredComponentDto {
                role: d.component.as_str().to_string(),
                reason: d.reason.clone(),
            })
            .collect();
        for cid in plan_deferred_components {
            if *cid != ComponentId::Shell
                && !deferred_non_shell.iter().any(|d| d.role == cid.as_str())
            {
                deferred_non_shell.push(DeferredComponentDto {
                    role: cid.as_str().to_string(),
                    reason: format!("compatible previous {} generation deferred by planner", cid.as_str()),
                });
            }
        }

        // 1. Daemon preflights (read-only) before mutating anything.
        for step in steps {
            if let ActivationStep::PreflightDaemon { component } = step {
                let bin = verified.component_path(*component);
                let iso_dir = self
                    .inner
                    .engine
                    .store()
                    .staging_dir()
                    .join(format!("preflight-{tx_id}"));
                let _ = fs::create_dir_all(&iso_dir);
                let pf = self
                    .inner
                    .engine
                    .adapter()
                    .probe_component_release_info(&bin, &iso_dir);
                let _ = fs::remove_dir_all(&iso_dir);
                if let Err(err) = pf {
                    let wrapped = UpdateError::new(
                        ErrorStage::Activate,
                        UpdateErrorCode::DaemonPreflightFailed,
                        format!("{} preflight failed: {err}", component.as_str()),
                    );
                    self.fail_attempt(tx_id, UpdatePhase::Ready, &wrapped);
                    return Err(wrapped);
                }
            }
        }

        // 2. Warm Shadow UI Worker BEFORE touching daemons (Doc 07 §9.1 step 1-2: avoid changing
        // daemons only to discover UI fails to boot!).
        let mut warmed_shadow = None;
        if steps.contains(&ActivationStep::WarmShadowWorker) {
            self.set_phase(UpdatePhase::Preparing, "warming_shadow");
            let worker_bin = verified.component_path(ComponentId::UiWorker);
            match self.inner.orch.spawn_and_warm_shadow_worker(
                tx_id,
                &worker_bin,
                verified.version(),
            ) {
                Ok(shadow) => warmed_shadow = Some(shadow),
                Err(err) => {
                    let wrapped = UpdateError::new(
                        ErrorStage::Activate,
                        UpdateErrorCode::ShadowTimeout,
                        format!("shadow worker warmup failed (original UI unaffected): {err}"),
                    );
                    self.fail_attempt(tx_id, UpdatePhase::Ready, &wrapped);
                    return Err(wrapped);
                }
            }
        }

        // Mark inflight_tx_id durably BEFORE starting any mutating runtime action (R02).
        {
            let mut dep = match self.inner.engine.journal().load_deployment() {
                Ok(d) => d,
                Err(err) => {
                    if let Some(shadow) = warmed_shadow.take() {
                        self.inner.orch.abort_shadow_worker(&shadow);
                    }
                    self.fail_attempt(tx_id, UpdatePhase::Ready, &err);
                    return Err(err);
                }
            };
            dep.inflight_tx_id = Some(tx_id.to_string());
            if let Err(err) = self.inner.engine.journal().save_deployment(&dep) {
                if let Some(shadow) = warmed_shadow.take() {
                    self.inner.orch.abort_shadow_worker(&shadow);
                }
                self.fail_attempt(tx_id, UpdatePhase::Ready, &err);
                return Err(err);
            }
        }

        // 3. Compatible daemon handoffs (`muxd`, `cored`) with authoritative step intents & outcomes!
        self.set_phase(UpdatePhase::Activating, "handoff_daemons");
        let mut muxd_upgraded = false;
        let mut cored_upgraded = false;

        if steps.contains(&ActivationStep::HandoffMuxd) {
            if let Some(ref mux_sock) = self.inner.orch.config().muxd_socket {
                step_no += 1;
                let mux_bin = verified.component_path(ComponentId::Muxd);
                let target_hash = verified
                    .payload()
                    .component(ComponentId::Muxd)
                    .map(|c| c.sha256.clone())
                    .unwrap_or_default();
                let intent = serde_json::json!({
                    "tx_id": tx_id,
                    "release_id": verified.id().to_hex(),
                    "binary": mux_bin.display().to_string(),
                    "source_runtime_set": source_set_id,
                    "source_component_hash": inventory.muxd.as_ref().map(|m| m.component_hash.clone()),
                    "source_pid": inventory.muxd.as_ref().and_then(|m| m.pid),
                    "source_pid_start_identity": inventory.muxd.as_ref().and_then(|m| m.pid_start_identity.clone()),
                    "target_component_hash": target_hash,
                    "target_version": verified.version(),
                    "expected_epoch": inventory.muxd.as_ref().map(|m| m.exec_generation).unwrap_or(0),
                });
                // Authoritative intent MUST succeed BEFORE executing external execv!
                if let Err(err) = self.inner.engine.journal().record_step_intent(
                    tx_id,
                    step_no,
                    "handoff_muxd",
                    &intent,
                ) {
                    if let Some(shadow) = warmed_shadow.take() {
                        self.inner.orch.abort_shadow_worker(&shadow);
                    }
                    self.clear_inflight_tx_best_effort(tx_id);
                    self.fail_attempt(tx_id, UpdatePhase::Ready, &err);
                    return Err(err);
                }
                if let Err(err) = self.inner.engine.journal().check_fault(
                    &JournalFaultPoint::AfterStepIntentBeforeAction {
                        step_kind: "handoff_muxd".into(),
                    },
                ) {
                    if let Some(shadow) = warmed_shadow.take() {
                        self.inner.orch.abort_shadow_worker(&shadow);
                    }
                    // Preserve open step intent for crash-recovery testing; do NOT execute action.
                    let mut st = self.inner.state.lock();
                    st.active_tx_id = None;
                    st.active_cancel = None;
                    st.snapshot.can_cancel = false;
                    st.snapshot.error = Some(err_to_dto(&err));
                    drop(st);
                    self.publish_snapshot();
                    return Err(err);
                }

                match self.handoff_muxd(tx_id, &mux_bin, mux_sock, verified) {
                    Ok(obs) => {
                        muxd_upgraded = true;
                        let now = chrono::Utc::now().timestamp();
                        let new_pid = obs.get("pid").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
                        let new_gen = obs
                            .get("exec_generation")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0);
                        let comp_row = ComponentInstanceRow {
                            role: ComponentId::Muxd,
                            release_id: Some(verified.id()),
                            bootstrap_id: None,
                            component_hash: target_hash,
                            build_id: verified
                                .payload()
                                .component(ComponentId::Muxd)
                                .map(|c| c.build_id.clone())
                                .unwrap_or_default(),
                            pid: new_pid,
                            pid_start_identity: read_pid_start_identity(new_pid).unwrap_or_default(),
                            exec_generation: new_gen,
                            protocol_json: serde_json::to_string(
                                &verified
                                    .payload()
                                    .component(ComponentId::Muxd)
                                    .map(|c| c.protocols.clone())
                                    .unwrap_or_default(),
                            )
                            .unwrap_or_default(),
                            writer_epoch: 0,
                            health: "healthy".into(),
                            tx_id: Some(tx_id.to_string()),
                            updated_at: now,
                        };
                        if let Err(err) = self
                            .inner
                            .engine
                            .journal()
                            .record_step_outcome_with_component(
                                tx_id,
                                step_no,
                                &serde_json::json!({"ok": true}),
                                Some(&obs),
                                Some(&comp_row),
                            )
                        {
                            // External muxd handoff ALREADY happened, but authoritative outcome write failed:
                            // STOP immediately, preserve observable state, NEVER proceed or re-exec!
                            if let Some(shadow) = warmed_shadow.take() {
                                self.inner.orch.abort_shadow_worker(&shadow);
                            }
                            let rec_err = UpdateError::with_source(
                                ErrorStage::Journal,
                                UpdateErrorCode::RecoveryRequired,
                                "muxd handoff succeeded but recording authoritative step outcome failed; stopped to preserve probeable state",
                                err,
                            );
                            self.record_recovery_required_in_memory(&rec_err);
                            return Err(rec_err);
                        }
                    }
                    Err(err) => {
                        if let Some(shadow) = warmed_shadow.take() {
                            self.inner.orch.abort_shadow_worker(&shadow);
                        }
                        let _ = self.inner.engine.journal().record_step_outcome(
                            tx_id,
                            step_no,
                            &serde_json::json!({
                                "ok": false,
                                "recovery_required": err.code == UpdateErrorCode::RecoveryRequired,
                                "error": err.message
                            }),
                            None,
                        );
                        self.clear_inflight_tx_best_effort(tx_id);
                        if err.code == UpdateErrorCode::RecoveryRequired {
                            if let Ok(mut dep) = self.inner.engine.journal().load_deployment() {
                                dep.status_meta.recovery_required_reason =
                                    Some(err.message.clone());
                                let _ = self.inner.engine.journal().save_deployment(&dep);
                            }
                            self.fail_attempt(tx_id, UpdatePhase::RecoveryRequired, &err);
                        } else {
                            self.fail_attempt(tx_id, UpdatePhase::Ready, &err);
                        }
                        return Err(err);
                    }
                }
            }
        }

        if steps.contains(&ActivationStep::HandoffCored) {
            if let Some(ref cored_sock) = self.inner.orch.config().cored_socket {
                step_no += 1;
                let cored_bin = verified.component_path(ComponentId::Cored);
                let target_hash = verified
                    .payload()
                    .component(ComponentId::Cored)
                    .map(|c| c.sha256.clone())
                    .unwrap_or_default();
                let intent = serde_json::json!({
                    "tx_id": tx_id,
                    "release_id": verified.id().to_hex(),
                    "binary": cored_bin.display().to_string(),
                    "source_runtime_set": source_set_id,
                    "source_component_hash": inventory.cored.as_ref().map(|c| c.component_hash.clone()),
                    "source_pid": inventory.cored.as_ref().and_then(|c| c.pid),
                    "source_pid_start_identity": inventory.cored.as_ref().and_then(|c| c.pid_start_identity.clone()),
                    "target_component_hash": target_hash,
                    "target_version": verified.version(),
                    "expected_epoch": inventory.cored.as_ref().map(|c| c.writer_epoch).unwrap_or(0),
                });
                if let Err(err) = self.inner.engine.journal().record_step_intent(
                    tx_id,
                    step_no,
                    "handoff_cored",
                    &intent,
                ) {
                    if let Some(shadow) = warmed_shadow.take() {
                        self.inner.orch.abort_shadow_worker(&shadow);
                    }
                    self.clear_inflight_tx_best_effort(tx_id);
                    self.fail_attempt(tx_id, UpdatePhase::Ready, &err);
                    return Err(err);
                }
                if let Err(err) = self.inner.engine.journal().check_fault(
                    &JournalFaultPoint::AfterStepIntentBeforeAction {
                        step_kind: "handoff_cored".into(),
                    },
                ) {
                    if let Some(shadow) = warmed_shadow.take() {
                        self.inner.orch.abort_shadow_worker(&shadow);
                    }
                    let mut st = self.inner.state.lock();
                    st.active_tx_id = None;
                    st.active_cancel = None;
                    st.snapshot.can_cancel = false;
                    st.snapshot.error = Some(err_to_dto(&err));
                    drop(st);
                    self.publish_snapshot();
                    return Err(err);
                }

                match self.handoff_cored(tx_id, &cored_bin, cored_sock, verified) {
                    Ok(obs) => {
                        cored_upgraded = true;
                        let now = chrono::Utc::now().timestamp();
                        let new_pid = obs.get("new_pid").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
                        let new_gen = obs
                            .get("active_generation")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0);
                        let comp_row = ComponentInstanceRow {
                            role: ComponentId::Cored,
                            release_id: Some(verified.id()),
                            bootstrap_id: None,
                            component_hash: target_hash,
                            build_id: verified
                                .payload()
                                .component(ComponentId::Cored)
                                .map(|c| c.build_id.clone())
                                .unwrap_or_default(),
                            pid: new_pid,
                            pid_start_identity: read_pid_start_identity(new_pid).unwrap_or_default(),
                            exec_generation: 0,
                            protocol_json: serde_json::to_string(
                                &verified
                                    .payload()
                                    .component(ComponentId::Cored)
                                    .map(|c| c.protocols.clone())
                                    .unwrap_or_default(),
                            )
                            .unwrap_or_default(),
                            writer_epoch: new_gen,
                            health: "healthy".into(),
                            tx_id: Some(tx_id.to_string()),
                            updated_at: now,
                        };
                        if let Err(err) = self
                            .inner
                            .engine
                            .journal()
                            .record_step_outcome_with_component(
                                tx_id,
                                step_no,
                                &serde_json::json!({"ok": true}),
                                Some(&obs),
                                Some(&comp_row),
                            )
                        {
                            if let Some(shadow) = warmed_shadow.take() {
                                self.inner.orch.abort_shadow_worker(&shadow);
                            }
                            let rec_err = UpdateError::with_source(
                                ErrorStage::Journal,
                                UpdateErrorCode::RecoveryRequired,
                                "cored handoff succeeded but recording authoritative step outcome failed; stopped to preserve probeable state",
                                err,
                            );
                            self.record_recovery_required_in_memory(&rec_err);
                            return Err(rec_err);
                        }
                    }
                    Err(err) => {
                        if let Some(shadow) = warmed_shadow.take() {
                            self.inner.orch.abort_shadow_worker(&shadow);
                        }
                        let _ = self.inner.engine.journal().record_step_outcome(
                            tx_id,
                            step_no,
                            &serde_json::json!({"ok": false, "error": err.message}),
                            None,
                        );
                        self.clear_inflight_tx_best_effort(tx_id);
                        // Partial-compatible if muxd already succeeded cleanly: durably commit the
                        // measured mixed runtime set so GC keeps muxd's new slot & status is honest!
                        if muxd_upgraded {
                            let mut partial_deferred = deferred_non_shell.clone();
                            push_deferred_unique(
                                &mut partial_deferred,
                                ComponentId::Cored,
                                format!("cored handoff failed after muxd upgraded: {}", err.message),
                            );
                            if steps.contains(&ActivationStep::CutoverWorker) {
                                push_deferred_unique(
                                    &mut partial_deferred,
                                    ComponentId::UiWorker,
                                    "UI cutover skipped because cored handoff failed".into(),
                                );
                            }
                            let final_err = UpdateError::new(
                                ErrorStage::Activate,
                                UpdateErrorCode::DaemonPartialCompatible,
                                format!("muxd upgraded cleanly, cored handoff failed: {}", err.message),
                            );
                            let recovery_reason = (err.code == UpdateErrorCode::RecoveryRequired)
                                .then(|| err.message.clone());
                            return self.finalize_partial_after_daemon_upgrade(
                                tx_id,
                                verified,
                                partial_deferred,
                                Some(if recovery_reason.is_some() { &err } else { &final_err }),
                                None,
                                recovery_reason,
                                Vec::new(),
                            );
                        }
                        if err.code == UpdateErrorCode::RecoveryRequired {
                            if let Ok(mut dep) = self.inner.engine.journal().load_deployment() {
                                dep.status_meta.recovery_required_reason =
                                    Some(err.message.clone());
                                let _ = self.inner.engine.journal().save_deployment(&dep);
                            }
                            self.fail_attempt(tx_id, UpdatePhase::RecoveryRequired, &err);
                            return Err(err);
                        }
                        self.fail_attempt(tx_id, UpdatePhase::Ready, &err);
                        return Err(err);
                    }
                }
            }
        }

        // 4. Cutover Worker + Probation + Atomic Durable Commit BEFORE releasing standby (R02)!
        let mut standby_cleanup_pending = false;
        let mut runtime_committed = false;

        if let Some(shadow) = warmed_shadow.take() {
            step_no += 1;
            let worker_bin = verified.component_path(ComponentId::UiWorker);
            let target_worker_hash = verified
                .payload()
                .component(ComponentId::UiWorker)
                .map(|c| c.sha256.clone())
                .unwrap_or_default();
            let cand_pid = shadow.pid();
            let cutover_intent = serde_json::json!({
                "tx_id": tx_id,
                "release_id": verified.id().to_hex(),
                "version": verified.version(),
                "source_runtime_set": source_set_id,
                "source_component_hash": inventory.worker.as_ref().map(|w| w.component_hash.clone()),
                "source_pid": inventory.worker.as_ref().and_then(|w| w.pid),
                "target_component_hash": target_worker_hash,
                "candidate_pid": cand_pid,
                "candidate_pid_start_identity": read_pid_start_identity(cand_pid),
                "expected_epoch": inventory.worker.as_ref().map(|w| w.writer_epoch).unwrap_or(0),
            });
            if let Err(err) = self.inner.engine.journal().record_step_intent(
                tx_id,
                step_no,
                "cutover_worker",
                &cutover_intent,
            ) {
                self.inner.orch.abort_shadow_worker(&shadow);
                self.clear_inflight_tx_best_effort(tx_id);
                self.fail_attempt(tx_id, UpdatePhase::Ready, &err);
                return Err(err);
            }
            if let Err(err) = self.inner.engine.journal().check_fault(
                &JournalFaultPoint::AfterStepIntentBeforeAction {
                    step_kind: "cutover_worker".into(),
                },
            ) {
                self.inner.orch.abort_shadow_worker(&shadow);
                let mut st = self.inner.state.lock();
                st.active_tx_id = None;
                st.active_cancel = None;
                st.snapshot.can_cancel = false;
                st.snapshot.error = Some(err_to_dto(&err));
                drop(st);
                self.publish_snapshot();
                return Err(err);
            }
            self.set_phase(UpdatePhase::Observing, "observing_probation");

            let preview_snap = self.snapshot();
            let cutover_step_no = step_no;
            match self.inner.orch.cutover_and_probate_shadow(
                tx_id,
                shadow,
                &worker_bin,
                verified.version(),
                Some(preview_snap),
                |pending_info| {
                    // Runs AFTER probation passes while old Standby Worker is STILL ALIVE!
                    self.commit_runtime_set_atomic(
                        tx_id,
                        verified,
                        Some((cutover_step_no, pending_info)),
                        true,
                    )
                },
                || {
                    self.inner
                        .engine
                        .journal()
                        .check_fault(&JournalFaultPoint::AfterRuntimeCommit)
                },
            ) {
                Ok(WorkerSwapOutcome::Committed {
                    standby_cleanup_pending: cleanup_pend,
                    ..
                }) => {
                    runtime_committed = true;
                    standby_cleanup_pending = cleanup_pend;
                    if !standby_cleanup_pending {
                        let _ = self.inner.engine.journal().mark_attempt_cleanup_done(tx_id);
                    }
                }
                Ok(WorkerSwapOutcome::CommitFailedRolledBack {
                    reason,
                    error_code,
                    unknown_side_effects,
                    recovery_required,
                    ..
                }) => {
                    let final_code = if recovery_required {
                        UpdateErrorCode::RecoveryRequired
                    } else {
                        error_code
                    };
                    let err = UpdateError::new(ErrorStage::Journal, final_code, reason);
                    let next_phase = if recovery_required {
                        UpdatePhase::RecoveryRequired
                    } else {
                        UpdatePhase::Ready
                    };
                    let _ = self.inner.engine.journal().record_step_outcome(
                        tx_id,
                        step_no,
                        &serde_json::json!({
                            "ok": false,
                            "commit_failed": true,
                            "recovery_required": recovery_required,
                            "unknown_side_effects": unknown_side_effects,
                            "error": err.message
                        }),
                        None,
                    );
                    self.clear_inflight_tx_best_effort(tx_id);
                    if muxd_upgraded || cored_upgraded {
                        let mut partial_deferred = deferred_non_shell.clone();
                        push_deferred_unique(
                            &mut partial_deferred,
                            ComponentId::UiWorker,
                            format!("UI worker cutover commit failed and rolled back to standby: {}", err.message),
                        );
                        let _ = self.finalize_partial_after_daemon_upgrade(
                            tx_id,
                            verified,
                            partial_deferred,
                            Some(&err),
                            None,
                            recovery_required.then(|| err.message.clone()),
                            unknown_side_effects,
                        );
                        return Err(err);
                    }
                    self.fail_attempt(tx_id, next_phase, &err);
                    if !unknown_side_effects.is_empty() {
                        self.inner.state.lock().snapshot.unknown_side_effects = unknown_side_effects;
                        self.publish_snapshot();
                    }
                    return Err(err);
                }
                Ok(WorkerSwapOutcome::DeferredRetryable { reason, code, .. }) => {
                    // Doc 07 §8 / §11.1 / R07: NEVER re-exec healthy upgraded daemons or ban version!
                    // If any daemon already upgraded, durably record the mixed runtime set & enter PartialCompatible!
                    let detail = if muxd_upgraded || cored_upgraded {
                        format!(
                            "partial_compatible (daemons upgraded cleanly; UI cutover deferred): {reason}"
                        )
                    } else {
                        reason.clone()
                    };
                    let err = UpdateError::new(ErrorStage::Activate, code, detail.clone());
                    let _ = self.inner.engine.journal().record_step_outcome(
                        tx_id,
                        step_no,
                        &serde_json::json!({"ok": false, "retryable": true, "error": err.message}),
                        None,
                    );
                    self.clear_inflight_tx_best_effort(tx_id);
                    if muxd_upgraded || cored_upgraded {
                        let mut partial_deferred = deferred_non_shell.clone();
                        push_deferred_unique(
                            &mut partial_deferred,
                            ComponentId::UiWorker,
                            reason.clone(),
                        );
                        let safe_r = (code == UpdateErrorCode::BusySafePoint).then_some(detail);
                        let maybe_err = (code != UpdateErrorCode::BusySafePoint).then_some(&err);
                        return self.finalize_partial_after_daemon_upgrade(
                            tx_id,
                            verified,
                            partial_deferred,
                            maybe_err,
                            safe_r,
                            None,
                            Vec::new(),
                        );
                    }
                    if code == UpdateErrorCode::BusySafePoint {
                        if let Ok(mut dep) = self.inner.engine.journal().load_deployment() {
                            dep.status_meta.waiting_safe_reason = Some(detail.clone());
                            dep.status_meta.has_managed_disk_bundle =
                                inventory.disk.target_bundle_path.is_some();
                            let _ = self.inner.engine.journal().save_deployment(&dep);
                        }
                        {
                            let mut st = self.inner.state.lock();
                            st.active_tx_id = None;
                            st.active_cancel = None;
                            st.snapshot.phase = UpdatePhase::WaitingSafe;
                            st.snapshot.result = "deferred".into();
                            st.snapshot.next_action = "retry_after_safe_point".into();
                            st.snapshot.deferred_reason = Some(detail.clone());
                            st.snapshot.error = None;
                            st.snapshot.can_cancel = false;
                        }
                        self.finish_attempt(tx_id, AttemptStatus::Waiting, Some(&detail))?;
                        return Ok(self.publish_snapshot());
                    }
                    // Transient FrameNotReady / ShadowTimeout: keep valid slot, record rolled_back
                    // snapshot WITH tx_id so caller can immediately run `update retry <tx_id>` (HOT-03).
                    self.fail_attempt(tx_id, UpdatePhase::Ready, &err);
                    {
                        let mut st = self.inner.state.lock();
                        st.snapshot.result = "rolled_back".into();
                        st.snapshot.can_cancel = false;
                    }
                    return Ok(self.publish_snapshot());
                }
                Ok(WorkerSwapOutcome::RolledBackCrash {
                    reason,
                    unknown_side_effects,
                    recovery_required,
                    ..
                }) => {
                    // Attributable candidate crash during probation -> increment health retry count (budget 3).
                    let _ = self.inner.engine.journal().record_quarantine(
                        &verified.id().to_hex(),
                        "release_health",
                        ErrorStage::Observe,
                        &reason,
                        "health_retry_budget",
                    );
                    let _ = self.inner.engine.journal().record_step_outcome(
                        tx_id,
                        step_no,
                        &serde_json::json!({
                            "ok": false,
                            "crashed": true,
                            "recovery_required": recovery_required,
                            "unknown_side_effects": unknown_side_effects,
                            "error": reason
                        }),
                        None,
                    );
                    self.clear_inflight_tx_best_effort(tx_id);
                    let code = if recovery_required {
                        UpdateErrorCode::RecoveryRequired
                    } else {
                        UpdateErrorCode::CandidateCrash
                    };
                    let err = UpdateError::new(ErrorStage::Observe, code, reason.clone());
                    if muxd_upgraded || cored_upgraded {
                        let mut partial_deferred = deferred_non_shell.clone();
                        push_deferred_unique(
                            &mut partial_deferred,
                            ComponentId::UiWorker,
                            format!("UI worker rolled back to standby after candidate failure: {reason}"),
                        );
                        return self.finalize_partial_after_daemon_upgrade(
                            tx_id,
                            verified,
                            partial_deferred,
                            Some(&err),
                            None,
                            recovery_required.then_some(reason),
                            unknown_side_effects,
                        );
                    }
                    let next_phase = if recovery_required {
                        UpdatePhase::RecoveryRequired
                    } else {
                        UpdatePhase::Ready
                    };
                    self.fail_attempt(tx_id, next_phase, &err);
                    {
                        let mut st = self.inner.state.lock();
                        st.snapshot.result = if recovery_required {
                            "recovery_required".into()
                        } else {
                            "rolled_back".into()
                        };
                        st.snapshot.unknown_side_effects = unknown_side_effects;
                        st.snapshot.can_cancel = false;
                    }
                    return Ok(self.publish_snapshot());
                }
                Err(e) => {
                    let err = UpdateError::with_source(
                        ErrorStage::Activate,
                        UpdateErrorCode::DaemonHandoffFailed,
                        "worker cutover error",
                        e,
                    );
                    let _ = self.inner.engine.journal().record_step_outcome(
                        tx_id,
                        step_no,
                        &serde_json::json!({"ok": false, "error": err.message}),
                        None,
                    );
                    self.clear_inflight_tx_best_effort(tx_id);
                    self.fail_attempt(tx_id, UpdatePhase::Ready, &err);
                    return Err(err);
                }
            }
        }

        // 5. Commit valid runtime set + LKG atomically when no worker cutover ran.
        if !runtime_committed {
            if let Err(e) = self.commit_runtime_set_atomic(tx_id, verified, None, false) {
                self.fail_attempt(tx_id, UpdatePhase::RecoveryRequired, &e);
                return Err(e);
            }
        }
        self.set_phase(UpdatePhase::RuntimeCommitted, "runtime_committed");

        // 6. Sync full verified `.app` bundle on disk (NEVER moves ReleaseStore slot, NEVER inside DB tx!).
        let mut bundle_synced = false;
        let mut bundle_err: Option<UpdateError> = None;
        if steps.contains(&ActivationStep::SyncDiskBundle) {
            if let Err(e) = self
                .inner
                .engine
                .journal()
                .check_fault(&JournalFaultPoint::BeforeDiskSync)
            {
                bundle_err = Some(e);
            } else if let Some(target_app) = self.inner.orch.resolved_app_bundle() {
                self.set_phase(UpdatePhase::Installing, "installing_bundle");
                let now = chrono::Utc::now().timestamp();
                let req = InstallRequest {
                    tx_id: tx_id.to_string(),
                    nonce: uuid::Uuid::new_v4().to_string(),
                    verified_release_id: verified.id(),
                    expected_target_tree_sha256: inventory.disk.installed_tree_sha256.clone(),
                    expected_new_tree_sha256: Some(verified.payload().bundle.tree_sha256.clone()),
                    recorded_target_path: target_app,
                    channel: self.inner.engine.trust().channel,
                    mode: InstallMode::SyncWhileShellAlive,
                    expected_shell_pid: None,
                    expected_shell_pid_start_identity: None,
                    expected_helper_sha256: None,
                    ready_ack_socket: None,
                    silent_relaunch: false,
                    created_at_epoch: now,
                    expires_at_epoch: Some(now.saturating_add(300)),
                };
                match execute_install_request(
                    &req,
                    verified,
                    self.inner.engine.trust(),
                    self.inner.engine.adapter().as_ref(),
                    self.inner.engine.journal(),
                    None,
                ) {
                    Ok(_) => {
                        bundle_synced = true;
                    }
                    Err(e) => {
                        bundle_err = Some(e);
                    }
                }
            }
        }

        // 7. Determine honest final state from MEASURED components + disk + Shell via the SINGLE
        //    shared `evaluate_deployment_outcome` function (never blur runtime vs disk vs Shell! R07).
        let _ = bundle_synced;
        let post_inv = self.collect_runtime_inventory();
        let has_managed_disk = post_inv.disk.target_bundle_path.is_some();
        let target_shell_fp =
            extract_shell_code_fingerprint(&verified.component_path(ComponentId::Shell));
        let shell_code_matched = verified
            .payload()
            .component(ComponentId::Shell)
            .is_some_and(|s| shell_code_matches(&post_inv.shell, s, target_shell_fp.as_deref()));
        let eval = self.evaluate_live_status(
            &post_inv,
            verified,
            true,
            standby_cleanup_pending,
            &deferred_non_shell,
            bundle_err.as_ref().map(|e| e.message.clone()),
            None,
            None,
            shell_restart_after_sync,
            explicit_shell_restart,
        );

        let status = match eval.phase {
            UpdatePhase::FullyApplied => AttemptStatus::Completed,
            UpdatePhase::RuntimeCommitted
            | UpdatePhase::AwaitingShellRestart
            | UpdatePhase::PartialCompatible => AttemptStatus::Committed,
            UpdatePhase::WaitingSafe => AttemptStatus::Waiting,
            UpdatePhase::RecoveryRequired => AttemptStatus::Recovering,
            _ => AttemptStatus::Committed,
        };

        // Persist status metadata & pending_shell_release_id so reopening journal yields IDENTICAL status!
        {
            let mut dep = match self.inner.engine.journal().load_deployment() {
                Ok(d) => d,
                Err(e) => {
                    self.fail_attempt(tx_id, UpdatePhase::RuntimeCommitted, &e);
                    return Err(e);
                }
            };
            if eval.shell_restart_required
                && (!shell_code_matched || dep.pending_install_json.is_some())
            {
                dep.pending_shell_release_id = Some(verified.id());
            } else {
                dep.pending_shell_release_id = None;
            }
            dep.status_meta = DeploymentStatusMeta {
                deferred_components: eval.deferred_components.clone(),
                bundle_sync_pending: eval.bundle_sync_pending,
                bundle_sync_error: bundle_err.as_ref().map(|e| e.message.clone()).or_else(|| {
                    eval.bundle_sync_pending
                        .then(|| eval.deferred_reason.clone())
                        .flatten()
                }),
                waiting_safe_reason: None,
                recovery_required_reason: None,
                has_managed_disk_bundle: has_managed_disk,
                shell_code_matched_release_id: shell_code_matched.then_some(verified.id()),
            };
            if let Err(e) = self.inner.engine.journal().save_deployment(&dep) {
                self.fail_attempt(tx_id, UpdatePhase::RuntimeCommitted, &e);
                return Err(e);
            }
        }

        {
            let mut st = self.inner.state.lock();
            st.active_tx_id = None;
            st.active_cancel = None;
            apply_evaluated_to_snapshot(&mut st.snapshot, &eval);
            st.snapshot.can_cancel = false;
            if let Some(ref e) = bundle_err {
                st.snapshot.error = Some(err_to_dto(e));
            } else {
                st.snapshot.error = None;
            }
            if eval.phase == UpdatePhase::FullyApplied {
                st.available_candidate = None;
                st.staged_release_id = None;
                st.snapshot.available_release = None;
                st.snapshot.staged_release = None;
            }
        }
        let note = bundle_err
            .as_ref()
            .map(|e| e.message.clone())
            .or_else(|| eval.deferred_reason.clone());
        self.finish_attempt(tx_id, status, note.as_deref())?;
        self.apply_inventory_to_snapshot(post_inv);

        // Durable commit + deployment metadata have now transferred references to
        // `current_runtime_set` / `last_known_good_set` / `pending_shell_release_id` /
        // `releases.last_healthy_at`. Release temporary tx leases BEFORE GC under the SAME `op_lock`!
        let _ = tx_leases.release();

        // Run reference-closure GC under the coordinator lock after durable commit!
        let keep_n = self.inner.state.lock().policy.keep_recent_healthy_releases;
        let _ = self
            .inner
            .engine
            .store()
            .gc_unreferenced(self.inner.engine.journal(), keep_n);

        Ok(self.publish_snapshot())
    }

    /// Run a maintenance / boot-verification closure serialized under the coordinator's single
    /// `op_lock` so incoming CLI/UI update mutations wait cleanly for BootReady completion.
    pub fn run_serialized_maintenance<F, R>(&self, f: F) -> R
    where
        F: FnOnce() -> R,
    {
        let _op = self.inner.op_lock.lock();
        f()
    }

    /// Lightweight daemon health probe (`muxd_healthy`, `cored_healthy`, `cored_authority_ok`)
    /// without hashing the `.app` bundle tree on disk (used for BootReady evidence).
    pub fn probe_daemon_boot_health(&self) -> (bool, bool, bool) {
        let cfg = self.inner.orch.config();
        let muxd_healthy = cfg.muxd_socket.as_ref().is_some_and(|sock| {
            MuxClient::connect(sock, &cfg.shell_version)
                .and_then(|c| c.ping_detailed())
                .is_ok()
        });
        let (cored_healthy, cored_authority_ok) = match cfg.cored_socket.as_ref() {
            Some(sock) => CoredClient::new(sock.clone())
                .ping_detailed()
                .ok()
                .map_or((false, false), |p| (true, p.active_generation > 0)),
            None => (true, true),
        };
        (muxd_healthy, cored_healthy, cored_authority_ok)
    }

    /// Run reference-closure GC strictly under the coordinator's single `op_lock` (R09).
    pub fn gc_unreferenced_sync(&self) -> UpdateResult<snaildock_update::GcSummary> {
        let _op = self.inner.op_lock.lock();
        let keep_n = self.inner.state.lock().policy.keep_recent_healthy_releases;
        self.inner
            .engine
            .store()
            .gc_unreferenced(self.inner.engine.journal(), keep_n)
    }

    pub fn reload_ui_sync(&self, tx_id_opt: Option<String>) -> UpdateResult<UpdateSnapshotDto> {
        let _op = self.inner.op_lock.lock();
        self.ensure_not_recovery_blocked()?;
        let tx_id = tx_id_opt
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| new_tx_id("reload"));
        let _reload_leases = self
            .inner
            .engine
            .journal()
            .acquire_source_and_candidate_leases_atomic(
                &tx_id,
                None,
                &[],
                "reload_ui",
                "reload",
            )?;
        let Some((worker_bin, ver)) = self.inner.orch.active_worker_spec() else {
            return Err(UpdateError::new(
                ErrorStage::Activate,
                UpdateErrorCode::Internal,
                "no active UI worker spec available for reload",
            ));
        };
        self.begin_attempt(&tx_id, UpdateOperation::ReloadUi, UpdatePhase::Preparing, None, None)?;
        let shadow = self
            .inner
            .orch
            .spawn_and_warm_shadow_worker(&tx_id, &worker_bin, &ver)
            .map_err(|e| {
                let err = UpdateError::new(
                    ErrorStage::Activate,
                    UpdateErrorCode::ShadowTimeout,
                    format!("reload shadow failed: {e}"),
                );
                self.fail_attempt(&tx_id, UpdatePhase::Idle, &err);
                err
            })?;
        match self.inner.orch.cutover_and_probate_shadow(
            &tx_id,
            shadow,
            &worker_bin,
            &ver,
            None,
            |_| Ok(()),
            || Ok(()),
        ) {
            Ok(WorkerSwapOutcome::Committed { .. }) => {
                {
                    let mut st = self.inner.state.lock();
                    st.active_tx_id = None;
                    st.active_cancel = None;
                    st.snapshot.phase = UpdatePhase::FullyApplied;
                    st.snapshot.result = "ui_reloaded".into();
                    st.snapshot.error = None;
                    st.snapshot.can_cancel = false;
                }
                self.finish_attempt(&tx_id, AttemptStatus::Completed, None)?;
                self.refresh_runtime_components_in_snapshot();
                Ok(self.publish_snapshot())
            }
            Ok(WorkerSwapOutcome::CommitFailedRolledBack {
                reason,
                error_code,
                recovery_required,
                ..
            }) => {
                let err = UpdateError::new(
                    ErrorStage::Journal,
                    if recovery_required {
                        UpdateErrorCode::RecoveryRequired
                    } else {
                        error_code
                    },
                    reason,
                );
                let phase = if recovery_required {
                    UpdatePhase::RecoveryRequired
                } else {
                    UpdatePhase::Idle
                };
                self.fail_attempt(&tx_id, phase, &err);
                Err(err)
            }
            Ok(WorkerSwapOutcome::DeferredRetryable { reason, code, .. }) => {
                let err = UpdateError::new(ErrorStage::Activate, code, reason);
                self.fail_attempt(&tx_id, UpdatePhase::Idle, &err);
                Err(err)
            }
            Ok(WorkerSwapOutcome::RolledBackCrash {
                reason,
                recovery_required,
                ..
            }) => {
                let err = UpdateError::new(
                    ErrorStage::Observe,
                    if recovery_required {
                        UpdateErrorCode::RecoveryRequired
                    } else {
                        UpdateErrorCode::CandidateCrash
                    },
                    reason,
                );
                let phase = if recovery_required {
                    UpdatePhase::RecoveryRequired
                } else {
                    UpdatePhase::Idle
                };
                self.fail_attempt(&tx_id, phase, &err);
                Err(err)
            }
            Err(e) => {
                let err = UpdateError::with_source(
                    ErrorStage::Activate,
                    UpdateErrorCode::Internal,
                    "UI reload failed",
                    e,
                );
                self.fail_attempt(&tx_id, UpdatePhase::Idle, &err);
                Err(err)
            }
        }
    }

    /// Controlled Shell restart preserving `muxd` PTYs & `cored` (Doc 07 §10.3).
    /// When a pending release still needs disk installation, spawns the restricted installer
    /// (`snaildock update _install-tx`) with a journal-authorized `(tx_id, nonce)`.
    pub fn restart_shell_sync(&self, silent: bool) -> UpdateResult<UpdateSnapshotDto> {
        let op = self.inner.op_lock.lock();
        self.restart_shell_locked(&op, silent)
    }

    fn restart_shell_locked(
        &self,
        _op: &parking_lot::MutexGuard<'_, ()>,
        silent: bool,
    ) -> UpdateResult<UpdateSnapshotDto> {
        self.ensure_not_recovery_blocked()?;
        // Re-check live safe-point activity right before Shell exit (R06)!
        // Both silent and explicit restarts defer during in-flight saves, IME, drag, fullscreen
        // transitions, or active modals; silent restarts also defer on active app, native
        // fullscreen, or unsaved drafts.
        let live_activity = self.inner.orch.capture_activity_inventory_fresh(0);
        if let Some((reason, unblock)) = check_shell_restart_safepoint(&live_activity, silent) {
            let msg = format!("{reason} ({unblock})");
            {
                let mut st = self.inner.state.lock();
                st.snapshot.deferred_reason = Some(msg.clone());
                if st.snapshot.phase != UpdatePhase::AwaitingShellRestart {
                    st.snapshot.phase = UpdatePhase::WaitingSafe;
                }
                st.snapshot.result = "waiting_safe".into();
            }
            self.publish_snapshot();
            return Err(UpdateError::new(
                ErrorStage::Restart,
                UpdateErrorCode::BusySafePoint,
                msg,
            ));
        }
        let target_app = self
            .inner
            .orch
            .resolved_app_bundle()
            .filter(|p| p.is_dir())
            .ok_or_else(|| {
                UpdateError::new(
                    ErrorStage::Restart,
                    UpdateErrorCode::NotFound,
                    "cannot locate .app bundle for Shell restart",
                )
            })?;

        let tx_id = new_tx_id("restart");
        let boot_nonce = uuid::Uuid::new_v4().to_string();
        let dep = self.inner.engine.journal().load_deployment()?;
        let _restart_leases = self
            .inner
            .engine
            .journal()
            .acquire_source_and_candidate_leases_atomic(
                &tx_id,
                dep.pending_shell_release_id,
                &[],
                "restart_shell",
                "restart",
            )?;
        let pending_release = dep
            .pending_shell_release_id
            .and_then(|id| self.inner.engine.open_verified(id).ok());

        // Prefer syncing `.app` on disk via `SyncWhileShellAlive` WHILE the running Shell is still
        // alive and interactive, so restart cutover only performs the fast sub-second handoff
        // instead of blocking behind `_install-tx` (which would otherwise keep the screen blank
        // for ~15s while copying + codesign-verifying the full `.app` bundle).
        let mut needs_install_after_exit = pending_release.as_ref().is_some_and(|rel| {
            snaildock_update::compute_bundle_tree_seal(&target_app)
                .map(|s| s.tree_sha256 != rel.payload().bundle.tree_sha256)
                .unwrap_or(true)
        });
        let has_installer_helper_override = self.inner.installer_helper_override.lock().is_some();
        if needs_install_after_exit
            && !has_installer_helper_override
            && is_target_parent_writable(&target_app)
        {
            if let Some(ref rel) = pending_release {
                let now = chrono::Utc::now().timestamp();
                let sync_tx_id = format!("{tx_id}-presync");
                let cur_tree = snaildock_update::compute_bundle_tree_seal(&target_app)
                    .ok()
                    .map(|s| s.tree_sha256);
                let sync_req = InstallRequest {
                    tx_id: sync_tx_id,
                    nonce: uuid::Uuid::new_v4().to_string(),
                    verified_release_id: rel.id(),
                    expected_target_tree_sha256: cur_tree,
                    expected_new_tree_sha256: Some(rel.payload().bundle.tree_sha256.clone()),
                    recorded_target_path: target_app.clone(),
                    channel: self.inner.engine.trust().channel,
                    mode: InstallMode::SyncWhileShellAlive,
                    expected_shell_pid: None,
                    expected_shell_pid_start_identity: None,
                    expected_helper_sha256: None,
                    ready_ack_socket: None,
                    silent_relaunch: silent,
                    created_at_epoch: now,
                    expires_at_epoch: Some(now.saturating_add(300)),
                };
                if execute_install_request(
                    &sync_req,
                    rel,
                    self.inner.engine.trust(),
                    self.inner.engine.adapter().as_ref(),
                    self.inner.engine.journal(),
                    None,
                )
                .is_ok()
                {
                    needs_install_after_exit = false;
                    // Re-check safe-point after live disk sync in case user started a save/modal/drag.
                    let post_sync_activity = self.inner.orch.capture_activity_inventory_fresh(0);
                    if let Some((reason, unblock)) =
                        check_shell_restart_safepoint(&post_sync_activity, silent)
                    {
                        let msg = format!("{reason} ({unblock})");
                        {
                            let mut st = self.inner.state.lock();
                            st.snapshot.deferred_reason = Some(msg.clone());
                            if st.snapshot.phase != UpdatePhase::AwaitingShellRestart {
                                st.snapshot.phase = UpdatePhase::WaitingSafe;
                            }
                            st.snapshot.result = "waiting_safe".into();
                        }
                        self.publish_snapshot();
                        return Err(UpdateError::new(
                            ErrorStage::Restart,
                            UpdateErrorCode::BusySafePoint,
                            msg,
                        ));
                    }
                }
            }
        }

        // Export coherent final HandoffEnvelope (routes, worktrees, unsaved drafts, selection,
        // scroll, base file revision, terminal scrolls) BEFORE stopping workers (R06)!
        let exported_handoff = match self
            .inner
            .orch
            .export_relaunch_handoff_envelope(&tx_id, Duration::from_millis(800))
        {
            Ok(env) => env,
            Err(err) => {
                let msg = format!(
                    "aborted Shell restart because coherent draft/layout checkpoint export failed: {err}"
                );
                {
                    let mut st = self.inner.state.lock();
                    st.snapshot.deferred_reason = Some(msg.clone());
                }
                self.publish_snapshot();
                return Err(UpdateError::new(
                    ErrorStage::Restart,
                    UpdateErrorCode::BusySafePoint,
                    msg,
                ));
            }
        };

        self.begin_attempt(
            &tx_id,
            UpdateOperation::RestartShell,
            UpdatePhase::Installing,
            pending_release.as_ref().map(|r| r.id()),
            None,
        )?;

        let update_root = self.inner.engine.store().root_dir();
        let checkpoint_meta = if let Some(ref env) = exported_handoff {
            match save_relaunch_handoff_checkpoint(update_root, &tx_id, env) {
                Ok(meta) => Some(meta),
                Err(e) => {
                    self.fail_attempt(&tx_id, UpdatePhase::AwaitingShellRestart, &e);
                    return Err(e);
                }
            }
        } else {
            None
        };

        // Save multi-window geometry, display UUIDs, focus, fullscreen intent, boot nonce, and
        // `0600` short-lived draft checkpoint reference (retained until new Shell confirms restore)!
        let mut relaunch_state = self
            .inner
            .orch
            .presenter()
            .capture_primary_window_relaunch_state()
            .unwrap_or_default();
        if relaunch_state.windows.is_empty() {
            relaunch_state.windows = self
                .inner
                .orch
                .presenter()
                .capture_all_windows_relaunch_state();
        }
        if relaunch_state.focused_window_id.is_none() {
            relaunch_state.focused_window_id = relaunch_state
                .windows
                .iter()
                .find(|w| w.is_active)
                .map(|w| w.window_id);
        }
        relaunch_state.tx_id = Some(tx_id.clone());
        relaunch_state.boot_nonce = Some(boot_nonce.clone());
        relaunch_state.silent = silent;
        relaunch_state.target_version = pending_release
            .as_ref()
            .map(|r| r.version().to_string())
            .or_else(|| snaildock_sys::read_app_bundle_version(&target_app));
        relaunch_state.target_build = pending_release
            .as_ref()
            .map(|r| r.build())
            .or_else(|| snaildock_sys::read_app_bundle_build(&target_app));
        relaunch_state.created_at_epoch = chrono::Utc::now().timestamp();
        if let Some((ref ck_path, ref ck_sha)) = checkpoint_meta {
            relaunch_state.handoff_checkpoint_path = Some(ck_path.to_string_lossy().into_owned());
            relaunch_state.handoff_checkpoint_sha256 = Some(ck_sha.clone());
        }
        let cleanup_relaunch_files = || {
            let _ = fs::remove_file(update_root.join("shell_relaunch_state.json"));
            if let Some((ref ck_path, _)) = checkpoint_meta {
                let _ = fs::remove_file(ck_path);
            }
        };
        if let Err(e) = save_relaunch_state(update_root, &relaunch_state) {
            cleanup_relaunch_files();
            self.fail_attempt(&tx_id, UpdatePhase::AwaitingShellRestart, &e);
            return Err(e);
        }

        // `needs_install_after_exit` was evaluated above (and pre-synced via `SyncWhileShellAlive`
        // whenever possible so the fast pre-synced relaunch path handles cutover without blank time).
        if needs_install_after_exit {
            let rel = pending_release.as_ref().unwrap();
            let canon_target = fs::canonicalize(&target_app).unwrap_or_else(|_| target_app.clone());
            let now = chrono::Utc::now().timestamp();
            let locks_dir = update_root.join("locks");
            let _ = fs::create_dir_all(&locks_dir);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&locks_dir, fs::Permissions::from_mode(0o700));
            }
            let ack_sock_path = {
                static ACK_SEQ: AtomicU64 = AtomicU64::new(1);
                let candidate = locks_dir.join(format!("installer-ack-{tx_id}.sock"));
                if candidate.to_string_lossy().len() <= 96 {
                    candidate
                } else {
                    #[cfg(unix)]
                    let uid = unsafe { libc::geteuid() };
                    #[cfg(not(unix))]
                    let uid = 0u32;
                    let short_dir = PathBuf::from(format!("/tmp/snaildock-ack-{uid}"));
                    let _ = fs::create_dir_all(&short_dir);
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let _ = fs::set_permissions(&short_dir, fs::Permissions::from_mode(0o700));
                    }
                    let seq = ACK_SEQ.fetch_add(1, Ordering::Relaxed);
                    short_dir.join(format!("a-{}-{seq}.sock", std::process::id()))
                }
            };
            let _ = fs::remove_file(&ack_sock_path);
            let ack_listener = std::os::unix::net::UnixListener::bind(&ack_sock_path).map_err(|e| {
                cleanup_relaunch_files();
                let err = UpdateError::with_source(
                    ErrorStage::Restart,
                    UpdateErrorCode::PermissionDenied,
                    "bind private installer ready-ack socket",
                    e,
                );
                self.fail_attempt(&tx_id, UpdatePhase::AwaitingShellRestart, &err);
                err
            })?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&ack_sock_path, fs::Permissions::from_mode(0o600));
            }

            let spawner_override = self.inner.installer_helper_override.lock().clone();
            let prepared_helper_opt = if spawner_override.is_some() {
                None
            } else {
                match prepare_controlled_installer_helper(
                    &tx_id,
                    self.inner.engine.data_dir(),
                    self.inner.engine.trust().channel,
                ) {
                    Ok(prepared) => Some(prepared),
                    Err(e) => {
                        let _ = fs::remove_file(&ack_sock_path);
                        cleanup_relaunch_files();
                        self.fail_attempt(&tx_id, UpdatePhase::AwaitingShellRestart, &e);
                        return Err(e);
                    }
                }
            };
            let expected_helper_sha = prepared_helper_opt.as_ref().map(|h| h.sha256.clone());

            let req = InstallRequest {
                tx_id: tx_id.clone(),
                nonce: boot_nonce.clone(),
                verified_release_id: rel.id(),
                expected_target_tree_sha256: snaildock_update::compute_bundle_tree_seal(
                    &canon_target,
                )
                .ok()
                .map(|s| s.tree_sha256),
                expected_new_tree_sha256: Some(rel.payload().bundle.tree_sha256.clone()),
                recorded_target_path: canon_target.clone(),
                channel: self.inner.engine.trust().channel,
                mode: InstallMode::InstallAfterShellExit,
                expected_shell_pid: Some(std::process::id()),
                expected_shell_pid_start_identity: Some(current_pid_start_identity()),
                expected_helper_sha256: expected_helper_sha.clone(),
                ready_ack_socket: Some(ack_sock_path.clone()),
                silent_relaunch: silent,
                created_at_epoch: now,
                expires_at_epoch: Some(now.saturating_add(120)),
            };
            if let Err(e) = save_authorized_install_request(update_root, &req) {
                let _ = fs::remove_file(&ack_sock_path);
                if let Some(ref helper) = prepared_helper_opt {
                    crate::remove_staged_helper_artifact(&helper.staged_artifact);
                }
                cleanup_relaunch_files();
                self.fail_attempt(&tx_id, UpdatePhase::AwaitingShellRestart, &e);
                return Err(e);
            }

            let spawn_res = if let Some(spawner) = spawner_override {
                spawner(&req, self.inner.engine.data_dir())
            } else {
                let helper = prepared_helper_opt.as_ref().unwrap();
                spawn_prepared_installer_helper(
                    helper,
                    &tx_id,
                    &boot_nonce,
                    self.inner.engine.data_dir(),
                )
                .map(|child| (child, expected_helper_sha.clone()))
            };
            let (mut helper_child, verify_sha) = match spawn_res {
                Ok(v) => v,
                Err(e) => {
                    clear_authorized_install_request(update_root, &tx_id);
                    let _ = fs::remove_file(&ack_sock_path);
                    if let Some(ref helper) = prepared_helper_opt {
                        crate::remove_staged_helper_artifact(&helper.staged_artifact);
                    }
                    cleanup_relaunch_files();
                    self.fail_attempt(&tx_id, UpdatePhase::AwaitingShellRestart, &e);
                    return Err(e);
                }
            };

            // Wait for matching ReadyToInstall ACK over private 0600 socket BEFORE exiting old Shell!
            let ack_timeout = *self.inner.installer_ack_timeout.lock();
            if let Err(ack_err) = crate::await_installer_ready_ack(
                &ack_listener,
                &tx_id,
                &boot_nonce,
                helper_child.id(),
                verify_sha.as_deref(),
                &mut helper_child,
                ack_timeout,
            ) {
                let _ = helper_child.kill();
                let _ = helper_child.wait();
                clear_authorized_install_request(update_root, &tx_id);
                let _ = fs::remove_file(&ack_sock_path);
                if let Some(ref helper) = prepared_helper_opt {
                    crate::remove_staged_helper_artifact(&helper.staged_artifact);
                }
                cleanup_relaunch_files();
                let err = UpdateError::with_source(
                    ErrorStage::Restart,
                    UpdateErrorCode::Timeout,
                    "restricted installer helper failed ReadyToInstall handshake; kept running Shell alive and revoked authorization",
                    ack_err,
                );
                self.fail_attempt(&tx_id, UpdatePhase::AwaitingShellRestart, &err);
                return Err(err);
            }
            let _ = fs::remove_file(&ack_sock_path);
        } else {
            // P0-02: Before skipping the external installer, verify target ReleaseId, tree,
            // signature, SyncWhileShellAlive install mode, and active `pending_install_json`,
            // and durably link `(install_tx_id, restart_tx_id, restart_nonce)`!
            match snaildock_update::bind_restart_tx_to_synced_install_intent(
                self.inner.engine.journal(),
                self.inner.engine.store(),
                self.inner.engine.trust(),
                self.inner.engine.adapter().as_ref(),
                &target_app,
                pending_release.as_ref(),
                &tx_id,
                &boot_nonce,
                silent,
            ) {
                Ok(linked_install_tx) => {
                    if let Some(inst_tx) = linked_install_tx {
                        relaunch_state.linked_install_tx_id = Some(inst_tx);
                        if let Err(e) = save_relaunch_state(update_root, &relaunch_state) {
                            let _ = snaildock_update::revoke_linked_restart_tx_from_install_intent(
                                self.inner.engine.journal(),
                                &tx_id,
                            );
                            cleanup_relaunch_files();
                            self.fail_attempt(&tx_id, UpdatePhase::AwaitingShellRestart, &e);
                            return Err(e);
                        }
                    }
                }
                Err(e) => {
                    cleanup_relaunch_files();
                    self.fail_attempt(&tx_id, UpdatePhase::AwaitingShellRestart, &e);
                    return Err(e);
                }
            }

            let detached_override = self.inner.detached_relauncher_override.lock().clone();
            let use_dual_window_relay =
                cfg!(target_os = "macos") && detached_override.is_none() && self.has_engine_owner_lock();

            if use_dual_window_relay {
                // Dual-Window Overlap Relay:
                // 1. Finish ALL journal writes BEFORE dropping `engine.lock` (strict single-writer!).
                // 2. Notify muxd of planned detach and stop Old Shell's UI Worker(s) while keeping
                //    Old Shell's native `NSWindow`s & retained `IOSurface`s frozen on screen!
                // 3. Unbind `shell-ctl.sock` path (keeping any open CLI response stream intact),
                //    release `engine.lock`, bind private 0600 relay socket, and spawn New Shell.
                // 4. Wait for New Shell's `CutoverComplete` (~350ms), hide Old Shell's windows
                //    synchronously BEFORE sending `CutoverAck`, return snapshot so CLI flushes
                //    cleanly, and exit Old Shell immediately!
                // 5. On candidate crash/timeout: kill candidate, re-acquire `engine.lock`, re-bind
                //    `shell-ctl.sock`, restart Old Shell's Worker + restore `exported_handoff`!
                let saved_worker_spec = self.inner.orch.active_worker_spec();
                let relay_mode = if silent {
                    if relaunch_state.was_fullscreen && !relaunch_state.was_borderless_fullscreen {
                        crate::relay::HandoffRelayMode::SilentBackgroundFullscreen
                    } else {
                        crate::relay::HandoffRelayMode::SilentBackground
                    }
                } else if relaunch_state.was_fullscreen && !relaunch_state.was_borderless_fullscreen
                {
                    crate::relay::HandoffRelayMode::Fullscreen
                } else {
                    crate::relay::HandoffRelayMode::Windowed
                };

                let relay_server = match crate::relay::HandoffRelayServer::bind(
                    update_root,
                    &tx_id,
                    boot_nonce.clone(),
                ) {
                    Ok(srv) => srv,
                    Err(e) => {
                        let _ = snaildock_update::revoke_linked_restart_tx_from_install_intent(
                            self.inner.engine.journal(),
                            &tx_id,
                        );
                        cleanup_relaunch_files();
                        let err = UpdateError::with_source(
                            ErrorStage::Restart,
                            UpdateErrorCode::Internal,
                            "bind handoff relay socket",
                            e,
                        );
                        self.fail_attempt(&tx_id, UpdatePhase::AwaitingShellRestart, &err);
                        return Err(err);
                    }
                };

                if let Some(ref mux_sock) = self.inner.orch.config().muxd_socket {
                    if let Ok(cli) =
                        MuxClient::connect(mux_sock, &self.inner.orch.config().shell_version)
                    {
                        let _ = cli.notify_client_detach("shell-restart", 300);
                    }
                }

                // Mark attempt Committed BEFORE releasing engine.lock so New Shell's BootReady
                // update to `FullyApplied / Completed` strictly happens-after Old Shell's writes!
                {
                    let mut st = self.inner.state.lock();
                    st.active_tx_id = None;
                    st.active_cancel = None;
                    st.snapshot.can_cancel = false;
                }
                self.finish_attempt(&tx_id, AttemptStatus::Committed, None)?;
                let snap = self.publish_snapshot();

                self.inner.orch.stop_workers_keeping_windows_frozen();
                self.inner.orch.unbind_control_socket_path();
                self.release_engine_owner_lock();

                let mut candidate = match crate::relay::spawn_relay_candidate_shell(
                    &target_app,
                    relay_server.socket_path(),
                    &boot_nonce,
                    relay_mode,
                    silent,
                ) {
                    Ok(child) => child,
                    Err(e) => {
                        let _ = self.reacquire_engine_owner_lock();
                        let _ = self.inner.orch.start_control_server();
                        let _ = snaildock_update::revoke_linked_restart_tx_from_install_intent(
                            self.inner.engine.journal(),
                            &tx_id,
                        );
                        cleanup_relaunch_files();
                        if let Some((w_bin, w_ver)) = saved_worker_spec {
                            if self.inner.orch.start_initial_worker(&w_bin, &w_ver).is_ok() {
                                if let Some(env) = exported_handoff {
                                    let _ = self.inner.orch.deliver_initial_relaunch_handoff(
                                        &tx_id,
                                        env,
                                        Duration::from_secs(2),
                                    );
                                }
                            }
                        }
                        let err = UpdateError::with_source(
                            ErrorStage::Restart,
                            UpdateErrorCode::Internal,
                            "spawn relay candidate Shell",
                            e,
                        );
                        self.fail_attempt(&tx_id, UpdatePhase::AwaitingShellRestart, &err);
                        return Err(err);
                    }
                };

                let presenter = self.inner.orch.presenter();
                match relay_server.wait_for_cutover(
                    &mut candidate,
                    Duration::from_secs(8),
                    move || {
                        presenter.hide_all_windows_immediately();
                    },
                ) {
                    Ok(_new_pid) => {
                        drop(relay_server);
                        self.inner.orch.complete_relay_restart_exit();
                        return Ok(snap);
                    }
                    Err(relay_err) => {
                        let _ = candidate.kill();
                        let _ = candidate.wait();
                        drop(relay_server);
                        let _ = self.reacquire_engine_owner_lock();
                        let _ = self.inner.orch.start_control_server();
                        let _ = snaildock_update::revoke_linked_restart_tx_from_install_intent(
                            self.inner.engine.journal(),
                            &tx_id,
                        );
                        cleanup_relaunch_files();
                        if let Some((w_bin, w_ver)) = saved_worker_spec {
                            if self.inner.orch.start_initial_worker(&w_bin, &w_ver).is_ok() {
                                if let Some(env) = exported_handoff {
                                    let _ = self.inner.orch.deliver_initial_relaunch_handoff(
                                        &tx_id,
                                        env,
                                        Duration::from_secs(2),
                                    );
                                }
                            }
                        }
                        let err = UpdateError::with_source(
                            ErrorStage::Restart,
                            UpdateErrorCode::Timeout,
                            "replacement Shell failed dual-window relay cutover; kept running Shell intact",
                            relay_err,
                        );
                        self.fail_attempt(&tx_id, UpdatePhase::AwaitingShellRestart, &err);
                        return Err(err);
                    }
                }
            }

            let relaunch_res = if let Some(spawner) = detached_override {
                spawner(&target_app, std::process::id(), silent)
            } else {
                snaildock_platform::spawn_detached_app_relaunch_after_pid_with_options(
                    &target_app,
                    std::process::id(),
                    silent,
                )
                .map_err(|e| {
                    UpdateError::with_source(
                        ErrorStage::Restart,
                        UpdateErrorCode::Internal,
                        "spawn detached Shell relauncher",
                        e,
                    )
                })
            };
            if let Err(e) = relaunch_res {
                let _ = snaildock_update::revoke_linked_restart_tx_from_install_intent(
                    self.inner.engine.journal(),
                    &tx_id,
                );
                cleanup_relaunch_files();
                self.fail_attempt(&tx_id, UpdatePhase::AwaitingShellRestart, &e);
                return Err(e);
            }
        }

        // Notify muxd of planned detach ONLY after ReadyToInstall/relaunch handoff succeeded!
        if let Some(ref mux_sock) = self.inner.orch.config().muxd_socket {
            if let Ok(cli) = MuxClient::connect(mux_sock, &self.inner.orch.config().shell_version) {
                let _ = cli.notify_client_detach("shell-restart", 300);
            }
        }

        {
            let mut st = self.inner.state.lock();
            st.active_tx_id = None;
            st.active_cancel = None;
            st.snapshot.can_cancel = false;
        }
        self.finish_attempt(&tx_id, AttemptStatus::Committed, None)?;
        let snap = self.publish_snapshot();
        self.inner.orch.stop_all_workers_for_restart();
        Ok(snap)
    }

    pub fn retry_sync(&self, tx_id: &str) -> UpdateResult<UpdateSnapshotDto> {
        let op = self.inner.op_lock.lock();
        self.ensure_not_recovery_blocked()?;
        let att = self
            .inner
            .engine
            .journal()
            .load_attempt(tx_id)?
            .ok_or_else(|| {
                UpdateError::new(
                    ErrorStage::Recover,
                    UpdateErrorCode::NotFound,
                    format!("unknown update tx_id '{tx_id}'"),
                )
            })?;

        // R10: `retry(tx_id)` MUST lock onto the original attempt's `target_release_id` and NEVER
        // silently switch to a different candidate!
        let rid = att.target_release_id.ok_or_else(|| {
            UpdateError::new(
                ErrorStage::Recover,
                UpdateErrorCode::NotFound,
                format!(
                    "cannot retry tx_id '{tx_id}': original attempt has no bound target_release_id (refusing to switch to an unrelated candidate)"
                ),
            )
        })?;
        let id_hex = rid.to_hex();

        // Manual retry clears ONLY health-type quarantine (NEVER security rejections — Doc 07 §11.1!).
        if let Some(q) = self.inner.engine.journal().get_quarantine(&id_hex)? {
            if q.retry_policy == "reject_digest" {
                return Err(UpdateError::new(
                    ErrorStage::Trust,
                    UpdateErrorCode::InvalidSignature,
                    format!(
                        "cannot retry permanently rejected release {id_hex}: {}",
                        q.reason
                    ),
                ));
            }
        }
        let _ = self
            .inner
            .engine
            .journal()
            .clear_health_quarantine(&id_hex);

        // Verify exact original target still exists and passes cryptographic re-verification!
        self.inner.engine.open_verified(rid).map_err(|e| {
            UpdateError::with_source(
                ErrorStage::Recover,
                e.code,
                format!(
                    "cannot retry tx_id '{tx_id}': original target release {id_hex} is no longer verified in ReleaseStore (refusing to switch candidates)"
                ),
                e,
            )
        })?;

        let short_parent = tx_id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .take(24)
            .collect::<String>();
        let retry_tx = new_tx_id(&format!("retry-{short_parent}"));
        self.inner
            .engine
            .journal()
            .append_audit_event(&serde_json::json!({
                "ts": chrono::Utc::now().to_rfc3339(),
                "event": "retry_linked",
                "parent_tx_id": tx_id,
                "tx_id": retry_tx,
                "target_release_id": id_hex,
            }));
        self.apply_verified_release_locked(&op, Some(retry_tx), rid, false)
    }

    pub fn cancel(&self, tx_id: Option<&str>) -> UpdateResult<UpdateSnapshotDto> {
        let req_tx = tx_id.map(str::trim).filter(|s| !s.is_empty());
        let action: Result<Option<Cancellation>, UpdateError> = {
            let mut st = self.inner.state.lock();
            let active_tx = st.active_tx_id.clone();
            let snap_tx = st.snapshot.tx_id.clone();
            let cur_phase = st.snapshot.phase;

            // 1. Validate requested `tx_id` strictly against active (or WaitingSafe) transaction (R10)!
            if let Some(want) = req_tx {
                if let Some(ref cur_active) = active_tx {
                    if cur_active != want {
                        return Err(UpdateError::new(
                            ErrorStage::Activate,
                            UpdateErrorCode::NotFound,
                            format!(
                                "cannot cancel tx_id '{want}': active transaction is '{cur_active}' (untouched)"
                            ),
                        ));
                    }
                } else if cur_phase == UpdatePhase::WaitingSafe
                    && snap_tx.as_deref() == Some(want)
                {
                    // Cancelling a parked WaitingSafe transaction cleanly.
                    st.snapshot.phase = UpdatePhase::Ready;
                    st.snapshot.result = "cancelled".into();
                    st.snapshot.deferred_reason = None;
                    st.snapshot.can_cancel = false;
                    drop(st);
                    if let Ok(Some(mut att)) = self.inner.engine.journal().load_attempt(want) {
                        att.phase = UpdatePhase::Ready;
                        att.status = AttemptStatus::Cancelled;
                        att.updated_at = chrono::Utc::now().timestamp();
                        let _ = self.inner.engine.journal().save_attempt(&att);
                    }
                    if let Ok(mut dep) = self.inner.engine.journal().load_deployment() {
                        dep.status_meta.waiting_safe_reason = None;
                        let _ = self.inner.engine.journal().save_deployment(&dep);
                    }
                    return Ok(self.publish_snapshot());
                } else {
                    return Err(UpdateError::new(
                        ErrorStage::Activate,
                        UpdateErrorCode::NotFound,
                        format!("cannot cancel tx_id '{want}': no matching active cancellable transaction"),
                    ));
                }
            } else if active_tx.is_none() && cur_phase == UpdatePhase::WaitingSafe {
                let waiting_tx = snap_tx.clone();
                st.snapshot.phase = UpdatePhase::Ready;
                st.snapshot.result = "cancelled".into();
                st.snapshot.deferred_reason = None;
                st.snapshot.can_cancel = false;
                drop(st);
                if let Some(wt) = waiting_tx {
                    if let Ok(Some(mut att)) = self.inner.engine.journal().load_attempt(&wt) {
                        att.phase = UpdatePhase::Ready;
                        att.status = AttemptStatus::Cancelled;
                        att.updated_at = chrono::Utc::now().timestamp();
                        let _ = self.inner.engine.journal().save_attempt(&att);
                    }
                }
                if let Ok(mut dep) = self.inner.engine.journal().load_deployment() {
                    dep.status_meta.waiting_safe_reason = None;
                    let _ = self.inner.engine.journal().save_deployment(&dep);
                }
                return Ok(self.publish_snapshot());
            }

            // 2. Reject cancellation during critical non-cancellable cutover/install phases!
            let cancellable_phase = matches!(
                cur_phase,
                UpdatePhase::Checking
                    | UpdatePhase::Downloading
                    | UpdatePhase::Verifying
                    | UpdatePhase::Staging
            );
            if !st.snapshot.can_cancel || !cancellable_phase || st.active_cancel.is_none() {
                Err(UpdateError::new(
                    ErrorStage::Activate,
                    UpdateErrorCode::BusySafePoint,
                    format!(
                        "cannot cancel in phase {:?} (critical cutover/install or no active cancellable work)",
                        cur_phase
                    ),
                ))
            } else {
                st.snapshot.can_cancel = false;
                Ok(st.active_cancel.take())
            }
        };
        let cancel = action?;
        if let Some(c) = cancel {
            c.cancel();
        }
        Ok(self.publish_snapshot())
    }

    /// Resolve a verified LKG worker path inside `ReleaseStore` for crash fallback.
    pub fn resolve_verified_lkg_worker(&self) -> Option<(PathBuf, String)> {
        let dep = self.inner.engine.journal().load_deployment().ok()?;
        let set = dep.last_known_good_set.or(dep.current_runtime_set)?;
        let rid_hex = set.worker_release?;
        let rid = ReleaseId::from_hex(&rid_hex).ok()?;
        let verified = self.inner.engine.open_verified(rid).ok()?;
        Some((
            verified.component_path(ComponentId::UiWorker),
            verified.version().to_string(),
        ))
    }

    pub fn collect_runtime_inventory(&self) -> RuntimeInventory {
        let cfg = self.inner.orch.config();
        // R07: ALWAYS use immutable startup Shell identity captured ONCE at Shell process boot!
        // Replacing `.app` on disk while Shell is alive MUST NEVER overwrite running Shell's hash.
        let startup_shell = self.inner.orch.startup_shell_identity();
        let shell_prov = self
            .inner
            .engine
            .resolve_component_provenance_by_hash(ComponentId::Shell, &startup_shell.component_hash);

        let shell_inv = LiveComponentInventory {
            id: ComponentId::Shell,
            release_id: shell_prov.as_ref().and_then(|p| p.release_id),
            bootstrap_id: shell_prov.as_ref().and_then(|p| p.bootstrap_id.clone()),
            version: shell_prov
                .as_ref()
                .map(|p| p.version.clone())
                .unwrap_or_else(|| startup_shell.version.clone()),
            build: shell_prov
                .as_ref()
                .map(|p| p.build)
                .unwrap_or(startup_shell.build),
            build_id: shell_prov
                .as_ref()
                .map(|p| p.build_id.clone())
                .unwrap_or_else(|| startup_shell.build_id.clone()),
            component_hash: startup_shell.component_hash.clone(),
            shell_code_fingerprint: startup_shell.shell_code_fingerprint.clone(),
            pid: Some(startup_shell.pid),
            pid_start_identity: Some(startup_shell.pid_start_identity.clone()),
            exec_generation: 0,
            writer_epoch: 0,
            protocols: BTreeMap::from([
                (
                    "surface".into(),
                    ProtocolRange(HOST_SURFACE_PROTOCOL_VERSION, HOST_SURFACE_PROTOCOL_VERSION),
                ),
                ("control".into(), ProtocolRange(1, 1)),
            ]),
            activation_epoch: shell_prov
                .as_ref()
                .and_then(|p| p.activation_epoch)
                .or(Some(SHELL_ACTIVATION_EPOCH)),
            handoff_read: None,
            handoff_write: None,
            db_read: None,
            db_write: None,
            reachable: true,
            health_detail: Some("healthy".into()),
        };

        let worker_inv = self.inner.orch.active_worker_spec().map(|(bin, ver)| {
            let hash = self
                .inner
                .orch
                .active_worker_hash()
                .filter(|h| !h.is_empty())
                .or_else(|| sha256_file_hex(&bin).ok())
                .unwrap_or_default();
            let worker_prov = self
                .inner
                .engine
                .resolve_component_provenance_by_hash(ComponentId::UiWorker, &hash);
            let pid = self.inner.orch.active_worker_pid();
            let mut protocols = BTreeMap::from([
                (
                    "surface".into(),
                    ProtocolRange(HOST_SURFACE_PROTOCOL_VERSION, HOST_SURFACE_PROTOCOL_VERSION),
                ),
                ("mux".into(), ProtocolRange(MUX_PROTOCOL_VERSION, MUX_PROTOCOL_VERSION)),
                ("cored".into(), ProtocolRange(CORED_PROTOCOL_VERSION, CORED_PROTOCOL_VERSION)),
            ]);
            if let Some(ref p) = worker_prov {
                if !p.protocols.is_empty() {
                    protocols = p.protocols.clone();
                }
            }
            LiveComponentInventory {
                id: ComponentId::UiWorker,
                release_id: worker_prov.as_ref().and_then(|p| p.release_id),
                bootstrap_id: worker_prov.as_ref().and_then(|p| p.bootstrap_id.clone()),
                version: worker_prov
                    .as_ref()
                    .map(|p| p.version.clone())
                    .unwrap_or(ver),
                // R07: NEVER fake Worker build with `cfg.shell_build`! Use proven build or 0 if unverified.
                build: worker_prov.as_ref().map(|p| p.build).unwrap_or(0),
                build_id: worker_prov
                    .as_ref()
                    .map(|p| p.build_id.clone())
                    .unwrap_or_else(|| format!("ui_worker-{}", pid.unwrap_or(0))),
                component_hash: hash,
                shell_code_fingerprint: None,
                pid,
                pid_start_identity: pid.and_then(snaildock_update::read_pid_start_identity),
                exec_generation: 0,
                writer_epoch: self.inner.orch.active_worker_generation(),
                protocols,
                activation_epoch: None,
                handoff_read: worker_prov
                    .as_ref()
                    .and_then(|p| p.handoff_read)
                    .or(Some(ProtocolRange(
                        HANDOFF_ENVELOPE_SCHEMA_VERSION,
                        HANDOFF_ENVELOPE_SCHEMA_VERSION,
                    ))),
                handoff_write: worker_prov
                    .as_ref()
                    .and_then(|p| p.handoff_write)
                    .or(Some(HANDOFF_ENVELOPE_SCHEMA_VERSION)),
                db_read: None,
                db_write: None,
                reachable: true,
                health_detail: Some("healthy".into()),
            }
        });

        let mut live_pty_count = 0usize;
        let muxd_inv = cfg.muxd_socket.as_ref().map(|sock| {
            match MuxClient::connect(sock, &cfg.shell_version).and_then(|c| c.ping_detailed()) {
                Ok(p) => {
                    live_pty_count = p.live_sessions;
                    let hash = proc_exe_hash(p.daemon_pid);
                    let mux_prov = self
                        .inner
                        .engine
                        .resolve_component_provenance_by_hash(ComponentId::Muxd, &hash);
                    let mut protocols = BTreeMap::from([(
                        "mux".into(),
                        ProtocolRange(p.protocol_version, p.protocol_version),
                    )]);
                    if let Some(ref mp) = mux_prov {
                        if !mp.protocols.is_empty() {
                            protocols = mp.protocols.clone();
                        }
                    }
                    LiveComponentInventory {
                        id: ComponentId::Muxd,
                        release_id: mux_prov.as_ref().and_then(|mp| mp.release_id),
                        bootstrap_id: mux_prov.as_ref().and_then(|mp| mp.bootstrap_id.clone()),
                        version: if !p.daemon_version.is_empty() {
                            p.daemon_version
                        } else {
                            mux_prov
                                .as_ref()
                                .map(|mp| mp.version.clone())
                                .unwrap_or_default()
                        },
                        build: mux_prov.as_ref().map(|mp| mp.build).unwrap_or(0),
                        build_id: if !p.daemon_build_id.is_empty() {
                            p.daemon_build_id
                        } else {
                            mux_prov
                                .as_ref()
                                .map(|mp| mp.build_id.clone())
                                .unwrap_or_else(|| format!("muxd-pid-{}", p.daemon_pid))
                        },
                        component_hash: hash,
                        shell_code_fingerprint: None,
                        pid: Some(p.daemon_pid),
                        pid_start_identity: snaildock_update::read_pid_start_identity(p.daemon_pid),
                        exec_generation: p.exec_generation,
                        writer_epoch: 0,
                        protocols,
                        activation_epoch: None,
                        handoff_read: mux_prov
                            .as_ref()
                            .and_then(|mp| mp.handoff_read)
                            .or(Some(ProtocolRange(1, 1))),
                        handoff_write: mux_prov
                            .as_ref()
                            .and_then(|mp| mp.handoff_write)
                            .or(Some(1)),
                        db_read: None,
                        db_write: None,
                        reachable: true,
                        health_detail: Some("healthy".into()),
                    }
                }
                Err(_) => unreachable_component(ComponentId::Muxd),
            }
        });

        let cored_inv = cfg.cored_socket.as_ref().map(|sock| {
            match CoredClient::new(sock.clone()).ping_detailed() {
                Ok(p) => {
                    let hash = proc_exe_hash(p.daemon_pid);
                    let cored_prov = self
                        .inner
                        .engine
                        .resolve_component_provenance_by_hash(ComponentId::Cored, &hash);
                    let db_ver = p.db_schema_version.max(1);
                    let mut protocols = BTreeMap::from([(
                        "cored".into(),
                        ProtocolRange(p.protocol_version, p.protocol_version),
                    )]);
                    if let Some(ref cp) = cored_prov {
                        if !cp.protocols.is_empty() {
                            protocols = cp.protocols.clone();
                        }
                    }
                    LiveComponentInventory {
                        id: ComponentId::Cored,
                        release_id: cored_prov.as_ref().and_then(|cp| cp.release_id),
                        bootstrap_id: cored_prov.as_ref().and_then(|cp| cp.bootstrap_id.clone()),
                        version: if !p.daemon_version.is_empty() {
                            p.daemon_version
                        } else {
                            cored_prov
                                .as_ref()
                                .map(|cp| cp.version.clone())
                                .unwrap_or_default()
                        },
                        build: cored_prov.as_ref().map(|cp| cp.build).unwrap_or(0),
                        build_id: cored_prov
                            .as_ref()
                            .map(|cp| cp.build_id.clone())
                            .unwrap_or_else(|| format!("cored-pid-{}", p.daemon_pid)),
                        component_hash: hash,
                        shell_code_fingerprint: None,
                        pid: Some(p.daemon_pid),
                        pid_start_identity: snaildock_update::read_pid_start_identity(p.daemon_pid),
                        exec_generation: 0,
                        writer_epoch: p.active_generation,
                        protocols,
                        activation_epoch: None,
                        handoff_read: cored_prov
                            .as_ref()
                            .and_then(|cp| cp.handoff_read)
                            .or(Some(ProtocolRange(
                                CORED_HANDOFF_SCHEMA_VERSION,
                                CORED_HANDOFF_SCHEMA_VERSION,
                            ))),
                        handoff_write: cored_prov
                            .as_ref()
                            .and_then(|cp| cp.handoff_write)
                            .or(Some(CORED_HANDOFF_SCHEMA_VERSION)),
                        db_read: cored_prov
                            .as_ref()
                            .and_then(|cp| cp.db_read)
                            .or(Some(ProtocolRange(1, db_ver))),
                        db_write: cored_prov
                            .as_ref()
                            .and_then(|cp| cp.db_write)
                            .or(Some(db_ver)),
                        reachable: true,
                        health_detail: Some("healthy".into()),
                    }
                }
                Err(_) => unreachable_component(ComponentId::Cored),
            }
        });

        let target_bundle = self.inner.orch.resolved_app_bundle();
        let disk = if let Some(ref app) = target_bundle {
            let plist = read_bundle_plist_meta(app).ok();
            let tree = snaildock_update::compute_bundle_tree_seal(app)
                .ok()
                .map(|s| s.tree_sha256);
            DiskInventory {
                target_bundle_path: Some(app.to_string_lossy().into_owned()),
                installed_tree_sha256: tree,
                installed_version: plist.as_ref().map(|p| p.short_version.clone()),
                installed_build: plist.map(|p| p.build_number),
                writable: is_target_parent_writable(app),
                app_translocated: is_app_translocated(app),
                read_only_volume: app.to_string_lossy().starts_with("/Volumes/")
                    && !is_target_parent_writable(app),
                free_bytes: snaildock_update::available_disk_bytes(app),
            }
        } else {
            DiskInventory {
                target_bundle_path: None,
                installed_tree_sha256: None,
                installed_version: None,
                installed_build: None,
                writable: false,
                app_translocated: false,
                read_only_volume: false,
                free_bytes: snaildock_update::available_disk_bytes(self.inner.engine.data_dir()),
            }
        };

        // R07: Hook is an on-demand disk CLI entrypoint, NOT a persistent daemon! Record it with
        // explicit `disk_entry_verified` / `disk_entry_unverified` health and `pid: None` so it is
        // never confused with a live probed running client.
        let hook_inv = target_bundle
            .as_deref()
            .map(|app| app.join(ComponentId::Hook.bundle_rel_path()))
            .filter(|p| p.is_file())
            .map(|p| {
                let hash = sha256_file_hex(&p).unwrap_or_default();
                let hook_prov = self
                    .inner
                    .engine
                    .resolve_component_provenance_by_hash(ComponentId::Hook, &hash);
                let mut protocols = BTreeMap::from([(
                    "cored".into(),
                    ProtocolRange(CORED_PROTOCOL_VERSION, CORED_PROTOCOL_VERSION),
                )]);
                if let Some(ref hp) = hook_prov {
                    if !hp.protocols.is_empty() {
                        protocols = hp.protocols.clone();
                    }
                }
                LiveComponentInventory {
                    id: ComponentId::Hook,
                    release_id: hook_prov.as_ref().and_then(|hp| hp.release_id),
                    bootstrap_id: hook_prov.as_ref().and_then(|hp| hp.bootstrap_id.clone()),
                    version: hook_prov
                        .as_ref()
                        .map(|hp| hp.version.clone())
                        .or_else(|| disk.installed_version.clone())
                        .unwrap_or_default(),
                    build: hook_prov
                        .as_ref()
                        .map(|hp| hp.build)
                        .or(disk.installed_build)
                        .unwrap_or(0),
                    build_id: hook_prov
                        .as_ref()
                        .map(|hp| hp.build_id.clone())
                        .unwrap_or_else(|| "hook-disk-entry".into()),
                    component_hash: hash,
                    shell_code_fingerprint: None,
                    pid: None,
                    pid_start_identity: None,
                    exec_generation: 0,
                    writer_epoch: 0,
                    protocols,
                    activation_epoch: None,
                    handoff_read: None,
                    handoff_write: None,
                    db_read: None,
                    db_write: None,
                    reachable: true,
                    health_detail: Some(if hook_prov.is_some() {
                        "disk_entry_verified".into()
                    } else {
                        "disk_entry_unverified".into()
                    }),
                }
            });

        RuntimeInventory {
            host_os_version: detect_macos_version(),
            host_arch: snaildock_domain::host_release_arch().to_string(),
            engine_schema: UPDATE_ENGINE_SCHEMA_V1,
            shell: shell_inv,
            worker: worker_inv,
            muxd: muxd_inv,
            cored: cored_inv,
            hook: hook_inv,
            disk,
            activity: self.inner.orch.capture_activity_inventory(live_pty_count),
        }
    }

    fn handoff_muxd(
        &self,
        tx_id: &str,
        mux_bin: &Path,
        mux_sock: &Path,
        verified: &VerifiedRelease,
    ) -> UpdateResult<serde_json::Value> {
        let target_hash = verified
            .payload()
            .component(ComponentId::Muxd)
            .map(|c| c.sha256.clone())
            .unwrap_or_default();
        let cli = MuxClient::connect(mux_sock, &self.inner.orch.config().shell_version).map_err(
            |e| {
                UpdateError::with_source(
                    ErrorStage::Activate,
                    UpdateErrorCode::DaemonHandoffFailed,
                    "connect muxd before handoff",
                    e,
                )
            },
        )?;
        let before = cli.ping_detailed().map_err(|e| {
            UpdateError::with_source(
                ErrorStage::Activate,
                UpdateErrorCode::DaemonHandoffFailed,
                "ping muxd before handoff",
                e,
            )
        })?;
        let before_hash = proc_exe_hash(before.daemon_pid);
        let live_before: HashMap<String, (i32, u64, u64)> = cli
            .list_sessions()
            .unwrap_or_default()
            .into_iter()
            .filter(|s| !s.exited)
            .map(|s| (s.session_id, (s.child_pid, s.seq, s.generation)))
            .collect();

        let rpc_res = cli.hot_exec_upgrade_with_tx(
            mux_bin,
            Some(verified.version()),
            Some(tx_id),
            Some(before.exec_generation),
        );
        drop(cli);

        let inject_ack_loss = {
            let mut g = self.inner.daemon_ack_loss_fault.lock();
            if *g == Some(ComponentId::Muxd) {
                *g = None;
                true
            } else {
                false
            }
        };

        let rpc_err_opt: Option<String> = if inject_ack_loss {
            Some("simulated lost ACK after muxd hot_exec_upgrade request".into())
        } else {
            rpc_res.err().map(|e| e.to_string())
        };

        // Definitive pre-mutation semantic rejections never started execv -> fail immediately.
        if let Some(ref msg) = rpc_err_opt {
            if msg.contains("tx_id_conflict")
                || msg.contains("exec_generation fence mismatch")
                || msg.contains("self-check")
                || msg.contains("version mismatch")
                || msg.contains("not executable")
                || msg.contains("already in progress")
            {
                return Err(UpdateError::new(
                    ErrorStage::Activate,
                    UpdateErrorCode::DaemonHandoffFailed,
                    format!("muxd hot_exec_upgrade rejected before execv: {msg}"),
                ));
            }
        }

        // R08: Whether ACK succeeded OR was lost, ALWAYS inspect live muxd before deciding
        // (NEVER blindly re-send HotExecUpgrade!).
        let dl = Instant::now() + Duration::from_secs(5);
        let mut last_still_old = false;
        while Instant::now() < dl {
            thread::sleep(Duration::from_millis(25));
            let Ok(reconn) =
                MuxClient::connect(mux_sock, &self.inner.orch.config().shell_version)
            else {
                last_still_old = false;
                continue;
            };
            let Ok(after) = reconn.ping_detailed() else {
                last_still_old = false;
                continue;
            };
            let advanced = after.exec_generation > before.exec_generation
                || after.last_tx_id.as_deref() == Some(tx_id);
            if !advanced {
                // Still on exact pre-handoff v1 identity (either execv hasn't fired yet or execv
                // syscall failed cleanly and v1 resumed serving!).
                let cur_hash = proc_exe_hash(after.daemon_pid);
                last_still_old = after.daemon_pid == before.daemon_pid
                    && after.exec_generation == before.exec_generation
                    && (before_hash.is_empty() || cur_hash == before_hash);
                if rpc_err_opt.is_some()
                    && last_still_old
                    && dl.saturating_duration_since(Instant::now()) < Duration::from_millis(4500)
                {
                    return Err(UpdateError::new(
                        ErrorStage::Activate,
                        UpdateErrorCode::DaemonHandoffFailed,
                        format!(
                            "muxd handoff ACK lost/failed and live inspection confirmed daemon remained on pre-handoff identity (pid={}, exec_gen={}): {}",
                            after.daemon_pid,
                            after.exec_generation,
                            rpc_err_opt.as_deref().unwrap_or("unknown")
                        ),
                    ));
                }
                continue;
            }
            if after.daemon_pid != before.daemon_pid {
                return Err(UpdateError::new(
                    ErrorStage::Activate,
                    UpdateErrorCode::DaemonHandoffFailed,
                    format!(
                        "muxd PID changed across in-place execv ({} -> {})",
                        before.daemon_pid, after.daemon_pid
                    ),
                ));
            }
            if after.daemon_version != verified.version() {
                return Err(UpdateError::new(
                    ErrorStage::Activate,
                    UpdateErrorCode::DaemonHandoffFailed,
                    format!(
                        "muxd version mismatch after execv: expected {}, got {}",
                        verified.version(),
                        after.daemon_version
                    ),
                ));
            }
            let after_hash = proc_exe_hash(after.daemon_pid);
            if !target_hash.is_empty() && !after_hash.is_empty() && after_hash != target_hash {
                return Err(UpdateError::new(
                    ErrorStage::Activate,
                    UpdateErrorCode::DaemonHandoffFailed,
                    format!(
                        "muxd binary hash mismatch after execv: expected {target_hash}, got {after_hash}"
                    ),
                ));
            }
            let sessions_after: HashMap<String, (i32, u64, u64)> = reconn
                .list_sessions()
                .unwrap_or_default()
                .into_iter()
                .map(|s| (s.session_id, (s.child_pid, s.seq, s.generation)))
                .collect();
            for (sid, (cpid, b_seq, b_gen)) in &live_before {
                match sessions_after.get(sid) {
                    Some((ap, a_seq, a_gen)) if ap == cpid && a_seq >= b_seq && a_gen >= b_gen => {}
                    Some((ap, a_seq, a_gen)) => {
                        return Err(UpdateError::new(
                            ErrorStage::Activate,
                            UpdateErrorCode::RecoveryRequired,
                            format!(
                                "muxd session '{sid}' invariant broken across execv (child_pid {cpid}->{ap}, seq {b_seq}->{a_seq}, gen {b_gen}->{a_gen})"
                            ),
                        ));
                    }
                    None => {
                        return Err(UpdateError::new(
                            ErrorStage::Activate,
                            UpdateErrorCode::RecoveryRequired,
                            format!("muxd lost PTY session '{sid}' (child_pid={cpid}) across execv"),
                        ));
                    }
                }
            }
            return Ok(serde_json::json!({
                "pid": after.daemon_pid,
                "exec_generation": after.exec_generation,
                "version": after.daemon_version,
                "component_hash": after_hash,
                "recovered_from_lost_ack": rpc_err_opt.is_some(),
                "sessions": live_before.len(),
            }));
        }

        // If v1 stayed cleanly alive on the exact pre-handoff identity (e.g. execv syscall failed
        // and muxd resumed serving all PTYs), report clean non-destructive DaemonHandoffFailed!
        if last_still_old {
            return Err(UpdateError::new(
                ErrorStage::Activate,
                UpdateErrorCode::DaemonHandoffFailed,
                format!(
                    "muxd in-place execv did not complete; original muxd (pid={}, exec_gen={}) remains healthy with all {} active PTY session(s)",
                    before.daemon_pid,
                    before.exec_generation,
                    live_before.len()
                ),
            ));
        }

        // Otherwise muxd became unreachable after execv started (single PTY owner crash!):
        // MUST record RecoveryRequired AND exact active PTY session loss — NEVER fake recovery!
        let lost_sids: Vec<&str> = live_before.keys().map(String::as_str).collect();
        Err(UpdateError::new(
            ErrorStage::Activate,
            UpdateErrorCode::RecoveryRequired,
            format!(
                "muxd failed to become healthy after in-place execv (single PTY owner limit); lost {} active PTY session(s): {:?}",
                live_before.len(),
                lost_sids
            ),
        ))
    }

    fn handoff_cored(
        &self,
        tx_id: &str,
        cored_bin: &Path,
        cored_sock: &Path,
        verified: &VerifiedRelease,
    ) -> UpdateResult<serde_json::Value> {
        let target_hash = verified
            .payload()
            .component(ComponentId::Cored)
            .map(|c| c.sha256.clone())
            .unwrap_or_default();
        let cli = CoredClient::new(cored_sock.to_path_buf());
        let before = cli.ping_detailed().map_err(|e| {
            UpdateError::with_source(
                ErrorStage::Activate,
                UpdateErrorCode::DaemonHandoffFailed,
                "ping cored before handoff",
                e,
            )
        })?;
        let before_hash = proc_exe_hash(before.daemon_pid);

        let rpc_res = cli.blue_green_upgrade_with_tx(
            cored_bin,
            Some(verified.version()),
            Some(tx_id),
            Some(before.active_generation),
        );

        let inject_ack_loss = {
            let mut g = self.inner.daemon_ack_loss_fault.lock();
            if *g == Some(ComponentId::Cored) {
                *g = None;
                true
            } else {
                false
            }
        };

        let (expected_new_pid, rpc_err_opt) = if inject_ack_loss {
            (
                None,
                Some("simulated lost ACK after cored blue_green_upgrade request".to_string()),
            )
        } else {
            match rpc_res {
                Ok((_old_pid, new_pid, media_port)) => {
                    if media_port != before.media_port {
                        return Err(UpdateError::new(
                            ErrorStage::Activate,
                            UpdateErrorCode::DaemonHandoffFailed,
                            format!(
                                "cored media port changed across SCM_RIGHTS handoff ({} -> {media_port})",
                                before.media_port
                            ),
                        ));
                    }
                    (Some(new_pid), None)
                }
                Err(e) => {
                    let msg = e.to_string();
                    if msg.contains("tx_id_conflict")
                        || msg.contains("generation_cas_conflict")
                        || msg.contains("preflight_failed")
                        || msg.contains("upgrade_in_progress")
                    {
                        return Err(UpdateError::new(
                            ErrorStage::Activate,
                            UpdateErrorCode::DaemonHandoffFailed,
                            format!("cored blue_green_upgrade rejected before handoff: {msg}"),
                        ));
                    }
                    (None, Some(msg))
                }
            }
        };

        // R08: Whether ACK succeeded OR was lost, ALWAYS inspect live cored before deciding!
        let dl = Instant::now() + Duration::from_secs(5);
        let mut last_still_old = false;
        while Instant::now() < dl {
            if let Ok(after) = cli.ping_detailed() {
                let transitioned = expected_new_pid.is_some_and(|np| after.daemon_pid == np)
                    || after.last_tx_id.as_deref() == Some(tx_id)
                    || after.daemon_pid != before.daemon_pid;
                if transitioned {
                    if after.daemon_version != verified.version() {
                        return Err(UpdateError::new(
                            ErrorStage::Activate,
                            UpdateErrorCode::DaemonHandoffFailed,
                            format!(
                                "cored version mismatch: expected {}, got {}",
                                verified.version(),
                                after.daemon_version
                            ),
                        ));
                    }
                    if after.media_port != before.media_port {
                        return Err(UpdateError::new(
                            ErrorStage::Activate,
                            UpdateErrorCode::RecoveryRequired,
                            format!(
                                "cored media port changed across handoff ({} -> {})",
                                before.media_port, after.media_port
                            ),
                        ));
                    }
                    if after.active_generation != before.active_generation
                        || after.active_worker_pid != before.active_worker_pid
                    {
                        return Err(UpdateError::new(
                            ErrorStage::Activate,
                            UpdateErrorCode::RecoveryRequired,
                            format!(
                                "cored writer authority diverged across handoff (gen {}->{}, worker_pid {}->{})",
                                before.active_generation,
                                after.active_generation,
                                before.active_worker_pid,
                                after.active_worker_pid
                            ),
                        ));
                    }
                    if after.hook_seq < before.hook_seq {
                        return Err(UpdateError::new(
                            ErrorStage::Activate,
                            UpdateErrorCode::RecoveryRequired,
                            format!(
                                "cored hook sequence regressed across handoff ({} -> {})",
                                before.hook_seq, after.hook_seq
                            ),
                        ));
                    }
                    let after_hash = proc_exe_hash(after.daemon_pid);
                    if !target_hash.is_empty()
                        && !after_hash.is_empty()
                        && after_hash != target_hash
                    {
                        return Err(UpdateError::new(
                            ErrorStage::Activate,
                            UpdateErrorCode::DaemonHandoffFailed,
                            format!(
                                "cored binary hash mismatch after handoff: expected {target_hash}, got {after_hash}"
                            ),
                        ));
                    }
                    return Ok(serde_json::json!({
                        "old_pid": before.daemon_pid,
                        "new_pid": after.daemon_pid,
                        "media_port": after.media_port,
                        "active_generation": after.active_generation,
                        "hook_seq": after.hook_seq,
                        "component_hash": after_hash,
                        "recovered_from_lost_ack": rpc_err_opt.is_some(),
                    }));
                }
                let cur_hash = proc_exe_hash(after.daemon_pid);
                last_still_old = after.daemon_pid == before.daemon_pid
                    && (before_hash.is_empty() || cur_hash == before_hash);
                if rpc_err_opt.is_some()
                    && last_still_old
                    && dl.saturating_duration_since(Instant::now()) < Duration::from_millis(4500)
                {
                    return Err(UpdateError::new(
                        ErrorStage::Activate,
                        UpdateErrorCode::DaemonHandoffFailed,
                        format!(
                            "cored handoff failed and live inspection confirmed original cored (pid={}) remains healthy: {}",
                            after.daemon_pid,
                            rpc_err_opt.as_deref().unwrap_or("unknown")
                        ),
                    ));
                }
            }
            thread::sleep(Duration::from_millis(20));
        }
        if last_still_old {
            return Err(UpdateError::new(
                ErrorStage::Activate,
                UpdateErrorCode::DaemonHandoffFailed,
                format!(
                    "cored blue-green handoff did not transition; original cored (pid={}) remains healthy",
                    before.daemon_pid
                ),
            ));
        }
        Err(UpdateError::new(
            ErrorStage::Activate,
            UpdateErrorCode::RecoveryRequired,
            "timed out waiting for cored to answer after blue-green handoff",
        ))
    }

    /// Collect live OS/RPC probes for `muxd`, `cored`, and active `ui_worker` for startup recovery (R02).
    pub fn collect_live_step_probes(&self) -> Vec<ObservedStepProbe> {
        let cfg = self.inner.orch.config();
        let mut out = crate::collect_startup_recovery_step_probes(
            cfg.muxd_socket.as_deref(),
            cfg.cored_socket.as_deref(),
            &cfg.shell_version,
        );
        if let Some(wpid) = self.inner.orch.active_worker_pid() {
            out.push(ObservedStepProbe {
                role: ComponentId::UiWorker,
                pid: Some(wpid),
                pid_start_identity: read_pid_start_identity(wpid),
                component_hash: self.inner.orch.active_worker_hash().filter(|h| !h.is_empty()),
                build_id: Some(format!("ui_worker-{wpid}")),
                exec_generation: None,
                writer_epoch: Some(self.inner.orch.active_worker_generation()),
                last_tx_id: None,
                healthy: true,
            });
        }
        out
    }

    fn clear_inflight_tx_best_effort(&self, tx_id: &str) {
        if let Ok(mut dep) = self.inner.engine.journal().load_deployment() {
            if dep.inflight_tx_id.as_deref() == Some(tx_id) {
                dep.inflight_tx_id = None;
                let _ = self.inner.engine.journal().save_deployment(&dep);
            }
        }
    }

    fn record_recovery_required_in_memory(&self, err: &UpdateError) {
        {
            let mut st = self.inner.state.lock();
            st.active_tx_id = None;
            st.active_cancel = None;
            st.snapshot.phase = UpdatePhase::RecoveryRequired;
            st.snapshot.result = "recovery_required".into();
            st.snapshot.can_cancel = false;
            st.snapshot.error = Some(err_to_dto(err));
        }
        self.publish_snapshot();
    }

    #[allow(clippy::too_many_arguments)]
    fn evaluate_live_status(
        &self,
        inv: &RuntimeInventory,
        verified: &VerifiedRelease,
        runtime_committed: bool,
        cleanup_pending: bool,
        deferred_components: &[DeferredComponentDto],
        disk_sync_error: Option<String>,
        waiting_safe_reason: Option<String>,
        recovery_reason: Option<String>,
        shell_restart_after_sync: bool,
        force_shell_restart: bool,
    ) -> EvaluatedDeploymentStatus {
        let p = verified.payload();
        let target_shell_fp =
            extract_shell_code_fingerprint(&verified.component_path(ComponentId::Shell));
        let shell_matches = p
            .component(ComponentId::Shell)
            .is_some_and(|s| shell_code_matches(&inv.shell, s, target_shell_fp.as_deref()));
        let worker_matches = inv.worker.as_ref().map(|w| {
            p.component(ComponentId::UiWorker)
                .is_some_and(|s| s.sha256 == w.component_hash)
        });
        let muxd_matches = inv.muxd.as_ref().map(|m| {
            p.component(ComponentId::Muxd)
                .is_some_and(|s| s.sha256 == m.component_hash)
        });
        let cored_matches = inv.cored.as_ref().map(|c| {
            p.component(ComponentId::Cored)
                .is_some_and(|s| s.sha256 == c.component_hash)
        });
        let has_managed_disk_bundle = inv.disk.target_bundle_path.is_some();
        let disk_matches_target = inv
            .disk
            .installed_tree_sha256
            .as_deref()
            .is_some_and(|h| h == p.bundle.tree_sha256);

        let input = DeploymentStatusInput {
            recovery_required: recovery_reason.is_some(),
            recovery_reason,
            waiting_safe_reason,
            has_target_release: true,
            runtime_committed,
            shell_matches_target: shell_matches,
            worker_matches_target: worker_matches,
            muxd_matches_target: muxd_matches,
            cored_matches_target: cored_matches,
            has_managed_disk_bundle,
            disk_matches_target,
            disk_writable: inv.disk.writable,
            disk_sync_error,
            shell_update_required: shell_restart_after_sync
                && has_managed_disk_bundle
                && (!shell_matches || force_shell_restart),
            boot_receipt_pending: false,
            cleanup_pending,
            deferred_components: deferred_components.to_vec(),
        };
        evaluate_deployment_outcome(&input)
    }

    #[allow(clippy::too_many_arguments)]
    fn finalize_partial_after_daemon_upgrade(
        &self,
        tx_id: &str,
        verified: &VerifiedRelease,
        deferred_components: Vec<DeferredComponentDto>,
        error: Option<&UpdateError>,
        waiting_safe_reason: Option<String>,
        recovery_reason: Option<String>,
        unknown_side_effects: Vec<snaildock_domain::UnknownSideEffectNotice>,
    ) -> UpdateResult<UpdateSnapshotDto> {
        let post_inv = self.collect_runtime_inventory();
        let target_shell_fp =
            extract_shell_code_fingerprint(&verified.component_path(ComponentId::Shell));
        let shell_code_matched = verified
            .payload()
            .component(ComponentId::Shell)
            .is_some_and(|s| shell_code_matches(&post_inv.shell, s, target_shell_fp.as_deref()));
        let eval = self.evaluate_live_status(
            &post_inv,
            verified,
            true,
            false,
            &deferred_components,
            None,
            waiting_safe_reason.clone(),
            recovery_reason.clone(),
            post_inv.disk.target_bundle_path.is_some() && !shell_code_matched,
            false,
        );
        let status_meta = DeploymentStatusMeta {
            deferred_components: eval.deferred_components.clone(),
            bundle_sync_pending: eval.bundle_sync_pending,
            bundle_sync_error: eval
                .bundle_sync_pending
                .then(|| eval.deferred_reason.clone())
                .flatten(),
            waiting_safe_reason,
            recovery_required_reason: recovery_reason,
            has_managed_disk_bundle: post_inv.disk.target_bundle_path.is_some(),
            shell_code_matched_release_id: shell_code_matched.then_some(verified.id()),
        };
        let attempt_status = if eval.recovery_required {
            AttemptStatus::Recovering
        } else {
            AttemptStatus::Committed
        };
        // Atomically persist measured mixed RuntimeSetRecord & ComponentInstanceRows so GC keeps
        // BOTH the newly upgraded daemon slot and the active older UI Worker slot (R07)!
        let _ = self.commit_runtime_set_atomic_with_status(
            tx_id,
            verified,
            None,
            false,
            eval.phase,
            attempt_status,
            Some(status_meta),
            error.map(|e| e.message.clone()).or_else(|| eval.deferred_reason.clone()),
        );
        if let Some(err) = error {
            if let Ok(Some(mut att)) = self.inner.engine.journal().load_attempt(tx_id) {
                att.error_code = Some(err.code.as_str().to_string());
                att.error_context = Some(err.message.clone());
                att.phase = eval.phase;
                att.status = attempt_status;
                att.updated_at = chrono::Utc::now().timestamp();
                let _ = self.inner.engine.journal().save_attempt(&att);
            }
        }
        {
            let mut st = self.inner.state.lock();
            st.active_tx_id = None;
            st.active_cancel = None;
            apply_evaluated_to_snapshot(&mut st.snapshot, &eval);
            st.snapshot.can_cancel = false;
            st.snapshot.error = error.map(err_to_dto);
            st.snapshot.unknown_side_effects = unknown_side_effects;
        }
        self.apply_inventory_to_snapshot(post_inv);
        Ok(self.publish_snapshot())
    }

    fn commit_runtime_set_atomic(
        &self,
        tx_id: &str,
        verified: &VerifiedRelease,
        worker_commit: Option<(u32, &PendingWorkerCommitInfo)>,
        cleanup_pending: bool,
    ) -> UpdateResult<()> {
        self.commit_runtime_set_atomic_with_status(
            tx_id,
            verified,
            worker_commit,
            cleanup_pending,
            UpdatePhase::RuntimeCommitted,
            AttemptStatus::Committed,
            None,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn commit_runtime_set_atomic_with_status(
        &self,
        tx_id: &str,
        verified: &VerifiedRelease,
        worker_commit: Option<(u32, &PendingWorkerCommitInfo)>,
        cleanup_pending: bool,
        new_phase: UpdatePhase,
        new_attempt_status: AttemptStatus,
        status_meta: Option<DeploymentStatusMeta>,
        note: Option<String>,
    ) -> UpdateResult<()> {
        let now = chrono::Utc::now().timestamp();
        let rid_hex = verified.id().to_hex();
        let mut inv = self.collect_runtime_inventory();
        if let Some((_, info)) = worker_commit {
            let hash = if !info.new_worker_hash.is_empty() {
                info.new_worker_hash.clone()
            } else {
                sha256_file_hex(&info.new_worker_bin).unwrap_or_default()
            };
            let w_prov = self
                .inner
                .engine
                .resolve_component_provenance_by_hash(ComponentId::UiWorker, &hash);
            let matches_target = verified
                .payload()
                .component(ComponentId::UiWorker)
                .is_some_and(|spec| spec.sha256 == hash);
            let worker_build = if matches_target {
                verified.build()
            } else {
                w_prov.as_ref().map(|p| p.build).unwrap_or(0)
            };
            let worker_build_id = verified
                .payload()
                .component(ComponentId::UiWorker)
                .filter(|spec| spec.sha256 == hash)
                .map(|spec| spec.build_id.clone())
                .or_else(|| w_prov.as_ref().map(|p| p.build_id.clone()))
                .unwrap_or_else(|| format!("ui_worker-{}", info.new_worker_pid));
            inv.worker = Some(LiveComponentInventory {
                id: ComponentId::UiWorker,
                release_id: if matches_target {
                    Some(verified.id())
                } else {
                    w_prov.as_ref().and_then(|p| p.release_id)
                },
                bootstrap_id: if matches_target {
                    None
                } else {
                    w_prov.as_ref().and_then(|p| p.bootstrap_id.clone())
                },
                version: info.new_worker_version.clone(),
                build: worker_build,
                build_id: worker_build_id,
                component_hash: hash,
                shell_code_fingerprint: None,
                pid: Some(info.new_worker_pid),
                pid_start_identity: info.new_worker_pid_start_identity.clone(),
                exec_generation: 0,
                writer_epoch: info.new_generation_id,
                protocols: BTreeMap::from([
                    (
                        "surface".into(),
                        ProtocolRange(HOST_SURFACE_PROTOCOL_VERSION, HOST_SURFACE_PROTOCOL_VERSION),
                    ),
                    (
                        "mux".into(),
                        ProtocolRange(MUX_PROTOCOL_VERSION, MUX_PROTOCOL_VERSION),
                    ),
                    (
                        "cored".into(),
                        ProtocolRange(CORED_PROTOCOL_VERSION, CORED_PROTOCOL_VERSION),
                    ),
                ]),
                activation_epoch: None,
                handoff_read: Some(ProtocolRange(
                    HANDOFF_ENVELOPE_SCHEMA_VERSION,
                    HANDOFF_ENVELOPE_SCHEMA_VERSION,
                )),
                handoff_write: Some(HANDOFF_ENVELOPE_SCHEMA_VERSION),
                db_read: None,
                db_write: None,
                reachable: true,
                health_detail: Some("healthy".into()),
            });
        }

        let mut component_instances = Vec::new();
        for comp in [
            Some(&inv.shell),
            inv.worker.as_ref(),
            inv.muxd.as_ref(),
            inv.cored.as_ref(),
            inv.hook.as_ref(),
        ]
        .into_iter()
        .flatten()
        {
            let matches_target = verified
                .payload()
                .component(comp.id)
                .is_some_and(|spec| spec.sha256 == comp.component_hash);
            let actual_release_id = if matches_target {
                Some(verified.id())
            } else {
                comp.release_id
            };
            let actual_bootstrap_id = if matches_target {
                None
            } else {
                comp.bootstrap_id.clone()
            };
            let health = comp.health_detail.clone().unwrap_or_else(|| {
                if comp.reachable {
                    "healthy".into()
                } else {
                    "unreachable".into()
                }
            });
            component_instances.push(ComponentInstanceRow {
                role: comp.id,
                release_id: actual_release_id,
                bootstrap_id: actual_bootstrap_id,
                component_hash: comp.component_hash.clone(),
                build_id: comp.build_id.clone(),
                pid: comp.pid.unwrap_or(0),
                pid_start_identity: comp.pid_start_identity.clone().unwrap_or_default(),
                exec_generation: comp.exec_generation,
                protocol_json: serde_json::to_string(&comp.protocols).unwrap_or_default(),
                writer_epoch: comp.writer_epoch,
                health,
                tx_id: Some(tx_id.to_string()),
                updated_at: now,
            });
        }

        let prev_set = self
            .inner
            .engine
            .journal()
            .load_deployment()
            .ok()
            .and_then(|d| d.current_runtime_set);
        let resolve_role_release = |role: ComponentId, comp: Option<&LiveComponentInventory>| {
            if let Some(c) = comp {
                if verified
                    .payload()
                    .component(role)
                    .is_some_and(|s| s.sha256 == c.component_hash)
                {
                    return Some(rid_hex.clone());
                }
                if let Some(rid) = c.release_id {
                    return Some(rid.to_hex());
                }
                if let Some(ref boot) = c.bootstrap_id {
                    return Some(boot.clone());
                }
            }
            prev_set.as_ref().and_then(|prev| match role {
                ComponentId::Shell => prev.shell_release.clone(),
                ComponentId::UiWorker => prev.worker_release.clone(),
                ComponentId::Muxd => prev.muxd_release.clone(),
                ComponentId::Cored => prev.cored_release.clone(),
                ComponentId::Hook => prev.hook_release.clone(),
            })
        };

        let new_runtime_set = RuntimeSetRecord {
            set_id: format!("rt-{tx_id}"),
            shell_release: resolve_role_release(ComponentId::Shell, Some(&inv.shell)),
            worker_release: resolve_role_release(ComponentId::UiWorker, inv.worker.as_ref()),
            muxd_release: resolve_role_release(ComponentId::Muxd, inv.muxd.as_ref()),
            cored_release: resolve_role_release(ComponentId::Cored, inv.cored.as_ref()),
            hook_release: resolve_role_release(ComponentId::Hook, inv.hook.as_ref()),
            verified_healthy_at: Some(now),
        };

        let (step_no, step_outcome, step_observed_identity) = match worker_commit {
            Some((no, info)) => (
                Some(no),
                Some(serde_json::json!({
                    "ok": true,
                    "cutover_ms": info.cutover_ms,
                    "short_barrier_ms": info.short_barrier_ms,
                    "flip_ms": info.flip_ms,
                    "probation_ms": info.probation_ms,
                    "replayed_inputs": info.replayed_inputs
                })),
                Some(serde_json::json!({
                    "pid": info.new_worker_pid,
                    "pid_start_identity": info.new_worker_pid_start_identity,
                    "writer_epoch": info.new_generation_id,
                    "component_hash": info.new_worker_hash,
                    "release_id": rid_hex
                })),
            ),
            None => (None, None, None),
        };

        let batch = RuntimeCommitBatch {
            tx_id: tx_id.to_string(),
            step_no,
            step_outcome,
            step_observed_identity,
            component_instances,
            new_runtime_set,
            new_phase,
            new_attempt_status,
            pending_shell_release_id: None,
            clear_inflight_tx: true,
            cleanup_pending,
            note,
            committed_at: now,
            status_meta,
        };
        self.inner
            .engine
            .journal()
            .commit_runtime_transaction(&batch)
    }

    fn resolve_staged_release_id(&self) -> Option<ReleaseId> {
        if let Some(id) = self.staged_release_id_cached() {
            if self.inner.engine.store().release_dir(id).is_dir() {
                return Some(id);
            }
        }
        self.inner
            .engine
            .journal()
            .load_deployment()
            .ok()
            .and_then(|d| d.desired_release_id)
            .filter(|&id| self.inner.engine.store().release_dir(id).is_dir())
    }

    fn build_remote_source(&self) -> UpdateResult<Arc<dyn ReleaseSource>> {
        // R11: Always validate proxy settings BEFORE using even a test/override remote source so
        // invalid custom proxy consistently returns `ProxyInvalid` with 0 HTTP requests!
        let proxy = self.inner.state.lock().proxy.clone();
        proxy.validate()?;
        if let Some(ref ov) = self.inner.remote_source_override {
            return Ok(Arc::clone(ov));
        }
        let transport = Arc::new(ReqwestTransport::new(proxy));
        let tokens = Arc::new(SystemGitHubTokenProvider { allow_gh_cli: true });
        let gh = GitHubReleaseSource::new(
            self.inner.engine.trust().github_repo.clone(),
            transport,
            tokens,
        )?;
        Ok(Arc::new(gh))
    }

    fn begin_attempt(
        &self,
        tx_id: &str,
        operation: UpdateOperation,
        phase: UpdatePhase,
        target_release_id: Option<ReleaseId>,
        cancel: Option<Cancellation>,
    ) -> UpdateResult<()> {
        let now = chrono::Utc::now().timestamp();
        let source_runtime_set_id = self
            .inner
            .engine
            .journal()
            .load_deployment()
            .ok()
            .and_then(|d| d.current_runtime_set.map(|s| s.set_id));
        self.inner.engine.journal().save_attempt(&AttemptRow {
            tx_id: tx_id.to_string(),
            target_release_id,
            source_runtime_set_id,
            operation,
            phase,
            status: AttemptStatus::Running,
            retry_after: None,
            created_at: now,
            updated_at: now,
            error_code: None,
            error_context: None,
            cleanup_pending: false,
        })?;
        {
            let mut st = self.inner.state.lock();
            st.active_tx_id = Some(tx_id.to_string());
            st.active_op = Some(operation);
            st.active_target = target_release_id;
            st.active_cancel = cancel;
            st.snapshot.tx_id = Some(tx_id.to_string());
            st.snapshot.operation = Some(operation);
            st.snapshot.phase = phase;
            st.snapshot.result = "running".into();
            st.snapshot.can_cancel = st.active_cancel.is_some()
                && matches!(
                    phase,
                    UpdatePhase::Checking
                        | UpdatePhase::Downloading
                        | UpdatePhase::Verifying
                        | UpdatePhase::Staging
                );
            st.snapshot.error = None;
        }
        self.publish_snapshot();
        Ok(())
    }

    fn finish_attempt(
        &self,
        tx_id: &str,
        status: AttemptStatus,
        note: Option<&str>,
    ) -> UpdateResult<()> {
        {
            let mut st = self.inner.state.lock();
            if st.active_tx_id.as_deref() == Some(tx_id) {
                st.active_tx_id = None;
                st.active_op = None;
                st.active_target = None;
                st.active_cancel = None;
            }
        }
        if let Some(mut att) = self.inner.engine.journal().load_attempt(tx_id)? {
            let phase = self.inner.state.lock().snapshot.phase;
            att.phase = phase;
            att.status = status;
            att.updated_at = chrono::Utc::now().timestamp();
            if let Some(m) = note {
                att.error_context = Some(m.to_string());
            }
            self.inner.engine.journal().save_attempt(&att)?;
        }
        if matches!(status, AttemptStatus::Completed | AttemptStatus::Committed) {
            let mut st = self.inner.state.lock();
            st.consecutive_transient_failures = 0;
            st.next_scheduled_retry_at = None;
            st.snapshot.retry_after_epoch = None;
        }
        Ok(())
    }

    fn fail_attempt(&self, tx_id: &str, next_phase: UpdatePhase, err: &UpdateError) {
        let status = if err.is_security_rejection() {
            AttemptStatus::Rejected
        } else if err.code == UpdateErrorCode::Cancelled {
            AttemptStatus::Cancelled
        } else {
            AttemptStatus::RetryableFailed
        };
        let is_transient_network = matches!(
            err.code,
            UpdateErrorCode::Timeout
                | UpdateErrorCode::NetworkError
                | UpdateErrorCode::Offline
                | UpdateErrorCode::RateLimited
                | UpdateErrorCode::ServerError
        );
        let (retry_after, retry_dur) = if is_transient_network {
            let next_count = {
                let mut st = self.inner.state.lock();
                st.consecutive_transient_failures =
                    st.consecutive_transient_failures.saturating_add(1);
                st.consecutive_transient_failures
            };
            let secs = snaildock_update::compute_long_term_retry_delay_secs(
                next_count,
                err.retry_after_secs,
            );
            (
                Some(chrono::Utc::now().timestamp().saturating_add(secs as i64)),
                Some(Duration::from_secs(secs)),
            )
        } else {
            let r = err
                .retry_after_secs
                .map(|s| chrono::Utc::now().timestamp().saturating_add(s as i64));
            (r, err.retry_after_secs.map(Duration::from_secs))
        };
        if let Ok(Some(mut att)) = self.inner.engine.journal().load_attempt(tx_id) {
            att.phase = next_phase;
            att.status = status;
            att.retry_after = retry_after;
            att.updated_at = chrono::Utc::now().timestamp();
            att.error_code = Some(err.code.as_str().to_string());
            att.error_context = Some(err.message.clone());
            let _ = self.inner.engine.journal().save_attempt(&att);
        }
        {
            let mut st = self.inner.state.lock();
            st.active_tx_id = None;
            st.active_op = None;
            st.active_target = None;
            st.active_cancel = None;
            if let Some(d) = retry_dur {
                st.next_scheduled_retry_at = Some(Instant::now() + d);
            }
            st.snapshot.phase = next_phase;
            st.snapshot.result = status.as_str().to_string();
            st.snapshot.retry_after_epoch = retry_after;
            st.snapshot.can_cancel = false;
            st.snapshot.error = Some(err_to_dto(err));
        }
        self.publish_snapshot();
    }

    fn set_phase(&self, phase: UpdatePhase, result: &str) {
        {
            let mut st = self.inner.state.lock();
            st.snapshot.phase = phase;
            st.snapshot.result = result.into();
            st.snapshot.can_cancel = st.active_cancel.is_some()
                && matches!(
                    phase,
                    UpdatePhase::Checking
                        | UpdatePhase::Downloading
                        | UpdatePhase::Verifying
                        | UpdatePhase::Staging
                );
        }
        self.publish_snapshot();
    }

    fn refresh_runtime_components_in_snapshot(&self) {
        let inv = self.collect_runtime_inventory();
        self.apply_inventory_to_snapshot(inv);
    }

    fn apply_inventory_to_snapshot(&self, inv: RuntimeInventory) {
        let mut comps = Vec::new();
        for c in [
            Some(inv.shell),
            inv.worker,
            inv.muxd,
            inv.cored,
            inv.hook,
        ]
        .into_iter()
        .flatten()
        {
            let health = c.health_detail.unwrap_or_else(|| {
                if c.reachable {
                    "healthy".into()
                } else {
                    "unreachable".into()
                }
            });
            comps.push(ComponentRuntimeDto {
                role: c.id.as_str().to_string(),
                version: c.version,
                build: c.build,
                build_id: c.build_id,
                component_hash: c.component_hash,
                pid: c.pid,
                exec_generation: c.exec_generation,
                health,
                protocol_summary: serde_json::to_string(&c.protocols).unwrap_or_default(),
                release_id: c.release_id.map(|r| r.to_hex()),
                bootstrap_id: c.bootstrap_id,
                pid_start_identity: c.pid_start_identity,
                writer_epoch: c.writer_epoch,
            });
        }
        let installed = inv.disk.installed_version.map(|v| ReleaseSummaryDto {
            release_id: inv.disk.installed_tree_sha256.unwrap_or_default(),
            channel: self.inner.engine.trust().channel.as_str().to_string(),
            version: v.clone(),
            build: inv.disk.installed_build.unwrap_or(0),
            release_tag: format!("v{v}"),
            published_at: None,
            archive_size: None,
        });
        let mut st = self.inner.state.lock();
        st.snapshot.live_probed = true;
        st.snapshot.runtime_components = comps;
        if installed.is_some() {
            st.snapshot.installed_release = installed;
        }
    }

    fn publish_snapshot(&self) -> UpdateSnapshotDto {
        let next_seq = self.inner.seq.fetch_add(1, Ordering::AcqRel) + 1;
        let snap = {
            let mut st = self.inner.state.lock();
            st.snapshot.schema_version = UPDATE_ENGINE_SCHEMA_V1;
            st.snapshot.seq = next_seq;
            st.snapshot.live_probed = true;
            st.snapshot.clone()
        };
        self.inner
            .orch
            .push_update_snapshot_to_active_worker(snap.clone());
        snap
    }
}

/// Save user-readable-only (`0600`) short-lived `ShellRelaunchState` (retained until new Shell
/// confirms restore via [`confirm_relaunch_checkpoint_restored`], R06).
pub fn save_relaunch_state(
    update_root: &Path,
    state: &ShellRelaunchState,
) -> UpdateResult<()> {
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

/// Save user-readable-only (`0600`) short-lived restart draft/layout checkpoint `HandoffEnvelope`
/// inside `update_root/locks/` (`0700`) and return `(path, sha256)` (R06).
pub fn save_relaunch_handoff_checkpoint(
    update_root: &Path,
    tx_id: &str,
    env: &snaildock_domain::HandoffEnvelope,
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
/// checkpoint (`relaunch-handoff-<tx>.json`) on Shell startup (P0-03, R06, DATA-01).
#[derive(Debug, Clone)]
pub enum RelaunchStateInspection {
    /// Neither `shell_relaunch_state.json` nor any orphan `relaunch-handoff-*.json` exists.
    NotDeclared,
    /// Fresh, valid `shell_relaunch_state.json` and (when declared) verified `0600` checkpoint.
    Ready {
        state: ShellRelaunchState,
        checkpoint: Option<snaildock_domain::HandoffEnvelope>,
    },
    /// A relaunch state or checkpoint was declared on disk, but is missing, unreadable, symlinked,
    /// path-escaping, digest-mismatched, corrupted JSON, or expired. Recovery materials and install
    /// backups MUST be preserved; `BootReady` and automatic cleanup MUST be blocked!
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

/// Inspect `shell_relaunch_state.json` and its declared `0600` draft/layout checkpoint WITHOUT
/// deleting them or swallowing checkpoint/state errors into `None` (P0-03).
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

/// Peek a fresh `ShellRelaunchState` WITHOUT deleting it so drafts & window layout survive crashes
/// before the new Shell confirms restore (R06).
///
/// Startup paths MUST use [`inspect_relaunch_state_and_checkpoint`] so declared-but-broken state
/// or checkpoints are never confused with `NotDeclared` (P0-03).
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

/// Load and verify the `0600` restart draft/layout checkpoint referenced by `state` WITHOUT
/// deleting it (retained until [`confirm_relaunch_checkpoint_restored`] runs, R06 / P0-03).
pub fn load_relaunch_handoff_checkpoint(
    update_root: &Path,
    state: &ShellRelaunchState,
) -> UpdateResult<Option<snaildock_domain::HandoffEnvelope>> {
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
        let actual_sha = snaildock_update::sha256_bytes_hex(&raw);
        if actual_sha != *exp_sha {
            return Err(UpdateError::new(
                ErrorStage::Recover,
                UpdateErrorCode::HashMismatch,
                "relaunch handoff checkpoint digest mismatch",
            ));
        }
    }
    let env: snaildock_domain::HandoffEnvelope = serde_json::from_slice(&raw).map_err(|e| {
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

/// Delete `shell_relaunch_state.json` and its `0600` draft checkpoint ONLY AFTER the new Shell
/// confirms that windows and drafts were restored cleanly (R06).
pub fn confirm_relaunch_checkpoint_restored(
    update_root: &Path,
    state: &ShellRelaunchState,
) {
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

pub fn save_authorized_install_request(
    update_root: &Path,
    req: &InstallRequest,
) -> UpdateResult<()> {
    use std::os::unix::fs::PermissionsExt;

    let dir = update_root.join("locks");
    fs::create_dir_all(&dir).map_err(|e| {
        UpdateError::with_source(
            ErrorStage::Restart,
            UpdateErrorCode::PermissionDenied,
            "create update locks directory",
            e,
        )
    })?;
    let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
    let path = dir.join(format!("install-req-{}.json", req.tx_id));
    if let Ok(meta) = fs::symlink_metadata(&path) {
        if meta.file_type().is_symlink() {
            return Err(UpdateError::new(
                ErrorStage::Restart,
                UpdateErrorCode::PathEscape,
                "refusing symlinked install-req authorization file",
            ));
        }
    }
    snaildock_sys::write_json_durable(&path, req).map_err(|e| {
        UpdateError::with_source(
            ErrorStage::Restart,
            UpdateErrorCode::PermissionDenied,
            "persist authorized InstallRequest",
            e,
        )
    })?;
    let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    Ok(())
}

pub fn load_authorized_install_request(
    update_root: &Path,
    tx_id: &str,
    nonce: &str,
) -> UpdateResult<InstallRequest> {
    use std::os::unix::fs::MetadataExt;

    let path = update_root
        .join("locks")
        .join(format!("install-req-{tx_id}.json"));
    let meta = fs::symlink_metadata(&path).map_err(|e| {
        UpdateError::with_source(
            ErrorStage::Install,
            UpdateErrorCode::PermissionDenied,
            format!("no authorized InstallRequest for tx {tx_id}"),
            e,
        )
    })?;
    if !meta.is_file() || meta.file_type().is_symlink() {
        return Err(UpdateError::new(
            ErrorStage::Install,
            UpdateErrorCode::PathEscape,
            "InstallRequest path must be a regular non-symlink file",
        ));
    }
    let self_uid = unsafe { libc::geteuid() };
    if meta.uid() != self_uid {
        return Err(UpdateError::new(
            ErrorStage::Install,
            UpdateErrorCode::PermissionDenied,
            format!("InstallRequest owner uid {} != current uid {self_uid}", meta.uid()),
        ));
    }
    let raw = fs::read(&path).map_err(|e| {
        UpdateError::with_source(
            ErrorStage::Install,
            UpdateErrorCode::PermissionDenied,
            format!("read authorized InstallRequest for tx {tx_id}"),
            e,
        )
    })?;
    let req: InstallRequest = serde_json::from_slice(&raw).map_err(|e| {
        UpdateError::with_source(
            ErrorStage::Install,
            UpdateErrorCode::JournalCorrupted,
            "parse authorized InstallRequest",
            e,
        )
    })?;
    if req.tx_id != tx_id || req.nonce != nonce {
        return Err(UpdateError::new(
            ErrorStage::Install,
            UpdateErrorCode::InvalidSignature,
            "InstallRequest tx_id or nonce mismatch (rejected unauthorized installer invocation)",
        ));
    }
    if let Some(exp) = req.expires_at_epoch {
        let now = chrono::Utc::now().timestamp();
        if now > exp {
            return Err(UpdateError::new(
                ErrorStage::Install,
                UpdateErrorCode::Timeout,
                format!("InstallRequest tx {tx_id} expired at {exp}"),
            ));
        }
    }
    Ok(req)
}

pub fn clear_authorized_install_request(update_root: &Path, tx_id: &str) {
    let _ = fs::remove_file(
        update_root
            .join("locks")
            .join(format!("install-req-{tx_id}.json")),
    );
}

#[derive(Debug, Clone)]
struct PreparedInstallerHelper {
    executable: PathBuf,
    staged_artifact: PathBuf,
    sha256: String,
}

#[cfg(target_os = "macos")]
fn copy_helper_app_bundle(src_app: &Path, dst_app: &Path) -> UpdateResult<()> {
    let out = std::process::Command::new("/usr/bin/ditto")
        .arg("--noqtn")
        .arg(src_app)
        .arg(dst_app)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| {
            crate::remove_staged_helper_artifact(dst_app);
            UpdateError::with_source(
                ErrorStage::Restart,
                UpdateErrorCode::PermissionDenied,
                "invoke ditto to clone trusted Shell .app bundle for restricted installer helper",
                e,
            )
        })?;
    if !out.status.success() {
        crate::remove_staged_helper_artifact(dst_app);
        return Err(UpdateError::new(
            ErrorStage::Restart,
            UpdateErrorCode::PermissionDenied,
            format!(
                "ditto failed copying trusted Shell .app bundle for restricted installer helper ({}): {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            ),
        ));
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn copy_helper_app_bundle(src_app: &Path, dst_app: &Path) -> UpdateResult<()> {
    fn copy_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
        fs::create_dir_all(dst)?;
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            let sp = entry.path();
            let dp = dst.join(entry.file_name());
            let meta = fs::symlink_metadata(&sp)?;
            if meta.file_type().is_symlink() {
                let target = fs::read_link(&sp)?;
                std::os::unix::fs::symlink(target, &dp)?;
            } else if meta.is_dir() {
                copy_recursive(&sp, &dp)?;
            } else {
                fs::copy(&sp, &dp)?;
                let _ = fs::set_permissions(&dp, meta.permissions());
            }
        }
        Ok(())
    }
    copy_recursive(src_app, dst_app).map_err(|e| {
        crate::remove_staged_helper_artifact(dst_app);
        UpdateError::with_source(
            ErrorStage::Restart,
            UpdateErrorCode::PermissionDenied,
            "copy trusted Shell .app bundle for restricted installer helper",
            e,
        )
    })
}

/// Prepare a verified temporary copy of the CURRENT trusted Shell executable inside the controlled
/// `0700` staging directory, preserving the enclosing `.app` bundle when running from a macOS app
/// bundle so Apple's `codesign --verify --strict` validates `Info.plist` and sealed resources
/// cleanly (R03).
fn prepare_controlled_installer_helper(
    tx_id: &str,
    data_dir: &Path,
    channel: snaildock_update::ReleaseChannel,
) -> UpdateResult<PreparedInstallerHelper> {
    let cur_exe = std::env::current_exe().map_err(|e| {
        UpdateError::with_source(
            ErrorStage::Restart,
            UpdateErrorCode::Internal,
            "locate current Shell executable",
            e,
        )
    })?;
    prepare_controlled_installer_helper_from_exe(&cur_exe, tx_id, data_dir, channel)
}

fn prepare_controlled_installer_helper_from_exe(
    source_exe: &Path,
    tx_id: &str,
    data_dir: &Path,
    channel: snaildock_update::ReleaseChannel,
) -> UpdateResult<PreparedInstallerHelper> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    if tx_id.is_empty()
        || tx_id.contains('/')
        || tx_id.contains('\\')
        || tx_id.contains("..")
    {
        return Err(UpdateError::new(
            ErrorStage::Restart,
            UpdateErrorCode::PathEscape,
            format!("invalid installer helper tx_id: {tx_id}"),
        ));
    }

    let cur_exe = fs::canonicalize(source_exe).map_err(|e| {
        UpdateError::with_source(
            ErrorStage::Restart,
            UpdateErrorCode::Internal,
            "canonicalize current Shell executable",
            e,
        )
    })?;
    let pre_sha = sha256_file_hex(&cur_exe)?;
    let helper_dir = data_dir.join("update/staging");
    fs::create_dir_all(&helper_dir).map_err(|e| {
        UpdateError::with_source(
            ErrorStage::Restart,
            UpdateErrorCode::PermissionDenied,
            "create controlled helper staging dir",
            e,
        )
    })?;
    let dir_meta = fs::symlink_metadata(&helper_dir).map_err(|e| {
        UpdateError::with_source(
            ErrorStage::Restart,
            UpdateErrorCode::PermissionDenied,
            "stat helper staging dir",
            e,
        )
    })?;
    if !dir_meta.is_dir() || dir_meta.file_type().is_symlink() {
        return Err(UpdateError::new(
            ErrorStage::Restart,
            UpdateErrorCode::PathEscape,
            "helper staging directory must not be a symlink",
        ));
    }
    let self_uid = unsafe { libc::geteuid() };
    if dir_meta.uid() != self_uid {
        return Err(UpdateError::new(
            ErrorStage::Restart,
            UpdateErrorCode::PermissionDenied,
            "helper staging directory is not owned by current user",
        ));
    }
    let _ = fs::set_permissions(&helper_dir, fs::Permissions::from_mode(0o700));

    // When the trusted Shell executable lives inside a signed macOS `.app` bundle, its Mach-O
    // CodeDirectory binds `Contents/Info.plist` and `_CodeSignature/CodeResources`. Copying only
    // the bare binary causes `codesign --verify --strict` to fail with `invalid Info.plist`, so
    // stage an intact copy of the `.app` bundle (`ditto --noqtn`, APFS CoW clone on same volume).
    let (staged_artifact, helper_bin) = if let Some((source_app, rel_exe)) =
        crate::enclosing_app_bundle_for_exe(&cur_exe)
    {
        let staged_app = helper_dir.join(format!("installer-{tx_id}.app"));
        crate::remove_staged_helper_artifact(&staged_app);
        copy_helper_app_bundle(&source_app, &staged_app)?;
        let _ = fs::set_permissions(&staged_app, fs::Permissions::from_mode(0o700));
        let staged_exe = staged_app.join(&rel_exe);
        let exe_meta = fs::symlink_metadata(&staged_exe).map_err(|e| {
            crate::remove_staged_helper_artifact(&staged_app);
            UpdateError::with_source(
                ErrorStage::Restart,
                UpdateErrorCode::PermissionDenied,
                "stat copied installer helper executable inside staged .app bundle",
                e,
            )
        })?;
        if !exe_meta.is_file() || exe_meta.file_type().is_symlink() || exe_meta.uid() != self_uid {
            crate::remove_staged_helper_artifact(&staged_app);
            return Err(UpdateError::new(
                ErrorStage::Restart,
                UpdateErrorCode::PathEscape,
                "staged installer helper executable inside .app bundle failed ownership/type check",
            ));
        }
        let _ = fs::set_permissions(&staged_exe, fs::Permissions::from_mode(0o700));
        (staged_app, staged_exe)
    } else {
        let helper_bin = helper_dir.join(format!("installer-{tx_id}"));
        crate::remove_staged_helper_artifact(&helper_bin);
        fs::copy(&cur_exe, &helper_bin).map_err(|e| {
            UpdateError::with_source(
                ErrorStage::Restart,
                UpdateErrorCode::PermissionDenied,
                "copy trusted Shell binary for restricted installer helper",
                e,
            )
        })?;
        let _ = fs::set_permissions(&helper_bin, fs::Permissions::from_mode(0o700));
        (helper_bin.clone(), helper_bin)
    };

    let post_sha = sha256_file_hex(&helper_bin).map_err(|e| {
        crate::remove_staged_helper_artifact(&staged_artifact);
        e
    })?;
    if pre_sha != post_sha {
        crate::remove_staged_helper_artifact(&staged_artifact);
        return Err(UpdateError::new(
            ErrorStage::Restart,
            UpdateErrorCode::HashMismatch,
            "installer helper executable changed during copy",
        ));
    }
    #[cfg(target_os = "macos")]
    if channel == snaildock_update::ReleaseChannel::Stable {
        let out = std::process::Command::new("/usr/bin/codesign")
            .args(["--verify", "--strict"])
            .arg(&helper_bin)
            .stdin(std::process::Stdio::null())
            .output()
            .map_err(|e| {
                crate::remove_staged_helper_artifact(&staged_artifact);
                UpdateError::with_source(
                    ErrorStage::Restart,
                    UpdateErrorCode::InvalidCodeSignature,
                    "invoke codesign --verify on installer helper",
                    e,
                )
            })?;
        if !out.status.success() {
            crate::remove_staged_helper_artifact(&staged_artifact);
            return Err(UpdateError::new(
                ErrorStage::Restart,
                UpdateErrorCode::InvalidCodeSignature,
                format!(
                    "installer helper failed Apple code signature verification: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ),
            ));
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = channel;
    Ok(PreparedInstallerHelper {
        executable: helper_bin,
        staged_artifact,
        sha256: post_sha,
    })
}

/// Spawn the verified detached restricted installer helper invoking `_install-tx` (Doc 07 §10.3).
fn spawn_prepared_installer_helper(
    helper: &PreparedInstallerHelper,
    tx_id: &str,
    nonce: &str,
    data_dir: &Path,
) -> UpdateResult<std::process::Child> {
    use std::os::unix::process::CommandExt;

    let mut cmd = std::process::Command::new(&helper.executable);
    cmd.args(["update", "_install-tx", "--tx-id", tx_id, "--nonce", nonce, "--data-dir"])
        .arg(data_dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    cmd.spawn().map_err(|e| {
        crate::remove_staged_helper_artifact(&helper.staged_artifact);
        UpdateError::with_source(
            ErrorStage::Restart,
            UpdateErrorCode::Internal,
            "spawn restricted installer helper",
            e,
        )
    })
}

fn candidate_to_summary(c: &ReleaseCandidate) -> ReleaseSummaryDto {
    let p = c.payload();
    ReleaseSummaryDto {
        release_id: c.release_id.to_hex(),
        channel: p.channel.as_str().to_string(),
        version: p.version.clone(),
        build: p.build,
        release_tag: p.release_tag.clone(),
        published_at: Some(p.published_at.clone()),
        archive_size: Some(p.archive.size),
    }
}

fn verified_to_summary(v: &VerifiedRelease) -> ReleaseSummaryDto {
    let p = v.payload();
    ReleaseSummaryDto {
        release_id: v.id().to_hex(),
        channel: p.channel.as_str().to_string(),
        version: p.version.clone(),
        build: p.build,
        release_tag: p.release_tag.clone(),
        published_at: Some(p.published_at.clone()),
        archive_size: Some(p.archive.size),
    }
}

fn err_to_dto(e: &UpdateError) -> UpdateErrorDto {
    UpdateErrorDto {
        code: e.code.as_str().to_string(),
        stage: e.stage.as_str().to_string(),
        retryable: e.is_retryable(),
        display_message: e.message.clone(),
    }
}

fn err_to_ctl(e: UpdateError) -> ShellControlResponse {
    ShellControlResponse::Error {
        code: e.code.as_str().to_string(),
        stage: e.stage.as_str().to_string(),
        retryable: e.is_retryable(),
        message: e.message,
    }
}

fn new_tx_id(prefix: &str) -> String {
    format!(
        "{prefix}-{}-{}",
        std::process::id(),
        snaildock_sys::monotonic_ms()
    )
}

fn push_deferred_unique(list: &mut Vec<DeferredComponentDto>, role: ComponentId, reason: String) {
    let role_s = role.as_str();
    if let Some(existing) = list.iter_mut().find(|d| d.role == role_s) {
        existing.reason = reason;
    } else {
        list.push(DeferredComponentDto {
            role: role_s.to_string(),
            reason,
        });
    }
}

fn apply_evaluated_to_snapshot(snap: &mut UpdateSnapshotDto, eval: &EvaluatedDeploymentStatus) {
    snap.phase = eval.phase;
    snap.result = eval.result.clone();
    snap.next_action = eval.next_action.clone();
    snap.partial_compatible = eval.partial_compatible;
    snap.bundle_sync_pending = eval.bundle_sync_pending;
    snap.shell_restart_required = eval.shell_restart_required;
    snap.deferred_components = eval.deferred_components.clone();
    snap.deferred_reason = eval.deferred_reason.clone();
}

fn unreachable_component(id: ComponentId) -> LiveComponentInventory {
    LiveComponentInventory {
        id,
        release_id: None,
        bootstrap_id: None,
        version: String::new(),
        build: 0,
        build_id: String::new(),
        component_hash: String::new(),
        shell_code_fingerprint: None,
        pid: None,
        pid_start_identity: None,
        exec_generation: 0,
        writer_epoch: 0,
        protocols: BTreeMap::new(),
        activation_epoch: None,
        handoff_read: None,
        handoff_write: None,
        db_read: None,
        db_write: None,
        reachable: false,
        health_detail: Some("unreachable".into()),
    }
}

fn proc_exe_hash(pid: u32) -> String {
    #[cfg(target_os = "macos")]
    {
        let mut buf = [0u8; 4096];
        let len = unsafe {
            libc::proc_pidpath(pid as libc::c_int, buf.as_mut_ptr().cast(), buf.len() as u32)
        };
        if len > 0 {
            if let Ok(path_str) = std::str::from_utf8(&buf[..len as usize]) {
                if let Ok(h) = sha256_file_hex(Path::new(path_str)) {
                    return h;
                }
            }
        }
    }
    let _ = pid;
    String::new()
}

fn detect_macos_version() -> String {
    #[cfg(target_os = "macos")]
    {
        if let Ok(out) = std::process::Command::new("/usr/bin/sw_vers")
            .arg("-productVersion")
            .output()
        {
            if out.status.success() {
                let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if !s.is_empty() {
                    return s;
                }
            }
        }
    }
    "14.0".into()
}

#[cfg(test)]
mod installer_helper_tests {
    use super::*;
    use std::collections::HashSet;
    use std::os::unix::fs::PermissionsExt;

    fn make_temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "snaildock-helper-test-{label}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn installer_helper_preserves_signed_app_bundle_verifies_and_cleans_up() {
        let root = make_temp_dir("signed-app-bundle");
        let source_app = root.join("SnailDock.app");
        let macos_dir = source_app.join("Contents/MacOS");
        let resources_dir = source_app.join("Contents/Resources");
        fs::create_dir_all(&macos_dir).unwrap();
        fs::create_dir_all(&resources_dir).unwrap();

        let source_exe = macos_dir.join("snaildock");
        fs::copy("/bin/echo", &source_exe).unwrap();
        fs::set_permissions(&source_exe, fs::Permissions::from_mode(0o755)).unwrap();

        let hook_exe = macos_dir.join("snaildock-hook");
        fs::copy("/bin/echo", &hook_exe).unwrap();
        fs::set_permissions(&hook_exe, fs::Permissions::from_mode(0o755)).unwrap();

        let res_file = resources_dir.join("sealed.txt");
        fs::write(&res_file, "sealed-resource-v1").unwrap();

        let info_plist = source_app.join("Contents/Info.plist");
        fs::write(
            &info_plist,
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key>
  <string>com.isnailbook.snaildock</string>
  <key>CFBundleExecutable</key>
  <string>snaildock</string>
  <key>CFBundleShortVersionString</key>
  <string>0.1.7</string>
  <key>CFBundleVersion</key>
  <string>12</string>
</dict>
</plist>
"#,
        )
        .unwrap();

        // Sign nested binary and enclosing `.app` bundle just like `bundle_macos_app.sh`.
        let sign_hook = std::process::Command::new("/usr/bin/codesign")
            .args([
                "--force",
                "--sign",
                "-",
                "--identifier",
                "com.isnailbook.snaildock.hook",
            ])
            .arg(&hook_exe)
            .output()
            .unwrap();
        assert!(
            sign_hook.status.success(),
            "sign hook failed: {}",
            String::from_utf8_lossy(&sign_hook.stderr)
        );
        let sign_app = std::process::Command::new("/usr/bin/codesign")
            .args(["--force", "--sign", "-"])
            .arg(&source_app)
            .output()
            .unwrap();
        assert!(
            sign_app.status.success(),
            "sign app failed: {}",
            String::from_utf8_lossy(&sign_app.stderr)
        );

        // Regression baseline: copying ONLY the bare Mach-O out of the signed `.app` bundle
        // triggers macOS `invalid Info.plist (plist or signature have been modified)`.
        let bare_copy = root.join("bare-snaildock");
        fs::copy(&source_exe, &bare_copy).unwrap();
        let bare_verify = std::process::Command::new("/usr/bin/codesign")
            .args(["--verify", "--strict"])
            .arg(&bare_copy)
            .output()
            .unwrap();
        assert!(
            !bare_verify.status.success(),
            "expected bare copy of bundle-signed binary to fail codesign"
        );
        let bare_stderr = String::from_utf8_lossy(&bare_verify.stderr);
        assert!(
            bare_stderr.contains("invalid Info.plist"),
            "expected invalid Info.plist on bare copy, got: {bare_stderr}"
        );

        // Fix: staging through `prepare_controlled_installer_helper_from_exe` preserves the
        // enclosing `.app` bundle inside `update/staging/installer-<tx>.app` so Stable codesign
        // verification passes cleanly on both prepare and helper startup.
        let data_dir = root.join("data");
        let staging_dir = data_dir.join("update/staging");
        let prepared = prepare_controlled_installer_helper_from_exe(
            &source_exe,
            "restart-53276-39791616",
            &data_dir,
            snaildock_update::ReleaseChannel::Stable,
        )
        .expect("prepare_controlled_installer_helper_from_exe must succeed for signed .app");

        assert_eq!(
            prepared.staged_artifact,
            staging_dir.join("installer-restart-53276-39791616.app")
        );
        assert!(prepared.staged_artifact.is_dir());
        assert_eq!(
            prepared.executable,
            prepared.staged_artifact.join("Contents/MacOS/snaildock")
        );
        assert_eq!(prepared.sha256, sha256_file_hex(&source_exe).unwrap());

        let verified_sha = crate::verify_controlled_helper_binary(
            &prepared.executable,
            &staging_dir,
            Some(&prepared.sha256),
            snaildock_update::ReleaseChannel::Stable,
            true,
        )
        .expect("verify_controlled_helper_binary must pass for staged .app helper");
        assert_eq!(verified_sha, prepared.sha256);

        // Wrong expected SHA must fail.
        assert!(crate::verify_controlled_helper_binary(
            &prepared.executable,
            &staging_dir,
            Some("0000000000000000000000000000000000000000000000000000000000000000"),
            snaildock_update::ReleaseChannel::Stable,
            true,
        )
        .is_err());

        // Tampering a sealed resource inside the staged `.app` must fail codesign verification.
        let staged_res = prepared.staged_artifact.join("Contents/Resources/sealed.txt");
        fs::write(&staged_res, "tampered").unwrap();
        assert!(
            crate::verify_controlled_helper_binary(
                &prepared.executable,
                &staging_dir,
                Some(&prepared.sha256),
                snaildock_update::ReleaseChannel::Stable,
                true,
            )
            .is_err(),
            "tampered sealed resource must be rejected"
        );
        fs::write(&staged_res, "sealed-resource-v1").unwrap();

        // Tampering Info.plist inside the staged `.app` must fail codesign verification.
        let staged_plist = prepared.staged_artifact.join("Contents/Info.plist");
        let orig_plist = fs::read(&staged_plist).unwrap();
        let mut tampered_plist = orig_plist.clone();
        tampered_plist.extend_from_slice(b"\n<!-- tampered -->\n");
        fs::write(&staged_plist, &tampered_plist).unwrap();
        assert!(
            crate::verify_controlled_helper_binary(
                &prepared.executable,
                &staging_dir,
                Some(&prepared.sha256),
                snaildock_update::ReleaseChannel::Stable,
                true,
            )
            .is_err(),
            "tampered Info.plist must be rejected"
        );
        fs::write(&staged_plist, &orig_plist).unwrap();

        // Cleanup removes the entire staged `.app` bundle directory cleanly.
        crate::cleanup_staged_helper_for_exe(&prepared.executable, &staging_dir);
        assert!(
            !prepared.staged_artifact.exists(),
            "staged .app bundle must be removed on cleanup"
        );
        assert_eq!(fs::read_dir(&staging_dir).unwrap().count(), 0);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn installer_helper_standalone_binary_security_guards_and_staging_sweep() {
        let root = make_temp_dir("standalone-and-guards");
        let data_dir = root.join("data");
        let staging_dir = data_dir.join("update/staging");

        // Standalone non-bundle binary stages as a single file (not `.app`).
        let standalone_src = root.join("standalone-cli");
        fs::copy("/bin/echo", &standalone_src).unwrap();
        fs::set_permissions(&standalone_src, fs::Permissions::from_mode(0o755)).unwrap();
        #[cfg(target_os = "macos")]
        {
            let sign = std::process::Command::new("/usr/bin/codesign")
                .args(["--force", "--sign", "-"])
                .arg(&standalone_src)
                .output()
                .unwrap();
            assert!(sign.status.success());
        }

        // Invalid tx_id values with path separators or traversal must be rejected.
        for bad_tx in ["", "../escape", "a/b", "tx..bad"] {
            let err = prepare_controlled_installer_helper_from_exe(
                &standalone_src,
                bad_tx,
                &data_dir,
                snaildock_update::ReleaseChannel::Stable,
            )
            .expect_err("path-escaping tx_id must be rejected");
            assert_eq!(err.code, UpdateErrorCode::PathEscape);
        }

        let prepared = prepare_controlled_installer_helper_from_exe(
            &standalone_src,
            "restart-standalone-1",
            &data_dir,
            snaildock_update::ReleaseChannel::Stable,
        )
        .expect("standalone helper staging must succeed");
        assert_eq!(
            prepared.staged_artifact,
            staging_dir.join("installer-restart-standalone-1")
        );
        assert_eq!(prepared.executable, prepared.staged_artifact);
        assert!(prepared.executable.is_file());

        let verified = crate::verify_controlled_helper_binary(
            &prepared.executable,
            &staging_dir,
            Some(&prepared.sha256),
            snaildock_update::ReleaseChannel::Stable,
            true,
        )
        .expect("standalone helper verification must pass");
        assert_eq!(verified, prepared.sha256);

        // Arbitrarily nested file inside staging (not a direct `.app` bundle) must be rejected.
        let nested_dir = staging_dir.join("untrusted-extract/bin");
        fs::create_dir_all(&nested_dir).unwrap();
        let nested_exe = nested_dir.join("snaildock");
        fs::copy(&standalone_src, &nested_exe).unwrap();
        assert!(
            crate::verify_controlled_helper_binary(
                &nested_exe,
                &staging_dir,
                None,
                snaildock_update::ReleaseChannel::Dev,
                false,
            )
            .is_err(),
            "helper nested inside arbitrary staging subdir must be rejected"
        );

        // Symlinked `.app` bundle inside staging pointing outside must be rejected.
        let outside_app = root.join("Outside.app");
        fs::create_dir_all(outside_app.join("Contents/MacOS")).unwrap();
        fs::write(outside_app.join("Contents/Info.plist"), "<plist/>").unwrap();
        fs::copy(&standalone_src, outside_app.join("Contents/MacOS/snaildock")).unwrap();
        let symlink_app = staging_dir.join("installer-symlink.app");
        std::os::unix::fs::symlink(&outside_app, &symlink_app).unwrap();
        assert!(
            crate::verify_controlled_helper_binary(
                &symlink_app.join("Contents/MacOS/snaildock"),
                &staging_dir,
                None,
                snaildock_update::ReleaseChannel::Dev,
                false,
            )
            .is_err(),
            "symlinked .app bundle must be rejected"
        );

        // Cleanup removes standalone file cleanly.
        crate::cleanup_staged_helper_for_exe(&prepared.executable, &staging_dir);
        assert!(!prepared.executable.exists());

        // `sweep_abandoned_staging_at` protects active `installer-<tx>.app` while sweeping abandoned
        // directories, files, and symlinks.
        let store = snaildock_update::ReleaseStore::new(&data_dir).unwrap();
        let live_app = staging_dir.join("installer-restart-live.app");
        let dead_app = staging_dir.join("installer-restart-dead.app");
        let dead_file = staging_dir.join("installer-restart-dead-file");
        fs::create_dir_all(live_app.join("Contents/MacOS")).unwrap();
        fs::create_dir_all(dead_app.join("Contents/MacOS")).unwrap();
        fs::write(&dead_file, b"stale").unwrap();
        let mut open_txs = HashSet::new();
        open_txs.insert("restart-live".to_string());
        let removed = store.sweep_abandoned_staging_at(&[], &open_txs, 1_700_000_000);
        assert!(removed >= 3, "expected dead app/file/symlink/nested cleaned, removed={removed}");
        assert!(live_app.exists(), "active installer-<tx>.app must be preserved during open tx");
        assert!(!dead_app.exists(), "abandoned installer-<tx>.app must be swept");
        assert!(!dead_file.exists(), "abandoned installer-<tx> file must be swept");
        assert!(outside_app.exists(), "sweeping symlink must never delete target outside staging");

        let _ = fs::remove_dir_all(&root);
    }
}
