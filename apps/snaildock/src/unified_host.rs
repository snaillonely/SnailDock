//! Unified 2-Process (`App + muxd`) Native In-Process GPUI Host & 2-Phase Dual-Window Relay.
//!
//! Merges windowing, workspace state, SQLite/JSON storage, Hook/CTL/media servers, and the single
//! [`UnifiedAppUpdateManager`] into one native GPUI `App` process while keeping `snaildock-muxd`
//! independent:
//! - Steady-state per data directory: 2 resident processes (`snaildock` + `snaildock-muxd`).
//! - Phase 1 (Background Warmup): `Old App A` stays 100% live and interactive while verifying the
//!   candidate, syncing the `.app` bundle on disk (`SyncWhileShellAlive`), spawning Candidate
//!   `App B` in hidden Standby mode (`--standby-relay`), and waiting for `B` to pre-paint its
//!   first Metal frame synchronously into `CAMetalLayer` and catch up on read-only `muxd` streams.
//! - Phase 2 (Sub-100ms Single-Writer Cutover): `A` freezes input acceptance briefly at a verified
//!   safe-point, quiesces & transfers `shell-ctl.sock`, `hook.sock`, `ctl.sock`, and
//!   `LocalMediaServer` TCP listener FDs via `SCM_RIGHTS`, executes atomic `muxd` `TransferOwners`,
//!   commits journal state, and hands `.instance.lock` + `engine.lock` to `B`.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::os::fd::OwnedFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex as StdMutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use parking_lot::Mutex;
use snaildock_domain::{
    DeferredComponentDto, HandoffEnvelope, ReleaseSummaryDto, ShellControlRequest,
    ShellControlResponse, ShellRelaunchState, UpdateOperation, UpdatePhase, UpdatePolicyDto,
    UpdateSnapshotDto, WindowRelaunchRecord, WorkerActivityReport, WorkerUpdateAction,
    CTL_PROTOCOL_VERSION, HANDOFF_ENVELOPE_SCHEMA_VERSION,
};
use snaildock_runtime::RuntimeQuiesceExport;
use snaildock_sys::{app_data_dir, mux_socket_path, shell_control_socket_path};
use snaildock_terminal::{MuxClient, MUX_PROTOCOL_VERSION};
use snaildock_ui::remote_hooks::{
    current_worker_activity_report, export_live_handoff_envelope, push_remote_update_snapshot,
    queue_apply_handoff_envelope_with_revision, RemoteUiHostCallbacks,
};
use snaildock_ui::{run_unified_in_process_gpui_app, UnifiedGpuiAppConfig};
use snaildock_update::{
    bind_restart_tx_to_synced_install_intent, check_interaction_deferral, check_relay_safepoint,
    compute_bundle_tree_seal, current_pid_start_identity, execute_install_request,
    extract_app_code_fingerprint, extract_muxd_code_fingerprint, has_verified_boot_receipt,
    is_app_translocated, is_target_parent_writable, load_dev_trust_root, load_local_trust_key,
    read_pid_start_identity, revoke_linked_restart_tx_from_install_intent, sha256_file_hex,
    verify_and_confirm_boot_ready, ActivationPlan, ActivityInventory, AttemptRow, AttemptStatus,
    BootReadyOutcome, BootVerificationEvidence, Cancellation, ComponentId, ComponentInstanceRow,
    DiskInventory, EngineOwnerLock, ErrorStage, GitHubReleaseSource, InstallReconciliation,
    InstallRequest, InstalledBundleIdentity, LiveComponentInventory, LocalFileSource,
    MacOsBundleAdapter, MuxdProbeState, PlanOptions, ProtocolRange, ReleaseCandidate,
    ReleaseChannel, ReleaseId, ReleaseSource, ReqwestTransport, RuntimeInventory, RuntimeSetRecord,
    SystemGitHubTokenProvider, TrustRoot, UpdateEngine, UpdateError, UpdateErrorCode, UpdateProxy,
    UpdateResult, VerifiedRelease, STABLE_BUNDLE_ID, UPDATE_ENGINE_SCHEMA_V2,
};

use crate::checkpoint::{
    confirm_relaunch_checkpoint_restored, load_fresh_relaunch_state,
    save_relaunch_handoff_checkpoint, save_relaunch_state,
};
use crate::control::PausableShellCtlServer;
use crate::policy::{is_cancellable_phase, AppUpdatePolicy, TriggerOrigin};
use crate::projection::{
    candidate_to_summary, err_to_ctl, err_to_dto, live_to_dto, verified_to_summary,
};
use crate::relay::{
    recv_two_phase_relay_msg, send_two_phase_relay_msg, spawn_standby_relay_candidate_app,
    wait_for_old_shell_exit, HandoffRelayClientConfig, HandoffRelayMode, HandoffRelayServer,
    RelayStageTimings, TwoPhaseRelayMsg, ENV_STANDBY_RELAY_TX_ID,
};
use crate::relay_bridge::{
    append_relay_timings_jsonl, attach_gpui_main_relay_loop, os_monotonic_us, relay_fault_point,
    MainUiRelayCmd,
};

const USER_ORIGIN_PREFIX: &str = "[origin=user] ";
const AUTO_ORIGIN_PREFIX: &str = "[origin=auto] ";

fn tag_origin_context(origin: TriggerOrigin, msg: &str) -> String {
    let clean = strip_origin_prefix(msg).1;
    match origin {
        TriggerOrigin::UserExplicit => format!("{USER_ORIGIN_PREFIX}{clean}"),
        TriggerOrigin::AutomaticScheduler => format!("{AUTO_ORIGIN_PREFIX}{clean}"),
    }
}

fn strip_origin_prefix(raw: &str) -> (Option<TriggerOrigin>, &str) {
    if let Some(rest) = raw.strip_prefix(USER_ORIGIN_PREFIX) {
        (Some(TriggerOrigin::UserExplicit), rest)
    } else if let Some(rest) = raw.strip_prefix(AUTO_ORIGIN_PREFIX) {
        (Some(TriggerOrigin::AutomaticScheduler), rest)
    } else {
        (None, raw)
    }
}

/// Measured startup identity of the running `snaildock` process, captured once at boot so in-place
/// disk bundle swaps never overwrite the running process identity (`P03`).
#[derive(Debug, Clone)]
pub struct BootRunningIdentity {
    pub version: String,
    pub build: u64,
    pub exe_hash: String,
    pub code_fp: Option<String>,
}

static BOOT_RUNNING_IDENTITY: std::sync::OnceLock<BootRunningIdentity> =
    std::sync::OnceLock::new();

pub fn capture_boot_running_identity() -> BootRunningIdentity {
    BOOT_RUNNING_IDENTITY
        .get_or_init(|| {
            let bundle = snaildock_platform::current_app_bundle_path();
            let version = bundle
                .as_deref()
                .and_then(snaildock_sys::read_app_bundle_version)
                .unwrap_or_else(|| snaildock_domain::effective_release_version().to_string());
            let build = bundle
                .as_deref()
                .and_then(snaildock_sys::read_app_bundle_build)
                .unwrap_or_else(snaildock_domain::compiled_build_number);
            let exe_path = std::env::current_exe().unwrap_or_default();
            let exe_hash = sha256_file_hex(&exe_path).unwrap_or_default();
            let code_fp = extract_app_code_fingerprint(&exe_path)
                .or_else(|| Some(env!("SNAILDOCK_APP_CODE_FP").to_string()));
            BootRunningIdentity {
                version,
                build,
                exe_hash,
                code_fp,
            }
        })
        .clone()
}

/// Resolve the active `TrustRoot` for `data_dir` without env-var trust overrides:
/// - If `expected_channel == Some(ReleaseChannel::Stable)` OR the running `.app` is the production
///   stable bundle ID (`com.isnailbook.snaildock`), ALWAYS use `TrustRoot::production(...)` (plus
///   any verified local-trust signing key initialized in `data_dir`).
/// - Otherwise if `<data_dir>/dev-trust/profile.json` exists, load the isolated dev `TrustRoot`.
/// - Otherwise return `TrustRoot::production(...)`.
pub fn resolve_trust_root_for_data_dir(data_dir: &Path) -> Result<TrustRoot> {
    resolve_trust_root_for_data_dir_for_channel(data_dir, None)
}

pub fn resolve_trust_root_for_data_dir_for_channel(
    data_dir: &Path,
    expected_channel: Option<ReleaseChannel>,
) -> Result<TrustRoot> {
    let running_bundle = snaildock_platform::current_app_bundle_path();
    let running_bid = running_bundle
        .as_deref()
        .and_then(snaildock_sys::read_app_bundle_identifier);
    let is_stable_bundle = running_bid
        .as_deref()
        .is_some_and(|b| b == STABLE_BUNDLE_ID);
    let force_stable = expected_channel == Some(ReleaseChannel::Stable) || is_stable_bundle;

    if !force_stable {
        if let Some(dev_root) = load_dev_trust_root(data_dir)? {
            return Ok(dev_root);
        }
    }
    let team_id = snaildock_platform::expected_publisher_team_identifier();
    let mut prod = TrustRoot::production(team_id)?;
    if let Some((local_key, local_prof)) = load_local_trust_key(data_dir)? {
        if let (Some(ref prod_team), Some(ref prof_team)) =
            (&prod.apple_team_id, &local_prof.apple_team_id)
        {
            if prod_team != prof_team {
                bail!(
                    "local-trust apple_team_id '{prof_team}' conflicts with production bundle Team ID '{prod_team}'"
                );
            }
        } else if prod.apple_team_id.is_none() && local_prof.apple_team_id.is_some() {
            prod.apple_team_id = local_prof.apple_team_id;
        }
        if !prod.trusted_keys.iter().any(|k| k.key_id == local_key.key_id) {
            prod.trusted_keys.push(local_key);
        }
    }
    Ok(prod)
}

/// Run single-writer startup update recovery, persisting `recovery_required_reason` when manual
/// intervention is required and returning `Some(reason)` to lock out mutations.
pub fn execute_startup_recovery(engine: &UpdateEngine) -> Option<String> {
    let blocked_reason = match engine.recover() {
        Err(err) => Some(format!(
            "startup update recovery error (manual recovery required): {err}"
        )),
        Ok(plan) => {
            if plan.needs_manual_recovery {
                Some(plan.summary)
            } else if let InstallReconciliation::RecoveryRequired { tx_id, reason } =
                plan.install_reconciliation
            {
                Some(format!("install tx {tx_id} requires manual recovery: {reason}"))
            } else {
                None
            }
        }
    };
    if let Some(ref reason) = blocked_reason {
        if let Ok(mut dep) = engine.journal().load_deployment() {
            if dep.status_meta.recovery_required_reason.is_none() {
                dep.status_meta.recovery_required_reason = Some(reason.clone());
                let _ = engine.journal().save_deployment(&dep);
            }
        }
    }
    blocked_reason
}

pub type ActivityProbeHook =
    Arc<dyn Fn() -> (ActivityInventory, Option<String>, Vec<WindowRelaunchRecord>) + Send + Sync>;

pub type StandbyRelayHook = Arc<
    dyn Fn(&str, Option<&VerifiedRelease>, bool) -> UpdateResult<UpdateSnapshotDto> + Send + Sync,
>;

/// Injectable configuration for driving [`UnifiedAppUpdateManager`] directly in isolated tests.
pub struct TestUpdateManagerOptions {
    pub policy: AppUpdatePolicy,
    pub proxy: UpdateProxy,
    pub mux_sock: PathBuf,
    pub app_bundle: Option<PathBuf>,
    pub boot_identity: BootRunningIdentity,
    pub recovery_blocked: Option<String>,
    pub release_source: Option<Arc<dyn ReleaseSource>>,
    pub activity_probe: Option<ActivityProbeHook>,
    pub standby_relay_hook: Option<StandbyRelayHook>,
}

struct UnifiedUpdateState {
    policy: AppUpdatePolicy,
    proxy: UpdateProxy,
    snapshot: UpdateSnapshotDto,
    available_candidate: Option<ReleaseCandidate>,
    staged_release_id: Option<ReleaseId>,
    active_cancel: Option<Cancellation>,
    active_tx_id: Option<String>,
    active_op: Option<UpdateOperation>,
    active_target_id: Option<ReleaseId>,
    waiting_origins: HashMap<String, TriggerOrigin>,
    last_check_at: Option<Instant>,
}

pub struct UnifiedAppUpdateManager {
    engine: Arc<UpdateEngine>,
    engine_owner_lock: Arc<Mutex<Option<EngineOwnerLock>>>,
    shell_ctl: Mutex<Option<Arc<PausableShellCtlServer>>>,
    ui_tx: Mutex<Option<async_channel::Sender<MainUiRelayCmd>>>,
    state: Mutex<UnifiedUpdateState>,
    op_lock: Mutex<()>,
    seq: AtomicU64,
    shutdown: AtomicBool,
    recovery_blocked_reason: Mutex<Option<String>>,
    scheduler_wake: (StdMutex<u64>, Condvar),
    mux_sock: PathBuf,
    app_bundle: Option<PathBuf>,
    boot_identity: BootRunningIdentity,
    release_source_override: Mutex<Option<Arc<dyn ReleaseSource>>>,
    activity_probe_override: Option<ActivityProbeHook>,
    standby_relay_override: Option<StandbyRelayHook>,
}

impl UnifiedAppUpdateManager {
    fn new(
        engine: Arc<UpdateEngine>,
        engine_owner_lock: Arc<Mutex<Option<EngineOwnerLock>>>,
        policy: AppUpdatePolicy,
        proxy: UpdateProxy,
        mux_sock: PathBuf,
        app_bundle: Option<PathBuf>,
        recovery_blocked: Option<String>,
    ) -> Arc<Self> {
        Self::build_internal(
            engine,
            engine_owner_lock,
            policy,
            proxy,
            mux_sock,
            app_bundle,
            capture_boot_running_identity(),
            recovery_blocked,
            None,
            None,
            None,
        )
    }

    pub fn new_for_tests(
        engine: Arc<UpdateEngine>,
        engine_owner_lock: Arc<Mutex<Option<EngineOwnerLock>>>,
        opts: TestUpdateManagerOptions,
    ) -> Arc<Self> {
        Self::build_internal(
            engine,
            engine_owner_lock,
            opts.policy,
            opts.proxy,
            opts.mux_sock,
            opts.app_bundle,
            opts.boot_identity,
            opts.recovery_blocked,
            opts.release_source,
            opts.activity_probe,
            opts.standby_relay_hook,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn build_internal(
        engine: Arc<UpdateEngine>,
        engine_owner_lock: Arc<Mutex<Option<EngineOwnerLock>>>,
        policy: AppUpdatePolicy,
        proxy: UpdateProxy,
        mux_sock: PathBuf,
        app_bundle: Option<PathBuf>,
        boot_identity: BootRunningIdentity,
        recovery_blocked: Option<String>,
        release_source: Option<Arc<dyn ReleaseSource>>,
        activity_probe: Option<ActivityProbeHook>,
        standby_relay_hook: Option<StandbyRelayHook>,
    ) -> Arc<Self> {
        let mut initial_snap = engine
            .snapshot_from_journal(1, true)
            .unwrap_or_else(|_| UpdateSnapshotDto {
                schema_version: UPDATE_ENGINE_SCHEMA_V2,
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

        let mut waiting_origins = HashMap::new();
        if let Ok(open) = engine.journal().list_open_attempts() {
            for att in open {
                if att.status == AttemptStatus::Waiting {
                    if let Some(ref ctx) = att.error_context {
                        if let (Some(orig), _) = strip_origin_prefix(ctx) {
                            waiting_origins.insert(att.tx_id, orig);
                        }
                    }
                }
            }
        }

        let mgr = Arc::new(Self {
            engine,
            engine_owner_lock,
            shell_ctl: Mutex::new(None),
            ui_tx: Mutex::new(None),
            state: Mutex::new(UnifiedUpdateState {
                policy,
                proxy,
                snapshot: initial_snap,
                available_candidate: None,
                staged_release_id: staged_id,
                active_cancel: None,
                active_tx_id: None,
                active_op: None,
                active_target_id: None,
                waiting_origins,
                last_check_at: None,
            }),
            op_lock: Mutex::new(()),
            seq: AtomicU64::new(1),
            shutdown: AtomicBool::new(false),
            recovery_blocked_reason: Mutex::new(recovery_blocked),
            scheduler_wake: (StdMutex::new(0), Condvar::new()),
            mux_sock,
            app_bundle,
            boot_identity,
            release_source_override: Mutex::new(release_source),
            activity_probe_override: activity_probe,
            standby_relay_override: standby_relay_hook,
        });
        let _ = mgr.project_read_only_snapshot(true);
        mgr
    }

    pub fn engine(&self) -> &Arc<UpdateEngine> {
        &self.engine
    }

    pub fn snapshot(&self) -> UpdateSnapshotDto {
        self.state.lock().snapshot.clone()
    }

    pub fn policy(&self) -> AppUpdatePolicy {
        self.state.lock().policy.clone()
    }

    pub fn set_release_source_for_tests(&self, src: Option<Arc<dyn ReleaseSource>>) {
        *self.release_source_override.lock() = src;
    }

    fn attach_ui_sender(&self, tx: async_channel::Sender<MainUiRelayCmd>) {
        *self.ui_tx.lock() = Some(tx);
    }

    pub fn attach_shell_ctl(&self, srv: Arc<PausableShellCtlServer>) {
        *self.shell_ctl.lock() = Some(srv);
    }

    pub fn wake_scheduler(&self) {
        let (lock, cvar) = &self.scheduler_wake;
        if let Ok(mut g) = lock.lock() {
            *g = g.wrapping_add(1);
            cvar.notify_all();
        }
    }

    fn publish_snapshot(&self) -> UpdateSnapshotDto {
        let next_seq = self.seq.fetch_add(1, Ordering::AcqRel) + 1;
        let snap = {
            let mut st = self.state.lock();
            st.snapshot.schema_version = UPDATE_ENGINE_SCHEMA_V2;
            st.snapshot.seq = next_seq;
            st.snapshot.live_probed = true;
            if let Some(ref d) = st.snapshot.deferred_reason {
                let (_, clean) = strip_origin_prefix(d);
                if clean.len() != d.len() {
                    st.snapshot.deferred_reason = Some(clean.to_string());
                }
            }
            st.snapshot.clone()
        };
        push_remote_update_snapshot(snap.clone());
        snap
    }

    /// Synchronize live process observations into the SQLite ledger ONLY under single-writer
    /// startup / `BootReady` / transaction-completion ownership — NEVER during read-only `status`
    /// or `doctor` queries (`B6`).
    pub fn sync_boot_runtime_to_journal(&self) {
        let _op = self.op_lock.lock();
        let _ = self.sync_live_runtime_to_journal_locked();
        let _ = self.project_read_only_snapshot(true);
    }

    fn sync_live_runtime_to_journal_locked(&self) -> RuntimeInventory {
        let inv = self.collect_runtime_inventory();
        let can_write =
            self.recovery_blocked_reason.lock().is_none() && self.engine_owner_lock.lock().is_some();
        if !can_write {
            return inv;
        }
        let now = chrono::Utc::now().timestamp();
        let app_proto_json =
            serde_json::to_string(&inv.app.protocols).unwrap_or_else(|_| "{}".into());
        let _ = self
            .engine
            .journal()
            .upsert_component_instance(&ComponentInstanceRow {
                role: ComponentId::App,
                release_id: inv.app.release_id,
                bootstrap_id: inv.app.bootstrap_id.clone(),
                component_hash: inv.app.component_hash.clone(),
                build_id: inv.app.build_id.clone(),
                pid: inv.app.pid.unwrap_or_else(std::process::id),
                pid_start_identity: inv
                    .app
                    .pid_start_identity
                    .clone()
                    .unwrap_or_else(current_pid_start_identity),
                exec_generation: inv.app.exec_generation,
                protocol_json: app_proto_json,
                writer_epoch: inv.app.writer_epoch,
                health: inv
                    .app
                    .health_detail
                    .clone()
                    .unwrap_or_else(|| "healthy".into()),
                tx_id: None,
                updated_at: now,
            });
        let mux_live = inv.muxd.live_inventory();
        if let Some(m) = mux_live {
            let mux_proto_json =
                serde_json::to_string(&m.protocols).unwrap_or_else(|_| "{}".into());
            let _ = self
                .engine
                .journal()
                .upsert_component_instance(&ComponentInstanceRow {
                    role: ComponentId::Muxd,
                    release_id: m.release_id,
                    bootstrap_id: m.bootstrap_id.clone(),
                    component_hash: m.component_hash.clone(),
                    build_id: m.build_id.clone(),
                    pid: m.pid.unwrap_or(0),
                    pid_start_identity: m.pid_start_identity.clone().unwrap_or_default(),
                    exec_generation: m.exec_generation,
                    protocol_json: mux_proto_json,
                    writer_epoch: m.writer_epoch,
                    health: m
                        .health_detail
                        .clone()
                        .unwrap_or_else(|| "healthy".into()),
                    tx_id: None,
                    updated_at: now,
                });
        }

        if let Ok(mut dep) = self.engine.journal().load_deployment() {
            let mut dep_changed = false;
            let app_origin = inv
                .app
                .release_id
                .map(|r| r.to_hex())
                .or_else(|| inv.app.bootstrap_id.clone());
            let mux_origin = mux_live
                .and_then(|m| {
                    m.release_id
                        .map(|r| r.to_hex())
                        .or_else(|| m.bootstrap_id.clone())
                })
                .or_else(|| {
                    dep.current_runtime_set
                        .as_ref()
                        .and_then(|s| s.muxd_release.clone())
                })
                .or_else(|| app_origin.clone());

            if let Some(ref a_orig) = app_origin {
                let needs_update = dep.current_runtime_set.as_ref().is_none_or(|cur| {
                    cur.app_release.as_deref() != Some(a_orig.as_str())
                        || cur.muxd_release != mux_origin
                });
                if needs_update {
                    let set = RuntimeSetRecord {
                        set_id: format!("set-{a_orig}"),
                        app_release: Some(a_orig.clone()),
                        muxd_release: mux_origin,
                        hook_release: Some(a_orig.clone()),
                        verified_healthy_at: Some(now),
                    };
                    dep.current_runtime_set = Some(set.clone());
                    if dep.last_known_good_set.is_none() {
                        dep.last_known_good_set = Some(set);
                    }
                    dep_changed = true;
                }
            }

            if dep.installed_bundle_identity.is_none() {
                if let (Some(ref path), Some(ref tree)) = (
                    inv.disk.target_bundle_path.as_ref(),
                    inv.disk.installed_tree_sha256.as_ref(),
                ) {
                    if let Some((rid, bid, ver, bld)) =
                        self.engine.resolve_bundle_provenance_by_tree_sha256(tree)
                    {
                        dep.installed_bundle_identity = Some(InstalledBundleIdentity {
                            path: path.to_string(),
                            bundle_id: self.engine.trust().bundle_id.clone(),
                            version: ver,
                            build: bld,
                            tree_sha256: tree.to_string(),
                            release_id: rid,
                            bootstrap_id: bid,
                            verified_at: now,
                        });
                        dep_changed = true;
                    }
                }
            }

            if dep_changed {
                let _ = self.engine.journal().save_deployment(&dep);
            }

            if self.state.lock().active_tx_id.is_none() {
                if let Some(rid) = dep.desired_release_id {
                    let has_open = self
                        .engine
                        .journal()
                        .list_open_attempts()
                        .is_ok_and(|v| !v.is_empty());
                    if has_open {
                        let target = self.resolve_target_app_bundle();
                        if self
                            .engine
                            .evaluate_journal_outcome(target.as_deref())
                            .is_ok_and(|ev| {
                                ev.phase == UpdatePhase::FullyApplied
                                    && !ev.recovery_required
                                    && !ev.bundle_sync_pending
                                    && !ev.shell_restart_required
                                    && !ev.partial_compatible
                            })
                        {
                            let _ = self
                                .engine
                                .journal()
                                .converge_open_attempts_for_applied_release(rid, None, None);
                        }
                    }
                }
            }
        }
        inv
    }

    /// Pure read-only projection combining persisted SQLite state with live in-memory probes (`B6`).
    /// Never writes a single row or WAL frame to `state.db`!
    fn project_read_only_snapshot(&self, notify_ui: bool) -> UpdateSnapshotDto {
        let inv = self.collect_runtime_inventory();
        let target = self.resolve_target_app_bundle();
        if let Ok(fresh) = self
            .engine
            .snapshot_from_journal_with_target(0, true, target.as_deref())
        {
            {
                let mut st = self.state.lock();
                if st.active_tx_id.is_none() {
                    let proxy_err = st.proxy.validate().err().map(|e| err_to_dto(&e));
                    let keep_unstaged_available = matches!(
                        fresh.phase,
                        UpdatePhase::Idle | UpdatePhase::FullyApplied
                    ) && st.available_candidate.as_ref().is_some_and(|cand| {
                        Some(cand.release_id.to_hex().as_str())
                            != fresh.desired_release.as_ref().map(|r| r.release_id.as_str())
                            && Some(cand.release_id.to_hex().as_str())
                                != fresh
                                    .installed_release
                                    .as_ref()
                                    .map(|r| r.release_id.as_str())
                    });
                    st.snapshot.tx_id = fresh.tx_id;
                    st.snapshot.operation = fresh.operation;
                    if keep_unstaged_available {
                        let cand_summary =
                            st.available_candidate.as_ref().map(candidate_to_summary);
                        if let Some(sum) = cand_summary {
                            st.snapshot.phase = UpdatePhase::Idle;
                            st.snapshot.result = "available".into();
                            st.snapshot.available_release = Some(sum);
                            st.snapshot.next_action = "none".into();
                        }
                    } else {
                        st.snapshot.phase = fresh.phase;
                        st.snapshot.result = fresh.result;
                        st.snapshot.available_release = fresh.available_release;
                        st.snapshot.next_action = fresh.next_action;
                    }
                    st.snapshot.staged_release = fresh.staged_release;
                    st.snapshot.installed_release = fresh.installed_release;
                    st.snapshot.code_compatible_release = fresh.code_compatible_release;
                    st.snapshot.desired_release = fresh.desired_release;
                    st.snapshot.shell_restart_required = fresh.shell_restart_required;
                    st.snapshot.bundle_sync_pending = fresh.bundle_sync_pending;
                    st.snapshot.deferred_reason = fresh
                        .deferred_reason
                        .map(|d| strip_origin_prefix(&d).1.to_string());
                    st.snapshot.error = fresh.error.or(proxy_err);
                    st.snapshot.deferred_components = fresh.deferred_components;
                    st.snapshot.partial_compatible = fresh.partial_compatible;
                }
            }
            self.apply_runtime_inventory_to_snapshot(&inv);
            if notify_ui {
                return self.publish_snapshot();
            }
            return self.state.lock().snapshot.clone();
        }
        self.apply_runtime_inventory_to_snapshot(&inv);
        self.state.lock().snapshot.clone()
    }

    fn ensure_not_recovery_blocked(&self) -> UpdateResult<()> {
        if let Some(reason) = self.recovery_blocked_reason.lock().clone() {
            return Err(UpdateError::new(
                ErrorStage::Recover,
                UpdateErrorCode::RecoveryRequired,
                format!("update mutations blocked while manual recovery is required: {reason}"),
            ));
        }
        Ok(())
    }

    fn collect_live_activity(
        &self,
    ) -> (ActivityInventory, Option<String>, Vec<WindowRelaunchRecord>) {
        if let Some(ref hook) = self.activity_probe_override {
            return hook();
        }
        let rep = current_worker_activity_report(snaildock_sys::monotonic_ms(), &[]);
        let (app_active, win_deferral, windows) =
            snaildock_platform::macos_capture_live_app_windows_for_relay();
        #[cfg(target_os = "macos")]
        let pressed = gpui::has_macos_pressed_keys_or_mouse_buttons();
        #[cfg(not(target_os = "macos"))]
        let pressed = false;

        let live_ptys =
            MuxClient::connect(&self.mux_sock, snaildock_domain::effective_release_version())
                .and_then(|c| c.list_sessions())
                .map(|v| v.into_iter().filter(|s| !s.exited).count())
                .unwrap_or(0);

        let any_fs = windows.iter().any(|w| w.was_fullscreen);
        let fs_transition = win_deferral.is_some();
        let inv = ActivityInventory {
            native_fullscreen: any_fs,
            fullscreen_transition: fs_transition,
            ime_marked_text: rep.ime_marked_text,
            mouse_drag_active: pressed,
            active_modal: rep.active_modal,
            dirty_unsaved_draft: rep.dirty_unsaved_draft,
            in_flight_document_save: rep.in_flight_document_save,
            activity_state_unknown: false,
            live_pty_count: live_ptys,
            app_active,
        };
        (inv, win_deferral, windows)
    }

    fn probe_live_muxd(
        &self,
        cur_ver: &str,
        existing_instances: &[ComponentInstanceRow],
    ) -> MuxdProbeState {
        match fs::symlink_metadata(&self.mux_sock) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return MuxdProbeState::NotRunning,
            Err(e) => {
                return MuxdProbeState::ProbeFailed {
                    reason: format!("inspect muxd socket {}: {e}", self.mux_sock.display()),
                };
            }
            Ok(_) => {}
        }

        // Distinguish a stale socket file with no listening daemon (`ConnectionRefused`/`NotFound`)
        // from an active daemon whose handshake, protocol version, or RPC fails (`A3`).
        match UnixStream::connect(&self.mux_sock) {
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                ) =>
            {
                return MuxdProbeState::NotRunning;
            }
            Err(e) => {
                return MuxdProbeState::ProbeFailed {
                    reason: format!("connect muxd socket {}: {e}", self.mux_sock.display()),
                };
            }
            Ok(probe_stream) => {
                drop(probe_stream);
            }
        }

        let client = match MuxClient::connect(&self.mux_sock, cur_ver) {
            Ok(c) => c,
            Err(e) => {
                return MuxdProbeState::ProbeFailed {
                    reason: format!("muxd handshake failed: {e:#}"),
                };
            }
        };
        let p = match client.ping_detailed() {
            Ok(d) => d,
            Err(e) => {
                return MuxdProbeState::ProbeFailed {
                    reason: format!("muxd ping failed: {e:#}"),
                };
            }
        };
        let sessions = match client.list_sessions() {
            Ok(s) => s,
            Err(e) => {
                return MuxdProbeState::ProbeFailed {
                    reason: format!("muxd list_sessions failed: {e:#}"),
                };
            }
        };
        let live_pty_count = sessions.iter().filter(|s| !s.exited).count();

        let mux_start_id = read_pid_start_identity(p.daemon_pid);
        let mux_exe_path = read_proc_exe_path(p.daemon_pid);
        let pinned_row = existing_instances.iter().find(|c| {
            c.role == ComponentId::Muxd
                && c.pid == p.daemon_pid
                && !c.component_hash.is_empty()
                && c.exec_generation == p.exec_generation
                && mux_start_id
                    .as_deref()
                    .is_some_and(|sid| c.pid_start_identity == sid)
        });
        let mhash = p
            .daemon_exe_sha256
            .clone()
            .filter(|s| !s.is_empty())
            .or_else(|| pinned_row.map(|c| c.component_hash.clone()))
            .or_else(|| {
                mux_exe_path
                    .as_deref()
                    .and_then(|ep| sha256_file_hex(ep).ok())
            })
            .unwrap_or_default();
        let mux_fp = p
            .daemon_code_fp
            .clone()
            .filter(|s| !s.is_empty())
            .or_else(|| {
                mux_exe_path.as_deref().and_then(|ep| {
                    let disk_matches_running =
                        mhash.is_empty() || sha256_file_hex(ep).ok().as_deref() == Some(&mhash);
                    disk_matches_running
                        .then(|| extract_muxd_code_fingerprint(ep))
                        .flatten()
                })
            });

        let mux_prov = self
            .engine
            .resolve_component_provenance_by_hash(ComponentId::Muxd, &mhash);
        let (mux_rel_id, mux_boot_id, mux_ver, mux_build) = if let Some(ref mp) = mux_prov {
            (
                mp.release_id,
                mp.bootstrap_id.clone(),
                mp.version.clone(),
                mp.build,
            )
        } else if let Some(row) = existing_instances.iter().find(|c| {
            c.role == ComponentId::Muxd && !mhash.is_empty() && c.component_hash == mhash
        }) {
            let bld = p
                .daemon_build
                .or_else(|| {
                    row.release_id
                        .and_then(|rid| self.engine.journal().get_release(rid).ok().flatten())
                        .map(|r| r.build)
                })
                .unwrap_or(0);
            (
                row.release_id,
                row.bootstrap_id.clone(),
                p.daemon_version.clone(),
                bld,
            )
        } else {
            (
                None,
                None,
                p.daemon_version.clone(),
                p.daemon_build.unwrap_or(0),
            )
        };

        MuxdProbeState::Healthy {
            live: LiveComponentInventory {
                id: ComponentId::Muxd,
                release_id: mux_rel_id,
                bootstrap_id: if mux_rel_id.is_none() {
                    mux_boot_id
                } else {
                    None
                },
                version: mux_ver,
                build: mux_build,
                build_id: p.daemon_build_id,
                component_hash: mhash,
                code_fingerprint: mux_fp,
                pid: Some(p.daemon_pid),
                pid_start_identity: mux_start_id,
                exec_generation: p.exec_generation,
                writer_epoch: 0,
                protocols: BTreeMap::from([(
                    "mux".into(),
                    ProtocolRange(p.protocol_version, p.protocol_version),
                )]),
                handoff_read: Some(ProtocolRange(1, 1)),
                handoff_write: Some(1),
                reachable: true,
                health_detail: Some("healthy".into()),
            },
            live_pty_count,
        }
    }

    fn collect_runtime_inventory(&self) -> RuntimeInventory {
        let app_hash = self.boot_identity.exe_hash.clone();
        let app_fp = self.boot_identity.code_fp.clone();
        let boot_ver = self.boot_identity.version.clone();
        let boot_build = self.boot_identity.build;

        let existing_instances = self
            .engine
            .journal()
            .list_component_instances()
            .unwrap_or_default();
        let app_prov = self
            .engine
            .resolve_component_provenance_by_hash(ComponentId::App, &app_hash);
        let (app_rel_id, app_boot_id, cur_ver, cur_build) = if let Some(ref p) = app_prov {
            (
                p.release_id,
                p.bootstrap_id.clone(),
                p.version.clone(),
                p.build,
            )
        } else if let Some(row) = existing_instances.iter().find(|c| {
            c.role == ComponentId::App && !app_hash.is_empty() && c.component_hash == app_hash
        }) {
            (row.release_id, row.bootstrap_id.clone(), boot_ver, boot_build)
        } else {
            (None, None, boot_ver, boot_build)
        };

        let app_inv = LiveComponentInventory {
            id: ComponentId::App,
            release_id: app_rel_id,
            bootstrap_id: if app_rel_id.is_none() {
                app_boot_id
            } else {
                None
            },
            version: cur_ver.clone(),
            build: cur_build,
            build_id: format!("app-{cur_ver}-b{cur_build}"),
            component_hash: app_hash,
            code_fingerprint: app_fp,
            pid: Some(std::process::id()),
            pid_start_identity: Some(current_pid_start_identity()),
            exec_generation: 0,
            writer_epoch: 1,
            protocols: BTreeMap::from([
                ("control".into(), ProtocolRange(1, 1)),
                (
                    "mux".into(),
                    ProtocolRange(MUX_PROTOCOL_VERSION, MUX_PROTOCOL_VERSION),
                ),
                ("hook".into(), ProtocolRange(1, 1)),
                (
                    "ctl".into(),
                    ProtocolRange(CTL_PROTOCOL_VERSION, CTL_PROTOCOL_VERSION),
                ),
            ]),
            handoff_read: Some(ProtocolRange(1, 1)),
            handoff_write: Some(HANDOFF_ENVELOPE_SCHEMA_VERSION),
            reachable: true,
            health_detail: Some("healthy".into()),
        };

        let mux_probe = self.probe_live_muxd(&cur_ver, &existing_instances);

        let target_bundle = self.resolve_target_app_bundle();
        let (inst_tree, inst_ver, inst_build, writable, translocated) =
            if let Some(ref tb) = target_bundle {
                let tree = tb
                    .is_dir()
                    .then(|| compute_bundle_tree_seal(tb).ok().map(|s| s.tree_sha256))
                    .flatten();
                let ver = snaildock_sys::read_app_bundle_version(tb);
                let bld = snaildock_sys::read_app_bundle_build(tb);
                (
                    tree,
                    ver,
                    bld,
                    is_target_parent_writable(tb),
                    is_app_translocated(tb),
                )
            } else {
                (None, None, None, false, false)
            };

        let (mut activity, _, _) = self.collect_live_activity();
        if let MuxdProbeState::Healthy { live_pty_count, .. } = mux_probe {
            activity.live_pty_count = live_pty_count;
        }
        let pending_install_unconfirmed = self
            .engine
            .journal()
            .load_deployment()
            .ok()
            .is_some_and(|d| {
                d.pending_install_json.is_some() || d.pending_app_release_id.is_some()
            });

        RuntimeInventory {
            host_os_version: macos_version_string(),
            host_arch: snaildock_domain::host_release_arch().to_string(),
            engine_schema: UPDATE_ENGINE_SCHEMA_V2,
            app: app_inv,
            muxd: mux_probe,
            disk: DiskInventory {
                target_bundle_path: target_bundle.map(|p| p.to_string_lossy().into_owned()),
                installed_tree_sha256: inst_tree,
                installed_version: inst_ver,
                installed_build: inst_build,
                writable,
                app_translocated: translocated,
                read_only_volume: false,
                free_bytes: None,
            },
            activity,
            pending_install_unconfirmed,
        }
    }

    fn refresh_runtime_components_in_snapshot(&self) {
        let inv = self.collect_runtime_inventory();
        self.apply_runtime_inventory_to_snapshot(&inv);
    }

    fn apply_runtime_inventory_to_snapshot(&self, inv: &RuntimeInventory) {
        let mut comps = vec![live_to_dto("app", &inv.app)];
        if let Some(m) = inv.muxd.live_inventory() {
            comps.push(live_to_dto("muxd", m));
        }
        let disk_prov = inv
            .disk
            .installed_tree_sha256
            .as_deref()
            .and_then(|t| self.engine.resolve_bundle_provenance_by_tree_sha256(t));
        let mut st = self.state.lock();
        st.snapshot.runtime_components = comps;
        if st.snapshot.installed_release.is_none() {
            if let (Some(v), Some(b)) = (
                inv.disk.installed_version.clone(),
                inv.disk.installed_build,
            ) {
                let rel_id_str = disk_prov
                    .and_then(|(rid, bid, _, _)| rid.map(|r| r.to_hex()).or(bid))
                    .unwrap_or_else(|| "unverified_disk".into());
                st.snapshot.installed_release = Some(ReleaseSummaryDto {
                    release_id: rel_id_str,
                    channel: self.engine.trust().channel.as_str().to_string(),
                    version: v.clone(),
                    build: b,
                    release_tag: format!("v{v}"),
                    published_at: None,
                    archive_size: None,
                });
            }
        }
    }

    fn resolve_target_app_bundle(&self) -> Option<PathBuf> {
        if let Some(ref b) = self.app_bundle {
            return Some(b.clone());
        }
        let data_dir = self.engine.data_dir();
        for rel in ["dev-trust/profile.json", "local-trust/profile.json"] {
            if let Ok(raw) = fs::read_to_string(data_dir.join(rel)) {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
                    if let Some(p) = v.get("target_app").and_then(|x| x.as_str()) {
                        let pb = PathBuf::from(p);
                        if pb.extension().and_then(|e| e.to_str()) == Some("app") {
                            return Some(pb);
                        }
                    }
                }
            }
        }
        None
    }

    fn build_remote_source(&self) -> UpdateResult<Arc<dyn ReleaseSource>> {
        let proxy = self.state.lock().proxy.clone();
        proxy.validate()?;
        if let Some(src) = self.release_source_override.lock().clone() {
            return Ok(src);
        }
        let api_override = std::env::var("SNAILDOCK_RELEASE_API_BASE")
            .ok()
            .filter(|s| !s.trim().is_empty());
        let allow_loopback = api_override.as_deref().is_some_and(|u| {
            u.starts_with("http://127.0.0.1:") || u.starts_with("http://localhost:")
        });
        let transport =
            Arc::new(ReqwestTransport::new(proxy).with_loopback_http_for_tests(allow_loopback));
        let tokens = Arc::new(SystemGitHubTokenProvider {
            allow_gh_cli: !allow_loopback,
        });
        let mut gh = GitHubReleaseSource::new(
            self.engine.trust().github_repo.clone(),
            transport,
            tokens,
        )?;
        if let Some(api) = api_override {
            gh = gh.with_api_base_for_tests(api);
        }
        Ok(Arc::new(gh))
    }

    fn save_attempt_row(
        &self,
        tx_id: &str,
        op: UpdateOperation,
        phase: UpdatePhase,
        status: AttemptStatus,
        target: Option<ReleaseId>,
        err_code: Option<String>,
        err_ctx: Option<String>,
    ) -> UpdateResult<()> {
        let now = chrono::Utc::now().timestamp();
        let existing = self.engine.journal().load_attempt(tx_id)?;
        // A1: Never silently overwrite an existing transaction's locked `target_release_id`
        // with a different candidate release!
        if let (Some(ref ex), Some(new_tid)) = (&existing, target) {
            if let Some(old_tid) = ex.target_release_id {
                if old_tid != new_tid {
                    return Err(UpdateError::new(
                        ErrorStage::Journal,
                        UpdateErrorCode::TargetIdentityChanged,
                        format!(
                            "attempt '{tx_id}' is permanently bound to release {}, refusing overwrite with {}",
                            old_tid.to_hex(),
                            new_tid.to_hex()
                        ),
                    ));
                }
            }
        }
        let created = existing.as_ref().map_or(now, |a| a.created_at);
        let effective_op = existing.as_ref().map_or(op, |a| a.operation);
        let effective_target = existing
            .as_ref()
            .and_then(|a| a.target_release_id)
            .or(target);
        self.engine.journal().save_attempt(&AttemptRow {
            tx_id: tx_id.to_string(),
            target_release_id: effective_target,
            source_runtime_set_id: None,
            operation: effective_op,
            phase,
            status,
            retry_after: None,
            created_at: created,
            updated_at: now,
            error_code: err_code,
            error_context: err_ctx,
            cleanup_pending: false,
        })
    }

    fn dedupe_inflight(
        &self,
        allowed_ops: &[UpdateOperation],
        expected_target: Option<ReleaseId>,
    ) -> Option<UpdateSnapshotDto> {
        let st = self.state.lock();
        let active_tx = st.active_tx_id.as_ref()?;
        let active_op = st.active_op?;
        if !allowed_ops.contains(&active_op) {
            return None;
        }
        if let (Some(want), Some(cur)) = (expected_target, st.active_target_id) {
            if want != cur {
                return None;
            }
        }
        let mut snap = st.snapshot.clone();
        snap.tx_id = Some(active_tx.clone());
        Some(snap)
    }

    pub fn handle_control_request(
        self: &Arc<Self>,
        req: ShellControlRequest,
    ) -> ShellControlResponse {
        match req {
            ShellControlRequest::Status => {
                // B6: Read-only projection — ZERO SQLite mutations on `status`!
                let has_active = self.state.lock().active_tx_id.is_some();
                let snapshot = if has_active {
                    self.refresh_runtime_components_in_snapshot();
                    self.state.lock().snapshot.clone()
                } else {
                    self.project_read_only_snapshot(false)
                };
                ShellControlResponse::Snapshot { snapshot }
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
                let want = self
                    .state
                    .lock()
                    .available_candidate
                    .as_ref()
                    .map(|c| c.release_id);
                if let Some(existing) =
                    self.dedupe_inflight(&[UpdateOperation::Prepare, UpdateOperation::Apply], want)
                {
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
                if tx_id.is_none() {
                    let want = {
                        let st = self.state.lock();
                        st.staged_release_id
                            .or_else(|| st.available_candidate.as_ref().map(|c| c.release_id))
                    };
                    if let Some(existing) = self
                        .dedupe_inflight(&[UpdateOperation::Apply, UpdateOperation::Prepare], want)
                    {
                        return ShellControlResponse::Snapshot { snapshot: existing };
                    }
                }
                match self.apply_sync(tx_id, explicit_shell_restart, TriggerOrigin::UserExplicit) {
                    Ok(snapshot) => ShellControlResponse::Snapshot { snapshot },
                    Err(e) => err_to_ctl(e),
                }
            }
            ShellControlRequest::UpdateRetry { tx_id } => match self.retry_sync(&tx_id) {
                Ok(snapshot) => ShellControlResponse::Snapshot { snapshot },
                Err(e) => err_to_ctl(e),
            },
            ShellControlRequest::UpdateCancel { tx_id } => {
                match self.cancel_sync(tx_id.as_deref()) {
                    Ok(snapshot) => ShellControlResponse::Snapshot { snapshot },
                    Err(e) => err_to_ctl(e),
                }
            }
            ShellControlRequest::UpdateRestartShell { silent } => {
                match self.relaunch_app_via_standby_relay(None, None, silent) {
                    Ok(snapshot) => ShellControlResponse::Snapshot { snapshot },
                    Err(e) => err_to_ctl(e),
                }
            }
            ShellControlRequest::UpdateDoctor => {
                // B6: Read-only diagnostic report — ZERO SQLite writes on `doctor`!
                let proxy = self.state.lock().proxy.clone();
                let target = self.resolve_target_app_bundle();
                match self.engine.doctor_report(target.as_deref(), &proxy, true) {
                    Ok(report) => ShellControlResponse::Doctor { report },
                    Err(e) => err_to_ctl(e),
                }
            }
        }
    }

    /// Unified synchronous entrypoint for GPUI Settings actions — calls the exact same `check_sync`,
    /// `prepare_sync`, `apply_sync`, `retry_sync`, `cancel_sync`, and policy sync as CLI (`A1`).
    pub fn handle_ui_action_sync(
        self: &Arc<Self>,
        action: WorkerUpdateAction,
    ) -> UpdateResult<UpdateSnapshotDto> {
        match action {
            WorkerUpdateAction::SyncPolicy(dto) => Ok(sync_policy_into_manager(self, dto)),
            WorkerUpdateAction::Cancel { tx_id } => self.cancel_sync(tx_id.as_deref()),
            WorkerUpdateAction::Check => {
                if let Some(existing) = self.dedupe_inflight(&[UpdateOperation::Check], None) {
                    return Ok(existing);
                }
                self.check_sync()
            }
            WorkerUpdateAction::Prepare => {
                let want = self
                    .state
                    .lock()
                    .available_candidate
                    .as_ref()
                    .map(|c| c.release_id);
                if let Some(existing) =
                    self.dedupe_inflight(&[UpdateOperation::Prepare, UpdateOperation::Apply], want)
                {
                    return Ok(existing);
                }
                self.prepare_sync()
            }
            WorkerUpdateAction::Apply => {
                let want = {
                    let st = self.state.lock();
                    st.staged_release_id
                        .or_else(|| st.available_candidate.as_ref().map(|c| c.release_id))
                };
                if let Some(existing) =
                    self.dedupe_inflight(&[UpdateOperation::Apply, UpdateOperation::Prepare], want)
                {
                    return Ok(existing);
                }
                self.apply_sync(None, false, TriggerOrigin::UserExplicit)
            }
            WorkerUpdateAction::Retry { tx_id } => {
                let Some(id) = tx_id.filter(|s| !s.trim().is_empty()) else {
                    return Err(UpdateError::new(
                        ErrorStage::Recover,
                        UpdateErrorCode::NotFound,
                        "retry requires a bound transaction tx_id",
                    ));
                };
                self.retry_sync(&id)
            }
            WorkerUpdateAction::RestartShell { silent } => {
                self.relaunch_app_via_standby_relay(None, None, silent)
            }
        }
    }

    fn snapshot_for_tx(&self, tx_id: &str) -> UpdateResult<UpdateSnapshotDto> {
        {
            let st = self.state.lock();
            if st.active_tx_id.as_deref() == Some(tx_id) {
                let mut snap = st.snapshot.clone();
                snap.tx_id = Some(tx_id.to_string());
                return Ok(snap);
            }
        }
        let att = self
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
        self.refresh_runtime_components_in_snapshot();
        let mut snap = self.state.lock().snapshot.clone();
        snap.tx_id = Some(att.tx_id.clone());
        snap.operation = Some(att.operation);
        snap.phase = att.phase;
        snap.result = att.status.as_str().to_string();
        snap.can_cancel = false;
        let cleaned_ctx = att
            .error_context
            .as_deref()
            .map(|c| strip_origin_prefix(c).1.to_string());
        if att.status == AttemptStatus::Waiting {
            snap.deferred_reason = cleaned_ctx.clone();
        }
        if att.phase == UpdatePhase::FullyApplied && att.status == AttemptStatus::Completed {
            snap.shell_restart_required = false;
            snap.bundle_sync_pending = false;
            snap.partial_compatible = false;
            snap.available_release = None;
            snap.staged_release = None;
            snap.deferred_reason = cleaned_ctx;
            snap.next_action = "none".into();
            snap.result = "ok".into();
        }
        Ok(snap)
    }

    pub fn cancel_sync(&self, tx_id_opt: Option<&str>) -> UpdateResult<UpdateSnapshotDto> {
        let req_tx = tx_id_opt.map(str::trim).filter(|s| !s.is_empty());
        let cancel_tok = {
            let mut st = self.state.lock();
            let active_tx = st.active_tx_id.clone();
            let snap_tx = st.snapshot.tx_id.clone();
            let cur_phase = st.snapshot.phase;

            if let Some(ref cur_active) = active_tx {
                if let Some(want) = req_tx {
                    if want != cur_active {
                        return Err(UpdateError::new(
                            ErrorStage::Activate,
                            UpdateErrorCode::NotFound,
                            format!(
                                "cannot cancel tx_id '{want}': active transaction is '{cur_active}' (untouched)"
                            ),
                        ));
                    }
                }
                if !st.snapshot.can_cancel
                    || !is_cancellable_phase(cur_phase)
                    || st.active_cancel.is_none()
                {
                    return Err(UpdateError::new(
                        ErrorStage::Activate,
                        UpdateErrorCode::BusySafePoint,
                        format!(
                            "cannot cancel transaction '{cur_active}' in non-cancellable phase {cur_phase:?}"
                        ),
                    ));
                }
                st.snapshot.can_cancel = false;
                st.active_cancel.clone()
            } else if let Some(want) = req_tx {
                drop(st);
                let att = self
                    .engine
                    .journal()
                    .load_attempt(want)?
                    .ok_or_else(|| {
                        UpdateError::new(
                            ErrorStage::Activate,
                            UpdateErrorCode::NotFound,
                            format!("unknown update tx_id '{want}'"),
                        )
                    })?;
                if att.status != AttemptStatus::Waiting {
                    return Err(UpdateError::new(
                        ErrorStage::Activate,
                        UpdateErrorCode::NotFound,
                        format!(
                            "cannot cancel tx_id '{want}': transaction is not active or waiting (status={})",
                            att.status.as_str()
                        ),
                    ));
                }
                let mut cancelled_att = att;
                cancelled_att.phase = UpdatePhase::Ready;
                cancelled_att.status = AttemptStatus::Cancelled;
                cancelled_att.updated_at = chrono::Utc::now().timestamp();
                self.engine.journal().save_attempt(&cancelled_att)?;
                {
                    let mut st2 = self.state.lock();
                    st2.waiting_origins.remove(want);
                    if st2.snapshot.tx_id.as_deref() == Some(want) {
                        st2.snapshot.phase = UpdatePhase::Ready;
                        st2.snapshot.result = "cancelled".into();
                        st2.snapshot.deferred_reason = None;
                        st2.snapshot.can_cancel = false;
                    }
                }
                if snap_tx.as_deref() == Some(want) {
                    if let Ok(mut dep) = self.engine.journal().load_deployment() {
                        dep.status_meta.waiting_safe_reason = None;
                        let _ = self.engine.journal().save_deployment(&dep);
                    }
                }
                return Ok(self.publish_snapshot());
            } else if cur_phase == UpdatePhase::WaitingSafe {
                let waiting_tx = snap_tx.clone();
                st.snapshot.phase = UpdatePhase::Ready;
                st.snapshot.result = "cancelled".into();
                st.snapshot.deferred_reason = None;
                st.snapshot.can_cancel = false;
                if let Some(ref wt) = waiting_tx {
                    st.waiting_origins.remove(wt);
                }
                drop(st);
                if let Some(wt) = waiting_tx {
                    if let Ok(Some(mut att)) = self.engine.journal().load_attempt(&wt) {
                        att.phase = UpdatePhase::Ready;
                        att.status = AttemptStatus::Cancelled;
                        att.updated_at = chrono::Utc::now().timestamp();
                        let _ = self.engine.journal().save_attempt(&att);
                    }
                }
                if let Ok(mut dep) = self.engine.journal().load_deployment() {
                    dep.status_meta.waiting_safe_reason = None;
                    let _ = self.engine.journal().save_deployment(&dep);
                }
                return Ok(self.publish_snapshot());
            } else {
                return Err(UpdateError::new(
                    ErrorStage::Activate,
                    UpdateErrorCode::BusySafePoint,
                    "no active or waiting update transaction to cancel",
                ));
            }
        };

        if let Some(c) = cancel_tok {
            c.cancel();
        }
        Ok(self.state.lock().snapshot.clone())
    }

    pub fn retry_sync(&self, tx_id: &str) -> UpdateResult<UpdateSnapshotDto> {
        let tx_trimmed = tx_id.trim();
        if tx_trimmed.is_empty() {
            return Err(UpdateError::new(
                ErrorStage::Recover,
                UpdateErrorCode::NotFound,
                "retry requires a non-empty tx_id",
            ));
        }
        if self.state.lock().active_tx_id.as_deref() == Some(tx_trimmed) {
            return Ok(self.state.lock().snapshot.clone());
        }

        let op_guard = self.op_lock.lock();
        self.ensure_not_recovery_blocked()?;

        let att = self
            .engine
            .journal()
            .load_attempt(tx_trimmed)?
            .ok_or_else(|| {
                UpdateError::new(
                    ErrorStage::Recover,
                    UpdateErrorCode::NotFound,
                    format!("unknown update tx_id '{tx_trimmed}'"),
                )
            })?;

        if matches!(
            att.status,
            AttemptStatus::Completed | AttemptStatus::Rejected | AttemptStatus::Cancelled
        ) {
            return Err(UpdateError::new(
                ErrorStage::Plan,
                UpdateErrorCode::TargetIdentityChanged,
                format!(
                    "cannot retry terminal transaction '{tx_trimmed}' (status={})",
                    att.status.as_str()
                ),
            ));
        }

        // A1: First lock original target by `tx_id` BEFORE opening any candidate!
        let orig_rid = att.target_release_id.ok_or_else(|| {
            UpdateError::new(
                ErrorStage::Recover,
                UpdateErrorCode::NotFound,
                format!(
                    "cannot retry tx_id '{tx_trimmed}': original attempt has no bound target_release_id"
                ),
            )
        })?;
        let orig_hex = orig_rid.to_hex();

        // Check if `tx_id`'s target was superseded by a newer staged/desired release (`B`)!
        let desired_rid = self
            .engine
            .journal()
            .load_deployment()
            .ok()
            .and_then(|d| d.desired_release_id);
        let staged_rid = self.state.lock().staged_release_id;
        let superseded_by = staged_rid
            .filter(|&s| s != orig_rid)
            .or_else(|| desired_rid.filter(|&d| d != orig_rid));
        if let Some(newer_rid) = superseded_by {
            if att.status == AttemptStatus::Waiting {
                let mut cancelled = att;
                cancelled.phase = UpdatePhase::Idle;
                cancelled.status = AttemptStatus::Cancelled;
                cancelled.updated_at = chrono::Utc::now().timestamp();
                cancelled.error_context = Some(format!(
                    "superseded_by_release:{}",
                    newer_rid.to_hex()
                ));
                let _ = self.engine.journal().save_attempt(&cancelled);
                self.state.lock().waiting_origins.remove(tx_trimmed);
            }
            return Err(UpdateError::new(
                ErrorStage::Plan,
                UpdateErrorCode::TargetIdentityChanged,
                format!(
                    "cannot retry tx_id '{tx_trimmed}': target release {orig_hex} was superseded by newer target {}",
                    newer_rid.to_hex()
                ),
            ));
        }

        // Manual retry clears ONLY health-type quarantine, NEVER security/digest rejections!
        if let Some(q) = self.engine.journal().get_quarantine(&orig_hex)? {
            if q.retry_policy == "reject_digest" {
                return Err(UpdateError::new(
                    ErrorStage::Trust,
                    UpdateErrorCode::InvalidSignature,
                    format!(
                        "cannot retry permanently rejected release {orig_hex}: {}",
                        q.reason
                    ),
                ));
            }
        }
        let _ = self.engine.journal().clear_health_quarantine(&orig_hex);

        let t_verify_0 = Instant::now();
        let verified = self.engine.open_verified(orig_rid).map_err(|e| {
            UpdateError::with_source(
                ErrorStage::Recover,
                e.code,
                format!(
                    "cannot retry tx_id '{tx_trimmed}': original target release {orig_hex} is not verified in ReleaseStore"
                ),
                e,
            )
        })?;
        let verify_ms = t_verify_0.elapsed().as_millis() as u64;

        // Carry the SAME `tx_id` through deferral, relay, and BootReceiptRow!
        self.apply_verified_release_locked(
            &op_guard,
            tx_trimmed.to_string(),
            verified,
            false,
            TriggerOrigin::UserExplicit,
            verify_ms,
        )
    }

    fn check_sync(&self) -> UpdateResult<UpdateSnapshotDto> {
        let _op = self.op_lock.lock();
        self.ensure_not_recovery_blocked()?;
        let tx_id = format!("chk-{}", uuid::Uuid::new_v4());
        let cancel = Cancellation::new();
        {
            let mut st = self.state.lock();
            st.active_tx_id = Some(tx_id.clone());
            st.active_op = Some(UpdateOperation::Check);
            st.active_target_id = None;
            st.active_cancel = Some(cancel.clone());
            st.snapshot.tx_id = Some(tx_id.clone());
            st.snapshot.operation = Some(UpdateOperation::Check);
            st.snapshot.phase = UpdatePhase::Checking;
            st.snapshot.can_cancel = true;
        }
        let _ = self.save_attempt_row(
            &tx_id,
            UpdateOperation::Check,
            UpdatePhase::Checking,
            AttemptStatus::Running,
            None,
            None,
            None,
        );
        self.publish_snapshot();

        let discover_res = self
            .build_remote_source()
            .and_then(|source| self.engine.discover(source.as_ref(), &cancel));

        let found = match discover_res {
            Ok(f) => f,
            Err(e) => {
                {
                    let mut st = self.state.lock();
                    st.active_tx_id = None;
                    st.active_op = None;
                    st.active_target_id = None;
                    st.active_cancel = None;
                    st.snapshot.phase = UpdatePhase::Idle;
                    st.snapshot.can_cancel = false;
                    st.snapshot.error = Some(err_to_dto(&e));
                }
                let status = if e.code == UpdateErrorCode::Cancelled {
                    AttemptStatus::Cancelled
                } else if e.is_retryable() {
                    AttemptStatus::RetryableFailed
                } else {
                    AttemptStatus::Rejected
                };
                let _ = self.save_attempt_row(
                    &tx_id,
                    UpdateOperation::Check,
                    UpdatePhase::Idle,
                    status,
                    None,
                    Some(e.code.as_str().into()),
                    Some(e.message.clone()),
                );
                self.publish_snapshot();
                return Err(e);
            }
        };

        {
            let mut st = self.state.lock();
            st.last_check_at = Some(Instant::now());
            st.active_tx_id = None;
            st.active_op = None;
            st.active_target_id = None;
            st.active_cancel = None;
            st.snapshot.can_cancel = false;
        }
        let inv = self.collect_runtime_inventory();

        if let Some(cand) = found {
            let summary = candidate_to_summary(&cand);
            let semver_ge = snaildock_update::compare_dotted_version(
                &inv.app.version,
                &cand.payload().version,
            )
            .is_ge();
            let matched_rel = self
                .engine
                .journal()
                .load_deployment()
                .ok()
                .and_then(|d| d.status_meta.app_code_matched_release_id);
            let already_current = !inv.pending_install_unconfirmed
                && semver_ge
                && (inv.app.build >= cand.payload().build
                    || matched_rel == Some(cand.release_id))
                && inv
                    .disk
                    .installed_build
                    .is_none_or(|b| b >= cand.payload().build);
            if already_current {
                self.state.lock().available_candidate = None;
                let _ = self.save_attempt_row(
                    &tx_id,
                    UpdateOperation::Check,
                    UpdatePhase::Idle,
                    AttemptStatus::Completed,
                    None,
                    None,
                    None,
                );
                let mut snap = self.project_read_only_snapshot(true);
                if snap.phase == UpdatePhase::Idle {
                    self.state.lock().snapshot.result = "already_latest".into();
                    snap = self.publish_snapshot();
                }
                return Ok(snap);
            }
            {
                let mut st = self.state.lock();
                st.available_candidate = Some(cand.clone());
                st.snapshot.available_release = Some(summary.clone());
                if self.engine.open_verified(cand.release_id).is_ok() {
                    st.staged_release_id = Some(cand.release_id);
                    st.snapshot.staged_release = Some(summary);
                    st.snapshot.phase = UpdatePhase::Ready;
                    st.snapshot.result = "ready".into();
                } else {
                    st.snapshot.phase = UpdatePhase::Idle;
                    st.snapshot.result = "available".into();
                }
                st.snapshot.error = None;
            }
        } else {
            self.state.lock().available_candidate = None;
            let _ = self.save_attempt_row(
                &tx_id,
                UpdateOperation::Check,
                UpdatePhase::Idle,
                AttemptStatus::Completed,
                None,
                None,
                None,
            );
            let mut snap = self.project_read_only_snapshot(true);
            if snap.phase == UpdatePhase::Idle {
                self.state.lock().snapshot.result = "already_latest".into();
                snap = self.publish_snapshot();
            }
            return Ok(snap);
        }
        let _ = self.save_attempt_row(
            &tx_id,
            UpdateOperation::Check,
            UpdatePhase::Idle,
            AttemptStatus::Completed,
            None,
            None,
            None,
        );
        Ok(self.publish_snapshot())
    }

    fn prepare_sync(&self) -> UpdateResult<UpdateSnapshotDto> {
        let initial_avail = self.state.lock().available_candidate.clone();
        let cand = match initial_avail {
            Some(c) => c,
            None => {
                let snap = self.check_sync()?;
                let after_check = self.state.lock().available_candidate.clone();
                match after_check {
                    Some(c) => c,
                    None => return Ok(snap),
                }
            }
        };
        let _op = self.op_lock.lock();
        self.ensure_not_recovery_blocked()?;
        let tx_id = format!("prep-{}", uuid::Uuid::new_v4());
        let cancel = Cancellation::new();
        {
            let mut st = self.state.lock();
            st.active_tx_id = Some(tx_id.clone());
            st.active_op = Some(UpdateOperation::Prepare);
            st.active_target_id = Some(cand.release_id);
            st.active_cancel = Some(cancel.clone());
            st.snapshot.tx_id = Some(tx_id.clone());
            st.snapshot.operation = Some(UpdateOperation::Prepare);
            st.snapshot.phase = UpdatePhase::Downloading;
            st.snapshot.can_cancel = true;
        }
        let _ = self.save_attempt_row(
            &tx_id,
            UpdateOperation::Prepare,
            UpdatePhase::Downloading,
            AttemptStatus::Running,
            Some(cand.release_id),
            None,
            None,
        );
        self.publish_snapshot();
        let source = self.build_remote_source()?;
        let verified = match self
            .engine
            .prepare(source.as_ref(), &cand, &tx_id, &cancel, |_| {})
        {
            Ok(v) => v,
            Err(e) => {
                let is_cancelled = e.code == UpdateErrorCode::Cancelled || cancel.is_cancelled();
                {
                    let mut st = self.state.lock();
                    st.active_tx_id = None;
                    st.active_op = None;
                    st.active_target_id = None;
                    st.active_cancel = None;
                    st.snapshot.phase = UpdatePhase::Idle;
                    st.snapshot.can_cancel = false;
                    if is_cancelled {
                        st.snapshot.result = "cancelled".into();
                        st.snapshot.error = None;
                    } else {
                        st.snapshot.error = Some(err_to_dto(&e));
                    }
                }
                let _ = self.save_attempt_row(
                    &tx_id,
                    UpdateOperation::Prepare,
                    UpdatePhase::Idle,
                    if is_cancelled {
                        AttemptStatus::Cancelled
                    } else if e.is_retryable() {
                        AttemptStatus::RetryableFailed
                    } else {
                        AttemptStatus::Rejected
                    },
                    Some(cand.release_id),
                    (!is_cancelled).then(|| e.code.as_str().into()),
                    Some(e.message.clone()),
                );
                self.publish_snapshot();
                return Err(e);
            }
        };
        if let Ok(mut dep) = self.engine.journal().load_deployment() {
            dep.desired_release_id = Some(verified.id());
            let _ = self.engine.journal().save_deployment(&dep);
        }
        let summary = verified_to_summary(&verified);
        {
            let mut st = self.state.lock();
            st.staged_release_id = Some(verified.id());
            st.active_tx_id = None;
            st.active_op = None;
            st.active_target_id = None;
            st.active_cancel = None;
            st.snapshot.phase = UpdatePhase::Ready;
            st.snapshot.result = "ready".into();
            st.snapshot.staged_release = Some(summary.clone());
            st.snapshot.desired_release = Some(summary);
            st.snapshot.can_cancel = false;
            st.snapshot.error = None;
        }
        let _ = self.save_attempt_row(
            &tx_id,
            UpdateOperation::Prepare,
            UpdatePhase::Ready,
            AttemptStatus::Completed,
            Some(verified.id()),
            None,
            None,
        );
        Ok(self.publish_snapshot())
    }

    fn import_local_sync(
        &self,
        dmg_path: &Path,
        envelope_path: &Path,
        stage_only: bool,
        explicit_relaunch: bool,
    ) -> UpdateResult<UpdateSnapshotDto> {
        self.ensure_not_recovery_blocked()?;
        let t_verify_0 = Instant::now();
        let tx_id = format!("local-{}", uuid::Uuid::new_v4());
        let cancel = Cancellation::new();
        let src = LocalFileSource::new(dmg_path, envelope_path);

        let op_guard = self.op_lock.lock();
        self.ensure_not_recovery_blocked()?;
        let _ = self.save_attempt_row(
            &tx_id,
            UpdateOperation::ImportLocal,
            UpdatePhase::Verifying,
            AttemptStatus::Running,
            None,
            None,
            None,
        );
        let cand = match self.engine.discover(&src, &cancel) {
            Ok(Some(c)) => c,
            Ok(None) => {
                let err = UpdateError::new(
                    ErrorStage::Discover,
                    UpdateErrorCode::InvalidEnvelope,
                    "local source produced no candidate",
                );
                let _ = self.save_attempt_row(
                    &tx_id,
                    UpdateOperation::ImportLocal,
                    UpdatePhase::Idle,
                    AttemptStatus::Rejected,
                    None,
                    Some(err.code.as_str().into()),
                    Some(err.message.clone()),
                );
                return Err(err);
            }
            Err(e) => {
                let _ = self.save_attempt_row(
                    &tx_id,
                    UpdateOperation::ImportLocal,
                    UpdatePhase::Idle,
                    if e.is_retryable() {
                        AttemptStatus::RetryableFailed
                    } else {
                        AttemptStatus::Rejected
                    },
                    None,
                    Some(e.code.as_str().into()),
                    Some(e.message.clone()),
                );
                return Err(e);
            }
        };
        let verified = match self.engine.prepare(&src, &cand, &tx_id, &cancel, |_| {}) {
            Ok(v) => v,
            Err(e) => {
                let _ = self.save_attempt_row(
                    &tx_id,
                    UpdateOperation::ImportLocal,
                    UpdatePhase::Idle,
                    if e.is_retryable() {
                        AttemptStatus::RetryableFailed
                    } else {
                        AttemptStatus::Rejected
                    },
                    Some(cand.release_id),
                    Some(e.code.as_str().into()),
                    Some(e.message.clone()),
                );
                return Err(e);
            }
        };
        if let Ok(mut dep) = self.engine.journal().load_deployment() {
            dep.desired_release_id = Some(verified.id());
            let _ = self.engine.journal().save_deployment(&dep);
        }
        let summary = verified_to_summary(&verified);
        {
            let mut st = self.state.lock();
            st.staged_release_id = Some(verified.id());
            st.snapshot.tx_id = Some(tx_id.clone());
            st.snapshot.operation = Some(UpdateOperation::ImportLocal);
            st.snapshot.phase = UpdatePhase::Ready;
            st.snapshot.result = "staged".into();
            st.snapshot.staged_release = Some(summary.clone());
            st.snapshot.desired_release = Some(summary);
            st.snapshot.error = None;
        }
        let _ = self.save_attempt_row(
            &tx_id,
            UpdateOperation::ImportLocal,
            UpdatePhase::Ready,
            AttemptStatus::Completed,
            Some(verified.id()),
            None,
            None,
        );
        self.publish_snapshot();
        let verify_ms = t_verify_0.elapsed().as_millis() as u64;

        if stage_only {
            return Ok(self.state.lock().snapshot.clone());
        }
        self.apply_verified_release_locked(
            &op_guard,
            tx_id,
            verified,
            explicit_relaunch,
            TriggerOrigin::UserExplicit,
            verify_ms,
        )
    }

    pub fn apply_sync(
        &self,
        tx_id_opt: Option<String>,
        explicit_relaunch: bool,
        origin: TriggerOrigin,
    ) -> UpdateResult<UpdateSnapshotDto> {
        self.ensure_not_recovery_blocked()?;
        let explicit_tx = tx_id_opt
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        // A1: If caller supplied an explicit `tx_id` that already exists in the journal, lock onto
        // its original `target_release_id` first instead of opening whatever is currently staged!
        if let Some(ref req_tx) = explicit_tx {
            let op_guard = self.op_lock.lock();
            self.ensure_not_recovery_blocked()?;
            if let Some(att) = self.engine.journal().load_attempt(req_tx)? {
                if matches!(
                    att.status,
                    AttemptStatus::Completed | AttemptStatus::Rejected | AttemptStatus::Cancelled
                ) {
                    return Err(UpdateError::new(
                        ErrorStage::Plan,
                        UpdateErrorCode::TargetIdentityChanged,
                        format!(
                            "cannot apply terminal transaction '{req_tx}' (status={})",
                            att.status.as_str()
                        ),
                    ));
                }
                let orig_rid = att.target_release_id.ok_or_else(|| {
                    UpdateError::new(
                        ErrorStage::Recover,
                        UpdateErrorCode::NotFound,
                        format!("transaction '{req_tx}' has no bound target_release_id"),
                    )
                })?;
                let desired_rid = self
                    .engine
                    .journal()
                    .load_deployment()
                    .ok()
                    .and_then(|d| d.desired_release_id);
                let staged_rid = self.state.lock().staged_release_id;
                if let Some(newer) = staged_rid
                    .filter(|&s| s != orig_rid)
                    .or_else(|| desired_rid.filter(|&d| d != orig_rid))
                {
                    return Err(UpdateError::new(
                        ErrorStage::Plan,
                        UpdateErrorCode::TargetIdentityChanged,
                        format!(
                            "transaction '{req_tx}' targets {}, which was superseded by {}",
                            orig_rid.to_hex(),
                            newer.to_hex()
                        ),
                    ));
                }
                let t_v0 = Instant::now();
                let verified = self.engine.open_verified(orig_rid)?;
                let v_ms = t_v0.elapsed().as_millis() as u64;
                return self.apply_verified_release_locked(
                    &op_guard,
                    req_tx.clone(),
                    verified,
                    explicit_relaunch,
                    origin,
                    v_ms,
                );
            }
        }

        let staged_id = {
            let st = self.state.lock();
            st.staged_release_id.or_else(|| {
                self.engine
                    .journal()
                    .load_deployment()
                    .ok()
                    .and_then(|d| d.desired_release_id.or(d.pending_app_release_id))
            })
        };
        let release_id = match staged_id {
            Some(id) => id,
            None => {
                if origin.is_automatic() {
                    return Ok(self.state.lock().snapshot.clone());
                }
                let prep = self.prepare_sync()?;
                let after_prep = self.state.lock().staged_release_id;
                match after_prep {
                    Some(id) => id,
                    None => return Ok(prep),
                }
            }
        };

        let op_guard = self.op_lock.lock();
        self.ensure_not_recovery_blocked()?;
        let t_verify_0 = Instant::now();
        let verified = self.engine.open_verified(release_id)?;
        let verify_ms = t_verify_0.elapsed().as_millis() as u64;

        let resumable = self
            .engine
            .journal()
            .find_resumable_waiting_attempt(release_id)
            .ok()
            .flatten();
        let prior_origin = resumable.as_ref().and_then(|att| {
            self.state
                .lock()
                .waiting_origins
                .get(&att.tx_id)
                .copied()
                .or_else(|| {
                    att.error_context
                        .as_deref()
                        .and_then(|c| strip_origin_prefix(c).0)
                })
        });
        let effective_origin = if origin == TriggerOrigin::UserExplicit
            || prior_origin == Some(TriggerOrigin::UserExplicit)
        {
            TriggerOrigin::UserExplicit
        } else {
            TriggerOrigin::AutomaticScheduler
        };
        let tx_id = explicit_tx
            .or_else(|| resumable.map(|a| a.tx_id))
            .unwrap_or_else(|| format!("apply-{}", uuid::Uuid::new_v4()));

        self.apply_verified_release_locked(
            &op_guard,
            tx_id,
            verified,
            explicit_relaunch,
            effective_origin,
            verify_ms,
        )
    }

    fn apply_verified_release_locked(
        &self,
        _op_guard: &parking_lot::MutexGuard<'_, ()>,
        tx_id: String,
        verified: VerifiedRelease,
        explicit_relaunch: bool,
        origin: TriggerOrigin,
        verify_ms: u64,
    ) -> UpdateResult<UpdateSnapshotDto> {
        let automatic = origin.is_automatic();
        let inv = self.collect_runtime_inventory();

        // B1: Automatic apply/relay is ONLY allowed when `auto_apply` is enabled AND the app is in
        // the background (`!inv.activity.app_active`). Never steal focus!
        if automatic && !self.state.lock().policy.can_scheduler_auto_apply(inv.activity.app_active)
        {
            return self.defer_relay_waiting_safe(
                &tx_id,
                Some(&verified),
                origin,
                "staged candidate ready; waiting for background safe-point to apply",
            );
        }

        let plan = self.engine.plan(
            &verified,
            &inv,
            PlanOptions {
                explicit_relaunch_app: explicit_relaunch,
                automatic,
            },
        );
        let to_deferred_muxd_dto = |opt: Option<String>| -> Option<DeferredComponentDto> {
            opt.map(|reason| DeferredComponentDto {
                role: ComponentId::Muxd.as_str().to_string(),
                reason,
            })
        };

        match plan {
            ActivationPlan::Noop { reason } => {
                self.record_in_place_applied(&tx_id, &verified, &inv, None, &reason);
                Ok(self.publish_snapshot())
            }
            ActivationPlan::Reject { reason } => {
                let err = UpdateError::new(
                    ErrorStage::Plan,
                    UpdateErrorCode::ProtocolIncompatible,
                    reason,
                );
                let _ = self.save_attempt_row(
                    &tx_id,
                    UpdateOperation::Apply,
                    UpdatePhase::Ready,
                    AttemptStatus::Rejected,
                    Some(verified.id()),
                    Some(err.code.as_str().into()),
                    Some(err.message.clone()),
                );
                Err(err)
            }
            ActivationPlan::Deferred {
                reason,
                unblock_condition,
            } => {
                let msg = format!("{reason} ({unblock_condition})");
                self.defer_relay_waiting_safe(&tx_id, Some(&verified), origin, &msg)
            }
            ActivationPlan::InstallOnly {
                reason,
                deferred_muxd,
            } => {
                if let Some(target_app) = self.resolve_target_app_bundle() {
                    let cur_tree = target_app
                        .is_dir()
                        .then(|| {
                            compute_bundle_tree_seal(&target_app)
                                .ok()
                                .map(|s| s.tree_sha256)
                        })
                        .flatten();
                    if cur_tree.as_deref() != Some(verified.payload().bundle.tree_sha256.as_str())
                        || inv.pending_install_unconfirmed
                    {
                        let now = chrono::Utc::now().timestamp();
                        let req = InstallRequest {
                            tx_id: tx_id.clone(),
                            nonce: uuid::Uuid::new_v4().to_string(),
                            verified_release_id: verified.id(),
                            expected_target_tree_sha256: cur_tree,
                            expected_new_tree_sha256: Some(
                                verified.payload().bundle.tree_sha256.clone(),
                            ),
                            recorded_target_path: target_app,
                            channel: self.engine.trust().channel,
                            await_boot_receipt: false,
                            silent_relaunch: false,
                            created_at_epoch: now,
                            expires_at_epoch: Some(now.saturating_add(300)),
                        };
                        execute_install_request(
                            &req,
                            &verified,
                            self.engine.trust(),
                            self.engine.adapter().as_ref(),
                            self.engine.journal(),
                            None,
                        )?;
                    }
                    // If `muxd` is running idle (`0` PTYs) and its binary changed on disk,
                    // retire the idle daemon so the updated `muxd` spawns cleanly on demand.
                    if deferred_muxd.is_none() {
                        self.retire_idle_outdated_muxd_if_safe(&verified);
                    }
                }
                let deferred_dto = to_deferred_muxd_dto(deferred_muxd);
                let post_inv = self.collect_runtime_inventory();
                let note = format!(
                    "已安装 v{} (build {})，App 功能代码一致，下次启动生效 ({reason})",
                    verified.version(),
                    verified.build()
                );
                self.record_in_place_applied(&tx_id, &verified, &post_inv, deferred_dto, &note);
                Ok(self.state.lock().snapshot.clone())
            }
            ActivationPlan::Relay {
                silent_background_eligible,
                deferred_muxd,
                ..
            } => {
                let silent = automatic && silent_background_eligible;
                let deferred_dto = to_deferred_muxd_dto(deferred_muxd);
                self.execute_two_phase_standby_relay(
                    tx_id,
                    Some(verified),
                    origin,
                    silent,
                    deferred_dto,
                    verify_ms,
                    0,
                )
            }
        }
    }

    fn retire_idle_outdated_muxd_if_safe(&self, verified: &VerifiedRelease) {
        let Some(spec) = verified.payload().component(ComponentId::Muxd) else {
            return;
        };
        if let Ok(client) = MuxClient::connect(&self.mux_sock, verified.version()) {
            if let (Ok(ping), Ok(sessions)) = (client.ping_detailed(), client.list_sessions()) {
                let live_count = sessions.iter().filter(|s| !s.exited).count();
                let hash_differs = ping
                    .daemon_exe_sha256
                    .as_deref()
                    .is_none_or(|h| h != spec.sha256);
                if live_count == 0 && hash_differs {
                    client.shutdown_if_idle();
                    drop(client);
                    let _ = snaildock_platform::ensure_muxd_running(&self.mux_sock);
                }
            }
        }
    }

    fn record_in_place_applied(
        &self,
        tx_id: &str,
        verified: &VerifiedRelease,
        inv: &RuntimeInventory,
        deferred_muxd: Option<DeferredComponentDto>,
        note: &str,
    ) {
        let now = chrono::Utc::now().timestamp();
        let hex = verified.id().to_hex();
        let app_binary_exact_match = verified
            .payload()
            .component(ComponentId::App)
            .is_some_and(|spec| {
                !inv.app.component_hash.is_empty() && inv.app.component_hash == spec.sha256
            });

        let _ = self.sync_live_runtime_to_journal_locked();

        if let Ok(mut dep) = self.engine.journal().load_deployment() {
            let running_app_origin = if app_binary_exact_match {
                Some(hex.clone())
            } else {
                inv.app
                    .release_id
                    .map(|r| r.to_hex())
                    .or_else(|| inv.app.bootstrap_id.clone())
                    .or_else(|| {
                        dep.current_runtime_set
                            .as_ref()
                            .and_then(|s| s.app_release.clone())
                    })
            };
            let running_mux_origin = inv
                .muxd
                .live_inventory()
                .and_then(|m| {
                    m.release_id
                        .map(|r| r.to_hex())
                        .or_else(|| m.bootstrap_id.clone())
                })
                .or_else(|| {
                    dep.current_runtime_set
                        .as_ref()
                        .and_then(|s| s.muxd_release.clone())
                })
                .or_else(|| running_app_origin.clone());

            if let Some(a_orig) = running_app_origin {
                let set = RuntimeSetRecord {
                    set_id: format!("set-{a_orig}"),
                    app_release: Some(a_orig.clone()),
                    muxd_release: running_mux_origin,
                    hook_release: Some(a_orig),
                    verified_healthy_at: Some(now),
                };
                dep.current_runtime_set = Some(set.clone());
                dep.last_known_good_set = Some(set);
            }

            dep.desired_release_id = Some(verified.id());
            dep.pending_app_release_id = None;
            dep.status_meta.bundle_sync_pending = false;
            dep.status_meta.bundle_sync_error = None;
            dep.status_meta.waiting_safe_reason = None;
            dep.status_meta.deferred_components = deferred_muxd.clone().into_iter().collect();
            dep.status_meta.app_code_matched_release_id = Some(verified.id());
            dep.status_meta.has_managed_disk_bundle = inv.disk.target_bundle_path.is_some();
            if let Some(ref p) = inv.disk.target_bundle_path {
                dep.installed_bundle_identity = Some(InstalledBundleIdentity {
                    path: p.clone(),
                    bundle_id: verified.payload().bundle_id.clone(),
                    version: verified.version().to_string(),
                    build: verified.build(),
                    tree_sha256: verified.payload().bundle.tree_sha256.clone(),
                    release_id: Some(verified.id()),
                    bootstrap_id: None,
                    verified_at: now,
                });
            }
            let _ = self.engine.journal().save_deployment(&dep);
        }

        if app_binary_exact_match {
            let _ = self.engine.journal().mark_release_healthy(verified.id(), now);
        } else if let Some(running_rid) = inv.app.release_id {
            let _ = self.engine.journal().mark_release_healthy(running_rid, now);
        }

        {
            let mut st = self.state.lock();
            st.active_tx_id = None;
            st.active_op = None;
            st.active_target_id = None;
            st.active_cancel = None;
            st.available_candidate = None;
            st.staged_release_id = None;
            st.waiting_origins.remove(tx_id);
        }
        let target_phase = if deferred_muxd.is_some() {
            UpdatePhase::PartialCompatible
        } else {
            UpdatePhase::FullyApplied
        };
        let _ = self.save_attempt_row(
            tx_id,
            UpdateOperation::Apply,
            target_phase,
            AttemptStatus::Completed,
            Some(verified.id()),
            None,
            Some(note.to_string()),
        );
        if deferred_muxd.is_none() {
            let _ = self
                .engine
                .journal()
                .converge_open_attempts_for_applied_release(verified.id(), Some(tx_id), Some(note));
        }
        let _ = self.project_read_only_snapshot(true);
    }

    fn relaunch_app_via_standby_relay(
        &self,
        tx_id_opt: Option<String>,
        verified_opt: Option<VerifiedRelease>,
        silent: bool,
    ) -> UpdateResult<UpdateSnapshotDto> {
        let _op = self.op_lock.lock();
        self.ensure_not_recovery_blocked()?;
        let tx_id = tx_id_opt
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("relaunch-{}", uuid::Uuid::new_v4()));
        let rel = verified_opt.or_else(|| {
            let dep = self.engine.journal().load_deployment().ok()?;
            if dep.pending_install_json.is_none() {
                return None;
            }
            let rid = dep.pending_app_release_id?;
            self.engine.open_verified(rid).ok()
        });
        self.execute_two_phase_standby_relay(
            tx_id,
            rel,
            TriggerOrigin::UserExplicit,
            silent,
            None,
            0,
            0,
        )
    }

    /// Execute the full 2-Phase Interactive-Warmup Dual-Window Relay (`A -> B`).
    #[allow(clippy::too_many_arguments)]
    fn execute_two_phase_standby_relay(
        &self,
        tx_id: String,
        verified_opt: Option<VerifiedRelease>,
        origin: TriggerOrigin,
        silent: bool,
        deferred_muxd: Option<DeferredComponentDto>,
        verify_ms: u64,
        mut disk_sync_ms: u64,
    ) -> UpdateResult<UpdateSnapshotDto> {
        if let Some(ref hook) = self.standby_relay_override {
            let (pre_act, pre_deferral, _) = self.collect_live_activity();
            if let Some(reason) = pre_deferral {
                let msg = format!("window transition deferred ({reason})");
                return self.defer_relay_waiting_safe(
                    &tx_id,
                    verified_opt.as_ref(),
                    origin,
                    &msg,
                );
            }
            if let Some((reason, unblock)) = check_relay_safepoint(&pre_act, silent) {
                let msg = format!("{reason} ({unblock})");
                return self.defer_relay_waiting_safe(
                    &tx_id,
                    verified_opt.as_ref(),
                    origin,
                    &msg,
                );
            }
            return hook(&tx_id, verified_opt.as_ref(), silent);
        }

        let mut timings = RelayStageTimings {
            verify_ms,
            disk_sync_ms,
            ..Default::default()
        };

        let target_app = self
            .resolve_target_app_bundle()
            .filter(|p| p.is_dir() || verified_opt.is_some())
            .ok_or_else(|| {
                UpdateError::new(
                    ErrorStage::Restart,
                    UpdateErrorCode::NotFound,
                    "cannot locate .app bundle for dual-window relay",
                )
            })?;

        {
            let (pre_act, pre_deferral, _) = self.collect_live_activity();
            if let Some(reason) = pre_deferral {
                let msg = format!("window transition deferred ({reason})");
                return self.defer_relay_waiting_safe(
                    &tx_id,
                    verified_opt.as_ref(),
                    origin,
                    &msg,
                );
            }
            if let Some((reason, unblock)) = check_relay_safepoint(&pre_act, silent) {
                let msg = format!("{reason} ({unblock})");
                return self.defer_relay_waiting_safe(
                    &tx_id,
                    verified_opt.as_ref(),
                    origin,
                    &msg,
                );
            }
        }

        // ── Phase 1A: Sync target `.app` on disk WHILE `App A` stays 100% interactive ──
        if let Some(ref rel) = verified_opt {
            let needs_disk_sync = !target_app.is_dir()
                || compute_bundle_tree_seal(&target_app)
                    .map(|s| s.tree_sha256 != rel.payload().bundle.tree_sha256)
                    .unwrap_or(true);
            if needs_disk_sync {
                let t_sync = Instant::now();
                let cur_tree = target_app
                    .is_dir()
                    .then(|| compute_bundle_tree_seal(&target_app).ok().map(|s| s.tree_sha256))
                    .flatten();
                let now = chrono::Utc::now().timestamp();
                let sync_req = InstallRequest {
                    tx_id: tx_id.clone(),
                    nonce: uuid::Uuid::new_v4().to_string(),
                    verified_release_id: rel.id(),
                    expected_target_tree_sha256: cur_tree,
                    expected_new_tree_sha256: Some(rel.payload().bundle.tree_sha256.clone()),
                    recorded_target_path: target_app.clone(),
                    channel: self.engine.trust().channel,
                    await_boot_receipt: true,
                    silent_relaunch: silent,
                    created_at_epoch: now,
                    expires_at_epoch: Some(now.saturating_add(300)),
                };
                execute_install_request(
                    &sync_req,
                    rel,
                    self.engine.trust(),
                    self.engine.adapter().as_ref(),
                    self.engine.journal(),
                    None,
                )?;
                disk_sync_ms = disk_sync_ms.saturating_add(t_sync.elapsed().as_millis() as u64);
                timings.disk_sync_ms = disk_sync_ms;
            }
            if deferred_muxd.is_none() {
                self.retire_idle_outdated_muxd_if_safe(rel);
            }
            if let Ok(mut dep) = self.engine.journal().load_deployment() {
                if dep.pending_install_json.is_some() {
                    dep.pending_app_release_id = Some(rel.id());
                }
                dep.status_meta.deferred_components = deferred_muxd.clone().into_iter().collect();
                let _ = self.engine.journal().save_deployment(&dep);
            }
        }

        let has_pending_install = self
            .engine
            .journal()
            .load_deployment()
            .ok()
            .and_then(|d| d.pending_install_json)
            .is_some();
        let attempt_op = if has_pending_install && verified_opt.is_some() {
            UpdateOperation::Apply
        } else {
            UpdateOperation::RestartShell
        };
        let attempt_target = if has_pending_install {
            verified_opt.as_ref().map(|v| v.id())
        } else {
            None
        };

        // ── Phase 1B: Capture live snapshot while `App A` remains interactive & spawn Standby `B` ──
        let (init_act, init_deferral, init_windows) = self.collect_live_activity();
        if let Some(reason) = init_deferral {
            let msg = format!("window transition deferred ({reason})");
            return self.defer_relay_waiting_safe(&tx_id, verified_opt.as_ref(), origin, &msg);
        }
        if let Some((reason, unblock)) = check_relay_safepoint(&init_act, silent) {
            let msg = format!("{reason} ({unblock})");
            return self.defer_relay_waiting_safe(&tx_id, verified_opt.as_ref(), origin, &msg);
        }

        let effective_silent = silent || !init_act.app_active;
        let any_fs = init_windows.iter().any(|w| w.was_fullscreen);
        let relay_mode = if effective_silent {
            if any_fs {
                HandoffRelayMode::SilentBackgroundFullscreen
            } else {
                HandoffRelayMode::SilentBackground
            }
        } else if any_fs {
            HandoffRelayMode::Fullscreen
        } else {
            HandoffRelayMode::Windowed
        };

        let (_, _, bg_rgb_hex) = self.query_main_cutover_context();
        let init_handoff = export_live_handoff_envelope(snaildock_sys::monotonic_ms());
        let (_, mux_target_seqs) =
            snaildock_runtime::current_mux_client_id_and_seqs().unwrap_or_default();

        let boot_nonce = uuid::Uuid::new_v4().to_string();
        let update_root = self.engine.store().root_dir();

        let linked_install_tx = if has_pending_install {
            let t_v = Instant::now();
            let linked = bind_restart_tx_to_synced_install_intent(
                self.engine.journal(),
                self.engine.store(),
                self.engine.trust(),
                self.engine.adapter().as_ref(),
                &target_app,
                verified_opt.as_ref(),
                &tx_id,
                &boot_nonce,
                effective_silent,
            )?;
            timings.verify_ms = timings
                .verify_ms
                .saturating_add(t_v.elapsed().as_millis() as u64);
            linked
        } else {
            None
        };
        let revoke_prelinked = || {
            if linked_install_tx.is_some() {
                let _ =
                    revoke_linked_restart_tx_from_install_intent(self.engine.journal(), &tx_id);
            }
        };

        let relay_server =
            HandoffRelayServer::bind(update_root, &tx_id, boot_nonce.clone()).map_err(|e| {
                revoke_prelinked();
                UpdateError::with_source(
                    ErrorStage::Restart,
                    UpdateErrorCode::Internal,
                    "bind 2-phase standby relay socket",
                    e,
                )
            })?;

        if let Ok(mut dep) = self.engine.journal().load_deployment() {
            if dep.status_meta.waiting_safe_reason.is_some() {
                dep.status_meta.waiting_safe_reason = None;
                let _ = self.engine.journal().save_deployment(&dep);
            }
        }
        let _ = self.save_attempt_row(
            &tx_id,
            attempt_op,
            UpdatePhase::Preparing,
            AttemptStatus::Running,
            attempt_target,
            None,
            None,
        );

        let t_spawn_0 = Instant::now();
        let mut child = spawn_standby_relay_candidate_app(
            &target_app,
            relay_server.socket_path(),
            &tx_id,
            &boot_nonce,
            relay_mode,
            effective_silent,
        )
        .map_err(|e| {
            revoke_prelinked();
            UpdateError::with_source(
                ErrorStage::Restart,
                UpdateErrorCode::CandidateCrash,
                "spawn standby candidate App B",
                e,
            )
        })?;

        let (relay_stream, _b_start_id) = match relay_server.accept_authenticated_standby(
            &tx_id,
            &mut child,
            Duration::from_secs(10),
        ) {
            Ok(pair) => pair,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                revoke_prelinked();
                let err = UpdateError::with_source(
                    ErrorStage::Activate,
                    UpdateErrorCode::CandidateCrash,
                    "standby candidate App B failed StandbyHello handshake; kept running App A intact",
                    e,
                );
                self.record_candidate_failure(&tx_id, verified_opt.as_ref(), &err);
                return Err(err);
            }
        };
        timings.standby_spawn_ms = t_spawn_0.elapsed().as_millis() as u64;

        let t_frame_0 = Instant::now();
        if let Err(e) = send_two_phase_relay_msg(
            &relay_stream,
            &TwoPhaseRelayMsg::WarmupSnapshot {
                rev: 1,
                mode: relay_mode.as_str().to_string(),
                silent: effective_silent,
                handoff: init_handoff,
                windows: init_windows.clone(),
                mux_target_seqs,
                bg_rgb_hex,
            },
            &[],
        ) {
            let _ = child.kill();
            let _ = child.wait();
            revoke_prelinked();
            let err = UpdateError::with_source(
                ErrorStage::Activate,
                UpdateErrorCode::CandidateCrash,
                "send WarmupSnapshot to standby candidate App B",
                e,
            );
            self.record_candidate_failure(&tx_id, verified_opt.as_ref(), &err);
            return Err(err);
        }

        let _ = relay_stream.set_read_timeout(Some(Duration::from_secs(10)));
        let b_mux_client_id = match recv_two_phase_relay_msg(&relay_stream) {
            Ok((
                TwoPhaseRelayMsg::StandbyReady {
                    mux_client_id,
                    first_frame_ms,
                    ..
                },
                _,
            )) => {
                timings.first_frame_ms =
                    first_frame_ms.max(t_frame_0.elapsed().as_millis() as u64);
                mux_client_id
            }
            Ok((other, _)) => {
                let _ = child.kill();
                let _ = child.wait();
                revoke_prelinked();
                let err = UpdateError::new(
                    ErrorStage::Activate,
                    UpdateErrorCode::CandidateCrash,
                    format!("unexpected standby message instead of StandbyReady: {other:?}"),
                );
                self.record_candidate_failure(&tx_id, verified_opt.as_ref(), &err);
                return Err(err);
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                revoke_prelinked();
                let err = UpdateError::with_source(
                    ErrorStage::Activate,
                    UpdateErrorCode::CandidateCrash,
                    "standby candidate App B crashed or timed out before StandbyReady; kept App A intact",
                    e,
                );
                self.record_candidate_failure(&tx_id, verified_opt.as_ref(), &err);
                return Err(err);
            }
        };

        // ── Phase 2: Sub-100ms Single-Writer Cutover (`t_freeze_start -> t_operable`) ──
        let (cut_act, cut_deferral, cut_windows) = self.collect_live_activity();
        if let Some(reason) = cut_deferral {
            let _ = send_two_phase_relay_msg(
                &relay_stream,
                &TwoPhaseRelayMsg::AbortCutover {
                    reason: reason.clone(),
                },
                &[],
            );
            let _ = child.kill();
            let _ = child.wait();
            revoke_prelinked();
            return self.defer_relay_waiting_safe(
                &tx_id,
                verified_opt.as_ref(),
                origin,
                &format!("window state changed during warmup ({reason})"),
            );
        }
        if let Some((reason, unblock)) = check_interaction_deferral(&cut_act) {
            let _ = send_two_phase_relay_msg(
                &relay_stream,
                &TwoPhaseRelayMsg::AbortCutover {
                    reason: reason.clone(),
                },
                &[],
            );
            let _ = child.kill();
            let _ = child.wait();
            revoke_prelinked();
            return self.defer_relay_waiting_safe(
                &tx_id,
                verified_opt.as_ref(),
                origin,
                &format!("{reason} ({unblock})"),
            );
        }

        let t_freeze_start_us = os_monotonic_us();
        let (exp_win_uid, exp_session_id, final_bg_rgb, final_handoff) =
            self.freeze_and_snapshot_main_for_cutover();

        let shell_ctl_srv = self.shell_ctl.lock().clone();
        if let Some(ref srv) = shell_ctl_srv {
            srv.pause_accept();
            let _ = srv.wait_in_flight_at_most(1, Duration::from_millis(12));
        }

        let quiesced: RuntimeQuiesceExport =
            snaildock_runtime::quiesce_and_export_runtime_handoff(Duration::from_millis(25));

        #[cfg(target_os = "macos")]
        let frozen_inputs = gpui::drain_macos_frozen_inputs();
        #[cfg(not(target_os = "macos"))]
        let frozen_inputs: Vec<gpui::MacosQueuedInputItem> = Vec::new();

        let force_side_effect_abort =
            relay_fault_point().as_deref() == Some("abort_side_effect_during_freeze");
        let has_side_effect_input =
            force_side_effect_abort || frozen_inputs.iter().any(|item| item.is_side_effect);
        let pre_transfer_elapsed_us = os_monotonic_us().saturating_sub(t_freeze_start_us);

        if has_side_effect_input {
            let _ = send_two_phase_relay_msg(
                &relay_stream,
                &TwoPhaseRelayMsg::AbortCutover {
                    reason: "side_effect_input_during_freeze".into(),
                },
                &[],
            );
            let _ = child.kill();
            let _ = child.wait();
            revoke_prelinked();
            snaildock_runtime::abort_quiesce_and_resume_runtime();
            if let Some(ref srv) = shell_ctl_srv {
                srv.resume_accept();
            }
            self.unfreeze_main_after_abort();
            return self.defer_relay_waiting_safe(
                &tx_id,
                verified_opt.as_ref(),
                origin,
                "interactive command/click input arrived during cutover freeze; aborted safely before TransferOwners",
            );
        }

        let queued_texts: Vec<String> = frozen_inputs.into_iter().filter_map(|i| i.text).collect();
        timings.quiesce_freeze_ms = pre_transfer_elapsed_us / 1_000;

        let mut fd_roles = Vec::new();
        let mut raw_fds = Vec::new();
        if let Some(ref srv) = shell_ctl_srv {
            if srv.listener_fd >= 0 {
                fd_roles.push("shell_ctl".to_string());
                raw_fds.push(srv.listener_fd);
            }
        }
        if let Some(fd) = quiesced.hook_listener_fd.filter(|&f| f >= 0) {
            fd_roles.push("hook".to_string());
            raw_fds.push(fd);
        }
        if let Some(fd) = quiesced.ctl_listener_fd.filter(|&f| f >= 0) {
            fd_roles.push("ctl".to_string());
            raw_fds.push(fd);
        }
        if let Some((fd, _, _, _)) = quiesced.media_handoff.as_ref() {
            if *fd >= 0 {
                fd_roles.push("media".to_string());
                raw_fds.push(*fd);
            }
        }

        if let Err(e) = send_two_phase_relay_msg(
            &relay_stream,
            &TwoPhaseRelayMsg::BeginCutover {
                rev: 2,
                handoff: final_handoff.clone(),
                windows: cut_windows.clone(),
                queued_texts,
                expected_window_uid: exp_win_uid,
                expected_session_id: exp_session_id,
                media_token: quiesced
                    .media_handoff
                    .as_ref()
                    .map(|(_, _, tok, _)| tok.clone()),
                media_grants: quiesced
                    .media_handoff
                    .as_ref()
                    .map(|(_, _, _, grants)| grants.clone())
                    .unwrap_or_default(),
                consumed_hook_ids: quiesced.consumed_hook_event_ids.clone(),
                fd_roles,
                bg_rgb_hex: final_bg_rgb,
            },
            &raw_fds,
        ) {
            let _ = child.kill();
            let _ = child.wait();
            revoke_prelinked();
            snaildock_runtime::abort_quiesce_and_resume_runtime();
            if let Some(ref srv) = shell_ctl_srv {
                srv.resume_accept();
            }
            self.unfreeze_main_after_abort();
            let err = UpdateError::with_source(
                ErrorStage::Activate,
                UpdateErrorCode::CandidateCrash,
                "BeginCutover send failed before TransferOwners; resumed App A intact",
                e,
            );
            self.record_candidate_failure(&tx_id, verified_opt.as_ref(), &err);
            return Err(err);
        }

        let _ = relay_stream.set_read_timeout(Some(Duration::from_secs(3)));
        match recv_two_phase_relay_msg(&relay_stream) {
            Ok((TwoPhaseRelayMsg::ReadyToTakeOver { .. }, _)) => {}
            other => {
                let _ = child.kill();
                let _ = child.wait();
                revoke_prelinked();
                snaildock_runtime::abort_quiesce_and_resume_runtime();
                if let Some(ref srv) = shell_ctl_srv {
                    srv.resume_accept();
                }
                self.unfreeze_main_after_abort();
                let err = UpdateError::new(
                    ErrorStage::Activate,
                    UpdateErrorCode::CandidateCrash,
                    format!(
                        "standby candidate failed ReadyToTakeOver ({other:?}); resumed App A intact"
                    ),
                );
                self.record_candidate_failure(&tx_id, verified_opt.as_ref(), &err);
                return Err(err);
            }
        }

        // ── A4 Step 1: Persist `0600` handoff checkpoint + relaunch state BEFORE TransferOwners ──
        let checkpoint_res: UpdateResult<()> = (|| {
            if relay_fault_point().as_deref() == Some("checkpoint_write_fail_before_transfer") {
                return Err(UpdateError::new(
                    ErrorStage::Restart,
                    UpdateErrorCode::PermissionDenied,
                    "injected checkpoint persistence failure before TransferOwners",
                ));
            }
            let (ck_path, ck_sha) =
                save_relaunch_handoff_checkpoint(update_root, &tx_id, &final_handoff)?;
            let relaunch_state = ShellRelaunchState {
                tx_id: Some(tx_id.clone()),
                linked_install_tx_id: linked_install_tx.clone(),
                boot_nonce: Some(boot_nonce.clone()),
                silent: effective_silent,
                target_version: verified_opt
                    .as_ref()
                    .map(|r| r.version().to_string())
                    .or_else(|| snaildock_sys::read_app_bundle_version(&target_app)),
                target_build: verified_opt
                    .as_ref()
                    .map(|r| r.build())
                    .or_else(|| snaildock_sys::read_app_bundle_build(&target_app)),
                created_at_epoch: chrono::Utc::now().timestamp(),
                frame: cut_windows.first().map(|w| w.frame),
                display_uuid: cut_windows.first().and_then(|w| w.display_uuid.clone()),
                was_fullscreen: any_fs,
                was_borderless_fullscreen: false,
                was_minimized: cut_windows.first().is_some_and(|w| w.was_minimized),
                windows: cut_windows.clone(),
                focused_window_id: exp_win_uid,
                handoff_checkpoint_path: Some(ck_path.to_string_lossy().into_owned()),
                handoff_checkpoint_sha256: Some(ck_sha),
            };
            save_relaunch_state(update_root, &relaunch_state)
        })();

        if let Err(ck_err) = checkpoint_res {
            let _ = send_two_phase_relay_msg(
                &relay_stream,
                &TwoPhaseRelayMsg::AbortCutover {
                    reason: format!("checkpoint persistence failed: {ck_err}"),
                },
                &[],
            );
            let _ = child.kill();
            let _ = child.wait();
            revoke_prelinked();
            snaildock_runtime::abort_quiesce_and_resume_runtime();
            if let Some(ref srv) = shell_ctl_srv {
                srv.resume_accept();
            }
            self.unfreeze_main_after_abort();
            self.record_candidate_failure(&tx_id, verified_opt.as_ref(), &ck_err);
            return Err(ck_err);
        }

        // ── A4 Step 2: Atomic `muxd` TransferOwners (fencing App A read-only immediately) ──
        let owned_session_ids: Vec<String> = quiesced
            .owned_mux_sessions
            .iter()
            .map(|s| s.session_id.clone())
            .collect();
        let t_mux_0 = Instant::now();
        let mut transferred_sessions = Vec::new();
        if b_mux_client_id > 0 && !quiesced.owned_mux_sessions.is_empty() {
            match snaildock_runtime::transfer_mux_owners_from_active(
                &tx_id,
                b_mux_client_id,
                &quiesced.owned_mux_sessions,
                Duration::from_secs(2),
            ) {
                Ok(transferred) => {
                    transferred_sessions = transferred;
                }
                Err(e) => {
                    let _ = send_two_phase_relay_msg(
                        &relay_stream,
                        &TwoPhaseRelayMsg::AbortCutover {
                            reason: format!("TransferOwners failed: {e}"),
                        },
                        &[],
                    );
                    let _ = child.kill();
                    let _ = child.wait();
                    revoke_prelinked();
                    snaildock_runtime::abort_quiesce_and_resume_runtime();
                    if let Some(ref srv) = shell_ctl_srv {
                        srv.resume_accept();
                    }
                    self.unfreeze_main_after_abort();
                    let err = UpdateError::with_source(
                        ErrorStage::Activate,
                        UpdateErrorCode::Internal,
                        format!(
                            "muxd TransferOwners failed atomically ({e}); App A retained ownership and resumed"
                        ),
                        e,
                    );
                    self.record_candidate_failure(&tx_id, verified_opt.as_ref(), &err);
                    return Err(err);
                }
            }
        }
        timings.mux_transfer_ms = t_mux_0.elapsed().as_millis() as u64;

        let crash_before_commit =
            relay_fault_point().as_deref() == Some("standby_crash_after_transfer_before_commit")
                || child.try_wait().ok().flatten().is_some();
        if crash_before_commit {
            let _ = child.kill();
            let _ = child.wait();
            revoke_prelinked();
            return self.recover_or_fence_after_post_transfer_failure(
                &tx_id,
                verified_opt.as_ref(),
                &owned_session_ids,
                shell_ctl_srv.as_ref(),
                "candidate App B crashed after TransferOwners before Commit",
            );
        }

        // ── A4 Step 3: Durable journal `Committed` write MUST succeed before releasing locks ──
        let commit_write_res = if relay_fault_point().as_deref() == Some("commit_journal_write_fail")
        {
            Err(UpdateError::new(
                ErrorStage::Journal,
                UpdateErrorCode::JournalCorrupted,
                "injected commit journal write failure after TransferOwners",
            ))
        } else {
            self.save_attempt_row(
                &tx_id,
                attempt_op,
                UpdatePhase::Installing,
                AttemptStatus::Committed,
                attempt_target,
                None,
                None,
            )
        };
        if let Err(commit_err) = commit_write_res {
            let _ = send_two_phase_relay_msg(
                &relay_stream,
                &TwoPhaseRelayMsg::AbortCutover {
                    reason: format!("commit journal write failed: {commit_err}"),
                },
                &[],
            );
            let _ = child.kill();
            let _ = child.wait();
            revoke_prelinked();
            return self.recover_or_fence_after_post_transfer_failure(
                &tx_id,
                verified_opt.as_ref(),
                &owned_session_ids,
                shell_ctl_srv.as_ref(),
                &format!("commit journal persistence failed after TransferOwners ({commit_err})"),
            );
        }

        {
            let mut st = self.state.lock();
            st.active_tx_id = None;
            st.active_op = None;
            st.active_target_id = None;
            st.active_cancel = None;
            st.waiting_origins.remove(&tx_id);
            st.snapshot.tx_id = Some(tx_id.clone());
            st.snapshot.phase = UpdatePhase::Installing;
            st.snapshot.result = "committed_handoff".into();
        }
        let committed_snap = self.publish_snapshot();

        snaildock_runtime::mark_runtime_handed_off_skip_quit_save();
        snaildock_platform::clear_instance_lock();
        let _ = self.engine_owner_lock.lock().take();

        if let Err(e) = send_two_phase_relay_msg(
            &relay_stream,
            &TwoPhaseRelayMsg::CommitOwnership {
                tx_id: tx_id.clone(),
                boot_nonce: boot_nonce.clone(),
                transferred_sessions: transferred_sessions.clone(),
                freeze_start_mono_us: t_freeze_start_us,
                pre_commit_timings: timings.clone(),
            },
            &[],
        ) {
            let _ = child.kill();
            let _ = child.wait();
            if snaildock_platform::acquire_global_instance_lock(300).is_ok() {
                if let Ok(el) = self.engine.try_acquire_owner_lock() {
                    *self.engine_owner_lock.lock() = Some(el);
                    revoke_prelinked();
                    return self.recover_or_fence_after_post_transfer_failure(
                        &tx_id,
                        verified_opt.as_ref(),
                        &owned_session_ids,
                        shell_ctl_srv.as_ref(),
                        &format!("CommitOwnership send failed ({e})"),
                    );
                }
            }
            return self.enter_ambiguous_readonly_recovery(
                &tx_id,
                attempt_op,
                attempt_target,
                shell_ctl_srv.as_ref(),
                &format!(
                    "CommitOwnership send failed ({e}) and single-writer locks could not be reclaimed; fenced App A read-only"
                ),
            );
        }

        // ── A4 Step 4: Distinguish `CutoverPresented`, lost receipt, and early B crash ──
        let _ = relay_stream.set_read_timeout(Some(Duration::from_secs(4)));
        if let Ok((TwoPhaseRelayMsg::CutoverPresented { .. }, _)) =
            recv_two_phase_relay_msg(&relay_stream)
        {
            snaildock_runtime::finalize_old_runtime_after_commit();
            if let Some(ref srv) = shell_ctl_srv {
                srv.stop_without_unlinking();
            }
            snaildock_platform::macos_hide_all_windows_immediately();
            let _ = send_two_phase_relay_msg(
                &relay_stream,
                &TwoPhaseRelayMsg::CutoverAck { ok: true },
                &[],
            );
            let _ = thread::Builder::new().name("app-old-exit".into()).spawn(|| {
                thread::sleep(Duration::from_millis(35));
                snaildock_platform::macos_fast_relay_terminate();
            });
            return Ok(committed_snap);
        }

        // `CutoverPresented` was not received (lost receipt OR B crashed right after CommitOwnership).
        // Probe for up to 1.5s whether B exited early vs B took ownership / wrote BootReceiptRow!
        let expected_tree = verified_opt
            .as_ref()
            .map(|r| r.payload().bundle.tree_sha256.clone())
            .or_else(|| {
                compute_bundle_tree_seal(&target_app)
                    .ok()
                    .map(|s| s.tree_sha256)
            })
            .unwrap_or_default();
        let probe_dl = Instant::now() + Duration::from_millis(1500);
        let mut b_exited_status = None;
        let mut b_confirmed_boot = false;
        while Instant::now() < probe_dl {
            if let Ok(Some(st)) = child.try_wait() {
                b_exited_status = Some(st);
                break;
            }
            if let Some(ref rel) = verified_opt {
                if has_verified_boot_receipt(
                    self.engine.journal(),
                    &tx_id,
                    &boot_nonce,
                    rel.id(),
                    &expected_tree,
                    &target_app,
                )
                .unwrap_or(false)
                {
                    b_confirmed_boot = true;
                    break;
                }
            }
            thread::sleep(Duration::from_millis(20));
        }

        if let Some(exit_status) = b_exited_status {
            let _ = child.wait();
            if snaildock_platform::acquire_global_instance_lock(400).is_ok() {
                if let Ok(el) = self.engine.try_acquire_owner_lock() {
                    *self.engine_owner_lock.lock() = Some(el);
                    revoke_prelinked();
                    return self.recover_or_fence_after_post_transfer_failure(
                        &tx_id,
                        verified_opt.as_ref(),
                        &owned_session_ids,
                        shell_ctl_srv.as_ref(),
                        &format!(
                            "candidate App B exited early ({exit_status}) after CommitOwnership before presenting windows"
                        ),
                    );
                }
            }
            return self.enter_ambiguous_readonly_recovery(
                &tx_id,
                attempt_op,
                attempt_target,
                shell_ctl_srv.as_ref(),
                &format!(
                    "candidate App B exited ({exit_status}) after CommitOwnership and single-writer locks could not be reclaimed; fenced App A read-only"
                ),
            );
        }

        // B is alive (or confirmed BootReceiptRow): `CutoverPresented` was merely lost on the relay
        // socket (`drop_cutover_presented`). B owns `.instance.lock` + `engine.lock`, so App A
        // must retire cleanly without touching locks or sockets.
        let _ = b_confirmed_boot;
        snaildock_runtime::finalize_old_runtime_after_commit();
        if let Some(ref srv) = shell_ctl_srv {
            srv.stop_without_unlinking();
        }
        snaildock_platform::macos_hide_all_windows_immediately();
        let _ = thread::Builder::new()
            .name("app-old-exit-fallback".into())
            .spawn(|| {
                thread::sleep(Duration::from_millis(35));
                snaildock_platform::macos_fast_relay_terminate();
            });
        Ok(committed_snap)
    }

    fn recover_or_fence_after_post_transfer_failure(
        &self,
        tx_id: &str,
        verified_opt: Option<&VerifiedRelease>,
        owned_session_ids: &[String],
        shell_ctl_srv: Option<&Arc<PausableShellCtlServer>>,
        failure_context: &str,
    ) -> UpdateResult<UpdateSnapshotDto> {
        match snaildock_runtime::query_and_reclaim_mux_owners_verified(
            tx_id,
            owned_session_ids,
            Duration::from_secs(2),
        ) {
            Ok(()) => {
                snaildock_runtime::abort_quiesce_and_resume_runtime();
                if let Some(srv) = shell_ctl_srv {
                    srv.resume_accept();
                }
                self.unfreeze_main_after_abort();
                let err = UpdateError::new(
                    ErrorStage::Activate,
                    UpdateErrorCode::CandidateCrash,
                    format!(
                        "{failure_context}; App A queried muxd, reclaimed write ownership at new generation, and resumed intact"
                    ),
                );
                self.record_candidate_failure(tx_id, verified_opt, &err);
                Err(err)
            }
            Err(reclaim_err) => self.enter_ambiguous_readonly_recovery(
                tx_id,
                UpdateOperation::Apply,
                verified_opt.map(|v| v.id()),
                shell_ctl_srv,
                &format!(
                    "{failure_context}; muxd ownership reclaim could not be verified ({reclaim_err:#}) — keeping App A strictly read-only"
                ),
            ),
        }
    }

    fn enter_ambiguous_readonly_recovery(
        &self,
        tx_id: &str,
        op: UpdateOperation,
        target: Option<ReleaseId>,
        shell_ctl_srv: Option<&Arc<PausableShellCtlServer>>,
        reason: &str,
    ) -> UpdateResult<UpdateSnapshotDto> {
        snaildock_runtime::fence_runtime_readonly_on_ambiguous_ownership();
        if let Some(srv) = shell_ctl_srv {
            srv.resume_accept();
        }
        *self.recovery_blocked_reason.lock() = Some(reason.to_string());
        let err = UpdateError::new(
            ErrorStage::Recover,
            UpdateErrorCode::RecoveryRequired,
            reason,
        );
        if self.engine_owner_lock.lock().is_some() {
            if let Ok(mut dep) = self.engine.journal().load_deployment() {
                dep.status_meta.recovery_required_reason = Some(reason.to_string());
                let _ = self.engine.journal().save_deployment(&dep);
            }
            let _ = self.save_attempt_row(
                tx_id,
                op,
                UpdatePhase::RecoveryRequired,
                AttemptStatus::Recovering,
                target,
                Some(err.code.as_str().into()),
                Some(reason.to_string()),
            );
        }
        {
            let mut st = self.state.lock();
            st.active_tx_id = None;
            st.active_op = None;
            st.active_target_id = None;
            st.active_cancel = None;
            st.snapshot.tx_id = Some(tx_id.to_string());
            st.snapshot.phase = UpdatePhase::RecoveryRequired;
            st.snapshot.result = "recovery_required".into();
            st.snapshot.next_action = "stop_for_manual_recovery".into();
            st.snapshot.error = Some(err_to_dto(&err));
        }
        self.publish_snapshot();
        Err(err)
    }

    fn defer_relay_waiting_safe(
        &self,
        tx_id: &str,
        verified_opt: Option<&VerifiedRelease>,
        origin: TriggerOrigin,
        msg: &str,
    ) -> UpdateResult<UpdateSnapshotDto> {
        let clean_msg = strip_origin_prefix(msg).1.to_string();
        let tagged_ctx = tag_origin_context(origin, &clean_msg);
        if let Ok(mut dep) = self.engine.journal().load_deployment() {
            dep.status_meta.waiting_safe_reason = Some(clean_msg.clone());
            let _ = self.engine.journal().save_deployment(&dep);
        }
        {
            let mut st = self.state.lock();
            st.active_tx_id = None;
            st.active_op = None;
            st.active_target_id = None;
            st.active_cancel = None;
            st.waiting_origins.insert(tx_id.to_string(), origin);
            st.snapshot.tx_id = Some(tx_id.to_string());
            st.snapshot.phase = UpdatePhase::WaitingSafe;
            st.snapshot.result = "waiting_safe".into();
            st.snapshot.next_action = "retry_after_safe_point".into();
            st.snapshot.deferred_reason = Some(clean_msg);
        }
        let _ = self.save_attempt_row(
            tx_id,
            UpdateOperation::Apply,
            UpdatePhase::WaitingSafe,
            AttemptStatus::Waiting,
            verified_opt.map(|v| v.id()),
            None,
            Some(tagged_ctx),
        );
        Ok(self.publish_snapshot())
    }

    fn record_candidate_failure(
        &self,
        tx_id: &str,
        verified_opt: Option<&VerifiedRelease>,
        err: &UpdateError,
    ) {
        if err.code == UpdateErrorCode::CandidateCrash && self.engine_owner_lock.lock().is_some() {
            if let Ok(dep) = self.engine.journal().load_deployment() {
                if let Some(ref raw) = dep.pending_install_json {
                    if let Ok(intent) =
                        serde_json::from_str::<snaildock_update::DurableInstallIntent>(raw)
                    {
                        let matches_pending = intent.tx_id == tx_id
                            || intent
                                .linked_restart
                                .as_ref()
                                .is_some_and(|l| l.restart_tx_id == tx_id)
                            || verified_opt.is_some_and(|v| intent.release_id == v.id());
                        if matches_pending {
                            let _ = snaildock_update::attempt_bounded_rollback_to_backup(
                                self.engine.journal(),
                                self.engine.adapter().as_ref(),
                                self.engine.trust(),
                                &intent.tx_id,
                                &err.message,
                            );
                        }
                    }
                }
            }
        }
        if let Some(v) = verified_opt {
            let _ = self.engine.journal().record_quarantine(
                &v.id().to_hex(),
                "release_health",
                err.stage,
                &err.message,
                "health_retry_budget",
            );
        }
        {
            let mut st = self.state.lock();
            st.active_tx_id = None;
            st.active_op = None;
            st.active_target_id = None;
            st.active_cancel = None;
            st.snapshot.tx_id = Some(tx_id.to_string());
            st.snapshot.phase = UpdatePhase::Idle;
            st.snapshot.result = "rolled_back".into();
            st.snapshot.error = Some(err_to_dto(err));
        }
        let _ = self.save_attempt_row(
            tx_id,
            UpdateOperation::Apply,
            UpdatePhase::Idle,
            AttemptStatus::RetryableFailed,
            verified_opt.map(|v| v.id()),
            Some(err.code.as_str().into()),
            Some(err.message.clone()),
        );
        self.publish_snapshot();
    }

    fn query_main_cutover_context(&self) -> (Option<u64>, Option<String>, u32) {
        let Some(tx) = self.ui_tx.lock().clone() else {
            return (None, None, 0x12151e);
        };
        let (rtx, rrx) = std::sync::mpsc::sync_channel(1);
        if tx
            .send_blocking(MainUiRelayCmd::QueryCutoverContext { reply: rtx })
            .is_ok()
        {
            if let Ok(v) = rrx.recv_timeout(Duration::from_millis(250)) {
                return v;
            }
        }
        (None, None, 0x12151e)
    }

    fn freeze_and_snapshot_main_for_cutover(
        &self,
    ) -> (Option<u64>, Option<String>, u32, HandoffEnvelope) {
        let Some(tx) = self.ui_tx.lock().clone() else {
            return (
                None,
                None,
                0x12151e,
                export_live_handoff_envelope(snaildock_sys::monotonic_ms()),
            );
        };
        let (rtx, rrx) = std::sync::mpsc::sync_channel(1);
        if tx
            .send_blocking(MainUiRelayCmd::FreezeAndSnapshotForCutover { reply: rtx })
            .is_ok()
        {
            if let Ok(v) = rrx.recv_timeout(Duration::from_millis(250)) {
                return v;
            }
        }
        (
            None,
            None,
            0x12151e,
            export_live_handoff_envelope(snaildock_sys::monotonic_ms()),
        )
    }

    fn unfreeze_main_after_abort(&self) {
        let Some(tx) = self.ui_tx.lock().clone() else {
            return;
        };
        let (rtx, rrx) = std::sync::mpsc::sync_channel(1);
        if tx
            .send_blocking(MainUiRelayCmd::UnfreezeAfterAbort { reply: rtx })
            .is_ok()
        {
            let _ = rrx.recv_timeout(Duration::from_millis(250));
        }
    }

    /// Single deterministic scheduler tick, directly callable from integration tests (`B1`, `B2`).
    pub fn scheduler_tick_once(self: &Arc<Self>) -> UpdateResult<Option<UpdateSnapshotDto>> {
        if self.recovery_blocked_reason.lock().is_some() {
            return Ok(None);
        }
        let (policy, last_check, waiting_info, has_active) = {
            let st = self.state.lock();
            let waiting = if st.snapshot.phase == UpdatePhase::WaitingSafe && st.active_tx_id.is_none()
            {
                let w_tx = st.snapshot.tx_id.clone();
                let w_orig = w_tx
                    .as_ref()
                    .and_then(|id| st.waiting_origins.get(id).copied())
                    .unwrap_or(TriggerOrigin::AutomaticScheduler);
                Some((w_tx, w_orig))
            } else {
                None
            };
            (
                st.policy.clone(),
                st.last_check_at,
                waiting,
                st.active_tx_id.is_some(),
            )
        };
        if has_active {
            return Ok(None);
        }

        if let Some((waiting_tx, waiting_origin)) = waiting_info {
            let (act, def, _) = self.collect_live_activity();
            if def.is_none()
                && check_interaction_deferral(&act).is_none()
                && policy.can_scheduler_resume_waiting_safe(
                    waiting_origin == TriggerOrigin::UserExplicit,
                    act.app_active,
                )
            {
                return self
                    .apply_sync(waiting_tx, false, waiting_origin)
                    .map(Some);
            }
            return Ok(None);
        }

        let interval = policy.check_interval_secs.max(60);
        if policy.auto_check
            && last_check.is_none_or(|t| t.elapsed() >= Duration::from_secs(interval))
        {
            let snap = self.check_sync()?;
            if policy.auto_apply && snap.available_release.is_some() {
                let prep_snap = self.prepare_sync()?;
                let (act, def, _) = self.collect_live_activity();
                if def.is_none()
                    && check_interaction_deferral(&act).is_none()
                    && policy.can_scheduler_auto_apply(act.app_active)
                {
                    return self
                        .apply_sync(None, false, TriggerOrigin::AutomaticScheduler)
                        .map(Some);
                }
                if policy.auto_apply && !policy.can_scheduler_auto_apply(act.app_active) {
                    return self
                        .apply_sync(None, false, TriggerOrigin::AutomaticScheduler)
                        .map(Some);
                }
                return Ok(Some(prep_snap));
            }
            return Ok(Some(snap));
        }

        Ok(None)
    }

    fn start_background_scheduler(self: &Arc<Self>) {
        let mgr = Arc::clone(self);
        let mut observed_seq = mgr
            .scheduler_wake
            .0
            .lock()
            .map(|g| *g)
            .unwrap_or(0);
        let _ = thread::Builder::new()
            .name("app-update-scheduler".into())
            .spawn(move || {
                mgr.wait_scheduler_tick(&mut observed_seq, Duration::from_secs(6));
                while !mgr.shutdown.load(Ordering::Acquire) {
                    let _ = mgr.scheduler_tick_once();
                    mgr.wait_scheduler_tick(&mut observed_seq, Duration::from_secs(5));
                }
            });
    }

    fn wait_scheduler_tick(&self, observed_seq: &mut u64, dur: Duration) {
        let (lock, cvar) = &self.scheduler_wake;
        if let Ok(guard) = lock.lock() {
            let (guard, _) = cvar
                .wait_timeout_while(guard, dur, |seq| {
                    *seq == *observed_seq && !self.shutdown.load(Ordering::Acquire)
                })
                .unwrap_or_else(|e| e.into_inner());
            *observed_seq = *guard;
        }
    }
}

struct UnifiedInProcessUiCallbacks {
    manager: Mutex<Option<Arc<UnifiedAppUpdateManager>>>,
}

impl UnifiedInProcessUiCallbacks {
    fn new(manager: Option<Arc<UnifiedAppUpdateManager>>) -> Arc<Self> {
        Arc::new(Self {
            manager: Mutex::new(manager),
        })
    }

    fn attach_manager(&self, mgr: Arc<UnifiedAppUpdateManager>) {
        *self.manager.lock() = Some(mgr);
    }
}

impl RemoteUiHostCallbacks for UnifiedInProcessUiCallbacks {
    fn sync_webview(
        &self,
        window_id: u64,
        visible: bool,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        url: Option<&str>,
        dark: bool,
    ) {
        snaildock_platform::sync_preview_webview_for_window(window_id, visible, x, y, w, h, url);
        if visible {
            let bg = if dark { "#12151e" } else { "#f7f8fb" };
            let fg = if dark { "#e6ecf8" } else { "#1a1f2e" };
            snaildock_platform::sync_preview_webview_theme(window_id, dark, bg, fg);
        }
    }

    fn send_update_action(&self, action: WorkerUpdateAction) -> bool {
        let Some(mgr) = self.manager.lock().clone() else {
            return false;
        };
        match action {
            WorkerUpdateAction::SyncPolicy(_) | WorkerUpdateAction::Cancel { .. } => {
                let _ = mgr.handle_ui_action_sync(action);
                true
            }
            other => {
                let _ = thread::Builder::new()
                    .name("app-ui-update-action".into())
                    .spawn(move || {
                        let _ = mgr.handle_ui_action_sync(other);
                    });
                true
            }
        }
    }

    fn any_remote_window_active(&self) -> bool {
        snaildock_platform::macos_is_this_app_active()
    }

    fn haptic_feedback(&self) {
        snaildock_platform::perform_haptic_feedback();
    }

    fn is_shadow_role(&self) -> bool {
        snaildock_runtime::is_standby_relay_mode()
    }

    fn shell_version(&self) -> Option<String> {
        Some(snaildock_domain::effective_release_version().to_string())
    }

    fn on_activity_state_changed(&self, report: WorkerActivityReport) {
        if !report.active_modal && !report.in_flight_document_save && !report.ime_marked_text {
            if let Some(mgr) = self.manager.lock().clone() {
                let waiting = mgr.state.lock().snapshot.phase == UpdatePhase::WaitingSafe;
                if waiting {
                    mgr.wake_scheduler();
                }
            }
        }
    }
}

fn sync_policy_into_manager(
    mgr: &Arc<UnifiedAppUpdateManager>,
    dto: UpdatePolicyDto,
) -> UpdateSnapshotDto {
    {
        let mut st = mgr.state.lock();
        st.policy.apply_dto(&dto);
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
            }
            Err(e) => st.snapshot.error = Some(err_to_dto(&e)),
        }
    }
    mgr.publish_snapshot()
}

// ─── Public Entrypoints: Active Unified App & Standby Relay Candidate ───────

/// Boot SnailDock in normal Active 2-process mode (`App + muxd`).
pub fn run_unified_app_host() -> Result<()> {
    let boot_id = capture_boot_running_identity();
    let data_dir = app_data_dir();
    let _ = fs::create_dir_all(&data_dir);
    let mux_sock = mux_socket_path();
    let ctl_sock = shell_control_socket_path();
    let running_bundle = snaildock_platform::current_app_bundle_path();
    let app_ver = boot_id.version;
    let app_build = boot_id.build;

    let trust: TrustRoot = resolve_trust_root_for_data_dir(&data_dir)?;
    let adapter = Arc::new(MacOsBundleAdapter::new());
    let engine = Arc::new(UpdateEngine::open(&data_dir, trust, adapter)?);

    let owner_lock = {
        let dl = Instant::now() + Duration::from_millis(800);
        loop {
            match engine.try_acquire_owner_lock() {
                Ok(l) => break l,
                Err(_) if Instant::now() < dl => thread::sleep(Duration::from_millis(15)),
                Err(e) => return Err(e.into()),
            }
        }
    };
    let engine_owner_lock = Arc::new(Mutex::new(Some(owner_lock)));

    let recovery_blocked = execute_startup_recovery(&engine);

    if recovery_blocked.is_none() {
        let _ = snaildock_platform::ensure_muxd_running(&mux_sock);
        if let Some(ref b) = running_bundle {
            let _ = engine.import_bootstrap_anchor(b);
        }
    }

    let saved_settings: snaildock_domain::Settings = fs::read(data_dir.join("settings.json"))
        .ok()
        .and_then(|raw| serde_json::from_slice(&raw).ok())
        .unwrap_or_default();
    let policy = AppUpdatePolicy::from_settings(&saved_settings, recovery_blocked.is_some());
    let proxy = UpdateProxy::from_config_unchecked(&saved_settings.proxy);

    let mgr = UnifiedAppUpdateManager::new(
        Arc::clone(&engine),
        Arc::clone(&engine_owner_lock),
        policy,
        proxy,
        mux_sock.clone(),
        running_bundle.clone(),
        recovery_blocked.clone(),
    );
    if recovery_blocked.is_none() {
        mgr.sync_boot_runtime_to_journal();
    }

    let mgr_ctl = Arc::clone(&mgr);
    let ctl_server = Arc::new(PausableShellCtlServer::start(
        ctl_sock,
        None,
        false,
        Arc::new(move |req| mgr_ctl.handle_control_request(req)),
    )?);
    mgr.attach_shell_ctl(Arc::clone(&ctl_server));

    if recovery_blocked.is_none() {
        if let crate::checkpoint::RelaunchStateInspection::Ready {
            checkpoint: Some(ck_env),
            ..
        } = crate::checkpoint::inspect_relaunch_state_and_checkpoint(
            engine.store().root_dir(),
            300,
        ) {
            queue_apply_handoff_envelope_with_revision(1, ck_env);
        }
    }

    let (ui_tx, ui_rx) = async_channel::unbounded();
    mgr.attach_ui_sender(ui_tx);
    let ui_callbacks = UnifiedInProcessUiCallbacks::new(Some(Arc::clone(&mgr)));
    let boot_confirm_ctx = recovery_blocked.is_none().then(|| {
        (
            Arc::clone(&mgr),
            running_bundle.clone(),
            app_ver.clone(),
            app_build,
        )
    });

    run_unified_in_process_gpui_app(UnifiedGpuiAppConfig {
        standby_relay: false,
        standby_window_records: Vec::new(),
        standby_fullscreen_warmup: false,
        silent_launch: snaildock_platform::is_silent_relaunch_env(),
        host_callbacks: Some(ui_callbacks),
        on_launched: Some(Box::new(move |cx| {
            snaildock_ui::workspace::apply_queued_handoff_to_all_workspace_windows(cx);
            attach_gpui_main_relay_loop(cx, ui_rx);
            if let Some((mgr_boot, bundle_boot, ver_boot, bld_boot)) = boot_confirm_ctx {
                let _ = thread::Builder::new()
                    .name("app-boot-confirm".into())
                    .spawn(move || {
                        confirm_unified_boot_ready(
                            &mgr_boot,
                            bundle_boot.as_deref(),
                            &ver_boot,
                            bld_boot,
                        );
                        mgr_boot.start_background_scheduler();
                    });
            }
        })),
    });

    mgr.shutdown.store(true, Ordering::Release);
    mgr.wake_scheduler();
    Ok(())
}

/// Boot Candidate `App B` in hidden Standby mode (`--standby-relay`), pre-paint its Metal frame
/// synchronously while `Old App A` stays live, and complete Phase 2 single-writer takeover.
pub fn run_standby_relay_candidate() -> Result<()> {
    let _ = capture_boot_running_identity();
    if relay_fault_point().as_deref() == Some("standby_crash_before_ready") {
        std::process::exit(42);
    }

    let cfg = HandoffRelayClientConfig::from_env().ok_or_else(|| {
        anyhow::anyhow!("missing SNAILDOCK_HANDOFF_RELAY_* env for --standby-relay")
    })?;
    let tx_id = std::env::var(ENV_STANDBY_RELAY_TX_ID).unwrap_or_default();
    if tx_id.trim().is_empty() {
        bail!("missing {ENV_STANDBY_RELAY_TX_ID}");
    }

    let relay_stream = UnixStream::connect(&cfg.socket_path).with_context(|| {
        format!(
            "connect standby relay socket {}",
            cfg.socket_path.display()
        )
    })?;
    let _ = relay_stream.set_read_timeout(Some(Duration::from_secs(15)));
    let _ = relay_stream.set_write_timeout(Some(Duration::from_secs(5)));
    snaildock_sys::verify_unix_peer_same_uid(&relay_stream)?;

    send_two_phase_relay_msg(
        &relay_stream,
        &TwoPhaseRelayMsg::StandbyHello {
            nonce: cfg.nonce.clone(),
            tx_id: tx_id.clone(),
            candidate_pid: std::process::id(),
            candidate_pid_start_identity: current_pid_start_identity(),
        },
        &[],
    )?;

    let (warmup_msg, _) = recv_two_phase_relay_msg(&relay_stream)?;
    let TwoPhaseRelayMsg::WarmupSnapshot {
        rev: init_rev,
        mode: mode_str,
        silent: init_silent,
        handoff: init_handoff,
        windows: init_windows,
        mux_target_seqs,
        bg_rgb_hex: _,
    } = warmup_msg
    else {
        bail!("expected initial WarmupSnapshot from Active App A");
    };
    let mode = HandoffRelayMode::parse(&mode_str).unwrap_or(cfg.mode);
    let fullscreen_warmup = mode == HandoffRelayMode::Fullscreen;

    queue_apply_handoff_envelope_with_revision(init_rev, init_handoff);

    let ui_callbacks = UnifiedInProcessUiCallbacks::new(None);
    let ui_callbacks_bg = Arc::clone(&ui_callbacks);
    let (ui_tx, ui_rx) = async_channel::unbounded();
    let init_windows_for_open = init_windows.clone();

    let t_boot_0 = Instant::now();
    let old_pid = cfg.old_pid;

    let _ = thread::Builder::new()
        .name("standby-relay-driver".into())
        .spawn(move || {
            if let Err(err) = drive_standby_relay_lifecycle(
                relay_stream,
                ui_tx,
                ui_callbacks_bg,
                init_rev,
                mode,
                init_silent,
                init_windows,
                mux_target_seqs,
                t_boot_0,
                old_pid,
            ) {
                eprintln!("[snaildock-standby] standby relay aborted/exited: {err:#}");
                std::process::exit(1);
            }
        });

    run_unified_in_process_gpui_app(UnifiedGpuiAppConfig {
        standby_relay: true,
        standby_window_records: init_windows_for_open,
        standby_fullscreen_warmup: fullscreen_warmup,
        silent_launch: true,
        host_callbacks: Some(ui_callbacks),
        on_launched: Some(Box::new(move |cx| {
            attach_gpui_main_relay_loop(cx, ui_rx);
        })),
    });

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn drive_standby_relay_lifecycle(
    relay_stream: UnixStream,
    ui_tx: async_channel::Sender<MainUiRelayCmd>,
    ui_callbacks: Arc<UnifiedInProcessUiCallbacks>,
    init_rev: u64,
    mode: HandoffRelayMode,
    silent: bool,
    init_windows: Vec<WindowRelaunchRecord>,
    mux_target_seqs: HashMap<String, u64>,
    t_boot_0: Instant,
    old_pid: u32,
) -> Result<()> {
    let (rtx, rrx) = std::sync::mpsc::sync_channel(1);
    ui_tx.send_blocking(MainUiRelayCmd::ApplyWarmupRevision {
        rev: init_rev,
        handoff: HandoffEnvelope::default(),
        windows: init_windows.clone(),
        fullscreen_warmup: mode == HandoffRelayMode::Fullscreen,
        reply: rtx,
    })?;
    let mut painted = rrx.recv_timeout(Duration::from_secs(5)).unwrap_or(false);
    if !painted {
        let (rtx2, rrx2) = std::sync::mpsc::sync_channel(1);
        ui_tx.send_blocking(MainUiRelayCmd::ApplyWarmupRevision {
            rev: init_rev,
            handoff: HandoffEnvelope::default(),
            windows: init_windows.clone(),
            fullscreen_warmup: mode == HandoffRelayMode::Fullscreen,
            reply: rtx2,
        })?;
        painted = rrx2.recv_timeout(Duration::from_secs(3)).unwrap_or(false);
    }
    anyhow::ensure!(painted, "Standby App B failed first_frame_painted proof");

    let catchup_dl = Instant::now() + Duration::from_millis(350);
    let (mut mux_cid, mut mux_seqs) =
        snaildock_runtime::current_mux_client_id_and_seqs().unwrap_or_default();
    while Instant::now() < catchup_dl {
        let caught_up = mux_target_seqs
            .iter()
            .all(|(sid, &want)| mux_seqs.get(sid).copied().unwrap_or(0) >= want);
        if caught_up {
            break;
        }
        thread::sleep(Duration::from_millis(6));
        (mux_cid, mux_seqs) =
            snaildock_runtime::current_mux_client_id_and_seqs().unwrap_or_default();
    }

    let first_frame_ms = t_boot_0.elapsed().as_millis() as u64;
    send_two_phase_relay_msg(
        &relay_stream,
        &TwoPhaseRelayMsg::StandbyReady {
            rev: init_rev,
            mux_client_id: mux_cid,
            mux_seqs,
            first_frame_ms,
        },
        &[],
    )?;

    let _ = relay_stream.set_read_timeout(Some(Duration::from_secs(30)));
    let (
        final_rev,
        final_handoff,
        final_windows,
        queued_texts,
        expected_window_uid,
        expected_session_id,
        media_token,
        media_grants,
        consumed_hook_ids,
        fd_roles,
        bg_rgb_hex,
        mut received_fds,
    ) = loop {
        let (msg, fds) = recv_two_phase_relay_msg(&relay_stream)?;
        match msg {
            TwoPhaseRelayMsg::AbortCutover { reason } => {
                bail!("Active App A aborted cutover before commit: {reason}");
            }
            TwoPhaseRelayMsg::WarmupSnapshot {
                rev,
                handoff,
                windows,
                ..
            } => {
                let (rtx, rrx) = std::sync::mpsc::sync_channel(1);
                ui_tx.send_blocking(MainUiRelayCmd::ApplyWarmupRevision {
                    rev,
                    handoff,
                    windows,
                    fullscreen_warmup: mode == HandoffRelayMode::Fullscreen,
                    reply: rtx,
                })?;
                let _ = rrx.recv_timeout(Duration::from_secs(2));
                let (cid, seqs) =
                    snaildock_runtime::current_mux_client_id_and_seqs().unwrap_or_default();
                send_two_phase_relay_msg(
                    &relay_stream,
                    &TwoPhaseRelayMsg::StandbyReady {
                        rev,
                        mux_client_id: cid,
                        mux_seqs: seqs,
                        first_frame_ms,
                    },
                    &[],
                )?;
            }
            TwoPhaseRelayMsg::BeginCutover {
                rev,
                handoff,
                windows,
                queued_texts,
                expected_window_uid,
                expected_session_id,
                media_token,
                media_grants,
                consumed_hook_ids,
                fd_roles,
                bg_rgb_hex,
            } => {
                break (
                    rev,
                    handoff,
                    windows,
                    queued_texts,
                    expected_window_uid,
                    expected_session_id,
                    media_token,
                    media_grants,
                    consumed_hook_ids,
                    fd_roles,
                    bg_rgb_hex,
                    fds,
                );
            }
            other => bail!("unexpected message waiting for BeginCutover: {other:?}"),
        }
    };

    let mut shell_ctl_fd: Option<OwnedFd> = None;
    let mut hook_fd: Option<OwnedFd> = None;
    let mut ctl_fd: Option<OwnedFd> = None;
    let mut media_fd: Option<OwnedFd> = None;
    for role in fd_roles {
        if received_fds.is_empty() {
            break;
        }
        let fd = received_fds.remove(0);
        match role.as_str() {
            "shell_ctl" => shell_ctl_fd = Some(fd),
            "hook" => hook_fd = Some(fd),
            "ctl" => ctl_fd = Some(fd),
            "media" => media_fd = Some(fd),
            _ => {}
        }
    }

    {
        let (rtx, rrx) = std::sync::mpsc::sync_channel(1);
        ui_tx.send_blocking(MainUiRelayCmd::PrepareStandbyFinalCutover {
            rev: final_rev,
            handoff: final_handoff,
            windows: final_windows.clone(),
            fullscreen_mode: mode == HandoffRelayMode::Fullscreen,
            bg_rgb_hex,
            reply: rtx,
        })?;
        let _ = rrx.recv_timeout(Duration::from_secs(2));
    }

    let (cur_mux_cid, _) =
        snaildock_runtime::current_mux_client_id_and_seqs().unwrap_or_default();
    send_two_phase_relay_msg(
        &relay_stream,
        &TwoPhaseRelayMsg::ReadyToTakeOver {
            rev: final_rev,
            mux_client_id: cur_mux_cid,
        },
        &[],
    )?;

    if relay_fault_point().as_deref() == Some("standby_crash_after_transfer_before_commit") {
        thread::sleep(Duration::from_millis(8));
        std::process::exit(43);
    }

    let _ = relay_stream.set_read_timeout(Some(Duration::from_secs(4)));
    let (
        committed_tx_id,
        committed_nonce,
        committed_transferred_sessions,
        freeze_start_mono_us,
        mut relay_timings,
    ) = match recv_two_phase_relay_msg(&relay_stream)? {
        (
            TwoPhaseRelayMsg::CommitOwnership {
                tx_id: c_tx,
                boot_nonce: c_nonce,
                transferred_sessions: c_sessions,
                freeze_start_mono_us: f_us,
                pre_commit_timings: t_pre,
            },
            _,
        ) => (c_tx, c_nonce, c_sessions, f_us, t_pre),
        (TwoPhaseRelayMsg::AbortCutover { reason }, _) => {
            snaildock_platform::macos_dismiss_fullscreen_relay_cover();
            bail!("App A aborted before CommitOwnership: {reason}");
        }
        (other, _) => {
            snaildock_platform::macos_dismiss_fullscreen_relay_cover();
            bail!("unexpected message waiting for CommitOwnership: {other:?}");
        }
    };

    if relay_fault_point().as_deref() == Some("standby_crash_after_commit") {
        std::process::exit(44);
    }

    if let Err(owner) = snaildock_platform::acquire_global_instance_lock(600) {
        snaildock_platform::macos_dismiss_fullscreen_relay_cover();
        bail!(
            "Standby App B failed to acquire .instance.lock after CommitOwnership (held by {owner:?})"
        );
    }

    let data_dir = app_data_dir();
    let mux_sock = mux_socket_path();
    let ctl_sock = shell_control_socket_path();
    let running_bundle = snaildock_platform::current_app_bundle_path();
    let trust = resolve_trust_root_for_data_dir(&data_dir)?;
    let adapter = Arc::new(MacOsBundleAdapter::new());
    let engine = Arc::new(UpdateEngine::open(&data_dir, trust, adapter)?);
    let owner_lock = {
        let dl = Instant::now() + Duration::from_millis(800);
        loop {
            match engine.try_acquire_owner_lock() {
                Ok(l) => break l,
                Err(_) if Instant::now() < dl => thread::sleep(Duration::from_millis(8)),
                Err(e) => {
                    snaildock_platform::macos_dismiss_fullscreen_relay_cover();
                    return Err(e.into());
                }
            }
        }
    };
    let engine_owner_lock = Arc::new(Mutex::new(Some(owner_lock)));

    let adopted_media = match (media_fd, media_token) {
        (Some(fd), Some(tok)) => Some((std::net::TcpListener::from(fd), tok, media_grants)),
        _ => None,
    };
    snaildock_runtime::promote_standby_runtime_to_active(
        &committed_transferred_sessions,
        hook_fd.map(UnixListener::from),
        ctl_fd.map(UnixListener::from),
        adopted_media,
        consumed_hook_ids,
    )?;

    {
        let (rtx, rrx) = std::sync::mpsc::sync_channel(1);
        ui_tx.send_blocking(MainUiRelayCmd::RevealAndOpenStandbyGate {
            windows: final_windows.clone(),
            was_app_active: !silent,
            silent,
            enter_fullscreen: mode == HandoffRelayMode::Fullscreen,
            expected_window_uid,
            expected_session_id,
            queued_texts,
            reply: rtx,
        })?;
        let _ = rrx.recv_timeout(Duration::from_secs(2));
    }

    let t_operable_us = os_monotonic_us();
    let t_operable_ms = t_operable_us / 1_000;
    if freeze_start_mono_us > 0 {
        relay_timings.cutover_operable_ms =
            t_operable_us.saturating_sub(freeze_start_mono_us) / 1_000;
    }
    if relay_fault_point().as_deref() != Some("drop_cutover_presented") {
        let _ = send_two_phase_relay_msg(
            &relay_stream,
            &TwoPhaseRelayMsg::CutoverPresented {
                new_pid: std::process::id(),
                operable_mono_ms: t_operable_ms,
            },
            &[],
        );
        let _ = relay_stream.set_read_timeout(Some(Duration::from_millis(300)));
        let _ = recv_two_phase_relay_msg(&relay_stream);
    }

    let _ = wait_for_old_shell_exit(old_pid, Duration::from_millis(400));
    {
        let (ptx, prx) = std::sync::mpsc::sync_channel(1);
        let _ = ui_tx.send_blocking(MainUiRelayCmd::PromoteActivationPolicy {
            activate: !silent,
            reply: ptx,
        });
        let _ = prx.recv_timeout(Duration::from_secs(1));
    }

    let saved_settings: snaildock_domain::Settings = fs::read(data_dir.join("settings.json"))
        .ok()
        .and_then(|raw| serde_json::from_slice(&raw).ok())
        .unwrap_or_default();
    let policy = AppUpdatePolicy::from_settings(&saved_settings, false);
    let proxy = UpdateProxy::from_config_unchecked(&saved_settings.proxy);

    let mgr = UnifiedAppUpdateManager::new(
        Arc::clone(&engine),
        Arc::clone(&engine_owner_lock),
        policy,
        proxy,
        mux_sock,
        running_bundle.clone(),
        None,
    );
    mgr.attach_ui_sender(ui_tx.clone());
    ui_callbacks.attach_manager(Arc::clone(&mgr));

    let mgr_ctl = Arc::clone(&mgr);
    let ctl_server = Arc::new(PausableShellCtlServer::start(
        ctl_sock,
        shell_ctl_fd,
        false,
        Arc::new(move |req| mgr_ctl.handle_control_request(req)),
    )?);
    mgr.attach_shell_ctl(ctl_server);

    let app_ver = running_bundle
        .as_deref()
        .and_then(snaildock_sys::read_app_bundle_version)
        .unwrap_or_else(|| snaildock_domain::effective_release_version().to_string());
    let app_build = running_bundle
        .as_deref()
        .and_then(snaildock_sys::read_app_bundle_build)
        .unwrap_or_else(snaildock_domain::compiled_build_number);

    let t_receipt_0 = Instant::now();
    confirm_relay_boot_ready(
        &mgr,
        running_bundle.as_deref(),
        &app_ver,
        app_build,
        Some(&committed_tx_id),
        Some(&committed_nonce),
    );
    relay_timings.boot_receipt_ms = t_receipt_0.elapsed().as_millis() as u64;
    append_relay_timings_jsonl(&data_dir, &committed_tx_id, mode, &relay_timings);
    mgr.start_background_scheduler();
    Ok(())
}

// ─── BootReady Confirmation & Diagnostics Helpers ───────────────────────────

fn confirm_unified_boot_ready(
    mgr: &Arc<UnifiedAppUpdateManager>,
    running_bundle: Option<&Path>,
    app_ver: &str,
    app_build: u64,
) {
    let update_root = mgr.engine.store().root_dir();
    let relaunch_st = load_fresh_relaunch_state(update_root, 300);
    let tx_id = relaunch_st.as_ref().and_then(|s| s.tx_id.as_deref());
    let nonce = relaunch_st.as_ref().and_then(|s| s.boot_nonce.as_deref());
    confirm_relay_boot_ready(mgr, running_bundle, app_ver, app_build, tx_id, nonce);
    if let Some(ref st) = relaunch_st {
        confirm_relaunch_checkpoint_restored(update_root, st);
    }
}

fn confirm_relay_boot_ready(
    mgr: &Arc<UnifiedAppUpdateManager>,
    running_bundle: Option<&Path>,
    app_ver: &str,
    app_build: u64,
    relaunch_tx_id: Option<&str>,
    relaunch_nonce: Option<&str>,
) {
    let Some(cur_bundle) = running_bundle else {
        return;
    };
    let muxd_ok = MuxClient::connect(&mgr.mux_sock, app_ver)
        .and_then(|c| c.ping_detailed())
        .is_ok();
    let evidence = BootVerificationEvidence {
        running_bundle_path: cur_bundle.to_path_buf(),
        running_version: app_ver.to_string(),
        running_build: app_build,
        running_app_pid: std::process::id(),
        running_app_pid_start_identity: current_pid_start_identity(),
        relaunch_tx_id: relaunch_tx_id.map(str::to_string),
        relaunch_nonce: relaunch_nonce.map(str::to_string),
        app_first_frame_ok: true,
        app_main_thread_ok: true,
        window_and_drafts_restored: true,
        muxd_healthy: muxd_ok,
    };

    let _op = mgr.op_lock.lock();
    match verify_and_confirm_boot_ready(
        mgr.engine.store(),
        mgr.engine.trust(),
        mgr.engine.adapter().as_ref(),
        mgr.engine.journal(),
        &evidence,
        None,
    ) {
        Ok(outcome) => {
            let now = chrono::Utc::now().timestamp();
            let confirmed_rid = match outcome {
                BootReadyOutcome::Confirmed { ref receipt, .. } => receipt.release_id,
                BootReadyOutcome::AlreadyConfirmed { ref receipt } => receipt.release_id,
                BootReadyOutcome::NoPendingInstall => mgr
                    .engine
                    .journal()
                    .load_deployment()
                    .ok()
                    .and_then(|d| d.pending_app_release_id.or(d.desired_release_id)),
            };
            if let Some(rid) = confirmed_rid {
                let hex = rid.to_hex();
                let live_inv = mgr.collect_runtime_inventory();
                let exe_hash = if !live_inv.app.component_hash.is_empty() {
                    live_inv.app.component_hash.clone()
                } else {
                    std::env::current_exe()
                        .ok()
                        .and_then(|p| sha256_file_hex(&p).ok())
                        .unwrap_or_default()
                };
                let app_proto_json = serde_json::to_string(&live_inv.app.protocols)
                    .unwrap_or_else(|_| "{\"control\":[1,1],\"mux\":[1,1]}".into());
                let _ = mgr
                    .engine
                    .journal()
                    .upsert_component_instance(&ComponentInstanceRow {
                        role: ComponentId::App,
                        release_id: Some(rid),
                        bootstrap_id: None,
                        component_hash: exe_hash,
                        build_id: format!("app-{app_ver}-b{app_build}"),
                        pid: std::process::id(),
                        pid_start_identity: current_pid_start_identity(),
                        exec_generation: 0,
                        protocol_json: app_proto_json,
                        writer_epoch: 1,
                        health: "healthy".into(),
                        tx_id: relaunch_tx_id.map(str::to_string),
                        updated_at: now,
                    });
                let mux_live = live_inv.muxd.live_inventory();
                if let Some(m) = mux_live {
                    let mux_proto_json =
                        serde_json::to_string(&m.protocols).unwrap_or_else(|_| "{}".into());
                    let _ =
                        mgr.engine
                            .journal()
                            .upsert_component_instance(&ComponentInstanceRow {
                                role: ComponentId::Muxd,
                                release_id: m.release_id,
                                bootstrap_id: m.bootstrap_id.clone(),
                                component_hash: m.component_hash.clone(),
                                build_id: m.build_id.clone(),
                                pid: m.pid.unwrap_or(0),
                                pid_start_identity: m
                                    .pid_start_identity
                                    .clone()
                                    .unwrap_or_default(),
                                exec_generation: m.exec_generation,
                                protocol_json: mux_proto_json,
                                writer_epoch: m.writer_epoch,
                                health: m
                                    .health_detail
                                    .clone()
                                    .unwrap_or_else(|| "healthy".into()),
                                tx_id: relaunch_tx_id.map(str::to_string),
                                updated_at: now,
                            });
                }
                let mux_origin = mux_live
                    .and_then(|m| {
                        m.release_id
                            .map(|r| r.to_hex())
                            .or_else(|| m.bootstrap_id.clone())
                    })
                    .unwrap_or_else(|| hex.clone());
                let mut has_deferred = false;
                if let Ok(mut dep) = mgr.engine.journal().load_deployment() {
                    let set = RuntimeSetRecord {
                        set_id: format!("set-{hex}"),
                        app_release: Some(hex.clone()),
                        muxd_release: Some(mux_origin),
                        hook_release: Some(hex),
                        verified_healthy_at: Some(now),
                    };
                    dep.current_runtime_set = Some(set.clone());
                    dep.last_known_good_set = Some(set);
                    dep.pending_app_release_id = None;
                    dep.status_meta.bundle_sync_pending = false;
                    dep.status_meta.bundle_sync_error = None;
                    dep.status_meta.waiting_safe_reason = None;
                    dep.status_meta.app_code_matched_release_id = Some(rid);
                    has_deferred = !dep.status_meta.deferred_components.is_empty();
                    let _ = mgr.engine.journal().save_deployment(&dep);
                }
                let _ = mgr.engine.journal().mark_release_healthy(rid, now);
                if !has_deferred {
                    let _ = mgr
                        .engine
                        .journal()
                        .converge_open_attempts_for_applied_release(rid, relaunch_tx_id, None);
                }
            }
            if let Some(rtx) = relaunch_tx_id {
                if let Ok(Some(mut att)) = mgr.engine.journal().load_attempt(rtx) {
                    let has_def = mgr
                        .engine
                        .journal()
                        .load_deployment()
                        .ok()
                        .is_some_and(|d| !d.status_meta.deferred_components.is_empty());
                    att.phase = if has_def {
                        UpdatePhase::PartialCompatible
                    } else {
                        UpdatePhase::FullyApplied
                    };
                    att.status = AttemptStatus::Completed;
                    att.cleanup_pending = false;
                    att.updated_at = now;
                    let _ = mgr.engine.journal().save_attempt(&att);
                }
            }
            if let Some(st) = load_fresh_relaunch_state(mgr.engine.store().root_dir(), 300) {
                confirm_relaunch_checkpoint_restored(mgr.engine.store().root_dir(), &st);
            } else {
                let _ = fs::remove_file(
                    mgr.engine.store().root_dir().join("shell_relaunch_state.json"),
                );
            }
            let _ = mgr.project_read_only_snapshot(true);
        }
        Err(e) => {
            snaildock_update::record_relaunch_boot_verification_failure(
                mgr.engine.journal(),
                relaunch_tx_id,
                &e,
            );
            let _ = mgr.project_read_only_snapshot(true);
        }
    }
}

fn read_proc_exe_path(pid: u32) -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn proc_pidpath(
                pid: libc::c_int,
                buffer: *mut libc::c_void,
                buffersize: u32,
            ) -> libc::c_int;
        }
        let mut buf = [0u8; 4096];
        let len = unsafe { proc_pidpath(pid as i32, buf.as_mut_ptr().cast(), buf.len() as u32) };
        if len > 0 {
            if let Ok(s) = std::str::from_utf8(&buf[..len as usize]) {
                let p = PathBuf::from(s);
                if p.is_file() {
                    return Some(p);
                }
            }
        }
    }
    None
}

fn macos_version_string() -> String {
    std::process::Command::new("/usr/bin/sw_vers")
        .arg("-productVersion")
        .output()
        .ok()
        .and_then(|o| {
            o.status
                .success()
                .then(|| String::from_utf8_lossy(&o.stdout).trim().to_string())
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "14.0".into())
}
