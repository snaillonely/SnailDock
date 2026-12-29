//! Tier 1 Immortal Window & Worker Orchestrator (`ShellOrchestrator`).
//!
//! Owns native macOS windows/swapchains, sequenced input routing, bounded cutover barriers,
//! Shadow Worker pre-warming with explicit `ReadyToPresentToken` verification, probation probing,
//! and fast standby rollback. All update delivery, trust, journal, planning, and disk installation
//! live cleanly inside `UpgradeCoordinator` + `snaildock-update`.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use parking_lot::{Condvar, Mutex};
use snaildock_domain::{
    classify_input_event, ContiguousInputTracker, HandoffEnvelope, InputSideEffectClass,
    OpAckRecord, OpCommitStatus, ReadyToPresentToken, RemoteCursorStyle, RemoteDisplayInfo,
    RemoteInputEvent, RemoteMenu, RemoteWindowAction, RemoteWindowDescriptor, SequencedInputEvent,
    ShellControlRequest, ShellControlResponse, ShellRelaunchState, ShellToWorker,
    SurfaceBackingKind, UnknownSideEffectNotice, UpdateSnapshotDto, WindowRelaunchRecord,
    WorkerActivityReport, WorkerRole, WorkerToShell, HOST_SURFACE_PROTOCOL_VERSION,
    SHELL_ABI_VERSION, SHELL_CAP_ACTIVITY_REPORT_V1, SHELL_CAP_INPUT_WATERMARK_V2,
    SHELL_CAP_MENUS_V1, SHELL_CAP_SHADOW_FRAME_GATE_V2, SHELL_CAP_UPDATE_SNAPSHOT_V2,
    SHELL_DEFAULT_CAPS,
};
use snaildock_runtime::CoredClient;
use snaildock_sys::{
    read_surface_frame, send_fds_with_payload, verify_unix_peer_same_uid, write_surface_frame,
    SharedPixelSurface,
};
use snaildock_terminal::MuxClient;
use snaildock_update::ActivityInventory;

use crate::coordinator::UpgradeCoordinator;
use crate::surface_pool::{WindowSwapchain, WorkerSurfacePool};

const MAX_HSP_FRAME_BYTES: usize = 32 * 1024 * 1024;
const MAX_BARRIER_BUFFER_EVENTS: usize = 4096;
const MAX_BARRIER_BUFFER_BYTES: usize = 4 * 1024 * 1024;
const MAX_PROBATION_REPLAY_EVENTS: usize = 4096;
const MAX_PROBATION_REPLAY_BYTES: usize = 4 * 1024 * 1024;

/// Presentation & OS-chrome callback interface implemented by Tier 1's macOS AppKit host
/// (and by deterministic in-memory presenters in headless SLO/chaos tests).
pub trait ShellPresenter: Send + Sync + 'static {
    fn displays(&self) -> Vec<RemoteDisplayInfo>;
    fn windows(&self) -> Vec<RemoteWindowDescriptor>;
    #[allow(clippy::too_many_arguments)]
    fn present_surface(
        &self,
        window_id: u64,
        worker_id: u64,
        surface: Arc<SharedPixelSurface>,
        logical_width: f32,
        logical_height: f32,
        scale_factor: f32,
        frame_seq: u64,
        resize_token: u64,
    );
    #[allow(clippy::too_many_arguments)]
    fn update_ime_anchor(
        &self,
        window_id: u64,
        focused: bool,
        caret_x: f32,
        caret_y: f32,
        caret_w: f32,
        caret_h: f32,
        has_marked_text: bool,
    );
    fn set_cursor(&self, style: RemoteCursorStyle);
    fn set_window_title(&self, window_id: u64, title: &str);
    fn open_window(
        &self,
        kind: &str,
        title: &str,
        width: f32,
        height: f32,
        fullscreen: bool,
        borderless_fullscreen: bool,
    ) -> Result<RemoteWindowDescriptor>;
    fn close_window(&self, window_id: u64);
    fn window_action(&self, window_id: u64, action: RemoteWindowAction);
    #[allow(clippy::too_many_arguments)]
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
    );
    fn clipboard_write(&self, text: &str);
    fn haptic_feedback(&self);
    fn open_external_url(&self, url: &str);
    fn reveal_in_finder(&self, path: &str);
    fn set_menus(&self, _menus: &[RemoteMenu]) {}
    #[allow(clippy::too_many_arguments)]
    fn prompt_for_paths(
        &self,
        _files: bool,
        _directories: bool,
        _multiple: bool,
        _prompt: Option<&str>,
        on_done: Box<dyn FnOnce(Option<Vec<String>>) + Send + 'static>,
    ) {
        on_done(None);
    }
    fn prompt_for_new_path(
        &self,
        _directory: &str,
        _suggested_name: Option<&str>,
        on_done: Box<dyn FnOnce(Option<String>) + Send + 'static>,
    ) {
        on_done(None);
    }
    fn request_quit(&self);
    /// Immediately hide all hosted native windows (`orderOut` + `CATransaction flush`) during a
    /// dual-window overlap relay once the replacement Shell has painted its replacement frame.
    fn hide_all_windows_immediately(&self) {}
    /// Fast exit invoked after a successful dual-window overlap relay (windows already hidden and
    /// workers already stopped).
    fn request_fast_relay_exit(&self) {
        self.request_quit();
    }
    fn any_window_native_fullscreen(&self) -> bool {
        self.windows()
            .iter()
            .any(|w| w.is_fullscreen && !w.is_borderless_fullscreen)
    }
    fn is_app_active(&self) -> bool {
        self.windows().iter().any(|w| w.is_active)
    }
    fn capture_primary_window_relaunch_state(&self) -> Option<ShellRelaunchState> {
        let all = self.capture_all_windows_relaunch_state();
        let primary = all.iter().find(|w| w.is_active).or_else(|| all.first())?;
        Some(ShellRelaunchState {
            frame: Some(primary.frame),
            display_uuid: primary.display_uuid.clone(),
            was_fullscreen: primary.was_fullscreen,
            was_borderless_fullscreen: primary.was_borderless_fullscreen,
            was_minimized: primary.was_minimized,
            focused_window_id: all.iter().find(|w| w.is_active).map(|w| w.window_id),
            windows: all,
            ..Default::default()
        })
    }
    fn capture_all_windows_relaunch_state(&self) -> Vec<WindowRelaunchRecord> {
        let displays = self.displays();
        self.windows()
            .into_iter()
            .map(|w| {
                let display_uuid = displays
                    .iter()
                    .find(|d| d.display_id == w.display_id)
                    .map(|d| d.uuid.clone());
                WindowRelaunchRecord {
                    window_id: w.window_id,
                    kind: w.kind,
                    title: w.title,
                    frame: [
                        w.x as f64,
                        w.y as f64,
                        w.logical_width as f64,
                        w.logical_height as f64,
                    ],
                    display_id: w.display_id,
                    display_uuid,
                    was_fullscreen: w.is_fullscreen,
                    was_borderless_fullscreen: w.is_borderless_fullscreen,
                    was_minimized: w.is_minimized,
                    is_active: w.is_active,
                    is_dark_mode: w.is_dark_mode,
                }
            })
            .collect()
    }
}

#[derive(Debug, Clone)]
pub struct OrchestratorConfig {
    pub data_dir: PathBuf,
    pub shell_version: String,
    pub shell_build: u64,
    pub cored_socket: Option<PathBuf>,
    pub muxd_socket: Option<PathBuf>,
    pub prefer_iosurface: bool,
    pub shadow_warmup_timeout: Duration,
    pub post_promote_ready_timeout: Duration,
    pub probation_duration: Duration,
    pub heartbeat_stall_timeout: Duration,
    pub quiescence_idle_window: Duration,
    pub quiescence_max_wait: Duration,
    pub target_app_bundle_override: Option<PathBuf>,
    pub bundled_worker_fallback: Option<PathBuf>,
    pub shell_control_socket: Option<PathBuf>,
    pub silent_relaunch: bool,
    pub max_barrier_events: usize,
    pub max_barrier_bytes: usize,
    pub max_probation_events: usize,
    pub max_probation_bytes: usize,
    /// Optional immutable startup Shell binary SHA-256 override for isolated tests simulating a
    /// running `.app` Shell process across on-disk bundle replacement (R07).
    pub startup_shell_hash_override: Option<String>,
    /// When true (`RecoveryRequired` startup lock-out, P1-05), initial Worker startup runs in
    /// read-only diagnostic mode and MUST NOT claim or mutate `cored` writer authority.
    pub recovery_blocked: bool,
}

impl Default for OrchestratorConfig {
    fn default() -> Self {
        Self {
            data_dir: snaildock_sys::app_data_dir(),
            shell_version: env!("CARGO_PKG_VERSION").to_string(),
            shell_build: snaildock_domain::compiled_build_number(),
            cored_socket: None,
            muxd_socket: None,
            prefer_iosurface: cfg!(target_os = "macos"),
            shadow_warmup_timeout: Duration::from_secs(30),
            post_promote_ready_timeout: Duration::from_millis(1500),
            probation_duration: Duration::from_secs(5),
            heartbeat_stall_timeout: Duration::from_millis(1200),
            quiescence_idle_window: Duration::from_millis(120),
            quiescence_max_wait: Duration::from_secs(5),
            target_app_bundle_override: None,
            bundled_worker_fallback: None,
            shell_control_socket: None,
            silent_relaunch: false,
            max_barrier_events: MAX_BARRIER_BUFFER_EVENTS,
            max_barrier_bytes: MAX_BARRIER_BUFFER_BYTES,
            max_probation_events: MAX_PROBATION_REPLAY_EVENTS,
            max_probation_bytes: MAX_PROBATION_REPLAY_BYTES,
            startup_shell_hash_override: None,
            recovery_blocked: false,
        }
    }
}

/// Immutable identity of the running Tier 1 Shell process captured ONCE at process startup (R07).
/// Replacing the `.app` bundle on disk while Shell is alive MUST NEVER alter this measured identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartupShellIdentity {
    pub exe_path: Option<PathBuf>,
    pub component_hash: String,
    pub shell_code_fingerprint: Option<String>,
    pub pid: u32,
    pub pid_start_identity: String,
    pub version: String,
    pub build: u64,
    pub build_id: String,
}

/// Measured timing breakdown of a single hot-swap cutover (R05, P1-07, Doc 07 §9.2 / §13.2).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CutoverTimingRecord {
    pub short_barrier_ms: u64,
    pub flip_ms: u64,
    pub probation_ms: u64,
    pub short_barrier_us: u64,
    pub flip_us: u64,
    pub probation_us: u64,
}

/// Measured microsecond & millisecond breakdown of a candidate failure rollback to Standby
/// (`07` §9.2 / §13.2, `09` `P1-07`: visual swapchain restore vs `cored` writer authority recovery).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RollbackTimingRecord {
    /// Elapsed time from rollback start until Standby's intact swapchain surfaces are re-presented
    /// across all host windows and active input route returns to Standby.
    pub standby_visual_restore_us: u64,
    /// Elapsed time for `claim_cored_generation` CAS to revoke candidate writer epoch and
    /// restore `cored` writer authority to Standby on a fresh generation (`prev_gen + 1`).
    pub cored_authority_recovery_us: u64,
    /// Elapsed time from rollback start until Standby acknowledges `RestoreFromStandby` +
    /// main-thread `ProbeMainThread` Pong (`0` if Standby restore failed).
    pub standby_full_ack_us: u64,
    pub total_rollback_us: u64,
    pub total_rollback_ms: u64,
}

enum ShadowReadyWaitError {
    BusySafePoint(String),
    FrameNotReady(String),
}

/// Measured identity of a probation-verified candidate UI Worker passed to `UpgradeCoordinator`
/// so the durable SQLite runtime commit executes BEFORE the old Standby Worker exits (R02).
#[derive(Debug, Clone)]
pub struct PendingWorkerCommitInfo {
    pub new_worker_id: u64,
    pub new_worker_pid: u32,
    pub new_worker_pid_start_identity: Option<String>,
    pub new_worker_bin: PathBuf,
    pub new_worker_version: String,
    pub new_worker_hash: String,
    pub new_generation_id: u64,
    pub old_worker_id: u64,
    pub old_worker_pid: Option<u32>,
    pub cutover_ms: u64,
    pub short_barrier_ms: u64,
    pub flip_ms: u64,
    pub probation_ms: u64,
    pub replayed_inputs: usize,
}

/// Outcome of a single Tier 2 UI Worker swap executed by `ShellOrchestrator` on behalf of
/// `UpgradeCoordinator`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerSwapOutcome {
    Committed {
        new_worker_id: u64,
        new_worker_pid: u32,
        new_generation_id: u64,
        cutover_ms: u64,
        short_barrier_ms: u64,
        flip_ms: u64,
        probation_ms: u64,
        replayed_inputs: usize,
        standby_cleanup_pending: bool,
    },
    /// Cutover aborted cleanly BEFORE/DURING barrier or post-promote frame wait (NOT a crash!).
    DeferredRetryable {
        reason: String,
        code: snaildock_update::UpdateErrorCode,
        restored_worker_id: u64,
        rollback_ms: u64,
    },
    /// Candidate crashed or stalled main thread during probation; rolled back to Standby.
    RolledBackCrash {
        reason: String,
        restored_worker_id: u64,
        rollback_ms: u64,
        withheld_side_effect_inputs: usize,
        unknown_side_effects: Vec<UnknownSideEffectNotice>,
        recovery_required: bool,
    },
    /// Durable SQLite commit failed BEFORE Standby exited; rolled back to Standby under a fresh epoch.
    CommitFailedRolledBack {
        reason: String,
        error_code: snaildock_update::UpdateErrorCode,
        restored_worker_id: u64,
        rollback_ms: u64,
        withheld_side_effect_inputs: usize,
        unknown_side_effects: Vec<UnknownSideEffectNotice>,
        recovery_required: bool,
    },
}

struct ExportedHandoff {
    tx_id: String,
    handoff_revision: u64,
    last_input_seq: u64,
    applied_seq_by_window: BTreeMap<u64, u64>,
    last_received_input_seq: u64,
    coherent: bool,
    incoherence_reason: Option<String>,
    envelope: HandoffEnvelope,
}

pub(crate) struct WorkerProcess {
    pub(crate) worker_id: u64,
    pub(crate) version: String,
    pub(crate) component_hash: String,
    pub(crate) supports_menus: bool,
    pub(crate) supports_input_watermark_v2: bool,
    pub(crate) supports_shadow_frame_gate_v2: bool,
    pub(crate) supports_activity_report_v1: bool,
    pub(crate) supports_update_snapshot_v2: bool,
    child: Mutex<Child>,
    tx: Mutex<UnixStream>,
    #[cfg(target_os = "macos")]
    mach_child_send_port: Option<u32>,
    backing_kind: SurfaceBackingKind,
    first_frame_windows: Mutex<HashSet<u64>>,
    latest_frame_by_window: Mutex<HashMap<u64, (u8, u64, f32, f32, u64)>>,
    ready_tokens: Mutex<HashMap<(String, u64, u64), ReadyToPresentToken>>,
    authority_acks: Mutex<HashMap<(String, u64), (bool, Option<String>)>>,
    latest_activity: Mutex<Option<(WorkerActivityReport, Instant)>>,
    activity_replies: Mutex<HashMap<u64, WorkerActivityReport>>,
    last_heartbeat_at: Mutex<Instant>,
    last_main_pong_at: Mutex<Instant>,
    last_main_pong_id: AtomicU64,
    last_applied_input_seq: AtomicU64,
    last_input_progress_at: Mutex<Instant>,
    input_tracker: Mutex<ContiguousInputTracker>,
    op_outcomes: Mutex<HashMap<String, OpAckRecord>>,
    frame_count: AtomicU64,
    generation_id: AtomicU64,
    exited: AtomicBool,
    handoff_export: Mutex<Option<ExportedHandoff>>,
    cv: Condvar,
    cv_lock: Mutex<()>,
}

impl WorkerProcess {
    fn send(&self, msg: &ShellToWorker) -> Result<()> {
        let mut s = self.tx.lock();
        write_surface_frame(&mut *s, msg).context("write ShellToWorker frame")
    }

    fn send_update_snapshot(&self, snapshot: UpdateSnapshotDto) -> Result<()> {
        let outgoing = if self.supports_update_snapshot_v2 {
            snapshot
        } else {
            snapshot.downgrade_for_legacy_receiver()
        };
        self.send(&ShellToWorker::UpdateSnapshot(outgoing))
    }

    pub(crate) fn pid(&self) -> u32 {
        self.child.lock().id()
    }

    fn reap_nonblocking(&self) -> bool {
        let mut child = self.child.lock();
        match child.try_wait() {
            Ok(Some(_)) => {
                self.exited.store(true, Ordering::Release);
                true
            }
            Ok(None) => false,
            Err(_) => {
                self.exited.store(true, Ordering::Release);
                true
            }
        }
    }

    pub(crate) fn is_alive(&self) -> bool {
        if self.exited.load(Ordering::Acquire) {
            let _ = self.reap_nonblocking();
            return false;
        }
        !self.reap_nonblocking()
    }

    fn kill_and_reap(&self) {
        self.exited.store(true, Ordering::Release);
        let mut child = self.child.lock();
        let _ = child.kill();
        let _ = child.wait();
    }
}

impl Drop for WorkerProcess {
    fn drop(&mut self) {
        #[cfg(target_os = "macos")]
        if let Some(p) = self.mach_child_send_port.take() {
            snaildock_sys::MachRendezvousServer::release_send_port(p);
        }
    }
}

#[derive(Default)]
struct InteractionState {
    mouse_button_down: bool,
    ime_has_marked_text: bool,
    active_file_dialogs: usize,
    last_input_at: Option<Instant>,
    dispatched_seq_by_window: BTreeMap<u64, u64>,
    input_barrier_active: bool,
    barrier_buffer: VecDeque<SequencedInputEvent>,
    barrier_bytes: usize,
    barrier_overflowed: bool,
    probation_replay_buffer: VecDeque<SequencedInputEvent>,
    probation_replay_bytes: usize,
    probation_overflowed: bool,
    probation_overflow_count: usize,
    recording_probation_inputs: bool,
}

#[derive(Default)]
struct CrashRecoveryState {
    in_progress: bool,
    recent_crashes: VecDeque<(Instant, String)>,
}

struct OrchestratorInner {
    cfg: OrchestratorConfig,
    startup_shell_identity: StartupShellIdentity,
    resolved_app_bundle: Option<PathBuf>,
    presenter: Arc<dyn ShellPresenter>,
    coordinator: Mutex<Option<UpgradeCoordinator>>,
    pool: Mutex<WorkerSurfacePool>,
    active_worker: Mutex<Option<Arc<WorkerProcess>>>,
    standby_worker: Mutex<Option<Arc<WorkerProcess>>>,
    active_worker_spec: Mutex<Option<(PathBuf, String)>>,
    crash_recovery: Mutex<CrashRecoveryState>,
    workers_by_id: Mutex<HashMap<u64, Arc<WorkerProcess>>>,
    interaction: Mutex<InteractionState>,
    input_dispatch_lock: Mutex<()>,
    latest_resize_token_by_window: Mutex<HashMap<u64, u64>>,
    last_cutover_timings: Mutex<Option<CutoverTimingRecord>>,
    last_rollback_timings: Mutex<Option<RollbackTimingRecord>>,
    pending_input_dispatched_at: Mutex<BTreeMap<u64, Instant>>,
    recent_input_latencies_us: Mutex<VecDeque<u64>>,
    next_worker_id: AtomicU64,
    next_input_seq: AtomicU64,
    next_resize_token: AtomicU64,
    next_probe_id: AtomicU64,
    next_activity_req_id: AtomicU64,
    topology_epoch: AtomicU64,
    handoff_revision: AtomicU64,
    hot_swap_lock: Mutex<()>,
    control_socket_bound: AtomicBool,
    pending_silent_launch_for_initial_worker: AtomicBool,
    shutdown: AtomicBool,
    fail_next_standby_cleanup: AtomicBool,
    fail_next_restore_ack: AtomicBool,
    fail_next_cas_conflict: AtomicBool,
    fail_next_authority_ack: AtomicBool,
}

#[derive(Clone)]
pub struct ShellOrchestrator {
    inner: Arc<OrchestratorInner>,
}

impl ShellOrchestrator {
    pub fn new(cfg: OrchestratorConfig, presenter: Arc<dyn ShellPresenter>) -> Self {
        let silent_relaunch = cfg.silent_relaunch;
        let resolved_app_bundle = cfg
            .target_app_bundle_override
            .clone()
            .or_else(snaildock_platform::current_app_bundle_path);
        let exe_path = std::env::current_exe().ok();
        let component_hash = cfg
            .startup_shell_hash_override
            .clone()
            .filter(|h| !h.is_empty())
            .or_else(|| {
                exe_path
                    .as_deref()
                    .and_then(|p| snaildock_sys::sha256_file_hex(p).ok())
            })
            .unwrap_or_default();
        let shell_code_fingerprint = if cfg
            .startup_shell_hash_override
            .as_deref()
            .is_some_and(|h| !h.is_empty())
        {
            None
        } else {
            exe_path
                .as_deref()
                .and_then(snaildock_update::extract_shell_code_fingerprint)
        };
        let startup_shell_identity = StartupShellIdentity {
            exe_path,
            component_hash,
            shell_code_fingerprint,
            pid: std::process::id(),
            pid_start_identity: snaildock_update::current_pid_start_identity(),
            version: cfg.shell_version.clone(),
            build: cfg.shell_build,
            build_id: format!("shell-{}-b{}", cfg.shell_version, cfg.shell_build),
        };
        Self {
            inner: Arc::new(OrchestratorInner {
                cfg,
                startup_shell_identity,
                resolved_app_bundle,
                presenter,
                coordinator: Mutex::new(None),
                pool: Mutex::new(WorkerSurfacePool::default()),
                active_worker: Mutex::new(None),
                standby_worker: Mutex::new(None),
                active_worker_spec: Mutex::new(None),
                crash_recovery: Mutex::new(CrashRecoveryState::default()),
                workers_by_id: Mutex::new(HashMap::new()),
                interaction: Mutex::new(InteractionState::default()),
                input_dispatch_lock: Mutex::new(()),
                latest_resize_token_by_window: Mutex::new(HashMap::new()),
                last_cutover_timings: Mutex::new(None),
                last_rollback_timings: Mutex::new(None),
                pending_input_dispatched_at: Mutex::new(BTreeMap::new()),
                recent_input_latencies_us: Mutex::new(VecDeque::new()),
                next_worker_id: AtomicU64::new(1),
                next_input_seq: AtomicU64::new(1),
                next_resize_token: AtomicU64::new(1),
                next_probe_id: AtomicU64::new(1),
                next_activity_req_id: AtomicU64::new(1),
                topology_epoch: AtomicU64::new(1),
                handoff_revision: AtomicU64::new(1),
                hot_swap_lock: Mutex::new(()),
                control_socket_bound: AtomicBool::new(false),
                pending_silent_launch_for_initial_worker: AtomicBool::new(silent_relaunch),
                shutdown: AtomicBool::new(false),
                fail_next_standby_cleanup: AtomicBool::new(false),
                fail_next_restore_ack: AtomicBool::new(false),
                fail_next_cas_conflict: AtomicBool::new(false),
                fail_next_authority_ack: AtomicBool::new(false),
            }),
        }
    }

    pub fn attach_coordinator(&self, coord: UpgradeCoordinator) {
        *self.inner.coordinator.lock() = Some(coord);
    }

    pub fn coordinator(&self) -> Option<UpgradeCoordinator> {
        self.inner.coordinator.lock().clone()
    }

    pub fn config(&self) -> &OrchestratorConfig {
        &self.inner.cfg
    }

    pub fn startup_shell_identity(&self) -> &StartupShellIdentity {
        &self.inner.startup_shell_identity
    }

    pub fn resolved_app_bundle(&self) -> Option<PathBuf> {
        self.inner.resolved_app_bundle.clone()
    }

    pub fn presenter(&self) -> &Arc<dyn ShellPresenter> {
        &self.inner.presenter
    }

    pub fn active_worker_id(&self) -> Option<u64> {
        self.inner.active_worker.lock().as_ref().map(|w| w.worker_id)
    }

    pub fn active_worker_pid(&self) -> Option<u32> {
        self.inner.active_worker.lock().as_ref().map(|w| w.pid())
    }

    pub fn active_worker_version(&self) -> Option<String> {
        self.inner
            .active_worker
            .lock()
            .as_ref()
            .map(|w| w.version.clone())
    }

    pub fn active_worker_hash(&self) -> Option<String> {
        self.inner
            .active_worker
            .lock()
            .as_ref()
            .map(|w| w.component_hash.clone())
    }

    pub fn active_worker_generation(&self) -> u64 {
        self.inner
            .active_worker
            .lock()
            .as_ref()
            .map_or(0, |w| w.generation_id.load(Ordering::Acquire))
    }

    pub fn active_worker_spec(&self) -> Option<(PathBuf, String)> {
        self.inner.active_worker_spec.lock().clone()
    }

    pub fn active_worker_contiguous_applied_seq(&self) -> u64 {
        self.inner
            .active_worker
            .lock()
            .as_ref()
            .map_or(0, |w| w.input_tracker.lock().global_contiguous_applied())
    }

    pub fn active_worker_window_applied_seq(&self, window_id: u64) -> u64 {
        self.inner
            .active_worker
            .lock()
            .as_ref()
            .map_or(0, |w| w.input_tracker.lock().window_contiguous_applied(window_id))
    }

    pub fn active_worker_op_outcomes(&self) -> Vec<OpAckRecord> {
        self.inner
            .active_worker
            .lock()
            .as_ref()
            .map(|w| w.op_outcomes.lock().values().cloned().collect())
            .unwrap_or_default()
    }

    /// Actively verify that the active UI Worker has rendered at least one frame and that its
    /// GPUI main thread answers `ProbeMainThread` within `timeout` (R03 BootReady health check).
    pub fn probe_active_worker_health(&self, timeout: Duration) -> (bool, bool) {
        let Some(active) = self.inner.active_worker.lock().clone() else {
            return (false, false);
        };
        if !active.is_alive() {
            return (false, false);
        }
        let first_frame_ok = !active.first_frame_windows.lock().is_empty();
        let probe_id = self.inner.next_probe_id.fetch_add(1, Ordering::AcqRel);
        if active.send(&ShellToWorker::ProbeMainThread { probe_id }).is_err() {
            return (first_frame_ok, false);
        }
        let dl = Instant::now() + timeout;
        while Instant::now() < dl {
            if !active.is_alive() {
                return (first_frame_ok, false);
            }
            if active.last_main_pong_id.load(Ordering::Acquire) >= probe_id {
                return (first_frame_ok, true);
            }
            thread::sleep(Duration::from_millis(15));
        }
        (first_frame_ok, false)
    }

    pub fn standby_worker_pid(&self) -> Option<u32> {
        self.inner.standby_worker.lock().as_ref().map(|w| w.pid())
    }

    pub fn standby_worker_alive(&self) -> bool {
        self.inner
            .standby_worker
            .lock()
            .as_ref()
            .is_some_and(|w| w.is_alive())
    }

    /// Retry shutting down any lingering standby worker left by a post-commit cleanup failure.
    /// Never rolls back an already committed active worker (R02).
    pub fn retry_standby_cleanup(&self) -> bool {
        let old_opt = self.inner.standby_worker.lock().take();
        if let Some(old) = old_opt {
            let _ = old.send(&ShellToWorker::Shutdown);
            let dl = Instant::now() + Duration::from_millis(500);
            while !old.reap_nonblocking() && Instant::now() < dl {
                thread::sleep(Duration::from_millis(15));
            }
            if !old.reap_nonblocking() {
                old.kill_and_reap();
            }
            self.cleanup_worker(old.worker_id);
            return true;
        }
        false
    }

    #[doc(hidden)]
    pub fn set_standby_cleanup_fault_for_tests(&self, fail_once: bool) {
        self.inner
            .fail_next_standby_cleanup
            .store(fail_once, Ordering::SeqCst);
    }

    #[doc(hidden)]
    pub fn set_restore_ack_fault_for_tests(&self, fail_once: bool) {
        self.inner
            .fail_next_restore_ack
            .store(fail_once, Ordering::SeqCst);
    }

    #[doc(hidden)]
    pub fn set_cas_conflict_fault_for_tests(&self, fail_once: bool) {
        self.inner
            .fail_next_cas_conflict
            .store(fail_once, Ordering::SeqCst);
    }

    #[doc(hidden)]
    pub fn set_authority_ack_fault_for_tests(&self, fail_once: bool) {
        self.inner
            .fail_next_authority_ack
            .store(fail_once, Ordering::SeqCst);
    }

    pub fn last_cutover_timings(&self) -> Option<CutoverTimingRecord> {
        *self.inner.last_cutover_timings.lock()
    }

    pub fn last_rollback_timings(&self) -> Option<RollbackTimingRecord> {
        *self.inner.last_rollback_timings.lock()
    }

    /// Drain measured end-to-end microsecond latencies (`dispatch_input` -> Worker `InputApplied`)
    /// accumulated since the previous drain (`P1-07`, `07` §13.2).
    pub fn drain_measured_input_latencies_us(&self) -> Vec<u64> {
        self.inner
            .recent_input_latencies_us
            .lock()
            .drain(..)
            .collect()
    }

    /// Dispatch a single sequenced input event and wait for the active Worker's contiguous
    /// per-window `InputApplied` watermark to cover it, returning the measured round-trip in `us`.
    pub fn dispatch_input_and_await_ack_us(
        &self,
        window_id: u64,
        event: RemoteInputEvent,
        timeout: Duration,
    ) -> Result<u64> {
        let t0 = Instant::now();
        let seq = self.dispatch_input(window_id, event);
        let dl = Instant::now() + timeout;
        while Instant::now() < dl {
            if self.active_worker_window_applied_seq(window_id) >= seq
                || self.active_worker_contiguous_applied_seq() >= seq
            {
                return Ok(t0.elapsed().as_micros() as u64);
            }
            thread::sleep(Duration::from_micros(250));
        }
        bail!("timed out awaiting InputApplied for window {window_id} input_seq={seq}")
    }

    pub fn bump_topology_epoch_for_window_change(&self) -> u64 {
        self.inner.topology_epoch.fetch_add(1, Ordering::AcqRel) + 1
    }

    pub fn active_surface_count(&self) -> usize {
        self.inner.pool.lock().active_surface_count()
    }

    pub fn shell_control_socket(&self) -> Option<&Path> {
        self.inner.cfg.shell_control_socket.as_deref()
    }

    pub fn capture_activity_inventory(&self, live_pty_count: usize) -> ActivityInventory {
        self.capture_activity_inventory_with_freshness(live_pty_count, false)
    }

    pub fn capture_activity_inventory_fresh(&self, live_pty_count: usize) -> ActivityInventory {
        self.capture_activity_inventory_with_freshness(live_pty_count, true)
    }

    fn capture_activity_inventory_with_freshness(
        &self,
        live_pty_count: usize,
        force_query: bool,
    ) -> ActivityInventory {
        let active_opt = self.inner.active_worker.lock().clone();
        let (worker_report, worker_unknown) = if let Some(ref active) = active_opt {
            if active.supports_activity_report_v1 {
                let cached = active.latest_activity.lock().clone();
                let fresh_cached = (!force_query)
                    .then_some(cached.as_ref())
                    .flatten()
                    .filter(|(_, at)| at.elapsed() <= Duration::from_millis(250))
                    .map(|(rep, _)| rep.clone());
                if let Some(rep) = fresh_cached {
                    (Some(rep), false)
                } else if let Some(rep) =
                    self.query_worker_activity_state(active, Duration::from_millis(350))
                {
                    (Some(rep), false)
                } else if let Some((rep, at)) = cached {
                    if at.elapsed() <= Duration::from_secs(2) {
                        (Some(rep), false)
                    } else {
                        (None, true)
                    }
                } else {
                    (None, true)
                }
            } else {
                (None, false)
            }
        } else {
            (None, false)
        };

        let inter = self.inner.interaction.lock();
        let w_modal = worker_report.as_ref().is_some_and(|r| r.active_modal);
        let w_dirty = worker_report.as_ref().is_some_and(|r| r.dirty_unsaved_draft);
        let w_saving = worker_report
            .as_ref()
            .is_some_and(|r| r.in_flight_document_save);
        let w_ime = worker_report.as_ref().is_some_and(|r| r.ime_marked_text);
        ActivityInventory {
            native_fullscreen: self.inner.presenter.any_window_native_fullscreen(),
            fullscreen_transition: snaildock_platform::macos_is_fullscreen_transition_in_progress(),
            ime_marked_text: inter.ime_has_marked_text || w_ime,
            mouse_drag_active: inter.mouse_button_down,
            active_modal: w_modal || inter.active_file_dialogs > 0,
            dirty_unsaved_draft: w_dirty,
            in_flight_document_save: w_saving,
            activity_state_unknown: worker_unknown,
            live_pty_count,
            app_active: self.inner.presenter.is_app_active(),
        }
    }

    fn query_worker_activity_state(
        &self,
        worker: &Arc<WorkerProcess>,
        timeout: Duration,
    ) -> Option<WorkerActivityReport> {
        let req_id = self
            .inner
            .next_activity_req_id
            .fetch_add(1, Ordering::AcqRel);
        if worker
            .send(&ShellToWorker::QueryActivityState { request_id: req_id })
            .is_err()
        {
            return None;
        }
        let dl = Instant::now() + timeout;
        let mut g = worker.cv_lock.lock();
        while Instant::now() < dl {
            let reply = worker.activity_replies.lock().remove(&req_id);
            if let Some(rep) = reply {
                return Some(rep);
            }
            if !worker.is_alive() {
                return None;
            }
            let rem = dl.saturating_duration_since(Instant::now());
            worker.cv.wait_for(&mut g, rem.min(Duration::from_millis(15)));
        }
        worker.activity_replies.lock().remove(&req_id)
    }

    /// Export a coherent final `HandoffEnvelope` from the currently active Worker before a
    /// controlled Tier 1 Shell restart (R06). Fails if the active Worker cannot export coherently
    /// (e.g. an atomic document save just started or main queue stalled).
    pub fn export_relaunch_handoff_envelope(
        &self,
        tx_id: &str,
        timeout: Duration,
    ) -> Result<Option<HandoffEnvelope>> {
        let active_opt = self.inner.active_worker.lock().clone();
        let Some(active) = active_opt else {
            return Ok(None);
        };
        let rev = self.inner.handoff_revision.fetch_add(1, Ordering::AcqRel);
        let (last_input_seq, exp_by_win) = {
            let inter = self.inner.interaction.lock();
            (
                self.inner
                    .next_input_seq
                    .load(Ordering::Acquire)
                    .saturating_sub(1),
                inter.dispatched_seq_by_window.clone(),
            )
        };
        let exported = self
            .request_handoff_export(&active, tx_id, rev, last_input_seq, exp_by_win, timeout)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "active UI worker timed out exporting coherent restart checkpoint HandoffEnvelope"
                )
            })?;
        if !exported.coherent {
            bail!(
                "active UI worker refused restart checkpoint export (non-coherent: {})",
                exported
                    .incoherence_reason
                    .as_deref()
                    .unwrap_or("in-flight save or unapplied inputs")
            );
        }
        Ok(Some(exported.envelope))
    }

    /// Deliver a persisted `0600` restart checkpoint `HandoffEnvelope` to the newly launched
    /// initial Worker after Shell restart and wait for confirmed per-window consumption (R06, P0-03).
    pub fn deliver_initial_relaunch_handoff(
        &self,
        tx_id: &str,
        env: HandoffEnvelope,
        timeout: Duration,
    ) -> Result<()> {
        let active_opt = self.inner.active_worker.lock().clone();
        let Some(active) = active_opt else {
            bail!("no active worker available to receive restart checkpoint handoff");
        };
        let all_windows = self.inner.presenter.windows();
        ensure!(
            !all_windows.is_empty(),
            "no host windows available to consume restart checkpoint handoff"
        );
        let rev = self.inner.handoff_revision.fetch_add(1, Ordering::AcqRel);
        let topo = self.inner.topology_epoch.load(Ordering::Acquire);
        let visible: Vec<u64> = all_windows
            .into_iter()
            .filter(|w| !w.is_minimized)
            .map(|w| w.window_id)
            .collect();
        ensure!(
            !visible.is_empty(),
            "no visible host windows available to confirm restart checkpoint handoff consumption"
        );
        let before_frames: HashMap<u64, u64> = active
            .latest_frame_by_window
            .lock()
            .iter()
            .map(|(&wid, &(_, seq, _, _, _))| (wid, seq))
            .collect();
        active
            .send(&ShellToWorker::PrepareShadowHandoff {
                tx_id: tx_id.to_string(),
                handoff_revision: rev,
                topology_epoch: topo,
                handoff: env,
            })
            .context("send restart checkpoint HandoffEnvelope to initial worker")?;
        let tokens = self
            .wait_for_shadow_ready_tokens(
                &active,
                tx_id,
                rev,
                topo,
                &visible,
                &before_frames,
                timeout,
            )
            .map_err(|e| match e {
                ShadowReadyWaitError::BusySafePoint(m)
                | ShadowReadyWaitError::FrameNotReady(m) => {
                    anyhow::anyhow!(
                        "initial worker failed to confirm restart handoff frame: {m}"
                    )
                }
            })?;
        for &wid in &visible {
            let Some(tok) = tokens.get(&wid) else {
                bail!(
                    "window {wid} did not confirm restart checkpoint ReadyToPresentToken"
                );
            };
            ensure!(
                tok.handoff_consumed,
                "window {wid} reported ReadyToPresentToken without handoff_consumed=true"
            );
        }
        self.present_verified_windows_from_worker(&active, &tokens);
        let (_ff, pong) = self.probe_active_worker_health(Duration::from_secs(2));
        ensure!(
            pong,
            "initial worker failed main-thread Pong after restart handoff"
        );
        Ok(())
    }

    /// Push the latest read-only `UpdateSnapshotDto` to the active UI Worker (Doc 07 §12.1).
    pub fn push_update_snapshot_to_active_worker(&self, snapshot: UpdateSnapshotDto) {
        let active_opt = self.inner.active_worker.lock().clone();
        if let Some(active) = active_opt {
            let _ = active.send_update_snapshot(snapshot);
        }
    }

    /// Start the Tier 1 Shell local control socket (`shell-ctl.sock`, 0600 + peer UID check).
    pub fn start_control_server(&self) -> Result<()> {
        let Some(sock_path) = self.inner.cfg.shell_control_socket.clone() else {
            return Ok(());
        };
        if self
            .inner
            .control_socket_bound
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Ok(());
        }
        if let Some(parent) = sock_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let bind_deadline = Instant::now() + Duration::from_millis(600);
        let listener = loop {
            let _ = fs::remove_file(&sock_path);
            match UnixListener::bind(&sock_path) {
                Ok(l) => break l,
                Err(e) if Instant::now() < bind_deadline => {
                    let _ = e;
                    thread::sleep(Duration::from_millis(20));
                }
                Err(e) => {
                    self.inner.control_socket_bound.store(false, Ordering::Release);
                    return Err(e)
                        .with_context(|| format!("bind shell control socket {}", sock_path.display()));
                }
            }
        };
        let _ = fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600));
        listener.set_nonblocking(true)?;

        let orch = self.clone();
        thread::Builder::new()
            .name("shell-ctl-server".into())
            .spawn(move || {
                while !orch.inner.shutdown.load(Ordering::Acquire)
                    && orch.inner.control_socket_bound.load(Ordering::Acquire)
                {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            if verify_unix_peer_same_uid(&stream).is_err() {
                                continue;
                            }
                            let o2 = orch.clone();
                            let _ = thread::Builder::new()
                                .name("shell-ctl-conn".into())
                                .spawn(move || o2.handle_control_connection(stream));
                        }
                        Err(e) if e.kind() == ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(25));
                        }
                        Err(_) => {
                            thread::sleep(Duration::from_millis(50));
                        }
                    }
                }
                // Only unlink the socket path if we still own it (if `unbind_control_socket_path`
                // already handed ownership to a replacement Shell, do NOT unlink the new Shell's
                // freshly bound socket!).
                if orch.inner.control_socket_bound.swap(false, Ordering::AcqRel) {
                    let _ = fs::remove_file(&sock_path);
                }
            })?;
        Ok(())
    }

    /// Release the `shell-ctl.sock` filesystem path cleanly before handing off to a replacement
    /// Shell (already-accepted client streams remain open so their final response flushes cleanly).
    pub fn unbind_control_socket_path(&self) {
        if self.inner.control_socket_bound.swap(false, Ordering::AcqRel) {
            if let Some(ref sock) = self.inner.cfg.shell_control_socket {
                let _ = fs::remove_file(sock);
            }
        }
    }

    fn handle_control_connection(&self, stream: UnixStream) {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(180)));
        let Ok(mut writer) = stream.try_clone() else {
            return;
        };
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let req: ShellControlRequest = match serde_json::from_str(line.trim()) {
            Ok(r) => r,
            Err(e) => {
                let resp = ShellControlResponse::Error {
                    code: "bad_request".into(),
                    stage: "control".into(),
                    retryable: false,
                    message: format!("invalid ShellControlRequest JSON: {e}"),
                };
                write_ctl_response(&mut writer, &resp);
                return;
            }
        };
        let (resp, deferred_exit) = with_deferred_ctl_exit(|| {
            if let Some(coord) = self.coordinator() {
                coord.handle_control_request(req)
            } else {
                ShellControlResponse::Error {
                    code: "no_coordinator".into(),
                    stage: "control".into(),
                    retryable: false,
                    message: "UpgradeCoordinator is not attached to ShellOrchestrator".into(),
                }
            }
        });
        write_ctl_response(&mut writer, &resp);
        let _ = writer.shutdown(std::net::Shutdown::Write);
        drop(writer);
        if let Some(fast_relay) = deferred_exit {
            if fast_relay {
                self.inner.presenter.request_fast_relay_exit();
            } else {
                self.inner.presenter.request_quit();
            }
        }
    }

    /// Boot the initial Active Tier 2 UI Worker and allocate surface swapchains for all open windows.
    /// Reads observed `cored` generation BEFORE claiming when `cored_socket` is configured (R08).
    pub fn start_initial_worker(&self, worker_binary: &Path, version: &str) -> Result<u64> {
        let gen_id = if self.inner.cfg.recovery_blocked {
            // P1-05: When startup update recovery is blocked (`RecoveryRequired`), allow read-only
            // diagnostic UI ONLY — NEVER mutate `cored` writer authority without grounds!
            0
        } else {
            let expected_gen = if self.inner.cfg.cored_socket.is_some() {
                let cur = self.current_cored_generation().ok_or_else(|| {
                    anyhow::anyhow!(
                        "cannot read current cored writer generation before initial worker registration"
                    )
                })?;
                Some(cur)
            } else {
                None
            };
            self.claim_cored_generation(std::process::id(), expected_gen, None, 1)?
        };
        let worker =
            self.spawn_worker_process(worker_binary, version, WorkerRole::Active, gen_id)?;
        let wid = worker.worker_id;
        *self.inner.active_worker.lock() = Some(Arc::clone(&worker));
        *self.inner.active_worker_spec.lock() =
            Some((worker_binary.to_path_buf(), version.to_string()));
        self.wait_for_first_frames(&worker, self.inner.cfg.shadow_warmup_timeout)?;
        self.present_all_windows_from_worker(&worker);
        if let Some(coord) = self.coordinator() {
            let _ = worker.send_update_snapshot(coord.snapshot());
        }
        Ok(wid)
    }

    /// Forward an input event from Tier 1's `NSView` to the active Worker with monotonic sequencing,
    /// stable event ID + authority epoch, atomic barrier overflow abort (ZERO dropped events),
    /// and byte+count bounded probation tracking (R04, Doc 07 §9.2).
    pub fn dispatch_input(&self, window_id: u64, event: RemoteInputEvent) -> u64 {
        let _dispatch_guard = self.inner.input_dispatch_lock.lock();
        let seq = self.inner.next_input_seq.fetch_add(1, Ordering::AcqRel);
        {
            let mut pend = self.inner.pending_input_dispatched_at.lock();
            if pend.len() >= 8192 {
                if let Some(first_k) = pend.keys().next().copied() {
                    pend.remove(&first_k);
                }
            }
            pend.insert(seq, Instant::now());
        }
        let active_opt = self.inner.active_worker.lock().clone();
        let epoch = active_opt
            .as_ref()
            .map_or(0, |w| w.generation_id.load(Ordering::Acquire));
        let ev = SequencedInputEvent {
            input_seq: seq,
            window_id,
            event,
            event_id: format!("inp-g{epoch}-w{window_id}-s{seq}"),
            epoch,
        };
        let ev_bytes = estimate_input_bytes(&ev);
        let max_barrier_events = self.inner.cfg.max_barrier_events.max(1);
        let max_barrier_bytes = self.inner.cfg.max_barrier_bytes.max(1);
        let max_probation_events = self.inner.cfg.max_probation_events.max(1);
        let max_probation_bytes = self.inner.cfg.max_probation_bytes.max(1);

        let mut blocker_cleared = false;
        let mut to_send: Vec<SequencedInputEvent> = Vec::new();
        {
            let mut inter = self.inner.interaction.lock();
            inter.last_input_at = Some(Instant::now());
            let prev_drag = inter.mouse_button_down;
            let prev_ime = inter.ime_has_marked_text;
            match &ev.event {
                RemoteInputEvent::MouseDown { .. } => inter.mouse_button_down = true,
                RemoteInputEvent::MouseUp { .. } => inter.mouse_button_down = false,
                RemoteInputEvent::Ime(snaildock_domain::RemoteImeEvent::SetMarkedText {
                    text,
                    ..
                }) => inter.ime_has_marked_text = !text.is_empty(),
                RemoteInputEvent::Ime(
                    snaildock_domain::RemoteImeEvent::InsertText { .. }
                    | snaildock_domain::RemoteImeEvent::UnmarkText,
                ) => inter.ime_has_marked_text = false,
                _ => {}
            }
            if (prev_drag && !inter.mouse_button_down) || (prev_ime && !inter.ime_has_marked_text) {
                blocker_cleared = true;
            }
            if inter.input_barrier_active {
                let fits_count = inter.barrier_buffer.len().saturating_add(1) <= max_barrier_events;
                let fits_bytes = inter.barrier_bytes.saturating_add(ev_bytes) <= max_barrier_bytes;
                if fits_count && fits_bytes {
                    inter.barrier_bytes = inter.barrier_bytes.saturating_add(ev_bytes);
                    inter.barrier_buffer.push_back(ev);
                } else {
                    // Atomic barrier abort: stop cutover immediately and return ALL buffered
                    // events PLUS the triggering event in strict order to the current Active worker.
                    inter.input_barrier_active = false;
                    inter.barrier_overflowed = true;
                    inter.barrier_bytes = 0;
                    to_send.extend(inter.barrier_buffer.drain(..));
                    to_send.push(ev);
                }
            } else {
                if inter.recording_probation_inputs {
                    // Reclaim space from already-committed side-effect ops first if needed.
                    if (inter.probation_replay_buffer.len().saturating_add(1) > max_probation_events
                        || inter.probation_replay_bytes.saturating_add(ev_bytes) > max_probation_bytes)
                        && active_opt.is_some()
                    {
                        let committed_ids: HashSet<String> = active_opt
                            .as_ref()
                            .map(|w| {
                                w.op_outcomes
                                    .lock()
                                    .iter()
                                    .filter(|(_, r)| r.status == OpCommitStatus::Committed)
                                    .map(|(k, _)| k.clone())
                                    .collect()
                            })
                            .unwrap_or_default();
                        while let Some(front) = inter.probation_replay_buffer.front() {
                            if committed_ids.contains(&front.event_id) {
                                let popped = inter.probation_replay_buffer.pop_front().unwrap();
                                inter.probation_replay_bytes = inter
                                    .probation_replay_bytes
                                    .saturating_sub(estimate_input_bytes(&popped));
                            } else {
                                break;
                            }
                        }
                    }
                    let fits_count =
                        inter.probation_replay_buffer.len().saturating_add(1) <= max_probation_events;
                    let fits_bytes =
                        inter.probation_replay_bytes.saturating_add(ev_bytes) <= max_probation_bytes;
                    if fits_count && fits_bytes {
                        inter.probation_replay_bytes =
                            inter.probation_replay_bytes.saturating_add(ev_bytes);
                        inter.probation_replay_buffer.push_back(ev.clone());
                    } else {
                        inter.probation_overflowed = true;
                        inter.probation_overflow_count =
                            inter.probation_overflow_count.saturating_add(1);
                    }
                }
                to_send.push(ev);
            }
            for e in &to_send {
                let slot = inter.dispatched_seq_by_window.entry(e.window_id).or_insert(0);
                *slot = (*slot).max(e.input_seq);
            }
        }
        if let Some(active) = active_opt {
            for e in to_send {
                active
                    .input_tracker
                    .lock()
                    .record_dispatched(e.window_id, e.input_seq);
                let _ = active.send(&ShellToWorker::Input(e));
            }
        }
        if blocker_cleared {
            if let Some(coord) = self.coordinator() {
                coord.on_safe_point_changed();
            }
        }
        seq
    }

    pub fn dispatch_menu_action(&self, action_id: u32) {
        let active_opt = self.inner.active_worker.lock().clone();
        if let Some(active) = active_opt {
            if active.supports_menus {
                let _ = active.send(&ShellToWorker::InvokeMenuAction { action_id });
            }
        }
    }

    pub fn set_ime_marked_active(&self, marked: bool) {
        let cleared = {
            let mut inter = self.inner.interaction.lock();
            let prev = inter.ime_has_marked_text;
            inter.ime_has_marked_text = marked;
            prev && !marked
        };
        if cleared {
            if let Some(coord) = self.coordinator() {
                coord.on_safe_point_changed();
            }
        }
    }

    pub fn notify_window_resized(
        &self,
        window_id: u64,
        logical_width: f32,
        logical_height: f32,
        scale_factor: f32,
        is_live_resize: bool,
    ) -> Result<u64> {
        let token = self.inner.next_resize_token.fetch_add(1, Ordering::AcqRel);
        self.inner.topology_epoch.fetch_add(1, Ordering::AcqRel);
        self.inner
            .latest_resize_token_by_window
            .lock()
            .insert(window_id, token);
        let Some(active) = self.inner.active_worker.lock().clone() else {
            return Ok(token);
        };
        let (reallocated, bw, bh) = {
            let mut pool = self.inner.pool.lock();
            if let Some(sc) = pool.get_mut(active.worker_id, window_id) {
                let changed = sc.update_size(
                    logical_width,
                    logical_height,
                    scale_factor,
                    self.inner.cfg.prefer_iosurface,
                )?;
                (changed, sc.bucket_width, sc.bucket_height)
            } else {
                let sc = pool.allocate_window(
                    active.worker_id,
                    window_id,
                    logical_width,
                    logical_height,
                    scale_factor,
                    self.inner.cfg.prefer_iosurface,
                )?;
                (true, sc.bucket_width, sc.bucket_height)
            }
        };
        if reallocated {
            self.send_allocated_surfaces(&active, window_id, token)?;
        } else {
            active.send(&ShellToWorker::Resize {
                window_id,
                logical_width,
                logical_height,
                scale_factor,
                bucket_width: bw,
                bucket_height: bh,
                resize_token: token,
                is_live_resize,
            })?;
        }
        Ok(token)
    }

    pub fn notify_vsync(&self, window_id: u64, vsync_ns: u64) {
        let active_opt = self.inner.active_worker.lock().clone();
        if let Some(active) = active_opt {
            let _ = active.send(&ShellToWorker::RequestFrame {
                window_id,
                vsync_ns,
            });
        }
    }

    /// Called by AppKit when a window exits macOS Native Fullscreen — triggers the coordinator
    /// to re-evaluate any deferred update or pending Shell restart safely.
    pub fn on_exited_native_fullscreen(&self) {
        if let Some(coord) = self.coordinator() {
            coord.on_safe_point_changed();
        }
    }

    /// Called by AppKit (`NSApplicationDidResignActiveNotification`) when the app moves to the
    /// background — arms immediate background silent Shell restart countdown when pending.
    pub fn on_app_resigned_active(&self) {
        if let Some(coord) = self.coordinator() {
            coord.on_app_resigned_active();
        }
    }

    /// Called by AppKit (`NSApplicationDidBecomeActiveNotification`) when the user returns to the
    /// app — cancels any pending background restart countdown immediately.
    pub fn on_app_became_active(&self) {
        if let Some(coord) = self.coordinator() {
            coord.on_app_became_active();
        }
    }

    /// Warm a read-only Shadow Worker in the background BEFORE mutating daemons or entering a
    /// cutover barrier (Doc 07 §9.1 steps 1-2).
    pub(crate) fn spawn_and_warm_shadow_worker(
        &self,
        tx_id: &str,
        worker_bin: &Path,
        target_version: &str,
    ) -> Result<Arc<WorkerProcess>> {
        let candidate =
            self.spawn_worker_process(worker_bin, target_version, WorkerRole::Shadow, 0)?;
        if let Err(err) =
            self.wait_for_first_frames(&candidate, self.inner.cfg.shadow_warmup_timeout)
        {
            candidate.kill_and_reap();
            self.cleanup_worker(candidate.worker_id);
            return Err(err.context("shadow worker warmup failed"));
        }
        // Optional non-destructive baseline snapshot pre-import so Shadow lays out real state!
        let old_opt = self.inner.active_worker.lock().clone();
        if let Some(old) = old_opt {
            let rev = self.inner.handoff_revision.fetch_add(1, Ordering::AcqRel);
            let topo = self.inner.topology_epoch.load(Ordering::Acquire);
            let exp_by_win = self.inner.interaction.lock().dispatched_seq_by_window.clone();
            if let Some(exported) = self.request_handoff_export(
                &old,
                tx_id,
                rev,
                self.inner.next_input_seq.load(Ordering::Acquire).saturating_sub(1),
                exp_by_win,
                Duration::from_millis(400),
            ) {
                let _ = candidate.send(&ShellToWorker::PrepareShadowHandoff {
                    tx_id: tx_id.to_string(),
                    handoff_revision: rev,
                    topology_epoch: topo,
                    handoff: exported.envelope,
                });
                let _ = self.wait_for_ready_tokens(
                    &candidate,
                    tx_id,
                    rev,
                    topo,
                    Duration::from_secs(3),
                );
            }
        }
        Ok(candidate)
    }

    pub(crate) fn abort_shadow_worker(&self, candidate: &Arc<WorkerProcess>) {
        candidate.kill_and_reap();
        self.cleanup_worker(candidate.worker_id);
    }

    /// Execute the short cutover barrier -> CAS writer epoch -> PromoteToActive -> ReadyToPresent
    /// -> 1-VSync surface flip -> Probation -> Commit (or Standby rollback) for a pre-warmed
    /// Shadow Worker (Doc 07 §9.1 & §9.2).
    ///
    /// Notice: NEVER deletes a valid ReleaseStore slot and NEVER blacklists a version on render
    /// timeout or safe-point deferral!
    pub(crate) fn cutover_and_probate_shadow(
        &self,
        tx_id: &str,
        candidate: Arc<WorkerProcess>,
        worker_bin: &Path,
        target_version: &str,
        on_commit_snapshot: Option<UpdateSnapshotDto>,
        on_durable_commit: impl FnOnce(&PendingWorkerCommitInfo) -> snaildock_update::UpdateResult<()>,
        on_after_commit: impl FnOnce() -> snaildock_update::UpdateResult<()>,
    ) -> Result<WorkerSwapOutcome> {
        let _swap_guard = self.inner.hot_swap_lock.lock();
        let old_worker = self.inner.active_worker.lock().clone();
        let old_id = old_worker.as_ref().map_or(0, |w| w.worker_id);

        // Re-check live safe-point activity (modal, in-flight save, IME, drag, fullscreen transition)
        // right before entering the cutover barrier (R06)!
        let pre_barrier_act = self.capture_activity_inventory_fresh(0);
        if let Some((reason, _)) = snaildock_update::check_hot_activity_deferral(&pre_barrier_act) {
            candidate.kill_and_reap();
            self.cleanup_worker(candidate.worker_id);
            return Ok(WorkerSwapOutcome::DeferredRetryable {
                reason: format!("cutover deferred before barrier: {reason}"),
                code: snaildock_update::UpdateErrorCode::BusySafePoint,
                restored_worker_id: old_id,
                rollback_ms: 0,
            });
        }

        if !self.wait_for_micro_quiescence() {
            candidate.kill_and_reap();
            self.cleanup_worker(candidate.worker_id);
            return Ok(WorkerSwapOutcome::DeferredRetryable {
                reason: "micro-quiescence timed out while mouse drag or IME remained active".into(),
                code: snaildock_update::UpdateErrorCode::BusySafePoint,
                restored_worker_id: old_id,
                rollback_ms: 0,
            });
        }

        let cutover_start = Instant::now();
        let topo_before = self.inner.topology_epoch.load(Ordering::Acquire);
        let visible_before: Vec<u64> = self
            .inner
            .presenter
            .windows()
            .into_iter()
            .filter(|w| !w.is_minimized)
            .map(|w| w.window_id)
            .collect();
        let final_rev = self.inner.handoff_revision.fetch_add(1, Ordering::AcqRel);
        let (last_input_seq, expected_window_seqs) = {
            let _dispatch_guard = self.inner.input_dispatch_lock.lock();
            let mut inter = self.inner.interaction.lock();
            inter.input_barrier_active = true;
            inter.barrier_buffer.clear();
            inter.barrier_bytes = 0;
            inter.barrier_overflowed = false;
            let seq = self
                .inner
                .next_input_seq
                .load(Ordering::Acquire)
                .saturating_sub(1);
            let by_win = inter.dispatched_seq_by_window.clone();
            (seq, by_win)
        };

        let envelope = if let Some(ref old) = old_worker {
            match self.request_handoff_export(
                old,
                tx_id,
                final_rev,
                last_input_seq,
                expected_window_seqs.clone(),
                Duration::from_millis(600),
            ) {
                Some(exp) => {
                    let received_gap = exp.last_received_input_seq > exp.last_input_seq;
                    let win_gap = !exp.applied_seq_by_window.is_empty()
                        && expected_window_seqs.iter().any(|(wid, &exp_s)| {
                            exp_s > 0
                                && exp.applied_seq_by_window.get(wid).copied().unwrap_or(0) < exp_s
                        });
                    let shell_tracker_gap = old.supports_input_watermark_v2
                        && !old
                            .input_tracker
                            .lock()
                            .is_caught_up(last_input_seq, &expected_window_seqs);
                    if exp.coherent
                        && exp.last_input_seq >= last_input_seq
                        && !received_gap
                        && !win_gap
                        && !shell_tracker_gap
                    {
                        Some(exp.envelope)
                    } else {
                        self.release_input_barrier_to_active();
                        candidate.kill_and_reap();
                        self.cleanup_worker(candidate.worker_id);
                        let reason = if !exp.coherent {
                            format!(
                                "old UI worker barrier export was non-coherent ({}); deferred safely",
                                exp.incoherence_reason
                                    .as_deref()
                                    .unwrap_or("in-flight save, unapplied inputs, or main queue busy")
                            )
                        } else if received_gap || win_gap || shell_tracker_gap {
                            format!(
                                "old UI worker has unapplied input gap (applied={}, expected={last_input_seq}, received={}); deferred safely",
                                exp.last_input_seq, exp.last_received_input_seq
                            )
                        } else {
                            "old UI worker barrier export had not drained all inputs before freeze; deferred safely".into()
                        };
                        return Ok(WorkerSwapOutcome::DeferredRetryable {
                            reason,
                            code: snaildock_update::UpdateErrorCode::BusySafePoint,
                            restored_worker_id: old.worker_id,
                            rollback_ms: cutover_start.elapsed().as_millis() as u64,
                        });
                    }
                }
                None => {
                    self.release_input_barrier_to_active();
                    candidate.kill_and_reap();
                    self.cleanup_worker(candidate.worker_id);
                    return Ok(WorkerSwapOutcome::DeferredRetryable {
                        reason: "old UI worker timed out exporting final HandoffEnvelope; deferred safely".into(),
                        code: snaildock_update::UpdateErrorCode::BusySafePoint,
                        restored_worker_id: old.worker_id,
                        rollback_ms: cutover_start.elapsed().as_millis() as u64,
                    });
                }
            }
        } else {
            None
        };

        // Check topology & atomic barrier overflow abort before shadow final-delta render!
        let barrier_invalid = {
            let _dispatch_guard = self.inner.input_dispatch_lock.lock();
            let inter = self.inner.interaction.lock();
            inter.barrier_overflowed
                || !inter.input_barrier_active
                || self.inner.topology_epoch.load(Ordering::Acquire) != topo_before
        };
        if barrier_invalid {
            self.release_input_barrier_to_active();
            candidate.kill_and_reap();
            self.cleanup_worker(candidate.worker_id);
            return Ok(WorkerSwapOutcome::DeferredRetryable {
                reason: "window topology changed or input barrier budget exceeded; barrier aborted atomically with zero dropped inputs"
                    .into(),
                code: snaildock_update::UpdateErrorCode::BusySafePoint,
                restored_worker_id: old_id,
                rollback_ms: cutover_start.elapsed().as_millis() as u64,
            });
        }

        // === R05 CRITICAL ORDERING: APPLY FINAL DELTA & VERIFY READY FRAME IN READ-ONLY SHADOW ===
        // BEFORE claiming cored writer generation AND BEFORE delivering ANY buffered inputs!
        // If candidate times out, emits stale tokens, or topology changes, candidate performs
        // ZERO writes and receives ZERO inputs, eliminating double-execution on fallback.
        let pre_shadow_frames: HashMap<u64, u64> = candidate
            .latest_frame_by_window
            .lock()
            .iter()
            .map(|(&wid, &(_, seq, _, _, _))| (wid, seq))
            .collect();
        let shadow_ready_res = match candidate.send(&ShellToWorker::PrepareShadowHandoff {
            tx_id: tx_id.to_string(),
            handoff_revision: final_rev,
            topology_epoch: topo_before,
            handoff: envelope.clone().unwrap_or_default(),
        }) {
            Ok(()) => self.wait_for_shadow_ready_tokens(
                &candidate,
                tx_id,
                final_rev,
                topo_before,
                &visible_before,
                &pre_shadow_frames,
                self.inner.cfg.post_promote_ready_timeout,
            ),
            Err(err) => Err(ShadowReadyWaitError::FrameNotReady(format!(
                "send final PrepareShadowHandoff failed: {err}"
            ))),
        };

        let verified_tokens = match shadow_ready_res {
            Ok(tokens) => tokens,
            Err(err) => {
                // Candidate stayed strictly in read-only Shadow (generation_id=0, 0 inputs, 0 writes)!
                candidate.kill_and_reap();
                self.cleanup_worker(candidate.worker_id);
                self.release_input_barrier_to_active();
                let (code, msg) = match err {
                    ShadowReadyWaitError::BusySafePoint(m) => {
                        (snaildock_update::UpdateErrorCode::BusySafePoint, m)
                    }
                    ShadowReadyWaitError::FrameNotReady(m) => {
                        (snaildock_update::UpdateErrorCode::FrameNotReady, m)
                    }
                };
                // Doc 07 §11.1 / HOT-03: render timeout is retryable and NEVER bans the version or
                // deletes the valid staged slot!
                return Ok(WorkerSwapOutcome::DeferredRetryable {
                    reason: format!(
                        "candidate shadow frame not ready before authority transfer (0 candidate writes): {msg}"
                    ),
                    code,
                    restored_worker_id: old_id,
                    rollback_ms: cutover_start.elapsed().as_millis() as u64,
                });
            }
        };

        // Re-verify barrier, quiescence, topology, visible windows, and live worker activity
        // (modal / in-flight save / IME / drag / fullscreen transition) right before CAS (R05/R06)!
        let pre_cas_act = self.capture_activity_inventory(0);
        let pre_cas_invalid_reason: Option<String> = {
            let _dispatch_guard = self.inner.input_dispatch_lock.lock();
            let inter = self.inner.interaction.lock();
            let cur_visible: HashSet<u64> = self
                .inner
                .presenter
                .windows()
                .into_iter()
                .filter(|w| !w.is_minimized)
                .map(|w| w.window_id)
                .collect();
            let missing_visible = cur_visible
                .iter()
                .any(|wid| !verified_tokens.contains_key(wid));
            if inter.barrier_overflowed || !inter.input_barrier_active {
                Some("input barrier overflowed before authority CAS".into())
            } else if self.inner.topology_epoch.load(Ordering::Acquire) != topo_before
                || missing_visible
            {
                Some("window topology or visible set changed before authority CAS".into())
            } else if let Some((reason, _)) =
                snaildock_update::check_hot_activity_deferral(&pre_cas_act)
            {
                Some(format!(
                    "safe-point blocker became active before authority CAS: {reason}"
                ))
            } else {
                None
            }
        };
        if let Some(reason) = pre_cas_invalid_reason {
            candidate.kill_and_reap();
            self.cleanup_worker(candidate.worker_id);
            self.release_input_barrier_to_active();
            return Ok(WorkerSwapOutcome::DeferredRetryable {
                reason,
                code: snaildock_update::UpdateErrorCode::BusySafePoint,
                restored_worker_id: old_id,
                rollback_ms: cutover_start.elapsed().as_millis() as u64,
            });
        }

        // === STEP 6: CAS CORED WRITER GENERATION -> PROMOTE -> EXPLICIT AUTHORITY ACK ===
        let expected_gen = self.current_cored_generation();
        if self.inner.cfg.cored_socket.is_some() && expected_gen.is_none() {
            candidate.kill_and_reap();
            self.cleanup_worker(candidate.worker_id);
            self.release_input_barrier_to_active();
            bail!("cannot read current cored writer generation before production CAS cutover");
        }
        let inject_cas_conflict = self
            .inner
            .fail_next_cas_conflict
            .swap(false, Ordering::SeqCst);
        let v2_pid = candidate.pid();
        let claim_tx_id = format!("{tx_id}:claim_active");
        let new_gen = if inject_cas_conflict {
            let bogus_expected = expected_gen.map(|g| g.saturating_add(999)).or(Some(999));
            let res = if self.inner.cfg.cored_socket.is_some() {
                self.claim_cored_generation(v2_pid, bogus_expected, Some(&claim_tx_id), 0)
            } else {
                Err(anyhow::anyhow!("injected CAS writer generation conflict"))
            };
            match res {
                Ok(g) => g,
                Err(err) => {
                    candidate.kill_and_reap();
                    self.cleanup_worker(candidate.worker_id);
                    self.release_input_barrier_to_active();
                    return Err(err.context("CAS cored writer generation conflict"));
                }
            }
        } else {
            match self.claim_cored_generation(
                v2_pid,
                expected_gen,
                Some(&claim_tx_id),
                expected_gen.unwrap_or(1) + 1,
            ) {
                Ok(g) => g,
                Err(err) => {
                    candidate.kill_and_reap();
                    self.cleanup_worker(candidate.worker_id);
                    self.release_input_barrier_to_active();
                    return Err(err.context("CAS cored writer generation failed"));
                }
            }
        };
        candidate.generation_id.store(new_gen, Ordering::Release);

        // PromoteToActive carries EMPTY `replay_inputs` so buffered inputs are NOT delivered
        // until candidate explicitly acknowledges authority adoption (`AuthorityAck`)!
        let auth_err = match candidate.send(&ShellToWorker::PromoteToActive {
            tx_id: tx_id.to_string(),
            handoff_revision: final_rev,
            topology_epoch: topo_before,
            generation_id: new_gen,
            handoff: None,
            replay_inputs: Vec::new(),
            baseline_input_seq: last_input_seq,
            baseline_window_seqs: expected_window_seqs.clone(),
        }) {
            Ok(()) => self
                .wait_for_authority_ack(&candidate, tx_id, new_gen, Duration::from_millis(800))
                .err(),
            Err(err) => Some(err.context("send PromoteToActive failed")),
        };

        if let Some(err) = auth_err {
            // Authority was already CAS-claimed in cored; candidate NEVER received buffered inputs.
            // Kill candidate, probe live cored owner, and recover old worker onto a fresh epoch
            // with verified Pong ACK — if reclaim/ACK fails, MUST enter RecoveryRequired!
            candidate.kill_and_reap();
            self.cleanup_worker(candidate.worker_id);
            let live_gen = self.current_cored_generation().unwrap_or(new_gen);
            let reclaim_res = if let Some(ref old) = old_worker {
                self.restore_standby_and_await_ack(old, live_gen, tx_id, Vec::new(), Vec::new())
            } else {
                Err(anyhow::anyhow!("no standby worker available after authority ACK failure"))
            };
            match reclaim_res {
                Ok(_) => {
                    self.release_input_barrier_to_active();
                    return Ok(WorkerSwapOutcome::DeferredRetryable {
                        reason: format!("candidate failed authority ACK before flip: {err}"),
                        code: snaildock_update::UpdateErrorCode::FrameNotReady,
                        restored_worker_id: old_id,
                        rollback_ms: cutover_start.elapsed().as_millis() as u64,
                    });
                }
                Err(reclaim_err) => {
                    return Ok(WorkerSwapOutcome::RolledBackCrash {
                        reason: format!(
                            "candidate failed authority ACK ({err}) and standby reclaim failed: {reclaim_err}"
                        ),
                        restored_worker_id: old_id,
                        rollback_ms: cutover_start.elapsed().as_millis() as u64,
                        withheld_side_effect_inputs: 0,
                        unknown_side_effects: Vec::new(),
                        recovery_required: true,
                    });
                }
            }
        }

        // === STEP 7: SINGLE-VSYNC ATOMIC FLIP + ROUTE SWITCH + SINGLE DELIVERY OF BUFFERED INPUTS ===
        let short_barrier_elapsed = cutover_start.elapsed();
        let short_barrier_ms = short_barrier_elapsed.as_millis() as u64;
        let short_barrier_us = short_barrier_elapsed.as_micros() as u64;
        let flip_start = Instant::now();
        let replayed_count = {
            let _dispatch_guard = self.inner.input_dispatch_lock.lock();
            self.present_verified_windows_from_worker(&candidate, &verified_tokens);
            *self.inner.active_worker.lock() = Some(Arc::clone(&candidate));
            *self.inner.standby_worker.lock() = old_worker.clone();
            if let Some(ref old) = old_worker {
                let _ = old.send(&ShellToWorker::EnterStandby);
            }
            let max_probation_events = self.inner.cfg.max_probation_events.max(1);
            let max_probation_bytes = self.inner.cfg.max_probation_bytes.max(1);
            let all_buffered: Vec<SequencedInputEvent> = {
                let mut inter = self.inner.interaction.lock();
                inter.input_barrier_active = false;
                inter.barrier_bytes = 0;
                inter.recording_probation_inputs = true;
                inter.probation_replay_buffer.clear();
                inter.probation_replay_bytes = 0;
                inter.probation_overflowed = false;
                inter.probation_overflow_count = 0;
                let drained: Vec<_> = inter.barrier_buffer.drain(..).collect();
                for ev in &drained {
                    let b = estimate_input_bytes(ev);
                    if inter.probation_replay_buffer.len().saturating_add(1) <= max_probation_events
                        && inter.probation_replay_bytes.saturating_add(b) <= max_probation_bytes
                    {
                        inter.probation_replay_bytes = inter.probation_replay_bytes.saturating_add(b);
                        inter.probation_replay_buffer.push_back(ev.clone());
                    } else {
                        inter.probation_overflowed = true;
                        inter.probation_overflow_count =
                            inter.probation_overflow_count.saturating_add(1);
                    }
                    let slot = inter.dispatched_seq_by_window.entry(ev.window_id).or_insert(0);
                    *slot = (*slot).max(ev.input_seq);
                }
                drained
            };
            let count = all_buffered.len();
            {
                let mut tr = candidate.input_tracker.lock();
                tr.seed_baseline(last_input_seq, &expected_window_seqs);
                for ev in &all_buffered {
                    tr.record_dispatched(ev.window_id, ev.input_seq);
                }
            }
            if !all_buffered.is_empty() {
                *candidate.last_input_progress_at.lock() = Instant::now();
                if candidate.supports_shadow_frame_gate_v2 {
                    let _ = candidate.send(&ShellToWorker::DeliverBufferedInputs {
                        tx_id: tx_id.to_string(),
                        generation_id: new_gen,
                        replay_inputs: all_buffered,
                    });
                } else {
                    for ev in all_buffered {
                        let _ = candidate.send(&ShellToWorker::Input(ev));
                    }
                }
            }
            count
        };
        let flip_elapsed = flip_start.elapsed();
        let flip_ms = flip_elapsed.as_millis() as u64;
        let flip_us = flip_elapsed.as_micros() as u64;
        let cutover_ms = cutover_start.elapsed().as_millis() as u64;

        // === STEP 8: STRENGTHENED PROBATION (LIVENESS, HEARTBEAT, PONG, CORED RPC, MUXD PROBE, INPUT ACK) ===
        let prob_start = Instant::now();
        *candidate.last_main_pong_at.lock() = prob_start;
        *candidate.last_input_progress_at.lock() = prob_start;
        let pong_id_before = candidate.last_main_pong_id.load(Ordering::Acquire);
        let mut last_probe_sent = prob_start
            .checked_sub(Duration::from_millis(200))
            .unwrap_or(prob_start);
        let mut service_probes_verified = false;
        let mut failure_reason: Option<String> = None;

        while prob_start.elapsed() < self.inner.cfg.probation_duration {
            if !candidate.is_alive() {
                failure_reason =
                    Some("candidate UI worker exited/panicked during probation".into());
                break;
            }
            let hb_age = candidate.last_heartbeat_at.lock().elapsed();
            if hb_age > self.inner.cfg.heartbeat_stall_timeout
                && prob_start.elapsed() > self.inner.cfg.heartbeat_stall_timeout
            {
                failure_reason = Some(format!(
                    "candidate UI worker heartbeat stalled ({}ms)",
                    hb_age.as_millis()
                ));
                break;
            }
            if last_probe_sent.elapsed() >= Duration::from_millis(150) {
                let probe_id = self.inner.next_probe_id.fetch_add(1, Ordering::AcqRel);
                let _ = candidate.send(&ShellToWorker::ProbeMainThread { probe_id });
                last_probe_sent = Instant::now();
            }
            let main_age = candidate.last_main_pong_at.lock().elapsed();
            if main_age > self.inner.cfg.heartbeat_stall_timeout
                && prob_start.elapsed() > self.inner.cfg.heartbeat_stall_timeout
            {
                failure_reason = Some(format!(
                    "candidate UI worker main thread stalled ({}ms)",
                    main_age.as_millis()
                ));
                break;
            }
            // Input ACK progress check during probation (R05).
            let pending_inputs = candidate.input_tracker.lock().pending_count();
            if pending_inputs > 0 {
                let ack_age = candidate.last_input_progress_at.lock().elapsed();
                if ack_age > self.inner.cfg.heartbeat_stall_timeout {
                    failure_reason = Some(format!(
                        "candidate UI worker stalled acknowledging {pending_inputs} probation inputs ({}ms)",
                        ack_age.as_millis()
                    ));
                    break;
                }
            }
            // Perform real cored RPC + read-only muxd terminal health probe once candidate is live.
            if !service_probes_verified && prob_start.elapsed() >= Duration::from_millis(60) {
                if let Err(svc_err) = self.verify_probation_service_probes(v2_pid, new_gen) {
                    failure_reason = Some(svc_err);
                    break;
                }
                service_probes_verified = true;
            }
            thread::sleep(Duration::from_millis(20));
        }

        if failure_reason.is_none() && !service_probes_verified {
            if let Err(svc_err) = self.verify_probation_service_probes(v2_pid, new_gen) {
                failure_reason = Some(svc_err);
            }
        }
        if failure_reason.is_none()
            && candidate.last_main_pong_id.load(Ordering::Acquire) <= pong_id_before
        {
            failure_reason =
                Some("candidate UI worker main thread never answered ProbeMainThread".into());
        }
        let prob_elapsed = prob_start.elapsed();
        let probation_ms = prob_elapsed.as_millis() as u64;
        let probation_us = prob_elapsed.as_micros() as u64;

        if let Some(reason) = failure_reason {
            let (rollback_ms, withheld_side_effects, unknown_side_effects, recovery_required) = self
                .rollback_candidate_to_standby(
                    tx_id,
                    &candidate,
                    old_worker.as_ref(),
                    new_gen,
                );
            return Ok(WorkerSwapOutcome::RolledBackCrash {
                reason,
                restored_worker_id: old_id,
                rollback_ms,
                withheld_side_effect_inputs: withheld_side_effects,
                unknown_side_effects,
                recovery_required,
            });
        }

        // Probation passed -> KEEP Standby alive until durable SQLite commit succeeds (R02)!
        let pending_info = PendingWorkerCommitInfo {
            new_worker_id: candidate.worker_id,
            new_worker_pid: v2_pid,
            new_worker_pid_start_identity: snaildock_update::read_pid_start_identity(v2_pid),
            new_worker_bin: worker_bin.to_path_buf(),
            new_worker_version: target_version.to_string(),
            new_worker_hash: candidate.component_hash.clone(),
            new_generation_id: new_gen,
            old_worker_id: old_id,
            old_worker_pid: old_worker.as_ref().map(|w| w.pid()),
            cutover_ms,
            short_barrier_ms,
            flip_ms,
            probation_ms,
            replayed_inputs: replayed_count,
        };

        if let Err(commit_err) = on_durable_commit(&pending_info) {
            let (rollback_ms, withheld_side_effects, unknown_side_effects, recovery_required) = self
                .rollback_candidate_to_standby(
                    tx_id,
                    &candidate,
                    old_worker.as_ref(),
                    new_gen,
                );
            return Ok(WorkerSwapOutcome::CommitFailedRolledBack {
                reason: format!("durable runtime commit failed before standby exit: {commit_err}"),
                error_code: commit_err.code,
                restored_worker_id: old_id,
                rollback_ms,
                withheld_side_effect_inputs: withheld_side_effects,
                unknown_side_effects,
                recovery_required,
            });
        }

        // Durable SQLite commit SUCCEEDED! From here on, NEVER roll back; only finalize & clean up standby.
        *self.inner.last_cutover_timings.lock() = Some(CutoverTimingRecord {
            short_barrier_ms,
            flip_ms,
            probation_ms,
            short_barrier_us,
            flip_us,
            probation_us,
        });
        {
            let mut inter = self.inner.interaction.lock();
            inter.recording_probation_inputs = false;
            inter.probation_replay_buffer.clear();
            inter.probation_replay_bytes = 0;
            inter.probation_overflowed = false;
            inter.probation_overflow_count = 0;
        }
        *self.inner.active_worker_spec.lock() =
            Some((worker_bin.to_path_buf(), target_version.to_string()));
        if let Some(snap) = on_commit_snapshot {
            let _ = candidate.send_update_snapshot(snap);
        } else if let Some(coord) = self.inner.coordinator.lock().clone() {
            // Ensure freshly reloaded UI workers immediately receive the latest authoritative snapshot (R10).
            let _ = candidate.send_update_snapshot(coord.snapshot());
        }

        // Post-commit hook (may simulate crash or post-commit failure before standby exits).
        let after_commit_failed = on_after_commit().is_err();
        let cleanup_faulted = self
            .inner
            .fail_next_standby_cleanup
            .swap(false, Ordering::SeqCst);
        let mut standby_cleanup_pending = after_commit_failed || cleanup_faulted;
        if !standby_cleanup_pending {
            let old_opt = self.inner.standby_worker.lock().take();
            if let Some(old) = old_opt {
                let _ = old.send(&ShellToWorker::Shutdown);
                let dl = Instant::now() + Duration::from_millis(500);
                while !old.reap_nonblocking() && Instant::now() < dl {
                    thread::sleep(Duration::from_millis(15));
                }
                if !old.reap_nonblocking() {
                    old.kill_and_reap();
                }
                if old.is_alive() {
                    *self.inner.standby_worker.lock() = Some(old);
                    standby_cleanup_pending = true;
                } else {
                    self.cleanup_worker(old.worker_id);
                }
            }
        }

        Ok(WorkerSwapOutcome::Committed {
            new_worker_id: candidate.worker_id,
            new_worker_pid: v2_pid,
            new_generation_id: new_gen,
            cutover_ms,
            short_barrier_ms,
            flip_ms,
            probation_ms,
            replayed_inputs: replayed_count,
            standby_cleanup_pending,
        })
    }

    fn rollback_candidate_to_standby(
        &self,
        tx_id: &str,
        candidate: &Arc<WorkerProcess>,
        old_worker: Option<&Arc<WorkerProcess>>,
        prev_gen: u64,
    ) -> (u64, usize, Vec<UnknownSideEffectNotice>, bool) {
        let rb_start = Instant::now();
        let cand_op_outcomes = candidate.op_outcomes.lock().clone();
        let (replay_since_flip, probation_overflowed) = {
            let _dispatch_guard = self.inner.input_dispatch_lock.lock();
            let mut inter = self.inner.interaction.lock();
            inter.recording_probation_inputs = false;
            let ov = inter.probation_overflowed;
            inter.probation_overflowed = false;
            inter.probation_overflow_count = 0;
            inter.probation_replay_bytes = 0;
            let buf = inter.probation_replay_buffer.drain(..).collect::<Vec<_>>();
            if let Some(old) = old_worker {
                self.present_all_windows_from_worker(old);
                *self.inner.active_worker.lock() = Some(Arc::clone(old));
            } else {
                *self.inner.active_worker.lock() = None;
            }
            *self.inner.standby_worker.lock() = None;
            (buf, ov)
        };
        let standby_visual_restore_us = rb_start.elapsed().as_micros() as u64;

        candidate.kill_and_reap();
        self.cleanup_worker(candidate.worker_id);

        // Distinguish editable text state vs committed ops vs confirmed-not-executed vs unknown external effects (R04).
        let mut safe_replay = Vec::with_capacity(replay_since_flip.len());
        let mut settled_skipped_seqs = Vec::new();
        let mut withheld_side_effects = 0usize;
        let mut unknown_side_effects = Vec::new();
        for ev in replay_since_flip {
            if let Some(rec) = cand_op_outcomes.get(&ev.event_id) {
                match rec.status {
                    OpCommitStatus::Committed => {
                        // Already durably committed by daemon / atomic save -> NEVER replay!
                        settled_skipped_seqs.push((ev.window_id, ev.input_seq));
                        continue;
                    }
                    OpCommitStatus::ConfirmedNotExecuted => {
                        // Confirmed rejected before mutation -> safe to resubmit!
                        safe_replay.push(ev);
                        continue;
                    }
                    OpCommitStatus::UnknownExternalEffect => {
                        settled_skipped_seqs.push((ev.window_id, ev.input_seq));
                        withheld_side_effects += 1;
                        unknown_side_effects.push(UnknownSideEffectNotice {
                            window_id: ev.window_id,
                            input_seq: ev.input_seq,
                            event_id: ev.event_id.clone(),
                            summary: rec
                                .detail
                                .clone()
                                .unwrap_or_else(|| describe_input_event(&ev.event)),
                        });
                        continue;
                    }
                }
            }

            match classify_input_event(&ev.event) {
                InputSideEffectClass::SideEffectCandidate => {
                    // Check cored side-effect ledger if available: if confirmed committed in cored,
                    // do not replay and do not falsely mark unknown.
                    let cored_committed = self
                        .query_cored_side_effect_op(&ev.event_id)
                        .unwrap_or(false);
                    settled_skipped_seqs.push((ev.window_id, ev.input_seq));
                    if cored_committed {
                        continue;
                    }
                    // Otherwise external side-effect outcome is unknown -> NEVER blind replay!
                    withheld_side_effects += 1;
                    unknown_side_effects.push(UnknownSideEffectNotice {
                        window_id: ev.window_id,
                        input_seq: ev.input_seq,
                        event_id: ev.event_id.clone(),
                        summary: describe_input_event(&ev.event),
                    });
                }
                InputSideEffectClass::EditableState => {
                    // Standby v1 never saw inputs dispatched after flip; preserve editable text/state
                    // even if candidate applied them in memory without committing to disk!
                    safe_replay.push(ev);
                }
            }
        }

        let mut recovery_required = probation_overflowed;
        let mut cored_authority_recovery_us = 0u64;
        let mut standby_full_ack_us = 0u64;
        if let Some(old) = old_worker {
            {
                let mut tr = old.input_tracker.lock();
                for &(wid, seq) in &settled_skipped_seqs {
                    tr.record_settled_skipped(wid, seq);
                }
                for e in &safe_replay {
                    tr.record_dispatched(e.window_id, e.input_seq);
                }
            }
            let live_gen = self.current_cored_generation().unwrap_or(prev_gen);
            match self.restore_standby_and_await_ack_timed(
                old,
                live_gen,
                tx_id,
                safe_replay,
                settled_skipped_seqs,
            ) {
                Ok((_gen, auth_us)) => {
                    cored_authority_recovery_us = auth_us;
                    standby_full_ack_us = rb_start.elapsed().as_micros() as u64;
                }
                Err(err) => {
                    eprintln!(
                        "[snaildock-shell] CRITICAL: standby restore/ACK failed during rollback: {err}"
                    );
                    recovery_required = true;
                }
            }
        } else {
            recovery_required = true;
        }
        let total_elapsed = rb_start.elapsed();
        let total_rollback_ms = total_elapsed.as_millis() as u64;
        let total_rollback_us = total_elapsed.as_micros() as u64;
        *self.inner.last_rollback_timings.lock() = Some(RollbackTimingRecord {
            standby_visual_restore_us,
            cored_authority_recovery_us,
            standby_full_ack_us,
            total_rollback_us,
            total_rollback_ms,
        });
        (
            total_rollback_ms,
            withheld_side_effects,
            unknown_side_effects,
            recovery_required,
        )
    }

    fn query_cored_side_effect_op(&self, op_id: &str) -> Result<bool> {
        let Some(sock) = self.inner.cfg.cored_socket.as_ref() else {
            return Ok(false);
        };
        if op_id.is_empty() {
            return Ok(false);
        }
        CoredClient::new(sock.clone()).query_side_effect_op(op_id)
    }

    fn restore_standby_and_await_ack(
        &self,
        old: &Arc<WorkerProcess>,
        prev_gen: u64,
        tx_id: &str,
        safe_replay: Vec<SequencedInputEvent>,
        settled_skipped_seqs: Vec<(u64, u64)>,
    ) -> Result<u64> {
        self.restore_standby_and_await_ack_timed(
            old,
            prev_gen,
            tx_id,
            safe_replay,
            settled_skipped_seqs,
        )
        .map(|(gen, _)| gen)
    }

    fn restore_standby_and_await_ack_timed(
        &self,
        old: &Arc<WorkerProcess>,
        prev_gen: u64,
        tx_id: &str,
        safe_replay: Vec<SequencedInputEvent>,
        settled_skipped_seqs: Vec<(u64, u64)>,
    ) -> Result<(u64, u64)> {
        if !old.is_alive() {
            anyhow::bail!("standby worker pid={} is no longer alive", old.pid());
        }
        let rollback_tx_id = format!("{tx_id}:rollback_claim");
        let t_auth = Instant::now();
        let restored_gen = self.claim_cored_generation(
            old.pid(),
            Some(prev_gen),
            Some(&rollback_tx_id),
            prev_gen + 1,
        )?;
        let auth_recovery_us = t_auth.elapsed().as_micros() as u64;
        old.generation_id.store(restored_gen, Ordering::Release);
        old.send(&ShellToWorker::RestoreFromStandby {
            generation_id: restored_gen,
            replay_inputs: safe_replay,
            settled_skipped_seqs,
        })
        .context("send RestoreFromStandby to standby worker")?;

        if self
            .inner
            .fail_next_restore_ack
            .swap(false, Ordering::SeqCst)
        {
            anyhow::bail!("injected standby restore ACK failure");
        }

        let probe_id = self.inner.next_probe_id.fetch_add(1, Ordering::AcqRel);
        old.send(&ShellToWorker::ProbeMainThread { probe_id })
            .context("send post-restore ProbeMainThread ACK probe")?;

        let dl = Instant::now() + Duration::from_millis(1500);
        while Instant::now() < dl {
            if !old.is_alive() {
                anyhow::bail!("standby worker exited while awaiting restore ACK");
            }
            if old.last_main_pong_id.load(Ordering::Acquire) >= probe_id {
                return Ok((restored_gen, auth_recovery_us));
            }
            thread::sleep(Duration::from_millis(10));
        }
        anyhow::bail!(
            "standby worker pid={} timed out acknowledging RestoreFromStandby (probe_id={probe_id})",
            old.pid()
        )
    }

    /// Stop all UI Worker processes while keeping Tier 1's `NSWindow`s and their retained
    /// `IOSurface` frames frozen on screen (used before spawning a Dual-Window Overlap Relay
    /// candidate Shell so there is zero `cored` writer-epoch fight and zero blank screen).
    pub(crate) fn stop_workers_keeping_windows_frozen(&self) {
        let workers: Vec<_> = self
            .inner
            .workers_by_id
            .lock()
            .drain()
            .map(|(_, w)| w)
            .collect();
        *self.inner.active_worker.lock() = None;
        *self.inner.standby_worker.lock() = None;
        for w in workers {
            let _ = w.send(&ShellToWorker::Shutdown);
            let dl = Instant::now() + Duration::from_millis(250);
            while w.is_alive() && Instant::now() < dl {
                thread::sleep(Duration::from_millis(10));
            }
            if w.is_alive() {
                w.kill_and_reap();
            }
            self.inner.pool.lock().drop_worker(w.worker_id);
        }
    }

    /// Complete a controlled Shell restart exit after Dual-Window Overlap Relay cutover.
    /// If running inside `handle_control_connection`, defers the actual process termination until
    /// right after the JSON response flushes to the CLI client.
    pub(crate) fn complete_relay_restart_exit(&self) {
        self.inner.shutdown.store(true, Ordering::SeqCst);
        self.stop_workers_keeping_windows_frozen();
        if !record_deferred_ctl_exit_if_active(true) {
            self.inner.presenter.request_fast_relay_exit();
        }
    }

    pub(crate) fn stop_all_workers_for_restart(&self) {
        self.inner.shutdown.store(true, Ordering::SeqCst);
        self.stop_workers_keeping_windows_frozen();
        if !record_deferred_ctl_exit_if_active(false) {
            self.inner.presenter.request_quit();
        }
    }

    pub fn shutdown_all(&self) {
        self.inner.shutdown.store(true, Ordering::SeqCst);
        if self.inner.control_socket_bound.swap(false, Ordering::AcqRel) {
            if let Some(ref sock) = self.inner.cfg.shell_control_socket {
                let _ = fs::remove_file(sock);
            }
        }
        let workers: Vec<_> = self
            .inner
            .workers_by_id
            .lock()
            .drain()
            .map(|(_, w)| w)
            .collect();
        *self.inner.active_worker.lock() = None;
        *self.inner.standby_worker.lock() = None;
        for w in workers {
            let _ = w.send(&ShellToWorker::Shutdown);
            let dl = Instant::now() + Duration::from_millis(300);
            while w.is_alive() && Instant::now() < dl {
                thread::sleep(Duration::from_millis(10));
            }
            if w.is_alive() {
                w.kill_and_reap();
            }
            self.inner.pool.lock().drop_worker(w.worker_id);
        }
    }

    fn current_cored_generation(&self) -> Option<u64> {
        let sock = self.inner.cfg.cored_socket.as_ref()?;
        CoredClient::new(sock.clone())
            .ping_detailed()
            .ok()
            .map(|p| p.active_generation)
    }

    fn claim_cored_generation(
        &self,
        worker_pid: u32,
        expected_generation: Option<u64>,
        tx_id: Option<&str>,
        fallback_without_cored: u64,
    ) -> Result<u64> {
        let Some(sock) = self.inner.cfg.cored_socket.as_ref() else {
            return Ok(fallback_without_cored);
        };
        if tx_id.is_some() && expected_generation.is_none() {
            bail!("production cored generation takeover requires explicit expected_generation");
        }
        let client = CoredClient::new(sock.clone());
        match client.claim_active_generation_cas(worker_pid, expected_generation, tx_id) {
            Ok(gen) => Ok(gen),
            Err(err) => {
                let msg = err.to_string();
                let semantic_reject = msg.contains("generation_cas_conflict")
                    || msg.contains("tx_id_conflict")
                    || msg.contains("missing_expected_generation");
                if semantic_reject {
                    return Err(err.context(format!(
                        "claim active generation from cored at {}",
                        sock.display()
                    )));
                }
                // R08: On lost ACK / transport failure, INSPECT cored first before deciding!
                if let (Some(exp), Ok(obs)) = (expected_generation, client.ping_detailed()) {
                    if obs.active_generation == exp + 1 && obs.active_worker_pid == worker_pid {
                        return Ok(obs.active_generation);
                    }
                    if obs.active_generation == exp && tx_id.is_some() {
                        // Confirmed NOT applied yet -> single idempotent retry with exact same (tx_id, exp).
                        return client
                            .claim_active_generation_cas(worker_pid, Some(exp), tx_id)
                            .with_context(|| {
                                format!(
                                    "retry claim active generation from cored at {}",
                                    sock.display()
                                )
                            });
                    }
                }
                Err(err.context(format!(
                    "claim active generation from cored at {}",
                    sock.display()
                )))
            }
        }
    }

    fn release_input_barrier_to_active(&self) {
        let _dispatch_guard = self.inner.input_dispatch_lock.lock();
        let drained: Vec<_> = {
            let mut inter = self.inner.interaction.lock();
            inter.input_barrier_active = false;
            inter.barrier_bytes = 0;
            inter.barrier_overflowed = false;
            let evs: Vec<_> = inter.barrier_buffer.drain(..).collect();
            for e in &evs {
                let slot = inter.dispatched_seq_by_window.entry(e.window_id).or_insert(0);
                *slot = (*slot).max(e.input_seq);
            }
            evs
        };
        let active_opt = self.inner.active_worker.lock().clone();
        if let Some(active) = active_opt {
            for ev in drained {
                active
                    .input_tracker
                    .lock()
                    .record_dispatched(ev.window_id, ev.input_seq);
                let _ = active.send(&ShellToWorker::Input(ev));
            }
        }
    }

    fn wait_for_micro_quiescence(&self) -> bool {
        let start = Instant::now();
        let max_wait = self.inner.cfg.quiescence_max_wait;
        let idle_win = self.inner.cfg.quiescence_idle_window;
        while start.elapsed() < max_wait {
            let quiet = {
                let inter = self.inner.interaction.lock();
                !inter.mouse_button_down
                    && !inter.ime_has_marked_text
                    && inter.active_file_dialogs == 0
                    && inter
                        .last_input_at
                        .is_none_or(|t| t.elapsed() >= idle_win)
            };
            if quiet {
                return true;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let inter = self.inner.interaction.lock();
        !inter.mouse_button_down && !inter.ime_has_marked_text && inter.active_file_dialogs == 0
    }

    fn request_handoff_export(
        &self,
        worker: &Arc<WorkerProcess>,
        tx_id: &str,
        handoff_revision: u64,
        last_input_seq: u64,
        expected_window_seqs: BTreeMap<u64, u64>,
        timeout: Duration,
    ) -> Option<ExportedHandoff> {
        *worker.handoff_export.lock() = None;
        if worker
            .send(&ShellToWorker::FreezeAndExportHandoff {
                tx_id: tx_id.to_string(),
                handoff_revision,
                last_input_seq,
                expected_window_seqs,
            })
            .is_err()
        {
            return None;
        }
        let dl = Instant::now() + timeout;
        let mut g = worker.cv_lock.lock();
        while Instant::now() < dl {
            let exp_opt = worker.handoff_export.lock().take();
            if let Some(exp) = exp_opt {
                if exp.tx_id == tx_id && exp.handoff_revision == handoff_revision {
                    return Some(exp);
                }
            }
            if !worker.is_alive() {
                return None;
            }
            let rem = dl.saturating_duration_since(Instant::now());
            worker.cv.wait_for(&mut g, rem.min(Duration::from_millis(20)));
        }
        worker
            .handoff_export
            .lock()
            .take()
            .filter(|e| e.tx_id == tx_id && e.handoff_revision == handoff_revision)
    }

    fn wait_for_first_frames(&self, worker: &Arc<WorkerProcess>, timeout: Duration) -> Result<()> {
        let expected: HashSet<u64> = self
            .inner
            .presenter
            .windows()
            .into_iter()
            .filter(|w| !w.is_minimized)
            .map(|w| w.window_id)
            .collect();
        if expected.is_empty() {
            return Ok(());
        }
        let start = Instant::now();
        let dl = start + timeout;
        let mut last_nudge = start;
        let mut g = worker.cv_lock.lock();
        while Instant::now() < dl {
            let missing: Vec<u64> = {
                let got = worker.first_frame_windows.lock();
                expected
                    .iter()
                    .copied()
                    .filter(|id| !got.contains(id))
                    .collect()
            };
            if missing.is_empty() {
                return Ok(());
            }
            if !worker.is_alive() {
                bail!("worker {} exited before rendering first frame", worker.worker_id);
            }
            if start.elapsed() >= Duration::from_millis(150)
                && last_nudge.elapsed() >= Duration::from_millis(100)
            {
                let now_ns = snaildock_sys::monotonic_ms().saturating_mul(1_000_000);
                for wid in missing {
                    let _ = worker.send(&ShellToWorker::RequestFrame {
                        window_id: wid,
                        vsync_ns: now_ns,
                    });
                }
                last_nudge = Instant::now();
            }
            let rem = dl.saturating_duration_since(Instant::now());
            worker.cv.wait_for(&mut g, rem.min(Duration::from_millis(25)));
        }
        bail!(
            "timed out waiting for first frame from worker {}",
            worker.worker_id
        );
    }

    fn wait_for_ready_tokens(
        &self,
        worker: &Arc<WorkerProcess>,
        tx_id: &str,
        handoff_revision: u64,
        topology_epoch: u64,
        timeout: Duration,
    ) -> Result<()> {
        let expected: Vec<u64> = self
            .inner
            .presenter
            .windows()
            .into_iter()
            .filter(|w| !w.is_minimized)
            .map(|w| w.window_id)
            .collect();
        if expected.is_empty() {
            return Ok(());
        }
        let dl = Instant::now() + timeout;
        let mut g = worker.cv_lock.lock();
        while Instant::now() < dl {
            let all_ready = {
                let toks = worker.ready_tokens.lock();
                expected.iter().all(|&wid| {
                    toks.get(&(tx_id.to_string(), handoff_revision, wid))
                        .is_some_and(|t| t.topology_epoch == topology_epoch)
                })
            };
            if all_ready {
                return Ok(());
            }
            if !worker.is_alive() {
                bail!("candidate worker exited while preparing handoff");
            }
            let rem = dl.saturating_duration_since(Instant::now());
            worker.cv.wait_for(&mut g, rem.min(Duration::from_millis(20)));
        }
        bail!("timed out waiting for shadow ReadyToPresent tokens")
    }

    fn verify_probation_service_probes(
        &self,
        expected_worker_pid: u32,
        expected_gen: u64,
    ) -> std::result::Result<(), String> {
        if let Some(ref cored_sock) = self.inner.cfg.cored_socket {
            let details = CoredClient::new(cored_sock.clone())
                .ping_detailed()
                .map_err(|e| format!("probation cored RPC probe failed: {e}"))?;
            if details.active_generation != expected_gen {
                return Err(format!(
                    "probation cored generation drift: expected {expected_gen}, actual {}",
                    details.active_generation
                ));
            }
            if details.active_worker_pid != 0 && details.active_worker_pid != expected_worker_pid {
                return Err(format!(
                    "probation cored owner pid drift: expected {expected_worker_pid}, actual {}",
                    details.active_worker_pid
                ));
            }
        }
        if let Some(ref mux_sock) = self.inner.cfg.muxd_socket {
            let cli = MuxClient::connect(mux_sock, &self.inner.cfg.shell_version)
                .map_err(|e| format!("probation muxd read-only probe connect failed: {e}"))?;
            cli.ping_detailed()
                .map_err(|e| format!("probation muxd read-only ping failed: {e}"))?;
        }
        Ok(())
    }

    fn wait_for_authority_ack(
        &self,
        worker: &Arc<WorkerProcess>,
        tx_id: &str,
        generation_id: u64,
        timeout: Duration,
    ) -> Result<()> {
        if self
            .inner
            .fail_next_authority_ack
            .swap(false, Ordering::SeqCst)
        {
            bail!("injected candidate AuthorityAck loss (tx={tx_id}, gen={generation_id})");
        }
        let fallback_probe_id = if !worker.supports_shadow_frame_gate_v2 {
            let pid = self.inner.next_probe_id.fetch_add(1, Ordering::AcqRel);
            let _ = worker.send(&ShellToWorker::ProbeMainThread { probe_id: pid });
            Some(pid)
        } else {
            None
        };
        let dl = Instant::now() + timeout;
        let mut g = worker.cv_lock.lock();
        while Instant::now() < dl {
            if let Some((ok, detail)) = worker
                .authority_acks
                .lock()
                .remove(&(tx_id.to_string(), generation_id))
            {
                if ok {
                    return Ok(());
                }
                bail!(
                    "candidate worker rejected authority activation: {}",
                    detail.unwrap_or_else(|| "unknown error".into())
                );
            }
            if let Some(pid) = fallback_probe_id {
                if worker.last_main_pong_id.load(Ordering::Acquire) >= pid {
                    return Ok(());
                }
            }
            if !worker.is_alive() {
                bail!("candidate worker exited while awaiting AuthorityAck");
            }
            let rem = dl.saturating_duration_since(Instant::now());
            worker.cv.wait_for(&mut g, rem.min(Duration::from_millis(15)));
        }
        bail!(
            "timed out waiting for candidate worker {} AuthorityAck (tx={tx_id}, gen={generation_id})",
            worker.worker_id
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn wait_for_shadow_ready_tokens(
        &self,
        worker: &Arc<WorkerProcess>,
        tx_id: &str,
        handoff_revision: u64,
        topology_epoch: u64,
        initial_visible: &[u64],
        before_frames: &HashMap<u64, u64>,
        timeout: Duration,
    ) -> std::result::Result<HashMap<u64, ReadyToPresentToken>, ShadowReadyWaitError> {
        let initial_set: HashSet<u64> = initial_visible.iter().copied().collect();
        let expected_resize: HashMap<u64, u64> = {
            let map = self.inner.latest_resize_token_by_window.lock();
            initial_visible
                .iter()
                .map(|&wid| (wid, map.get(&wid).copied().unwrap_or(0)))
                .collect()
        };
        let expected_surf_gen: HashMap<u64, u64> = {
            let pool = self.inner.pool.lock();
            initial_visible
                .iter()
                .map(|&wid| {
                    let sg = pool
                        .get(worker.worker_id, wid)
                        .map_or(1, |sc| sc.surface_generation);
                    (wid, sg)
                })
                .collect()
        };

        let dl = Instant::now() + timeout;
        let mut g = worker.cv_lock.lock();
        while Instant::now() < dl {
            if self.inner.topology_epoch.load(Ordering::Acquire) != topology_epoch {
                return Err(ShadowReadyWaitError::BusySafePoint(
                    "window topology or resize changed during shadow ready wait".into(),
                ));
            }
            if self.inner.interaction.lock().barrier_overflowed {
                return Err(ShadowReadyWaitError::BusySafePoint(
                    "input barrier overflowed during shadow ready wait".into(),
                ));
            }
            // Dynamically track visible window set: ignore minimized/hidden/closed windows,
            // but invalidate immediately if a NEW visible window appeared!
            let current_visible: Vec<u64> = self
                .inner
                .presenter
                .windows()
                .into_iter()
                .filter(|w| !w.is_minimized)
                .map(|w| w.window_id)
                .collect();
            if current_visible.iter().any(|wid| !initial_set.contains(wid)) {
                return Err(ShadowReadyWaitError::BusySafePoint(
                    "new visible window opened during shadow ready wait".into(),
                ));
            }
            if current_visible.is_empty() {
                return Ok(HashMap::new());
            }

            let matched = {
                let toks = worker.ready_tokens.lock();
                let latest = worker.latest_frame_by_window.lock();
                let pool = self.inner.pool.lock();
                let mut verified = HashMap::with_capacity(current_visible.len());
                let mut all_ok = true;
                for &wid in &current_visible {
                    let prev_seq = before_frames.get(&wid).copied().unwrap_or(0);
                    let exp_rt = expected_resize.get(&wid).copied().unwrap_or(0);
                    let exp_sg = expected_surf_gen.get(&wid).copied().unwrap_or(1);
                    let Some(tok) = toks.get(&(tx_id.to_string(), handoff_revision, wid)) else {
                        all_ok = false;
                        break;
                    };
                    let surf_gen_ok = if worker.supports_shadow_frame_gate_v2 {
                        tok.surface_generation == exp_sg && tok.handoff_consumed
                    } else {
                        tok.surface_generation == exp_sg || tok.surface_generation == 0
                    };
                    let token_valid = tok.tx_id == tx_id
                        && tok.handoff_revision == handoff_revision
                        && tok.window_id == wid
                        && tok.topology_epoch == topology_epoch
                        && tok.resize_token == exp_rt
                        && surf_gen_ok
                        && tok.frame_seq > prev_seq;
                    let slot_valid = pool
                        .get(worker.worker_id, wid)
                        .is_some_and(|sc| {
                            sc.surface_generation == exp_sg
                                && sc.surface_for_slot(tok.slot_index).is_some()
                        });
                    let frame_valid = latest.get(&wid).is_some_and(
                        |&(slot_idx, seq, _, _, rt)| {
                            seq >= tok.frame_seq
                                && rt == exp_rt
                                && (!worker.supports_shadow_frame_gate_v2
                                    || slot_idx == tok.slot_index
                                    || seq > tok.frame_seq)
                        },
                    );
                    if token_valid && slot_valid && frame_valid {
                        verified.insert(wid, tok.clone());
                    } else {
                        all_ok = false;
                        break;
                    }
                }
                all_ok.then_some(verified)
            };
            if let Some(verified) = matched {
                return Ok(verified);
            }
            if !worker.is_alive() {
                return Err(ShadowReadyWaitError::FrameNotReady(format!(
                    "candidate worker {} exited before shadow ReadyToPresent",
                    worker.worker_id
                )));
            }
            let rem = dl.saturating_duration_since(Instant::now());
            worker.cv.wait_for(&mut g, rem.min(Duration::from_millis(15)));
        }
        Err(ShadowReadyWaitError::FrameNotReady(format!(
            "timed out waiting for candidate worker {} shadow ReadyToPresent for all visible windows",
            worker.worker_id
        )))
    }

    fn present_verified_windows_from_worker(
        &self,
        worker: &Arc<WorkerProcess>,
        verified_tokens: &HashMap<u64, ReadyToPresentToken>,
    ) {
        let latest = worker.latest_frame_by_window.lock().clone();
        let pool = self.inner.pool.lock();
        for (&wid, tok) in verified_tokens {
            if let Some(sc) = pool.get(worker.worker_id, wid) {
                let (slot_idx, frame_seq, lw, lh, resize_token) = latest
                    .get(&wid)
                    .copied()
                    .unwrap_or((tok.slot_index, tok.frame_seq, sc.logical_width, sc.logical_height, tok.resize_token));
                let chosen_slot = if sc.surface_for_slot(tok.slot_index).is_some() {
                    tok.slot_index
                } else {
                    slot_idx
                };
                if let Some(surf) = sc.surface_for_slot(chosen_slot) {
                    self.inner.presenter.present_surface(
                        wid,
                        worker.worker_id,
                        surf,
                        lw,
                        lh,
                        sc.scale_factor,
                        frame_seq.max(tok.frame_seq),
                        resize_token,
                    );
                }
            }
        }
    }

    fn present_all_windows_from_worker(&self, worker: &Arc<WorkerProcess>) {
        let latest = worker.latest_frame_by_window.lock().clone();
        let pool = self.inner.pool.lock();
        for (wid, (slot_idx, frame_seq, lw, lh, resize_token)) in latest {
            if let Some(sc) = pool.get(worker.worker_id, wid) {
                if let Some(surf) = sc.surface_for_slot(slot_idx) {
                    self.inner.presenter.present_surface(
                        wid,
                        worker.worker_id,
                        surf,
                        lw,
                        lh,
                        sc.scale_factor,
                        frame_seq,
                        resize_token,
                    );
                }
            }
        }
    }

    fn cleanup_worker(&self, worker_id: u64) {
        self.inner.workers_by_id.lock().remove(&worker_id);
        self.inner.pool.lock().drop_worker(worker_id);
    }

    fn spawn_worker_process(
        &self,
        worker_binary: &Path,
        version: &str,
        role: WorkerRole,
        generation_id: u64,
    ) -> Result<Arc<WorkerProcess>> {
        let worker_id = self.inner.next_worker_id.fetch_add(1, Ordering::AcqRel);
        let sock_dir = {
            let candidate = self.inner.cfg.data_dir.join("handoff");
            if candidate.as_os_str().len() <= 68 {
                candidate
            } else if let Some(iso_sock) = std::env::var_os("SNAILDOCK_ISOLATION_ROOT")
                .map(|r| PathBuf::from(r).join("s"))
                .filter(|p| p.as_os_str().len() <= 80)
            {
                iso_sock
            } else {
                let uid = unsafe { libc::getuid() };
                PathBuf::from(format!("/tmp/snaildock-s-{uid}"))
            }
        };
        fs::create_dir_all(&sock_dir)?;
        let _ = fs::set_permissions(&sock_dir, fs::Permissions::from_mode(0o700));
        let sock_path = sock_dir.join(format!("s-{}-{worker_id}.sock", std::process::id()));
        let _ = fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path)
            .with_context(|| format!("bind surface socket {}", sock_path.display()))?;
        let _ = fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600));
        listener.set_nonblocking(true)?;

        let windows = self.inner.presenter.windows();
        let displays = self.inner.presenter.displays();

        let mut backing_kind = SurfaceBackingKind::ShmFd;
        {
            let mut pool = self.inner.pool.lock();
            for w in &windows {
                let sc = pool.allocate_window(
                    worker_id,
                    w.window_id,
                    w.logical_width,
                    w.logical_height,
                    w.scale_factor,
                    self.inner.cfg.prefer_iosurface,
                )?;
                backing_kind = sc.backing_kind();
            }
        }

        let worker_stderr = || -> Stdio {
            let log_dir = self.inner.cfg.data_dir.join("logs");
            let _ = fs::create_dir_all(&log_dir);
            fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(log_dir.join("ui-worker.log"))
                .map(Stdio::from)
                .unwrap_or_else(|_| Stdio::null())
        };

        let pass_silent_env = self
            .inner
            .pending_silent_launch_for_initial_worker
            .swap(false, Ordering::AcqRel);
        let build_cmd = || {
            let mut cmd = Command::new(worker_binary);
            cmd.arg("--surface-socket")
                .arg(&sock_path)
                .env("SNAILDOCK_SURFACE_SOCK", &sock_path)
                .env("SNAILDOCK_DATA_DIR", &self.inner.cfg.data_dir)
                .env("SNAILDOCK_SHELL_CAPS", SHELL_DEFAULT_CAPS)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(worker_stderr());
            if let Some(ref cored) = self.inner.cfg.cored_socket {
                cmd.env("SNAILDOCK_CORED_SOCK", cored);
            }
            if let Some(ref muxd) = self.inner.cfg.muxd_socket {
                cmd.env("SNAILDOCK_MUX_SOCK", muxd);
            }
            if let Some(ref bundle) = self.inner.resolved_app_bundle {
                cmd.env(snaildock_platform::SHELL_APP_BUNDLE_ENV, bundle);
            }
            if pass_silent_env {
                cmd.env(snaildock_platform::SILENT_RELAUNCH_ENV, "1");
            } else {
                cmd.env_remove(snaildock_platform::SILENT_RELAUNCH_ENV);
            }
            cmd
        };

        #[cfg(target_os = "macos")]
        let (mut child, mach_server) = if backing_kind == SurfaceBackingKind::IoSurfaceMachPort {
            let srv = snaildock_sys::MachRendezvousServer::new()?;
            let child = srv.with_spawn_inheritance(|| build_cmd().spawn())??;
            (child, Some(srv))
        } else {
            (build_cmd().spawn()?, None)
        };
        #[cfg(not(target_os = "macos"))]
        let mut child = build_cmd().spawn()?;

        let dl = Instant::now() + Duration::from_secs(4);
        let mut stream_opt = None;
        while Instant::now() < dl {
            match listener.accept() {
                Ok((s, _)) => {
                    let _ = s.set_nonblocking(false);
                    stream_opt = Some(s);
                    break;
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    if let Ok(Some(st)) = child.try_wait() {
                        let _ = fs::remove_file(&sock_path);
                        self.inner.pool.lock().drop_worker(worker_id);
                        bail!("worker {worker_id} exited prematurely during boot: {st}");
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = fs::remove_file(&sock_path);
                    self.inner.pool.lock().drop_worker(worker_id);
                    return Err(e.into());
                }
            }
        }
        let _ = fs::remove_file(&sock_path);
        let Some(mut stream) = stream_opt else {
            let _ = child.kill();
            let _ = child.wait();
            self.inner.pool.lock().drop_worker(worker_id);
            bail!("timed out waiting for UI Worker {worker_id} to connect");
        };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(4)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(4)));

        let hello: WorkerToShell = read_surface_frame(&mut stream, MAX_HSP_FRAME_BYTES)?
            .ok_or_else(|| anyhow::anyhow!("worker {worker_id} closed before Hello"))?;
        let WorkerToShell::Hello {
            protocol_version,
            build_id,
            ..
        } = hello
        else {
            bail!("expected WorkerToShell::Hello, got {hello:?}");
        };
        ensure!(
            protocol_version == HOST_SURFACE_PROTOCOL_VERSION,
            "worker protocol version mismatch: {protocol_version} != {HOST_SURFACE_PROTOCOL_VERSION}"
        );
        let supports_menus = build_id.contains(SHELL_CAP_MENUS_V1);
        let supports_input_watermark_v2 = build_id.contains(SHELL_CAP_INPUT_WATERMARK_V2);
        let supports_shadow_frame_gate_v2 = build_id.contains(SHELL_CAP_SHADOW_FRAME_GATE_V2);
        let supports_activity_report_v1 = build_id.contains(SHELL_CAP_ACTIVITY_REPORT_V1);
        let supports_update_snapshot_v2 = build_id.contains(SHELL_CAP_UPDATE_SNAPSHOT_V2);

        #[cfg(target_os = "macos")]
        let mach_child_send_port = if let Some(srv) = mach_server {
            let (child_send, _pid_tag) = srv.accept_child_port(3000)?;
            Some(child_send)
        } else {
            None
        };

        write_surface_frame(
            &mut stream,
            &ShellToWorker::HelloAck {
                protocol_version: HOST_SURFACE_PROTOCOL_VERSION,
                shell_version: self.inner.cfg.shell_version.clone(),
                shell_abi_version: SHELL_ABI_VERSION,
                worker_role: role,
                generation_id,
                backing_kind,
                displays,
                windows: windows.clone(),
            },
        )?;

        let _ = stream.set_read_timeout(None);
        let rx_stream = stream.try_clone()?;
        let component_hash = snaildock_sys::sha256_file_hex(worker_binary).unwrap_or_default();

        let now_inst = Instant::now();
        let worker = Arc::new(WorkerProcess {
            worker_id,
            version: version.to_string(),
            component_hash,
            supports_menus,
            supports_input_watermark_v2,
            supports_shadow_frame_gate_v2,
            supports_activity_report_v1,
            supports_update_snapshot_v2,
            child: Mutex::new(child),
            tx: Mutex::new(stream),
            #[cfg(target_os = "macos")]
            mach_child_send_port,
            backing_kind,
            first_frame_windows: Mutex::new(HashSet::new()),
            latest_frame_by_window: Mutex::new(HashMap::new()),
            ready_tokens: Mutex::new(HashMap::new()),
            authority_acks: Mutex::new(HashMap::new()),
            latest_activity: Mutex::new(None),
            activity_replies: Mutex::new(HashMap::new()),
            last_heartbeat_at: Mutex::new(now_inst),
            last_main_pong_at: Mutex::new(now_inst),
            last_main_pong_id: AtomicU64::new(0),
            last_applied_input_seq: AtomicU64::new(0),
            last_input_progress_at: Mutex::new(now_inst),
            input_tracker: Mutex::new(ContiguousInputTracker::default()),
            op_outcomes: Mutex::new(HashMap::new()),
            frame_count: AtomicU64::new(0),
            generation_id: AtomicU64::new(generation_id),
            exited: AtomicBool::new(false),
            handoff_export: Mutex::new(None),
            cv: Condvar::new(),
            cv_lock: Mutex::new(()),
        });
        self.inner
            .workers_by_id
            .lock()
            .insert(worker_id, Arc::clone(&worker));

        for w in &windows {
            let rt = self
                .inner
                .latest_resize_token_by_window
                .lock()
                .get(&w.window_id)
                .copied()
                .unwrap_or(0);
            self.send_allocated_surfaces(&worker, w.window_id, rt)?;
        }

        let orch = self.clone();
        let w_bg = Arc::clone(&worker);
        thread::Builder::new()
            .name(format!("shell-worker-rx-{worker_id}"))
            .spawn(move || {
                orch.worker_rx_loop(w_bg, rx_stream);
            })?;

        Ok(worker)
    }

    fn send_allocated_surfaces(
        &self,
        worker: &Arc<WorkerProcess>,
        window_id: u64,
        resize_token: u64,
    ) -> Result<()> {
        let (logical_w, logical_h, scale, surface_generation, metas, slots) = {
            let pool = self.inner.pool.lock();
            let sc: &WindowSwapchain = pool
                .get(worker.worker_id, window_id)
                .ok_or_else(|| anyhow::anyhow!("missing swapchain for window {window_id}"))?;
            (
                sc.logical_width,
                sc.logical_height,
                sc.scale_factor,
                sc.surface_generation,
                sc.slot_metas(),
                sc.slots.clone(),
            )
        };
        let mut tx = worker.tx.lock();
        write_surface_frame(
            &mut *tx,
            &ShellToWorker::SurfaceAllocated {
                window_id,
                logical_width: logical_w,
                logical_height: logical_h,
                scale_factor: scale,
                resize_token,
                surface_generation,
                slots: metas.clone(),
            },
        )?;
        match worker.backing_kind {
            SurfaceBackingKind::IoSurfaceMachPort => {
                #[cfg(target_os = "macos")]
                {
                    let child_send = worker
                        .mach_child_send_port
                        .ok_or_else(|| anyhow::anyhow!("missing Mach child send port"))?;
                    for (surf, meta) in slots.iter().zip(metas.iter()) {
                        let surf_port = surf.create_mach_port()?;
                        snaildock_sys::MachRendezvousServer::send_iosurface_port(
                            child_send,
                            surf_port,
                            meta.mach_tag,
                        )?;
                    }
                }
            }
            SurfaceBackingKind::ShmFd => {
                let fds: Vec<_> = slots.iter().filter_map(|s| s.shm_raw_fd()).collect();
                send_fds_with_payload(&tx, b"SHM_SLOTS", &fds)
                    .context("send ShmFd surface slots via SCM_RIGHTS")?;
            }
        }
        Ok(())
    }

    fn worker_rx_loop(&self, worker: Arc<WorkerProcess>, mut rx: UnixStream) {
        while !self.inner.shutdown.load(Ordering::Acquire) {
            let msg: WorkerToShell = match read_surface_frame(&mut rx, MAX_HSP_FRAME_BYTES) {
                Ok(Some(m)) => m,
                Ok(None) => break,
                Err(err) => {
                    if !self.inner.shutdown.load(Ordering::Acquire) {
                        eprintln!(
                            "[snaildock-shell] worker {} (pid={}) HSP rx loop aborted: {err}",
                            worker.worker_id,
                            worker.pid()
                        );
                    }
                    break;
                }
            };
            let is_active = self
                .inner
                .active_worker
                .lock()
                .as_ref()
                .is_some_and(|a| a.worker_id == worker.worker_id);

            match msg {
                WorkerToShell::FrameReady {
                    window_id,
                    slot_index,
                    frame_seq,
                    resize_token,
                    logical_width,
                    logical_height,
                    is_first_frame,
                } => {
                    worker.frame_count.fetch_add(1, Ordering::Relaxed);
                    *worker.last_heartbeat_at.lock() = Instant::now();
                    if is_first_frame || frame_seq >= 1 {
                        worker.first_frame_windows.lock().insert(window_id);
                    }
                    worker.latest_frame_by_window.lock().insert(
                        window_id,
                        (
                            slot_index,
                            frame_seq,
                            logical_width,
                            logical_height,
                            resize_token,
                        ),
                    );
                    if is_active {
                        let surf_opt = {
                            let mut pool = self.inner.pool.lock();
                            if let Some(sc) = pool.get_mut(worker.worker_id, window_id) {
                                sc.last_presented_slot = Some(slot_index);
                                sc.last_presented_frame_seq = frame_seq;
                                sc.surface_for_slot(slot_index).map(|s| (s, sc.scale_factor))
                            } else {
                                None
                            }
                        };
                        if let Some((surf, scale)) = surf_opt {
                            self.inner.presenter.present_surface(
                                window_id,
                                worker.worker_id,
                                surf,
                                logical_width,
                                logical_height,
                                scale,
                                frame_seq,
                                resize_token,
                            );
                        }
                    }
                    worker.cv.notify_all();
                }
                WorkerToShell::ReadyToPresent(tok) => {
                    // Discard stale or surface-generation-mismatched ready tokens immediately (R05).
                    let slot_and_gen_ok = {
                        let pool = self.inner.pool.lock();
                        pool.get(worker.worker_id, tok.window_id).is_some_and(|sc| {
                            let sg_ok = !worker.supports_shadow_frame_gate_v2
                                || (tok.surface_generation == sc.surface_generation
                                    && tok.handoff_consumed);
                            sg_ok && sc.surface_for_slot(tok.slot_index).is_some()
                        })
                    };
                    if slot_and_gen_ok {
                        worker.ready_tokens.lock().insert(
                            (tok.tx_id.clone(), tok.handoff_revision, tok.window_id),
                            tok,
                        );
                    }
                    worker.cv.notify_all();
                }
                WorkerToShell::AuthorityAck {
                    tx_id,
                    generation_id,
                    ok,
                    detail,
                } => {
                    worker
                        .authority_acks
                        .lock()
                        .insert((tx_id, generation_id), (ok, detail));
                    worker.cv.notify_all();
                }
                WorkerToShell::ActivityState { request_id, report } => {
                    let cleared_blocker = {
                        let mut slot = worker.latest_activity.lock();
                        let prev = slot.as_ref().map(|(r, _)| r.clone());
                        let accept = prev
                            .as_ref()
                            .is_none_or(|p| report.report_revision >= p.report_revision);
                        let cleared = prev.as_ref().is_some_and(|p| {
                            (p.active_modal && !report.active_modal)
                                || (p.in_flight_document_save && !report.in_flight_document_save)
                                || (p.ime_marked_text && !report.ime_marked_text)
                                || (p.dirty_unsaved_draft && !report.dirty_unsaved_draft)
                        });
                        if accept {
                            *slot = Some((report.clone(), Instant::now()));
                        }
                        cleared
                    };
                    if let Some(rid) = request_id {
                        worker.activity_replies.lock().insert(rid, report);
                    }
                    worker.cv.notify_all();
                    if is_active && cleared_blocker {
                        if let Some(coord) = self.coordinator() {
                            coord.on_safe_point_changed();
                        }
                    }
                }
                WorkerToShell::Heartbeat { .. } => {
                    *worker.last_heartbeat_at.lock() = Instant::now();
                }
                WorkerToShell::InputApplied {
                    last_applied_seq,
                    window_id,
                    applied_seq,
                    op_acks,
                    op_outcomes,
                    ..
                } => {
                    let ack_now = Instant::now();
                    *worker.last_input_progress_at.lock() = ack_now;
                    let contig_now = {
                        let mut tr = worker.input_tracker.lock();
                        if let Some(exact_seq) = applied_seq {
                            tr.record_applied(window_id, exact_seq);
                        } else if !worker.supports_input_watermark_v2 {
                            tr.record_legacy_applied_watermark(last_applied_seq);
                        } else {
                            // v2 worker sending without `applied_seq`: treat as individual seq only
                            // so out-of-order reports never jump over an unapplied gap!
                            tr.record_applied(window_id, last_applied_seq);
                        }
                        let cg = tr.global_contiguous_applied();
                        worker.last_applied_input_seq.store(cg, Ordering::Release);
                        cg
                    };
                    {
                        let mut pend = self.inner.pending_input_dispatched_at.lock();
                        let mut recorded = Vec::new();
                        if let Some(exact) = applied_seq {
                            if let Some(t0) = pend.remove(&exact) {
                                recorded.push(ack_now.saturating_duration_since(t0).as_micros() as u64);
                            }
                        }
                        let done_keys: Vec<u64> =
                            pend.range(..=contig_now).map(|(&k, _)| k).collect();
                        for k in done_keys {
                            if let Some(t0) = pend.remove(&k) {
                                recorded.push(ack_now.saturating_duration_since(t0).as_micros() as u64);
                            }
                        }
                        if !recorded.is_empty() {
                            let mut lats = self.inner.recent_input_latencies_us.lock();
                            for us in recorded {
                                if lats.len() >= 16384 {
                                    lats.pop_front();
                                }
                                lats.push_back(us);
                            }
                        }
                    }
                    if !op_acks.is_empty() || !op_outcomes.is_empty() {
                        let mut map = worker.op_outcomes.lock();
                        for op_id in op_acks {
                            map.entry(op_id.clone()).or_insert(OpAckRecord {
                                op_id,
                                input_seq: applied_seq.unwrap_or(last_applied_seq),
                                window_id: window_id.unwrap_or(0),
                                status: OpCommitStatus::Committed,
                                detail: None,
                            });
                        }
                        for rec in op_outcomes {
                            map.insert(rec.op_id.clone(), rec);
                        }
                    }
                }
                WorkerToShell::MainThreadPong {
                    probe_id,
                    last_applied_input_seq,
                    ..
                } => {
                    *worker.last_main_pong_at.lock() = Instant::now();
                    worker
                        .last_main_pong_id
                        .fetch_max(probe_id, Ordering::AcqRel);
                    if !worker.supports_input_watermark_v2 {
                        let mut tr = worker.input_tracker.lock();
                        tr.record_legacy_applied_watermark(last_applied_input_seq);
                        worker
                            .last_applied_input_seq
                            .store(tr.global_contiguous_applied(), Ordering::Release);
                    }
                }
                WorkerToShell::HandoffExported {
                    tx_id,
                    handoff_revision,
                    last_input_seq,
                    applied_seq_by_window,
                    last_received_input_seq,
                    coherent,
                    incoherence_reason,
                    op_acks,
                    envelope,
                } => {
                    if !op_acks.is_empty() {
                        let mut map = worker.op_outcomes.lock();
                        for rec in &op_acks {
                            map.insert(rec.op_id.clone(), rec.clone());
                        }
                    }
                    *worker.handoff_export.lock() = Some(ExportedHandoff {
                        tx_id,
                        handoff_revision,
                        last_input_seq,
                        applied_seq_by_window,
                        last_received_input_seq,
                        coherent,
                        incoherence_reason,
                        envelope,
                    });
                    worker.cv.notify_all();
                }
                WorkerToShell::UpdateImeAnchor {
                    window_id,
                    focused,
                    caret_x,
                    caret_y,
                    caret_w,
                    caret_h,
                    has_marked_text,
                } if is_active => {
                    let cleared = {
                        let mut inter = self.inner.interaction.lock();
                        let prev = inter.ime_has_marked_text;
                        inter.ime_has_marked_text = has_marked_text;
                        prev && !has_marked_text
                    };
                    self.inner.presenter.update_ime_anchor(
                        window_id,
                        focused,
                        caret_x,
                        caret_y,
                        caret_w,
                        caret_h,
                        has_marked_text,
                    );
                    if cleared {
                        if let Some(coord) = self.coordinator() {
                            coord.on_safe_point_changed();
                        }
                    }
                }
                WorkerToShell::SetCursor { style } if is_active => {
                    self.inner.presenter.set_cursor(style);
                }
                WorkerToShell::SetWindowTitle { window_id, title } if is_active => {
                    self.inner.presenter.set_window_title(window_id, &title);
                }
                WorkerToShell::OpenWindow {
                    request_id,
                    kind,
                    title,
                    width,
                    height,
                    fullscreen,
                    borderless_fullscreen,
                } if is_active => {
                    self.inner.topology_epoch.fetch_add(1, Ordering::AcqRel);
                    if let Ok(desc) = self.inner.presenter.open_window(
                        &kind,
                        &title,
                        width,
                        height,
                        fullscreen,
                        borderless_fullscreen,
                    ) {
                        let _ = self.inner.pool.lock().allocate_window(
                            worker.worker_id,
                            desc.window_id,
                            desc.logical_width,
                            desc.logical_height,
                            desc.scale_factor,
                            self.inner.cfg.prefer_iosurface,
                        );
                        let _ = worker.send(&ShellToWorker::WindowOpened {
                            request_id,
                            descriptor: desc.clone(),
                        });
                        let _ = self.send_allocated_surfaces(&worker, desc.window_id, 0);
                    }
                }
                WorkerToShell::CloseWindow { window_id } if is_active => {
                    self.inner.topology_epoch.fetch_add(1, Ordering::AcqRel);
                    self.inner.pool.lock().remove_window_all_workers(window_id);
                    self.inner.presenter.close_window(window_id);
                }
                WorkerToShell::WindowAction { window_id, action } if is_active => {
                    self.inner.presenter.window_action(window_id, action);
                }
                WorkerToShell::SyncWebView {
                    window_id,
                    visible,
                    x,
                    y,
                    w,
                    h,
                    url,
                    dark,
                } if is_active => {
                    self.inner.presenter.sync_webview(
                        window_id,
                        visible,
                        x,
                        y,
                        w,
                        h,
                        url.as_deref(),
                        dark,
                    );
                }
                WorkerToShell::ClipboardWrite { text } if is_active => {
                    self.inner.presenter.clipboard_write(&text);
                }
                WorkerToShell::HapticFeedback if is_active => {
                    self.inner.presenter.haptic_feedback();
                }
                WorkerToShell::OpenExternalUrl { url } if is_active => {
                    self.inner.presenter.open_external_url(&url);
                }
                WorkerToShell::RevealInFinder { path } if is_active => {
                    self.inner.presenter.reveal_in_finder(&path);
                }
                WorkerToShell::UpdateAction(action) if is_active => {
                    if let Some(coord) = self.coordinator() {
                        coord.dispatch_worker_action_async(action);
                    }
                }
                WorkerToShell::SetMenus { menus } if is_active => {
                    self.inner.presenter.set_menus(&menus);
                }
                WorkerToShell::PromptForPaths {
                    request_id,
                    files,
                    directories,
                    multiple,
                    prompt,
                } => {
                    if !is_active {
                        let _ = worker.send(&ShellToWorker::PromptForPathsResult {
                            request_id,
                            paths: None,
                        });
                        continue;
                    }
                    let dialog_guard = ActiveDialogGuard::acquire(self.clone());
                    let weak_worker = Arc::downgrade(&worker);
                    self.inner.presenter.prompt_for_paths(
                        files,
                        directories,
                        multiple,
                        prompt.as_deref(),
                        Box::new(move |paths| {
                            let _guard = dialog_guard;
                            if let Some(w) = weak_worker.upgrade() {
                                if !w.exited.load(Ordering::Acquire) {
                                    let _ = w.send(&ShellToWorker::PromptForPathsResult {
                                        request_id,
                                        paths,
                                    });
                                }
                            }
                        }),
                    );
                }
                WorkerToShell::PromptForNewPath {
                    request_id,
                    directory,
                    suggested_name,
                } => {
                    if !is_active {
                        let _ = worker.send(&ShellToWorker::PromptForNewPathResult {
                            request_id,
                            path: None,
                        });
                        continue;
                    }
                    let dialog_guard = ActiveDialogGuard::acquire(self.clone());
                    let weak_worker = Arc::downgrade(&worker);
                    self.inner.presenter.prompt_for_new_path(
                        &directory,
                        suggested_name.as_deref(),
                        Box::new(move |path| {
                            let _guard = dialog_guard;
                            if let Some(w) = weak_worker.upgrade() {
                                if !w.exited.load(Ordering::Acquire) {
                                    let _ = w.send(&ShellToWorker::PromptForNewPathResult {
                                        request_id,
                                        path,
                                    });
                                }
                            }
                        }),
                    );
                }
                WorkerToShell::RequestQuit if is_active => {
                    self.inner.shutdown.store(true, Ordering::SeqCst);
                    self.inner.presenter.request_quit();
                }
                _ => {}
            }
        }
        worker.exited.store(true, Ordering::Release);
        let _ = worker.reap_nonblocking();
        worker.cv.notify_all();
        if !self.inner.shutdown.load(Ordering::Acquire) {
            let was_active = self
                .inner
                .active_worker
                .lock()
                .as_ref()
                .is_some_and(|a| a.worker_id == worker.worker_id);
            if was_active {
                self.schedule_active_worker_crash_recovery(
                    worker.worker_id,
                    worker.version.clone(),
                );
            }
        }
    }

    fn schedule_active_worker_crash_recovery(&self, dead_worker_id: u64, crashed_version: String) {
        if self.inner.standby_worker.lock().is_some() {
            return;
        }
        {
            let mut st = self.inner.crash_recovery.lock();
            if st.in_progress {
                return;
            }
            st.in_progress = true;
        }
        let orch = self.clone();
        let spawn_res = thread::Builder::new()
            .name("shell-worker-recover".into())
            .spawn(move || {
                struct Guard(ShellOrchestrator);
                impl Drop for Guard {
                    fn drop(&mut self) {
                        self.0.inner.crash_recovery.lock().in_progress = false;
                    }
                }
                let _guard = Guard(orch.clone());
                let _swap_guard = orch.inner.hot_swap_lock.lock();
                if orch.inner.shutdown.load(Ordering::Acquire) {
                    return;
                }
                let dead_worker = {
                    let mut active = orch.inner.active_worker.lock();
                    if active
                        .as_ref()
                        .is_some_and(|a| a.worker_id == dead_worker_id)
                    {
                        if orch.inner.presenter.windows().is_empty() {
                            return;
                        }
                        active.take()
                    } else {
                        None
                    }
                };
                let Some(dead_worker) = dead_worker else {
                    return;
                };
                orch.cleanup_worker(dead_worker_id);
                dead_worker.kill_and_reap();

                let total_crashes = {
                    let mut st = orch.inner.crash_recovery.lock();
                    let now = Instant::now();
                    while st
                        .recent_crashes
                        .front()
                        .is_some_and(|(t, _)| now.duration_since(*t) > Duration::from_secs(60))
                    {
                        st.recent_crashes.pop_front();
                    }
                    st.recent_crashes.push_back((now, crashed_version.clone()));
                    st.recent_crashes.len()
                };
                if total_crashes > 6 {
                    eprintln!(
                        "[snaildock-shell] UI worker crashed {total_crashes} times in 60s; pausing auto-respawn"
                    );
                    return;
                }
                let backoff_ms = match total_crashes {
                    1 => 80,
                    2 => 250,
                    3 => 800,
                    _ => 2000,
                };
                thread::sleep(Duration::from_millis(backoff_ms));
                if orch.inner.shutdown.load(Ordering::Acquire) {
                    return;
                }

                // Prefer verified LKG / bundled worker when repeated crashes occur.
                let target = if total_crashes >= 2 {
                    orch.coordinator()
                        .and_then(|c| c.resolve_verified_lkg_worker())
                        .or_else(|| {
                            orch.inner
                                .cfg
                                .bundled_worker_fallback
                                .clone()
                                .map(|b| (b, orch.inner.cfg.shell_version.clone()))
                        })
                } else {
                    orch.inner.active_worker_spec.lock().clone()
                };
                let Some((worker_bin, ver)) = target else {
                    return;
                };
                let expected_gen = if orch.inner.cfg.cored_socket.is_some() {
                    let Some(cur) = orch.current_cored_generation() else {
                        return;
                    };
                    Some(cur)
                } else {
                    None
                };
                let respawn_tx = format!("respawn-{}-{}", std::process::id(), snaildock_sys::monotonic_ms());
                let Ok(gen_id) = orch.claim_cored_generation(
                    std::process::id(),
                    expected_gen,
                    Some(&respawn_tx),
                    1,
                ) else {
                    return;
                };
                if let Ok(new_worker) =
                    orch.spawn_worker_process(&worker_bin, &ver, WorkerRole::Active, gen_id)
                {
                    *orch.inner.active_worker.lock() = Some(Arc::clone(&new_worker));
                    *orch.inner.active_worker_spec.lock() = Some((worker_bin, ver));
                    if orch
                        .wait_for_first_frames(&new_worker, orch.inner.cfg.shadow_warmup_timeout)
                        .is_ok()
                    {
                        orch.present_all_windows_from_worker(&new_worker);
                        if let Some(coord) = orch.coordinator() {
                            let _ = new_worker.send_update_snapshot(coord.snapshot());
                        }
                    }
                }
            });
        if spawn_res.is_err() {
            self.inner.crash_recovery.lock().in_progress = false;
        }
    }
}

thread_local! {
    static DEFERRED_CTL_EXIT: std::cell::Cell<Option<Option<bool>>> = const { std::cell::Cell::new(None) };
}

fn with_deferred_ctl_exit<R>(f: impl FnOnce() -> R) -> (R, Option<bool>) {
    DEFERRED_CTL_EXIT.with(|cell| {
        let prev = cell.replace(Some(None));
        let out = f();
        let armed = cell.replace(prev).flatten();
        (out, armed)
    })
}

fn record_deferred_ctl_exit_if_active(fast_relay: bool) -> bool {
    DEFERRED_CTL_EXIT.with(|cell| match cell.get() {
        Some(_) => {
            cell.set(Some(Some(fast_relay)));
            true
        }
        None => false,
    })
}

fn write_ctl_response(writer: &mut UnixStream, resp: &ShellControlResponse) {
    if let Ok(b) = serde_json::to_vec(resp) {
        let _ = writer.write_all(&b);
        let _ = writer.write_all(b"\n");
        let _ = writer.flush();
    }
}

fn estimate_input_bytes(ev: &SequencedInputEvent) -> usize {
    match &ev.event {
        RemoteInputEvent::KeyDown { key, key_char, .. } => {
            64 + key.len() + key_char.as_ref().map_or(0, String::len)
        }
        RemoteInputEvent::Ime(snaildock_domain::RemoteImeEvent::SetMarkedText { text, .. })
        | RemoteInputEvent::Ime(snaildock_domain::RemoteImeEvent::InsertText { text }) => {
            64 + text.len()
        }
        RemoteInputEvent::MenuAction { action_id } => 64 + action_id.len(),
        _ => 64,
    }
}

fn describe_input_event(ev: &RemoteInputEvent) -> String {
    match ev {
        RemoteInputEvent::KeyDown { key, modifiers, .. } => {
            if modifiers.platform || modifiers.control || modifiers.alt {
                format!(
                    "shortcut(cmd={},ctrl={},alt={},key={key})",
                    modifiers.platform, modifiers.control, modifiers.alt
                )
            } else {
                format!("key_down({key})")
            }
        }
        RemoteInputEvent::KeyUp { key, .. } => format!("key_up({key})"),
        RemoteInputEvent::MouseDown { button, .. } => format!("mouse_down({button:?})"),
        RemoteInputEvent::MouseUp { button, .. } => format!("mouse_up({button:?})"),
        RemoteInputEvent::MenuAction { action_id } => format!("menu_action({action_id})"),
        RemoteInputEvent::CloseRequested => "close_requested".into(),
        RemoteInputEvent::Ime(snaildock_domain::RemoteImeEvent::InsertText { text }) => {
            format!("ime_insert_text(len={})", text.len())
        }
        _ => "side_effect_input".into(),
    }
}

struct ActiveDialogGuard(ShellOrchestrator);

impl ActiveDialogGuard {
    fn acquire(orch: ShellOrchestrator) -> Self {
        orch.inner.interaction.lock().active_file_dialogs += 1;
        Self(orch)
    }
}

impl Drop for ActiveDialogGuard {
    fn drop(&mut self) {
        let cleared = {
            let mut inter = self.0.inner.interaction.lock();
            let prev = inter.active_file_dialogs;
            inter.active_file_dialogs = prev.saturating_sub(1);
            prev > 0 && inter.active_file_dialogs == 0
        };
        if cleared {
            if let Some(coord) = self.0.coordinator() {
                coord.on_safe_point_changed();
            }
        }
    }
}

#[cfg(test)]
mod file_dialog_tests {
    use super::*;
    use std::sync::mpsc;

    type OpenPromptCall = (
        bool,
        bool,
        bool,
        Option<String>,
        Box<dyn FnOnce(Option<Vec<String>>) + Send + 'static>,
    );
    type SavePromptCall = (
        String,
        Option<String>,
        Box<dyn FnOnce(Option<String>) + Send + 'static>,
    );

    struct DialogTestPresenter {
        open_tx: Mutex<Option<mpsc::Sender<OpenPromptCall>>>,
        save_tx: Mutex<Option<mpsc::Sender<SavePromptCall>>>,
    }

    impl ShellPresenter for DialogTestPresenter {
        fn displays(&self) -> Vec<RemoteDisplayInfo> {
            vec![]
        }
        fn windows(&self) -> Vec<RemoteWindowDescriptor> {
            vec![]
        }
        fn present_surface(
            &self,
            _: u64,
            _: u64,
            _: Arc<SharedPixelSurface>,
            _: f32,
            _: f32,
            _: f32,
            _: u64,
            _: u64,
        ) {
        }
        fn update_ime_anchor(&self, _: u64, _: bool, _: f32, _: f32, _: f32, _: f32, _: bool) {}
        fn set_cursor(&self, _: RemoteCursorStyle) {}
        fn set_window_title(&self, _: u64, _: &str) {}
        fn open_window(
            &self,
            _: &str,
            _: &str,
            _: f32,
            _: f32,
            _: bool,
            _: bool,
        ) -> Result<RemoteWindowDescriptor> {
            bail!("unused in test")
        }
        fn close_window(&self, _: u64) {}
        fn window_action(&self, _: u64, _: RemoteWindowAction) {}
        fn sync_webview(&self, _: u64, _: bool, _: f32, _: f32, _: f32, _: f32, _: Option<&str>, _: bool) {}
        fn clipboard_write(&self, _: &str) {}
        fn haptic_feedback(&self) {}
        fn open_external_url(&self, _: &str) {}
        fn reveal_in_finder(&self, _: &str) {}
        fn request_quit(&self) {}

        fn prompt_for_paths(
            &self,
            files: bool,
            directories: bool,
            multiple: bool,
            prompt: Option<&str>,
            on_done: Box<dyn FnOnce(Option<Vec<String>>) + Send + 'static>,
        ) {
            if let Some(ref tx) = *self.open_tx.lock() {
                let _ = tx.send((
                    files,
                    directories,
                    multiple,
                    prompt.map(str::to_string),
                    on_done,
                ));
            } else {
                on_done(None);
            }
        }

        fn prompt_for_new_path(
            &self,
            directory: &str,
            suggested_name: Option<&str>,
            on_done: Box<dyn FnOnce(Option<String>) + Send + 'static>,
        ) {
            if let Some(ref tx) = *self.save_tx.lock() {
                let _ = tx.send((
                    directory.to_string(),
                    suggested_name.map(str::to_string),
                    on_done,
                ));
            } else {
                on_done(None);
            }
        }
    }

    #[test]
    fn prompt_for_paths_and_new_path_are_async_and_guard_safepoint() {
        let (open_tx, open_rx) = mpsc::channel();
        let (save_tx, save_rx) = mpsc::channel();
        let presenter = Arc::new(DialogTestPresenter {
            open_tx: Mutex::new(Some(open_tx)),
            save_tx: Mutex::new(Some(save_tx)),
        });
        let tmp = std::env::temp_dir().join(format!(
            "snaildock-shell-dialog-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let cfg = OrchestratorConfig {
            data_dir: tmp.clone(),
            prefer_iosurface: false,
            ..Default::default()
        };
        let orch = ShellOrchestrator::new(cfg, presenter);

        let (shell_sock, mut worker_sock) = UnixStream::pair().unwrap();
        let rx_stream = shell_sock.try_clone().unwrap();
        let dummy_child = Command::new("/usr/bin/true").spawn().unwrap();
        let now_inst = Instant::now();
        let worker = Arc::new(WorkerProcess {
            worker_id: 1,
            version: "0.1.7".into(),
            component_hash: "test".into(),
            supports_menus: true,
            supports_input_watermark_v2: true,
            supports_shadow_frame_gate_v2: true,
            supports_activity_report_v1: true,
            supports_update_snapshot_v2: true,
            child: Mutex::new(dummy_child),
            tx: Mutex::new(shell_sock),
            #[cfg(target_os = "macos")]
            mach_child_send_port: None,
            backing_kind: SurfaceBackingKind::ShmFd,
            first_frame_windows: Mutex::new(HashSet::new()),
            latest_frame_by_window: Mutex::new(HashMap::new()),
            ready_tokens: Mutex::new(HashMap::new()),
            authority_acks: Mutex::new(HashMap::new()),
            latest_activity: Mutex::new(None),
            activity_replies: Mutex::new(HashMap::new()),
            last_heartbeat_at: Mutex::new(now_inst),
            last_main_pong_at: Mutex::new(now_inst),
            last_main_pong_id: AtomicU64::new(0),
            last_applied_input_seq: AtomicU64::new(0),
            last_input_progress_at: Mutex::new(now_inst),
            input_tracker: Mutex::new(ContiguousInputTracker::default()),
            op_outcomes: Mutex::new(HashMap::new()),
            frame_count: AtomicU64::new(0),
            generation_id: AtomicU64::new(1),
            exited: AtomicBool::new(false),
            handoff_export: Mutex::new(None),
            cv: Condvar::new(),
            cv_lock: Mutex::new(()),
        });
        *orch.inner.active_worker.lock() = Some(Arc::clone(&worker));
        orch.inner.workers_by_id.lock().insert(1, Arc::clone(&worker));

        let orch_rx = orch.clone();
        let worker_rx = Arc::clone(&worker);
        let rx_thread = thread::spawn(move || {
            orch_rx.worker_rx_loop(worker_rx, rx_stream);
        });

        // 1) Request folder picker from worker.
        write_surface_frame(
            &mut worker_sock,
            &WorkerToShell::PromptForPaths {
                request_id: 7,
                files: false,
                directories: true,
                multiple: false,
                prompt: Some("选择已有项目文件夹".into()),
            },
        )
        .unwrap();

        let (files, dirs, multi, prompt, on_done) =
            open_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(!files);
        assert!(dirs);
        assert!(!multi);
        assert_eq!(prompt.as_deref(), Some("选择已有项目文件夹"));

        // While the dialog is open, safe-point must see an active dialog AND rx loop must stay non-blocking!
        assert_eq!(orch.inner.interaction.lock().active_file_dialogs, 1);
        write_surface_frame(
            &mut worker_sock,
            &WorkerToShell::MainThreadPong {
                probe_id: 42,
                frame_count: 99,
                last_applied_input_seq: 0,
                applied_seq_by_window: BTreeMap::new(),
            },
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while worker.last_main_pong_id.load(Ordering::Acquire) < 42 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(worker.last_main_pong_id.load(Ordering::Acquire), 42);

        // Complete the dialog asynchronously with a picked directory.
        on_done(Some(vec!["/Users/demo/projects/existing".into()]));
        let reply: ShellToWorker = read_surface_frame(&mut worker_sock, MAX_HSP_FRAME_BYTES)
            .unwrap()
            .unwrap();
        assert_eq!(
            reply,
            ShellToWorker::PromptForPathsResult {
                request_id: 7,
                paths: Some(vec!["/Users/demo/projects/existing".into()]),
            }
        );
        assert_eq!(orch.inner.interaction.lock().active_file_dialogs, 0);

        // 2) Verify PromptForNewPath cancel path too.
        write_surface_frame(
            &mut worker_sock,
            &WorkerToShell::PromptForNewPath {
                request_id: 8,
                directory: "/tmp".into(),
                suggested_name: Some("notes.md".into()),
            },
        )
        .unwrap();
        let (dir, name, on_save_done) = save_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(dir, "/tmp");
        assert_eq!(name.as_deref(), Some("notes.md"));
        assert_eq!(orch.inner.interaction.lock().active_file_dialogs, 1);
        on_save_done(None);
        let save_reply: ShellToWorker = read_surface_frame(&mut worker_sock, MAX_HSP_FRAME_BYTES)
            .unwrap()
            .unwrap();
        assert_eq!(
            save_reply,
            ShellToWorker::PromptForNewPathResult {
                request_id: 8,
                path: None,
            }
        );
        assert_eq!(orch.inner.interaction.lock().active_file_dialogs, 0);

        orch.inner.shutdown.store(true, Ordering::SeqCst);
        drop(worker_sock);
        let _ = rx_thread.join();
        let _ = fs::remove_dir_all(&tmp);
    }
}
