use std::collections::{HashMap, HashSet, VecDeque};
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
use snaildock_domain::{
    ComponentUpgradeStatus, HandoffEnvelope, ReleaseManifestV2, RemoteCursorStyle,
    RemoteDisplayInfo, RemoteInputEvent, RemoteMenu, RemoteWindowAction, RemoteWindowDescriptor,
    SequencedInputEvent, ShellControlRequest, ShellControlResponse, ShellToWorker,
    SurfaceBackingKind, UpdateTier, UpgradeOperation, UpgradeTransactionRecord, UpgradeTxState,
    WorkerRole, WorkerToShell, CORED_PROTOCOL_VERSION, HOST_SURFACE_PROTOCOL_VERSION,
    SHELL_ABI_VERSION, SHELL_CAP_HOT_UPDATE_V2, SHELL_CAP_MENUS_V1, SHELL_DEFAULT_CAPS,
};
use snaildock_runtime::CoredClient;
use snaildock_sys::{
    monotonic_ms, read_surface_frame, send_fds_with_payload, sync_staged_app_bundle_atomic,
    verify_manifest_with_trusted_keys, with_advisory_lock, write_surface_frame,
    PendingShellBundleSwap, ReleaseSlotStore, SharedPixelSurface, ShellRelaunchState,
};
use parking_lot::{Condvar, Mutex};

use crate::surface_pool::{WindowSwapchain, WorkerSurfacePool};

const MAX_HSP_FRAME_BYTES: usize = 32 * 1024 * 1024;
const MAX_BARRIER_BUFFER_EVENTS: usize = 4096;
const MAX_PROBATION_REPLAY_EVENTS: usize = 4096;

/// Presentation & OS-chrome callback interface implemented by Tier 1's macOS AppKit host
/// (and by a deterministic in-memory presenter for headless SLO & chaos tests).
pub trait ShellPresenter: Send + Sync + 'static {
    fn displays(&self) -> Vec<RemoteDisplayInfo>;
    fn windows(&self) -> Vec<RemoteWindowDescriptor>;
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
    fn request_quit(&self);
    /// Return true if any window is currently in macOS native fullscreen or Split View.
    fn any_window_native_fullscreen(&self) -> bool {
        self.windows()
            .iter()
            .any(|w| w.is_fullscreen && !w.is_borderless_fullscreen)
    }
    /// Return true if the macOS host application is currently active (frontmost).
    fn is_app_active(&self) -> bool {
        self.windows().iter().any(|w| w.is_active)
    }
    /// Capture the primary hosted window's placement, display UUID, and fullscreen state right
    /// before a Tier 1 Shell restart.
    fn capture_primary_window_relaunch_state(&self) -> Option<ShellRelaunchState> {
        None
    }
    /// Called when a rare `shell_required` update is deferred because the user is in fullscreen.
    fn notify_deferred_shell_update(&self, _version: &str) {}
}

#[derive(Debug, Clone)]
pub struct OrchestratorConfig {
    pub data_dir: PathBuf,
    pub shell_version: String,
    pub cored_socket: Option<PathBuf>,
    pub muxd_socket: Option<PathBuf>,
    pub prefer_iosurface: bool,
    pub probation_duration: Duration,
    pub heartbeat_stall_timeout: Duration,
    pub quiescence_idle_window: Duration,
    pub quiescence_max_wait: Duration,
    /// Optional target `.app` bundle override used by tests for APFS `RENAME_SWAP` verification.
    pub target_app_bundle_override: Option<PathBuf>,
    /// Bundled Tier 2 UI Worker binary used as fallback when auto-recovering from crashes.
    pub bundled_worker_fallback: Option<PathBuf>,
    /// Optional Unix control socket (`shell-ctl.sock`) for CLI/script upgrade, UI reload & status.
    pub shell_control_socket: Option<PathBuf>,
    /// True when this Shell instance was launched silently in the background (`open -g`).
    pub silent_relaunch: bool,
}

impl Default for OrchestratorConfig {
    fn default() -> Self {
        Self {
            data_dir: snaildock_sys::app_data_dir(),
            shell_version: env!("CARGO_PKG_VERSION").to_string(),
            cored_socket: None,
            muxd_socket: None,
            prefer_iosurface: cfg!(target_os = "macos"),
            probation_duration: Duration::from_secs(3),
            heartbeat_stall_timeout: Duration::from_millis(600),
            quiescence_idle_window: Duration::from_millis(150),
            quiescence_max_wait: Duration::from_secs(5),
            target_app_bundle_override: None,
            bundled_worker_fallback: None,
            shell_control_socket: None,
            silent_relaunch: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HotSwapOutcome {
    Committed {
        new_version: String,
        new_worker_id: u64,
        cutover_ms: u64,
        replayed_inputs: usize,
        shell_bundle_updated: bool,
        shell_relaunch_recommended: bool,
    },
    RolledBack {
        failed_version: String,
        restored_worker_id: u64,
        rollback_ms: u64,
        reason: String,
    },
    DeferredShellRequired {
        version: String,
        reason: String,
    },
}

struct WorkerProcess {
    worker_id: u64,
    version: String,
    supports_menus: bool,
    supports_hot_update_v2: bool,
    #[allow(dead_code)]
    role: WorkerRole,
    #[allow(dead_code)]
    generation_id: u64,
    child: Mutex<Child>,
    tx: Mutex<UnixStream>,
    #[cfg(target_os = "macos")]
    mach_child_send_port: Option<u32>,
    backing_kind: SurfaceBackingKind,
    first_frame_windows: Mutex<HashSet<u64>>,
    latest_frame_by_window: Mutex<HashMap<u64, (u8, u64, f32, f32, u64)>>,
    last_heartbeat_at: Mutex<Instant>,
    last_main_pong_at: Mutex<Instant>,
    last_main_pong_id: AtomicU64,
    last_applied_input_seq: AtomicU64,
    acked_op_ids: Mutex<HashSet<String>>,
    frame_count: AtomicU64,
    exited: AtomicBool,
    handoff_export: Mutex<Option<(u64, HandoffEnvelope)>>,
    cv: Condvar,
    cv_lock: Mutex<()>,
}

impl WorkerProcess {
    fn send(&self, msg: &ShellToWorker) -> Result<()> {
        let mut s = self.tx.lock();
        write_surface_frame(&mut *s, msg).context("write ShellToWorker frame")
    }

    fn pid(&self) -> u32 {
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

    fn is_alive(&self) -> bool {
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
    last_input_at: Option<Instant>,
    input_barrier_active: bool,
    barrier_buffer: VecDeque<SequencedInputEvent>,
    barrier_overflowed: bool,
    probation_replay_buffer: VecDeque<SequencedInputEvent>,
    probation_overflowed: bool,
    recording_probation_inputs: bool,
}

enum BundleSyncOutcome {
    NotApplicable,
    Synced { shell_binary_changed: bool },
    Failed(String),
}

/// Deferred Tier 1 Shell upgrade queued while user is in macOS Native Fullscreen / Split View.
#[derive(Debug, Clone)]
pub struct DeferredShellUpgrade {
    pub version: String,
    pub staging_app: PathBuf,
    pub target_app: PathBuf,
}

#[derive(Default)]
struct CrashRecoveryState {
    in_progress: bool,
    recent_crashes: VecDeque<(Instant, String)>,
}

struct OrchestratorInner {
    cfg: OrchestratorConfig,
    resolved_app_bundle: Option<PathBuf>,
    presenter: Arc<dyn ShellPresenter>,
    slots: ReleaseSlotStore,
    pool: Mutex<WorkerSurfacePool>,
    active_worker: Mutex<Option<Arc<WorkerProcess>>>,
    standby_worker: Mutex<Option<Arc<WorkerProcess>>>,
    active_worker_spec: Mutex<Option<(PathBuf, String)>>,
    crash_recovery: Mutex<CrashRecoveryState>,
    workers_by_id: Mutex<HashMap<u64, Arc<WorkerProcess>>>,
    interaction: Mutex<InteractionState>,
    next_worker_id: AtomicU64,
    next_input_seq: AtomicU64,
    next_resize_token: AtomicU64,
    next_probe_id: AtomicU64,
    hot_swap_lock: Mutex<()>,
    deferred_shell_upgrade: Mutex<Option<DeferredShellUpgrade>>,
    control_socket_bound: AtomicBool,
    pending_silent_launch_for_initial_worker: AtomicBool,
    shutdown: AtomicBool,
}

/// Core Tier 1 coordinator owning Worker lifecycle, isolated swapchains, micro-quiescence gate,
/// sequenced input barrier, 1-VSync cutover, 3s probation, and 16ms automatic rollback.
#[derive(Clone)]
pub struct ShellOrchestrator {
    inner: Arc<OrchestratorInner>,
}

impl ShellOrchestrator {
    pub fn new(cfg: OrchestratorConfig, presenter: Arc<dyn ShellPresenter>) -> Self {
        let silent_relaunch = cfg.silent_relaunch;
        let slots = ReleaseSlotStore::new(&cfg.data_dir);
        let resolved_app_bundle = cfg
            .target_app_bundle_override
            .clone()
            .or_else(snaildock_platform::current_app_bundle_path);
        let persisted_pending = slots
            .load_pending_shell_swap()
            .filter(|p| p.staging_app.is_dir())
            .map(|p| DeferredShellUpgrade {
                version: p.version,
                staging_app: p.staging_app,
                target_app: p.target_app,
            });
        Self {
            inner: Arc::new(OrchestratorInner {
                cfg,
                resolved_app_bundle,
                presenter,
                slots,
                pool: Mutex::new(WorkerSurfacePool::default()),
                active_worker: Mutex::new(None),
                standby_worker: Mutex::new(None),
                active_worker_spec: Mutex::new(None),
                crash_recovery: Mutex::new(CrashRecoveryState::default()),
                workers_by_id: Mutex::new(HashMap::new()),
                interaction: Mutex::new(InteractionState::default()),
                next_worker_id: AtomicU64::new(1),
                next_input_seq: AtomicU64::new(1),
                next_resize_token: AtomicU64::new(1),
                next_probe_id: AtomicU64::new(1),
                hot_swap_lock: Mutex::new(()),
                deferred_shell_upgrade: Mutex::new(persisted_pending),
                control_socket_bound: AtomicBool::new(false),
                pending_silent_launch_for_initial_worker: AtomicBool::new(silent_relaunch),
                shutdown: AtomicBool::new(false),
            }),
        }
    }

    pub fn release_store(&self) -> &ReleaseSlotStore {
        &self.inner.slots
    }

    pub fn active_worker_id(&self) -> Option<u64> {
        self.inner
            .active_worker
            .lock()
            .as_ref()
            .map(|w| w.worker_id)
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

    pub fn shell_control_socket(&self) -> Option<&Path> {
        self.inner.cfg.shell_control_socket.as_deref()
    }

    /// Start the Tier 1 Shell local control socket (`shell-ctl.sock`) so CLI scripts, local tools,
    /// and automated tests submit upgrades, UI reloads, restarts, and status queries exclusively
    /// through `ShellOrchestrator`.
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
        let _ = fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path).with_context(|| {
            self.inner.control_socket_bound.store(false, Ordering::Release);
            format!("bind shell control socket {}", sock_path.display())
        })?;
        let _ = fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600));
        listener.set_nonblocking(true)?;

        let orch = self.clone();
        thread::Builder::new()
            .name("shell-ctl-server".into())
            .spawn(move || {
                while !orch.inner.shutdown.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let _ = stream.set_nonblocking(false);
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
                let _ = fs::remove_file(&sock_path);
            })?;
        Ok(())
    }

    fn handle_control_connection(&self, stream: UnixStream) {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(120)));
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
                    message: format!("invalid ShellControlRequest JSON: {e}"),
                };
                if let Ok(b) = serde_json::to_vec(&resp) {
                    let _ = writer.write_all(&b);
                    let _ = writer.write_all(b"\n");
                    let _ = writer.flush();
                }
                return;
            }
        };
        let resp = self.handle_control_request(req);
        if let Ok(b) = serde_json::to_vec(&resp) {
            let _ = writer.write_all(&b);
            let _ = writer.write_all(b"\n");
            let _ = writer.flush();
        }
    }

    fn handle_control_request(&self, req: ShellControlRequest) -> ShellControlResponse {
        match req {
            ShellControlRequest::Status => ShellControlResponse::Status {
                shell_pid: std::process::id(),
                shell_version: self.inner.cfg.shell_version.clone(),
                shell_abi_version: SHELL_ABI_VERSION,
                protocol_version: HOST_SURFACE_PROTOCOL_VERSION,
                active_worker_id: self.active_worker_id(),
                active_worker_pid: self.active_worker_pid(),
                active_worker_version: self.active_worker_version(),
                deferred_shell_version: self
                    .deferred_shell_upgrade()
                    .map(|d| d.version),
                latest_tx: self.inner.slots.load_latest_transaction(),
            },
            ShellControlRequest::QueryTransaction { tx_id } => {
                if let Some(tx) = self.inner.slots.load_transaction(&tx_id) {
                    ShellControlResponse::TransactionResult { tx }
                } else {
                    ShellControlResponse::Error {
                        code: "not_found".into(),
                        message: format!("transaction {tx_id} not found"),
                    }
                }
            }
            ShellControlRequest::SubmitUpgrade {
                tx_id,
                slot_dir,
                force_fullscreen,
            } => {
                let tx_id = tx_id
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| format!("ctl-upd-{}-{}", std::process::id(), monotonic_ms()));
                let dir = PathBuf::from(&slot_dir);
                let manifest_path = dir.join("manifest.json");
                let sig_path = dir.join("manifest.sig");
                let manifest_bytes = match fs::read(&manifest_path) {
                    Ok(b) => b,
                    Err(e) => {
                        return ShellControlResponse::Error {
                            code: "missing_manifest".into(),
                            message: format!("failed to read {}: {e}", manifest_path.display()),
                        };
                    }
                };
                let sig_str = match fs::read_to_string(&sig_path) {
                    Ok(s) => s,
                    Err(e) => {
                        return ShellControlResponse::Error {
                            code: "missing_signature".into(),
                            message: format!("failed to read {}: {e}", sig_path.display()),
                        };
                    }
                };
                if let Err(e) = verify_manifest_with_trusted_keys(&manifest_bytes, &sig_str) {
                    return ShellControlResponse::Error {
                        code: "invalid_signature".into(),
                        message: format!("Ed25519 manifest signature rejected: {e}"),
                    };
                }
                let manifest: ReleaseManifestV2 = match serde_json::from_slice(&manifest_bytes) {
                    Ok(m) => m,
                    Err(e) => {
                        return ShellControlResponse::Error {
                            code: "invalid_manifest".into(),
                            message: format!("failed to parse ReleaseManifestV2: {e}"),
                        };
                    }
                };
                let slot_name = dir
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_else(|| manifest.version.clone());
                match self.execute_hot_upgrade_with_tx(
                    &tx_id,
                    &manifest,
                    &slot_name,
                    &dir,
                    force_fullscreen,
                ) {
                    Ok(tx) => ShellControlResponse::TransactionResult { tx },
                    Err(e) => ShellControlResponse::Error {
                        code: "upgrade_failed".into(),
                        message: e.to_string(),
                    },
                }
            }
            ShellControlRequest::ReloadUi { tx_id } => {
                let tx_id = tx_id
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| {
                        format!("ctl-reload-{}-{}", std::process::id(), monotonic_ms())
                    });
                match self.execute_ui_reload(&tx_id) {
                    Ok(tx) => ShellControlResponse::TransactionResult { tx },
                    Err(e) => ShellControlResponse::Error {
                        code: "reload_failed".into(),
                        message: e.to_string(),
                    },
                }
            }
            ShellControlRequest::RestartShell { tx_id, target_app } => {
                let tx_id = tx_id
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| {
                        format!("ctl-restart-{}-{}", std::process::id(), monotonic_ms())
                    });
                let target = target_app.as_deref().map(Path::new);
                match self.execute_app_restart(&tx_id, target) {
                    Ok(tx) => ShellControlResponse::TransactionResult { tx },
                    Err(e) => ShellControlResponse::Error {
                        code: "restart_failed".into(),
                        message: e.to_string(),
                    },
                }
            }
        }
    }

    pub fn active_surface_count(&self) -> usize {
        self.inner.pool.lock().active_surface_count()
    }

    pub fn deferred_shell_upgrade(&self) -> Option<DeferredShellUpgrade> {
        self.inner.deferred_shell_upgrade.lock().clone()
    }

    /// Boot the initial Active Tier 2 UI Worker and allocate surface swapchains for all open windows.
    pub fn start_initial_worker(&self, worker_binary: &Path, version: &str) -> Result<u64> {
        let gen_id = self.claim_cored_generation(std::process::id(), 1)?;
        let worker = self.spawn_worker_process(worker_binary, version, WorkerRole::Active, gen_id)?;
        let wid = worker.worker_id;
        *self.inner.active_worker.lock() = Some(Arc::clone(&worker));
        *self.inner.active_worker_spec.lock() =
            Some((worker_binary.to_path_buf(), version.to_string()));
        self.wait_for_first_frames(&worker, Duration::from_secs(6))?;
        self.present_all_windows_from_worker(&worker);
        Ok(wid)
    }

    /// Forward an input event from Tier 1's `NSView` to the active Worker with monotonic sequencing
    /// and automatic buffering during the <10ms cutover barrier and 3s probation rollback window.
    pub fn dispatch_input(&self, window_id: u64, event: RemoteInputEvent) -> u64 {
        let seq = self.inner.next_input_seq.fetch_add(1, Ordering::AcqRel);
        let ev = SequencedInputEvent {
            input_seq: seq,
            window_id,
            event,
        };
        let mut send_now = true;
        {
            let mut inter = self.inner.interaction.lock();
            inter.last_input_at = Some(Instant::now());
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
            if inter.input_barrier_active {
                if inter.barrier_buffer.len() < MAX_BARRIER_BUFFER_EVENTS {
                    inter.barrier_buffer.push_back(ev.clone());
                } else {
                    inter.barrier_overflowed = true;
                }
                send_now = false;
            } else if inter.recording_probation_inputs {
                if inter.probation_replay_buffer.len() < MAX_PROBATION_REPLAY_EVENTS {
                    inter.probation_replay_buffer.push_back(ev.clone());
                } else {
                    inter.probation_overflowed = true;
                }
            }
        }
        if send_now {
            if let Some(active) = self.inner.active_worker.lock().clone() {
                let _ = active.send(&ShellToWorker::Input(ev));
            }
        }
        seq
    }

    /// Forward a native macOS menu bar item click from Tier 1 `NSMenu` to the active Worker.
    pub fn dispatch_menu_action(&self, action_id: u32) {
        if let Some(active) = self.inner.active_worker.lock().clone() {
            if active.supports_menus {
                let _ = active.send(&ShellToWorker::InvokeMenuAction { action_id });
            }
        }
    }

    /// Update mouse-down / IME marked state explicitly (called by AppKit `NSTextInputClient`).
    pub fn set_ime_marked_active(&self, marked: bool) {
        self.inner.interaction.lock().ime_has_marked_text = marked;
    }

    /// Notify active worker of a window resize using 128px bucketed surface allocation; returns
    /// the assigned `resize_token` so Tier 1 can optionally wait up to 8ms for synchronized commit.
    pub fn notify_window_resized(
        &self,
        window_id: u64,
        logical_width: f32,
        logical_height: f32,
        scale_factor: f32,
        is_live_resize: bool,
    ) -> Result<u64> {
        let token = self.inner.next_resize_token.fetch_add(1, Ordering::AcqRel);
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

    /// Drive a VSync frame tick to the currently active worker.
    pub fn notify_vsync(&self, window_id: u64, vsync_ns: u64) {
        if let Some(active) = self.inner.active_worker.lock().clone() {
            let _ = active.send(&ShellToWorker::RequestFrame {
                window_id,
                vsync_ns,
            });
        }
    }

    /// Opportunistically apply any deferred `shell_required` or previously failed `.app` bundle
    /// swap once all windows have exited macOS Native Fullscreen. Idempotent across restarts.
    pub fn recover_pending_shell_bundle_swap(&self) -> Result<Option<String>> {
        if self.inner.presenter.any_window_native_fullscreen() {
            return Ok(None);
        }
        let deferred_opt = self.inner.deferred_shell_upgrade.lock().clone().or_else(|| {
            self.inner
                .slots
                .load_pending_shell_swap()
                .map(|p| DeferredShellUpgrade {
                    version: p.version,
                    staging_app: p.staging_app,
                    target_app: p.target_app,
                })
        });
        let Some(deferred) = deferred_opt else {
            return Ok(None);
        };
        if !deferred.staging_app.is_dir() {
            *self.inner.deferred_shell_upgrade.lock() = None;
            self.inner.slots.clear_pending_shell_swap();
            return Ok(None);
        }
        let lock_path = self.inner.cfg.data_dir.join("releases/shell-bundle-sync.lock");
        with_advisory_lock(&lock_path, || {
            if !deferred.staging_app.is_dir() {
                return Ok(());
            }
            let _ = sync_staged_app_bundle_atomic(&deferred.staging_app, &deferred.target_app)?;
            Ok(())
        })?;
        *self.inner.deferred_shell_upgrade.lock() = None;
        self.inner.slots.clear_pending_shell_swap();
        Ok(Some(deferred.version))
    }

    /// Opportunistically apply any deferred `shell_required` `.app` bundle swap once all windows
    /// have exited macOS Native Fullscreen. Returns the swapped version if an upgrade ran.
    pub fn on_exited_native_fullscreen(&self) -> Option<String> {
        match self.recover_pending_shell_bundle_swap() {
            Ok(v) => v,
            Err(err) => {
                eprintln!("[snaildock-shell] deferred shell bundle swap failed (kept pending): {err}");
                None
            }
        }
    }

    fn new_tx_record(
        &self,
        tx_id: &str,
        operation: UpgradeOperation,
        to_version: &str,
        target_slot: Option<String>,
    ) -> UpgradeTransactionRecord {
        let active_state = self.inner.slots.load_active_state();
        UpgradeTransactionRecord {
            tx_id: tx_id.to_string(),
            operation,
            state: UpgradeTxState::Pending,
            shell_pid: std::process::id(),
            shell_version: self.inner.cfg.shell_version.clone(),
            from_version: self
                .active_worker_version()
                .unwrap_or_else(|| self.inner.cfg.shell_version.clone()),
            to_version: to_version.to_string(),
            source_slot: active_state.active_slot,
            target_slot,
            old_worker_pid: self.active_worker_pid(),
            updated_at_epoch: chrono::Utc::now().timestamp(),
            updated_at_mono_ms: monotonic_ms(),
            ..Default::default()
        }
    }

    fn persist_tx(&self, tx: &mut UpgradeTransactionRecord, state: UpgradeTxState) {
        tx.state = state;
        tx.updated_at_epoch = chrono::Utc::now().timestamp();
        tx.updated_at_mono_ms = monotonic_ms();
        let _ = self.inner.slots.save_transaction(tx);
    }

    /// Execute a version hot-upgrade with durable transaction logging (`transactions/<tx_id>.json`
    /// + `last_upgrade_result.json`), full slot integrity check, verified Tier 3a/3b upgrades,
    /// main-thread probation probing, side-effect-safe rollback, and safe commit ordering.
    pub fn execute_hot_upgrade_with_tx(
        &self,
        tx_id: &str,
        manifest: &ReleaseManifestV2,
        slot_name: &str,
        slot_dir: &Path,
        force_even_if_shell_fullscreen: bool,
    ) -> Result<UpgradeTransactionRecord> {
        let (tx, _) = self.execute_hot_upgrade_inner(
            tx_id,
            manifest,
            slot_name,
            slot_dir,
            force_even_if_shell_fullscreen,
        )?;
        Ok(tx)
    }

    /// Execute a same-version Tier 2 UI Worker reload through the exact Shadow -> Micro-Quiescence
    /// -> Input Barrier -> 1-VSync Flip -> Probation pipeline without touching Shell PID, NSWindow,
    /// `muxd`, `cored`, `active_release.json`, blacklist, or the on-disk `.app` bundle.
    pub fn execute_ui_reload(&self, tx_id: &str) -> Result<UpgradeTransactionRecord> {
        let _swap_guard = self.inner.hot_swap_lock.lock();
        let (worker_bin, version) = self
            .inner
            .active_worker_spec
            .lock()
            .clone()
            .ok_or_else(|| anyhow::anyhow!("no active UI worker spec available for reload"))?;
        ensure!(
            worker_bin.is_file(),
            "active UI worker binary missing at {}",
            worker_bin.display()
        );
        let mut tx = self.new_tx_record(tx_id, UpgradeOperation::ReloadUi, &version, None);
        self.persist_tx(&mut tx, UpgradeTxState::Verified);
        let _ = self.run_worker_swap_locked(&mut tx, &worker_bin, &version, None)?;
        Ok(tx)
    }

    /// Execute an explicit Tier 1 Shell restart preserving `snaildock-muxd` PTYs and `snaildock-cored`.
    pub fn execute_app_restart(
        &self,
        tx_id: &str,
        target_app_override: Option<&Path>,
    ) -> Result<UpgradeTransactionRecord> {
        self.execute_app_restart_with_options(tx_id, target_app_override, false)
    }

    /// Execute a Tier 1 Shell restart with optional `silent: true` background relaunch (`open -g`).
    ///
    /// When `silent` is true, performs a final main-thread `NSApplication.isActive` check so a
    /// last-millisecond user focus switch aborts cleanly instead of interrupting foreground work.
    pub fn execute_app_restart_with_options(
        &self,
        tx_id: &str,
        target_app_override: Option<&Path>,
        silent: bool,
    ) -> Result<UpgradeTransactionRecord> {
        let _swap_guard = self.inner.hot_swap_lock.lock();
        if silent && self.inner.presenter.is_app_active() {
            bail!("aborted silent shell restart because app became active");
        }
        let target_app = target_app_override
            .map(Path::to_path_buf)
            .or_else(|| self.inner.resolved_app_bundle.clone())
            .or_else(|| {
                let def = PathBuf::from("/Applications/SnailDock.app");
                def.join("Contents/MacOS/snaildock").is_file().then_some(def)
            })
            .filter(|p| p.is_dir())
            .ok_or_else(|| anyhow::anyhow!("cannot locate .app bundle for shell restart"))?;

        let target_ver = snaildock_sys::read_app_bundle_version(&target_app);
        let mut relaunch_state = self
            .inner
            .presenter
            .capture_primary_window_relaunch_state()
            .unwrap_or_default();
        relaunch_state.silent = silent;
        relaunch_state.target_version = target_ver;
        relaunch_state.created_at_epoch = chrono::Utc::now().timestamp();
        let _ = self.inner.slots.save_shell_relaunch_state(&relaunch_state);

        let mut tx = self.new_tx_record(
            tx_id,
            UpgradeOperation::RestartShell,
            &self.inner.cfg.shell_version,
            None,
        );
        self.persist_tx(&mut tx, UpgradeTxState::Committing);

        if let Some(ref mux_sock) = self.inner.cfg.muxd_socket {
            if let Ok(cli) =
                snaildock_terminal::MuxClient::connect(mux_sock, &self.inner.cfg.shell_version)
            {
                let _ = cli.notify_client_detach("shell-restart", 300);
            }
        }

        snaildock_platform::spawn_detached_app_relaunch_after_pid_with_options(
            &target_app,
            std::process::id(),
            silent,
        )?;

        self.persist_tx(&mut tx, UpgradeTxState::Committed);
        let _ = self.inner.slots.record_hot_upgrade_result_full(
            Some(tx_id.to_string()),
            Some("restart_shell".into()),
            &self.inner.cfg.shell_version,
            "committed",
            None,
            false,
            false,
        );

        self.inner.shutdown.store(true, Ordering::SeqCst);
        self.stop_all_workers_only();
        self.inner.presenter.request_quit();
        Ok(tx)
    }

    /// Execute a full imperceptible hot-upgrade to a new release (verified Ed25519 manifest +
    /// immutable slot + verified Tier 3a/3b live upgrades + Shadow Tier 2 warmup + Micro-Quiescence
    /// + Sequenced Input Barrier + 1-VSync Flip + Probation with <16ms automatic rollback).
    pub fn execute_hot_upgrade(
        &self,
        manifest: &ReleaseManifestV2,
        slot_name: &str,
        slot_dir: &Path,
        force_even_if_shell_fullscreen: bool,
    ) -> Result<HotSwapOutcome> {
        let tx_id = format!("upd-{}-{}", std::process::id(), monotonic_ms());
        let (_, outcome) = self.execute_hot_upgrade_inner(
            &tx_id,
            manifest,
            slot_name,
            slot_dir,
            force_even_if_shell_fullscreen,
        )?;
        Ok(outcome)
    }

    fn execute_hot_upgrade_inner(
        &self,
        tx_id: &str,
        manifest: &ReleaseManifestV2,
        slot_name: &str,
        slot_dir: &Path,
        force_even_if_shell_fullscreen: bool,
    ) -> Result<(UpgradeTransactionRecord, HotSwapOutcome)> {
        let _swap_guard = self.inner.hot_swap_lock.lock();
        let mut tx = self.new_tx_record(
            tx_id,
            UpgradeOperation::UpgradeVersion,
            &manifest.version,
            Some(slot_name.to_string()),
        );
        self.persist_tx(&mut tx, UpgradeTxState::Pending);

        let fail_tx = |tx: &mut UpgradeTransactionRecord, err: anyhow::Error| -> anyhow::Error {
            let msg = err.to_string();
            tx.error = Some(msg.clone());
            self.persist_tx(tx, UpgradeTxState::Failed);
            let _ = self.inner.slots.record_hot_upgrade_result_full(
                Some(tx.tx_id.clone()),
                Some("upgrade_version".into()),
                &tx.to_version,
                "failed",
                Some(msg),
                false,
                false,
            );
            err
        };

        if self.inner.slots.is_blacklisted(&manifest.version) {
            return Err(fail_tx(
                &mut tx,
                anyhow::anyhow!("refusing hot-upgrade to blacklisted version {}", manifest.version),
            ));
        }

        // 0. Re-verify immutable slot Ed25519 signature + binary SHA-256 digests BEFORE launching anything!
        let (verified_manifest, _) = match self.inner.slots.verify_slot_integrity(slot_dir) {
            Ok(v) => v,
            Err(e) => return Err(fail_tx(&mut tx, e)),
        };
        if verified_manifest.version != manifest.version {
            return Err(fail_tx(
                &mut tx,
                anyhow::anyhow!(
                    "slot manifest version '{}' does not match requested version '{}'",
                    verified_manifest.version,
                    manifest.version
                ),
            ));
        }
        self.persist_tx(&mut tx, UpgradeTxState::Verified);

        // 1. Check effective update tier against this Tier 1 Shell.
        let tier = verified_manifest
            .effective_tier_for_shell(&self.inner.cfg.shell_version, SHELL_ABI_VERSION);
        if tier == UpdateTier::ShellRequired {
            let target_app = self
                .inner
                .resolved_app_bundle
                .clone()
                .unwrap_or_else(|| PathBuf::from("/Applications/SnailDock.app"));
            let staging_app = slot_dir.join("SnailDock.app");
            if self.inner.presenter.any_window_native_fullscreen() && !force_even_if_shell_fullscreen
            {
                let pending = PendingShellBundleSwap {
                    tx_id: tx_id.to_string(),
                    version: verified_manifest.version.clone(),
                    slot_name: slot_name.to_string(),
                    staging_app: staging_app.clone(),
                    target_app: target_app.clone(),
                    shell_required: true,
                    created_at_epoch: chrono::Utc::now().timestamp(),
                };
                let _ = self.inner.slots.save_pending_shell_swap(&pending);
                *self.inner.deferred_shell_upgrade.lock() = Some(DeferredShellUpgrade {
                    version: verified_manifest.version.clone(),
                    staging_app,
                    target_app,
                });
                self.inner
                    .presenter
                    .notify_deferred_shell_update(&verified_manifest.version);
                let reason =
                    "active native fullscreen window detected; deferred until fullscreen exit"
                        .to_string();
                tx.error = Some(reason.clone());
                self.persist_tx(&mut tx, UpgradeTxState::DeferredShellRequired);
                let _ = self.inner.slots.record_hot_upgrade_result_full(
                    Some(tx_id.to_string()),
                    Some("upgrade_version".into()),
                    &verified_manifest.version,
                    "deferred_shell_required",
                    Some(reason.clone()),
                    false,
                    false,
                );
                return Ok((
                    tx,
                    HotSwapOutcome::DeferredShellRequired {
                        version: verified_manifest.version,
                        reason,
                    },
                ));
            }
            if staging_app.is_dir() && target_app.is_dir() {
                let lock_path = self.inner.cfg.data_dir.join("releases/shell-bundle-sync.lock");
                let swap_res = with_advisory_lock(&lock_path, || {
                    sync_staged_app_bundle_atomic(&staging_app, &target_app)
                });
                if let Err(err) = swap_res {
                    let pending = PendingShellBundleSwap {
                        tx_id: tx_id.to_string(),
                        version: verified_manifest.version.clone(),
                        slot_name: slot_name.to_string(),
                        staging_app,
                        target_app,
                        shell_required: true,
                        created_at_epoch: chrono::Utc::now().timestamp(),
                    };
                    let _ = self.inner.slots.save_pending_shell_swap(&pending);
                    return Err(fail_tx(
                        &mut tx,
                        err.context("shell_required atomic .app bundle swap failed"),
                    ));
                }
                self.inner.slots.clear_pending_shell_swap();
                tx.shell_bundle_updated = true;
                tx.shell_relaunch_recommended = true;
            }
            let reason = "shell_required bundle swapped; ready for shell relaunch".to_string();
            tx.error = Some(reason.clone());
            self.persist_tx(&mut tx, UpgradeTxState::DeferredShellRequired);
            let _ = self.inner.slots.record_hot_upgrade_result_full(
                Some(tx_id.to_string()),
                Some("upgrade_version".into()),
                &verified_manifest.version,
                "deferred_shell_required",
                Some(reason.clone()),
                tx.shell_bundle_updated,
                tx.shell_relaunch_recommended,
            );
            return Ok((
                tx,
                HotSwapOutcome::DeferredShellRequired {
                    version: verified_manifest.version,
                    reason,
                },
            ));
        }

        // 2. Live-upgrade AND verify Tier 3a (`muxd`) & Tier 3b (`cored`) FIRST if present in the slot!
        self.persist_tx(&mut tx, UpgradeTxState::UpgradingDaemons);
        let muxd_cand = slot_dir.join("snaildock-muxd");
        if muxd_cand.is_file() {
            if let Some(ref mux_sock) = self.inner.cfg.muxd_socket {
                match self.upgrade_and_verify_muxd(&muxd_cand, mux_sock, &verified_manifest) {
                    Ok(comp) => tx.components.push(comp),
                    Err((comp, err)) => {
                        tx.components.push(comp);
                        return Err(fail_tx(&mut tx, err));
                    }
                }
            } else {
                tx.components.push(ComponentUpgradeStatus {
                    name: "muxd".into(),
                    attempted: false,
                    upgraded: false,
                    skipped_reason: Some("no muxd_socket configured".into()),
                    ..Default::default()
                });
            }
        }
        let cored_cand = slot_dir.join("snaildock-cored");
        if cored_cand.is_file() {
            if let Some(ref cored_sock) = self.inner.cfg.cored_socket {
                match self.upgrade_and_verify_cored(&cored_cand, cored_sock, &verified_manifest) {
                    Ok(comp) => tx.components.push(comp),
                    Err((comp, err)) => {
                        tx.components.push(comp);
                        return Err(fail_tx(&mut tx, err));
                    }
                }
            } else {
                tx.components.push(ComponentUpgradeStatus {
                    name: "cored".into(),
                    attempted: false,
                    upgraded: false,
                    skipped_reason: Some("no cored_socket configured".into()),
                    ..Default::default()
                });
            }
        }

        // 3. Execute verified Tier 2 UI Worker Shadow -> Quiescence -> Barrier -> Flip -> Probation -> Commit!
        let worker_bin = slot_dir.join("snaildock-ui-worker");
        if !worker_bin.is_file() {
            return Err(fail_tx(
                &mut tx,
                anyhow::anyhow!(
                    "release slot {} missing snaildock-ui-worker binary",
                    slot_dir.display()
                ),
            ));
        }
        let outcome = self.run_worker_swap_locked(
            &mut tx,
            &worker_bin,
            &verified_manifest.version,
            Some((slot_name, slot_dir)),
        )?;
        Ok((tx, outcome))
    }

    fn upgrade_and_verify_muxd(
        &self,
        muxd_cand: &Path,
        mux_sock: &Path,
        manifest: &ReleaseManifestV2,
    ) -> std::result::Result<ComponentUpgradeStatus, (ComponentUpgradeStatus, anyhow::Error)> {
        let mut comp = ComponentUpgradeStatus {
            name: "muxd".into(),
            attempted: true,
            ..Default::default()
        };
        let cli = match snaildock_terminal::MuxClient::connect(mux_sock, &self.inner.cfg.shell_version) {
            Ok(c) => c,
            Err(e) => {
                comp.error = Some(format!("connect muxd before upgrade: {e}"));
                return Err((comp, e.context("connect muxd before upgrade")));
            }
        };
        let before = match cli.ping_detailed() {
            Ok(p) => p,
            Err(e) => {
                comp.error = Some(format!("ping muxd before upgrade: {e}"));
                return Err((comp, e.context("ping muxd before upgrade")));
            }
        };
        comp.old_pid = Some(before.daemon_pid);
        comp.old_version = Some(before.daemon_version.clone());
        let live_sessions_before: HashMap<String, i32> = cli
            .list_sessions()
            .unwrap_or_default()
            .into_iter()
            .filter(|s| !s.exited)
            .map(|s| (s.session_id, s.child_pid))
            .collect();

        if let Err(e) = cli.hot_exec_upgrade(muxd_cand, Some(&manifest.version)) {
            comp.error = Some(format!("muxd hot_exec_upgrade RPC rejected: {e}"));
            return Err((comp, e));
        }
        drop(cli);

        let dl = Instant::now() + Duration::from_secs(4);
        let mut last_err = String::from("timed out waiting for muxd post-exec verification");
        while Instant::now() < dl {
            thread::sleep(Duration::from_millis(25));
            let Ok(reconn) =
                snaildock_terminal::MuxClient::connect(mux_sock, &self.inner.cfg.shell_version)
            else {
                continue;
            };
            let Ok(after) = reconn.ping_detailed() else {
                continue;
            };
            if after.exec_generation <= before.exec_generation {
                last_err = format!(
                    "muxd exec_generation did not advance (before={}, after={})",
                    before.exec_generation, after.exec_generation
                );
                continue;
            }
            if after.daemon_pid != before.daemon_pid {
                let err = anyhow::anyhow!(
                    "muxd PID changed unexpectedly across in-place execv (before={}, after={})",
                    before.daemon_pid,
                    after.daemon_pid
                );
                comp.error = Some(err.to_string());
                return Err((comp, err));
            }
            if after.daemon_version != manifest.version {
                let err = anyhow::anyhow!(
                    "muxd version mismatch after execv: expected '{}', got '{}'",
                    manifest.version,
                    after.daemon_version
                );
                comp.error = Some(err.to_string());
                return Err((comp, err));
            }
            if after.protocol_version < manifest.min_muxd_protocol {
                let err = anyhow::anyhow!(
                    "muxd protocol v{} below required min_muxd_protocol v{}",
                    after.protocol_version,
                    manifest.min_muxd_protocol
                );
                comp.error = Some(err.to_string());
                return Err((comp, err));
            }
            let sessions_after: HashMap<String, i32> = reconn
                .list_sessions()
                .unwrap_or_default()
                .into_iter()
                .map(|s| (s.session_id, s.child_pid))
                .collect();
            for (sid, child_pid) in &live_sessions_before {
                if sessions_after.get(sid) != Some(child_pid) {
                    let err = anyhow::anyhow!(
                        "muxd lost live PTY session '{sid}' (child_pid={child_pid}) across execv"
                    );
                    comp.error = Some(err.to_string());
                    return Err((comp, err));
                }
            }
            comp.upgraded = true;
            comp.new_pid = Some(after.daemon_pid);
            comp.new_version = Some(after.daemon_version);
            comp.protocol_version = Some(after.protocol_version);
            return Ok(comp);
        }
        comp.error = Some(last_err.clone());
        Err((comp, anyhow::anyhow!(last_err)))
    }

    fn upgrade_and_verify_cored(
        &self,
        cored_cand: &Path,
        cored_sock: &Path,
        manifest: &ReleaseManifestV2,
    ) -> std::result::Result<ComponentUpgradeStatus, (ComponentUpgradeStatus, anyhow::Error)> {
        let mut comp = ComponentUpgradeStatus {
            name: "cored".into(),
            attempted: true,
            ..Default::default()
        };
        let cli = CoredClient::new(cored_sock.to_path_buf());
        let before = match cli.ping_detailed() {
            Ok(p) => p,
            Err(e) => {
                comp.error = Some(format!("ping cored before upgrade: {e}"));
                return Err((comp, e.context("ping cored before upgrade")));
            }
        };
        comp.old_pid = Some(before.daemon_pid);
        comp.old_version = Some(before.daemon_version.clone());

        let (old_pid, new_pid, media_port) =
            match cli.blue_green_upgrade(cored_cand, Some(&manifest.version)) {
                Ok(v) => v,
                Err(e) => {
                    comp.error = Some(format!("cored blue_green_upgrade failed: {e}"));
                    return Err((comp, e));
                }
            };
        if new_pid == old_pid || new_pid == before.daemon_pid {
            let err = anyhow::anyhow!(
                "cored blue-green upgrade did not switch to a new daemon PID (before={}, reported={new_pid})",
                before.daemon_pid
            );
            comp.error = Some(err.to_string());
            return Err((comp, err));
        }
        if media_port != before.media_port {
            let err = anyhow::anyhow!(
                "cored media port changed across SCM_RIGHTS handoff ({} -> {media_port})",
                before.media_port
            );
            comp.error = Some(err.to_string());
            return Err((comp, err));
        }

        let dl = Instant::now() + Duration::from_secs(4);
        let mut last_err = String::from("timed out verifying new cored instance on rpc socket");
        while Instant::now() < dl {
            match cli.ping_detailed() {
                Ok(after) if after.daemon_pid == new_pid => {
                    if after.daemon_version != manifest.version {
                        let err = anyhow::anyhow!(
                            "cored version mismatch after blue-green handoff: expected '{}', got '{}'",
                            manifest.version,
                            after.daemon_version
                        );
                        comp.error = Some(err.to_string());
                        return Err((comp, err));
                    }
                    if after.protocol_version != CORED_PROTOCOL_VERSION {
                        let err = anyhow::anyhow!(
                            "cored protocol version mismatch after handoff: expected {CORED_PROTOCOL_VERSION}, got {}",
                            after.protocol_version
                        );
                        comp.error = Some(err.to_string());
                        return Err((comp, err));
                    }
                    if after.media_port != before.media_port {
                        let err = anyhow::anyhow!(
                            "cored post-handoff media port drifted ({} -> {})",
                            before.media_port,
                            after.media_port
                        );
                        comp.error = Some(err.to_string());
                        return Err((comp, err));
                    }
                    if after.active_generation < before.active_generation {
                        let err = anyhow::anyhow!(
                            "cored active_generation regressed ({} -> {})",
                            before.active_generation,
                            after.active_generation
                        );
                        comp.error = Some(err.to_string());
                        return Err((comp, err));
                    }
                    comp.upgraded = true;
                    comp.new_pid = Some(after.daemon_pid);
                    comp.new_version = Some(after.daemon_version);
                    comp.protocol_version = Some(after.protocol_version);
                    return Ok(comp);
                }
                Ok(other) => {
                    last_err = format!(
                        "cored rpc still answered by old pid={} (waiting for new_pid={new_pid})",
                        other.daemon_pid
                    );
                }
                Err(e) => {
                    last_err = format!("cored post-handoff ping error: {e}");
                }
            }
            thread::sleep(Duration::from_millis(20));
        }
        comp.error = Some(last_err.clone());
        Err((comp, anyhow::anyhow!(last_err)))
    }

    fn run_worker_swap_locked(
        &self,
        tx: &mut UpgradeTransactionRecord,
        worker_bin: &Path,
        target_version: &str,
        slot_ctx: Option<(&str, &Path)>,
    ) -> Result<HotSwapOutcome> {
        let op_str = match tx.operation {
            UpgradeOperation::UpgradeVersion => "upgrade_version",
            UpgradeOperation::ReloadUi => "reload_ui",
            UpgradeOperation::RestartShell => "restart_shell",
        };
        let old_worker = self.inner.active_worker.lock().clone();
        let mut worker_comp = ComponentUpgradeStatus {
            name: "ui_worker".into(),
            attempted: true,
            old_pid: old_worker.as_ref().map(|w| w.pid()),
            old_version: old_worker.as_ref().map(|w| w.version.clone()),
            ..Default::default()
        };

        self.persist_tx(tx, UpgradeTxState::WarmingShadow);
        let candidate = match self.spawn_worker_process(
            worker_bin,
            target_version,
            WorkerRole::Shadow,
            0,
        ) {
            Ok(w) => w,
            Err(err) => {
                if let Some((_, slot_dir)) = slot_ctx {
                    let _ = fs::remove_dir_all(slot_dir.join("SnailDock.app"));
                    let _ = self
                        .inner
                        .slots
                        .blacklist_version(target_version, &format!("boot failed: {err}"));
                }
                worker_comp.error = Some(err.to_string());
                tx.components.push(worker_comp);
                tx.error = Some(err.to_string());
                self.persist_tx(tx, UpgradeTxState::Failed);
                let _ = self.inner.slots.record_hot_upgrade_result_full(
                    Some(tx.tx_id.clone()),
                    Some(op_str.into()),
                    target_version,
                    "failed",
                    Some(err.to_string()),
                    false,
                    false,
                );
                return Err(err);
            }
        };

        if let Err(err) = self.wait_for_first_frames(&candidate, Duration::from_secs(6)) {
            candidate.kill_and_reap();
            self.cleanup_worker(candidate.worker_id);
            let reason = format!("shadow warmup failed: {err}");
            if let Some((_, slot_dir)) = slot_ctx {
                let _ = fs::remove_dir_all(slot_dir.join("SnailDock.app"));
                let _ = self
                    .inner
                    .slots
                    .blacklist_version(target_version, &format!("warmup failed: {err}"));
            }
            worker_comp.error = Some(reason.clone());
            tx.components.push(worker_comp);
            tx.error = Some(reason.clone());
            tx.new_worker_pid = self.active_worker_pid();
            self.persist_tx(tx, UpgradeTxState::RolledBack);
            let _ = self.inner.slots.record_hot_upgrade_result_full(
                Some(tx.tx_id.clone()),
                Some(op_str.into()),
                target_version,
                "rolled_back",
                Some(reason.clone()),
                false,
                false,
            );
            return Ok(HotSwapOutcome::RolledBack {
                failed_version: target_version.to_string(),
                restored_worker_id: old_worker.as_ref().map_or(0, |w| w.worker_id),
                rollback_ms: 0,
                reason,
            });
        }

        self.persist_tx(tx, UpgradeTxState::Quiescing);
        if !self.wait_for_micro_quiescence() {
            candidate.kill_and_reap();
            self.cleanup_worker(candidate.worker_id);
            let reason =
                "micro-quiescence timed out while mouse drag or IME composition remained active"
                    .to_string();
            worker_comp.error = Some(reason.clone());
            tx.components.push(worker_comp);
            tx.error = Some(reason.clone());
            tx.new_worker_pid = self.active_worker_pid();
            self.persist_tx(tx, UpgradeTxState::RolledBack);
            let _ = self.inner.slots.record_hot_upgrade_result_full(
                Some(tx.tx_id.clone()),
                Some(op_str.into()),
                target_version,
                "rolled_back",
                Some(reason.clone()),
                false,
                false,
            );
            return Ok(HotSwapOutcome::RolledBack {
                failed_version: target_version.to_string(),
                restored_worker_id: old_worker.as_ref().map_or(0, |w| w.worker_id),
                rollback_ms: 0,
                reason,
            });
        }

        self.persist_tx(tx, UpgradeTxState::Promoting);
        let cutover_start = Instant::now();
        let last_input_seq = {
            let mut inter = self.inner.interaction.lock();
            inter.input_barrier_active = true;
            inter.barrier_buffer.clear();
            inter.barrier_overflowed = false;
            self.inner
                .next_input_seq
                .load(Ordering::Acquire)
                .saturating_sub(1)
        };

        let envelope = if let Some(ref old) = old_worker {
            match self.request_handoff_export(old, last_input_seq, Duration::from_millis(400)) {
                Some(env) => Some(env),
                None => {
                    self.release_input_barrier_to_active();
                    candidate.kill_and_reap();
                    self.cleanup_worker(candidate.worker_id);
                    let reason =
                        "old UI worker failed or timed out exporting HandoffEnvelope".to_string();
                    worker_comp.error = Some(reason.clone());
                    tx.components.push(worker_comp);
                    tx.rollback_ms = Some(cutover_start.elapsed().as_millis() as u64);
                    tx.error = Some(reason.clone());
                    tx.new_worker_pid = self.active_worker_pid();
                    self.persist_tx(tx, UpgradeTxState::RolledBack);
                    let _ = self.inner.slots.record_hot_upgrade_result_full(
                        Some(tx.tx_id.clone()),
                        Some(op_str.into()),
                        target_version,
                        "rolled_back",
                        Some(reason.clone()),
                        false,
                        false,
                    );
                    return Ok(HotSwapOutcome::RolledBack {
                        failed_version: target_version.to_string(),
                        restored_worker_id: old.worker_id,
                        rollback_ms: cutover_start.elapsed().as_millis() as u64,
                        reason,
                    });
                }
            }
        } else {
            None
        };

        if self.inner.interaction.lock().barrier_overflowed {
            self.release_input_barrier_to_active();
            candidate.kill_and_reap();
            self.cleanup_worker(candidate.worker_id);
            let reason = format!(
                "input barrier overflowed (> {MAX_BARRIER_BUFFER_EVENTS} events); aborted cutover safely"
            );
            worker_comp.error = Some(reason.clone());
            tx.components.push(worker_comp);
            tx.rollback_ms = Some(cutover_start.elapsed().as_millis() as u64);
            tx.error = Some(reason.clone());
            self.persist_tx(tx, UpgradeTxState::RolledBack);
            let _ = self.inner.slots.record_hot_upgrade_result_full(
                Some(tx.tx_id.clone()),
                Some(op_str.into()),
                target_version,
                "rolled_back",
                Some(reason.clone()),
                false,
                false,
            );
            return Ok(HotSwapOutcome::RolledBack {
                failed_version: target_version.to_string(),
                restored_worker_id: old_worker.as_ref().map_or(0, |w| w.worker_id),
                rollback_ms: cutover_start.elapsed().as_millis() as u64,
                reason,
            });
        }

        let v2_pid = candidate.pid();
        let new_gen = match self.claim_cored_generation(v2_pid, 2) {
            Ok(g) => g,
            Err(err) => {
                self.release_input_barrier_to_active();
                candidate.kill_and_reap();
                self.cleanup_worker(candidate.worker_id);
                let reason = format!("cored claim_active_generation failed: {err}");
                worker_comp.error = Some(reason.clone());
                tx.components.push(worker_comp);
                tx.error = Some(reason.clone());
                self.persist_tx(tx, UpgradeTxState::Failed);
                let _ = self.inner.slots.record_hot_upgrade_result_full(
                    Some(tx.tx_id.clone()),
                    Some(op_str.into()),
                    target_version,
                    "failed",
                    Some(reason),
                    false,
                    false,
                );
                return Err(err);
            }
        };
        tx.generation_id = Some(new_gen);

        let buffered_inputs: Vec<SequencedInputEvent> = {
            let inter = self.inner.interaction.lock();
            inter.barrier_buffer.iter().cloned().collect()
        };
        let last_cloned_seq = buffered_inputs.last().map_or(0, |e| e.input_seq);
        let replayed_count = buffered_inputs.len();

        let pre_promote_frames: HashMap<u64, u64> = candidate
            .latest_frame_by_window
            .lock()
            .iter()
            .map(|(&wid, &(_, seq, _, _, _))| (wid, seq))
            .collect();

        let pre_flip_err = match candidate.send(&ShellToWorker::PromoteToActive {
            generation_id: new_gen,
            handoff: envelope,
            replay_inputs: buffered_inputs,
        }) {
            Ok(()) => self
                .wait_for_post_promote_frame(
                    &candidate,
                    &pre_promote_frames,
                    Duration::from_millis(300),
                )
                .err(),
            Err(err) => Some(err.context("promote send failed")),
        };

        if let Some(err) = pre_flip_err {
            candidate.kill_and_reap();
            self.cleanup_worker(candidate.worker_id);
            let mut recovery_required = false;
            if let Some(ref old) = old_worker {
                match self.claim_cored_generation(old.pid(), new_gen + 1) {
                    Ok(restored_gen) => {
                        let _ = old.send(&ShellToWorker::RestoreFromStandby {
                            generation_id: restored_gen,
                            replay_inputs: Vec::new(),
                        });
                    }
                    Err(gen_err) => {
                        eprintln!(
                            "[snaildock-shell] CRITICAL: failed to reclaim cored generation for old worker after pre-flip failure: {gen_err}"
                        );
                        recovery_required = true;
                    }
                }
            }
            self.release_input_barrier_to_active();
            let reason = format!("pre-flip promote failed: {err}");
            if let Some((_, slot_dir)) = slot_ctx {
                let _ = fs::remove_dir_all(slot_dir.join("SnailDock.app"));
                let _ = self
                    .inner
                    .slots
                    .blacklist_version(target_version, &reason);
            }
            worker_comp.error = Some(reason.clone());
            tx.components.push(worker_comp);
            let rb_ms = cutover_start.elapsed().as_millis() as u64;
            tx.rollback_ms = Some(rb_ms);
            tx.error = Some(reason.clone());
            tx.new_worker_pid = self.active_worker_pid();
            let st = if recovery_required {
                UpgradeTxState::RecoveryRequired
            } else {
                UpgradeTxState::RolledBack
            };
            self.persist_tx(tx, st);
            let _ = self.inner.slots.record_hot_upgrade_result_full(
                Some(tx.tx_id.clone()),
                Some(op_str.into()),
                target_version,
                if recovery_required {
                    "recovery_required"
                } else {
                    "rolled_back"
                },
                Some(reason.clone()),
                false,
                false,
            );
            return Ok(HotSwapOutcome::RolledBack {
                failed_version: target_version.to_string(),
                restored_worker_id: old_worker.as_ref().map_or(0, |w| w.worker_id),
                rollback_ms: rb_ms,
                reason,
            });
        }

        self.present_all_windows_from_worker(&candidate);
        *self.inner.active_worker.lock() = Some(Arc::clone(&candidate));
        *self.inner.standby_worker.lock() = old_worker.clone();
        if let Some(ref old) = old_worker {
            let _ = old.send(&ShellToWorker::EnterStandby);
        }
        {
            let mut inter = self.inner.interaction.lock();
            inter.input_barrier_active = false;
            inter.recording_probation_inputs = true;
            inter.probation_replay_buffer.clear();
            inter.probation_overflowed = false;
            let late: Vec<_> = inter
                .barrier_buffer
                .drain(..)
                .filter(|ev| ev.input_seq > last_cloned_seq)
                .collect();
            for ev in late {
                if inter.probation_replay_buffer.len() < MAX_PROBATION_REPLAY_EVENTS {
                    inter.probation_replay_buffer.push_back(ev.clone());
                } else {
                    inter.probation_overflowed = true;
                }
                let _ = candidate.send(&ShellToWorker::Input(ev));
            }
        }
        let cutover_ms = cutover_start.elapsed().as_millis() as u64;
        tx.cutover_ms = Some(cutover_ms);
        tx.replayed_inputs = replayed_count;
        self.persist_tx(tx, UpgradeTxState::Probation);

        let prob_start = Instant::now();
        *candidate.last_main_pong_at.lock() = prob_start;
        let pong_id_before = candidate.last_main_pong_id.load(Ordering::Acquire);
        let mut last_probe_sent = prob_start
            .checked_sub(Duration::from_millis(200))
            .unwrap_or(prob_start);
        let mut failure_reason: Option<String> = None;
        while prob_start.elapsed() < self.inner.cfg.probation_duration {
            if !candidate.is_alive() {
                failure_reason = Some("candidate UI worker exited/panicked during probation".into());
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
            if candidate.supports_hot_update_v2 {
                if last_probe_sent.elapsed() >= Duration::from_millis(120) {
                    let probe_id = self.inner.next_probe_id.fetch_add(1, Ordering::AcqRel);
                    let _ = candidate.send(&ShellToWorker::ProbeMainThread { probe_id });
                    last_probe_sent = Instant::now();
                }
                let main_age = candidate.last_main_pong_at.lock().elapsed();
                if main_age > self.inner.cfg.heartbeat_stall_timeout
                    && prob_start.elapsed() > self.inner.cfg.heartbeat_stall_timeout
                {
                    failure_reason = Some(format!(
                        "candidate UI worker main thread stalled ({}ms) despite live heartbeat",
                        main_age.as_millis()
                    ));
                    break;
                }
            }
            thread::sleep(Duration::from_millis(20));
        }
        if failure_reason.is_none()
            && candidate.supports_hot_update_v2
            && candidate.last_main_pong_id.load(Ordering::Acquire) <= pong_id_before
        {
            failure_reason = Some(
                "candidate UI worker main thread never responded to ProbeMainThread during probation"
                    .into(),
            );
        }

        let rollback_to_standby =
            |reason: String,
             should_blacklist: bool,
             tx: &mut UpgradeTransactionRecord,
             mut worker_comp: ComponentUpgradeStatus|
             -> Result<HotSwapOutcome> {
                let rb_start = Instant::now();
                let cand_applied_seq = candidate.last_applied_input_seq.load(Ordering::Acquire);
                let replay_since_flip: Vec<SequencedInputEvent> = {
                    let mut inter = self.inner.interaction.lock();
                    inter.recording_probation_inputs = false;
                    inter.probation_replay_buffer.drain(..).collect()
                };

                if let Some(ref old) = old_worker {
                    self.present_all_windows_from_worker(old);
                    *self.inner.active_worker.lock() = Some(Arc::clone(old));
                } else {
                    *self.inner.active_worker.lock() = None;
                }
                *self.inner.standby_worker.lock() = None;
                candidate.kill_and_reap();
                self.cleanup_worker(candidate.worker_id);

                let mut safe_replay = Vec::with_capacity(replay_since_flip.len());
                let mut withheld_side_effects = 0usize;
                for ev in replay_since_flip {
                    if ev.input_seq <= cand_applied_seq {
                        continue;
                    }
                    if is_side_effect_input(&ev.event) {
                        withheld_side_effects += 1;
                        continue;
                    }
                    safe_replay.push(ev);
                }
                tx.withheld_side_effect_inputs = withheld_side_effects;

                let mut recovery_required = false;
                let restored_id = if let Some(ref old) = old_worker {
                    match self.claim_cored_generation(old.pid(), new_gen + 1) {
                        Ok(restored_gen) => {
                            let _ = old.send(&ShellToWorker::RestoreFromStandby {
                                generation_id: restored_gen,
                                replay_inputs: safe_replay,
                            });
                        }
                        Err(gen_err) => {
                            eprintln!(
                                "[snaildock-shell] CRITICAL: failed to reclaim cored generation on rollback: {gen_err}"
                            );
                            recovery_required = true;
                        }
                    }
                    old.worker_id
                } else {
                    0
                };

                if should_blacklist {
                    if let Some((_, slot_dir)) = slot_ctx {
                        let _ = fs::remove_dir_all(slot_dir.join("SnailDock.app"));
                        let _ = self.inner.slots.blacklist_version(target_version, &reason);
                    }
                }
                let rollback_ms = rb_start.elapsed().as_millis() as u64;
                worker_comp.error = Some(reason.clone());
                tx.components.push(worker_comp);
                tx.rollback_ms = Some(rollback_ms);
                tx.new_worker_pid = self.active_worker_pid();
                tx.error = Some(reason.clone());
                let final_state = if recovery_required {
                    UpgradeTxState::RecoveryRequired
                } else {
                    UpgradeTxState::RolledBack
                };
                self.persist_tx(tx, final_state);
                let _ = self.inner.slots.record_hot_upgrade_result_full(
                    Some(tx.tx_id.clone()),
                    Some(op_str.into()),
                    target_version,
                    if recovery_required {
                        "recovery_required"
                    } else {
                        "rolled_back"
                    },
                    Some(reason.clone()),
                    false,
                    false,
                );
                Ok(HotSwapOutcome::RolledBack {
                    failed_version: target_version.to_string(),
                    restored_worker_id: restored_id,
                    rollback_ms,
                    reason,
                })
            };

        if let Some(reason) = failure_reason {
            return rollback_to_standby(reason, true, tx, worker_comp);
        }

        self.persist_tx(tx, UpgradeTxState::Committing);
        if let Some((slot_name, _)) = slot_ctx {
            if let Err(err) = self.inner.slots.commit_active_slot(slot_name, target_version) {
                return rollback_to_standby(
                    format!("commit_active_slot failed (rolled back to warm standby): {err}"),
                    false,
                    tx,
                    worker_comp,
                );
            }
        }

        {
            let mut inter = self.inner.interaction.lock();
            inter.recording_probation_inputs = false;
            inter.probation_replay_buffer.clear();
        }
        if let Some(old) = self.inner.standby_worker.lock().take() {
            let _ = old.send(&ShellToWorker::Shutdown);
            let deadline = Instant::now() + Duration::from_millis(500);
            while !old.reap_nonblocking() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(15));
            }
            if !old.reap_nonblocking() {
                old.kill_and_reap();
            }
            self.cleanup_worker(old.worker_id);
        }
        *self.inner.active_worker_spec.lock() =
            Some((worker_bin.to_path_buf(), target_version.to_string()));
        worker_comp.upgraded = true;
        worker_comp.new_pid = Some(v2_pid);
        worker_comp.new_version = Some(target_version.to_string());
        worker_comp.protocol_version = Some(HOST_SURFACE_PROTOCOL_VERSION);
        tx.components.push(worker_comp);
        tx.new_worker_pid = Some(v2_pid);

        let (shell_bundle_updated, shell_relaunch_recommended, final_state) =
            if let Some((slot_name, slot_dir)) = slot_ctx {
                match self.sync_shell_bundle_on_disk(slot_dir, &tx.tx_id, target_version, slot_name)
                {
                    BundleSyncOutcome::NotApplicable => {
                        (false, false, UpgradeTxState::Committed)
                    }
                    BundleSyncOutcome::Synced {
                        shell_binary_changed,
                    } => {
                        tx.components.push(ComponentUpgradeStatus {
                            name: "shell_bundle".into(),
                            attempted: true,
                            upgraded: true,
                            new_version: Some(target_version.to_string()),
                            ..Default::default()
                        });
                        (true, shell_binary_changed, UpgradeTxState::Committed)
                    }
                    BundleSyncOutcome::Failed(err_msg) => {
                        tx.bundle_sync_error = Some(err_msg.clone());
                        tx.components.push(ComponentUpgradeStatus {
                            name: "shell_bundle".into(),
                            attempted: true,
                            upgraded: false,
                            error: Some(err_msg),
                            ..Default::default()
                        });
                        (false, false, UpgradeTxState::CommittedBundleSyncPending)
                    }
                }
            } else {
                (false, false, UpgradeTxState::Committed)
            };

        tx.shell_bundle_updated = shell_bundle_updated;
        tx.shell_relaunch_recommended = shell_relaunch_recommended;
        self.persist_tx(tx, final_state);
        let status_str = if final_state == UpgradeTxState::CommittedBundleSyncPending {
            "committed_bundle_sync_pending"
        } else {
            "committed"
        };
        let _ = self.inner.slots.record_hot_upgrade_result_full(
            Some(tx.tx_id.clone()),
            Some(op_str.into()),
            target_version,
            status_str,
            tx.bundle_sync_error.clone(),
            shell_bundle_updated,
            shell_relaunch_recommended,
        );
        Ok(HotSwapOutcome::Committed {
            new_version: target_version.to_string(),
            new_worker_id: candidate.worker_id,
            cutover_ms,
            replayed_inputs: replayed_count,
            shell_bundle_updated,
            shell_relaunch_recommended,
        })
    }

    fn sync_shell_bundle_on_disk(
        &self,
        slot_dir: &Path,
        tx_id: &str,
        version: &str,
        slot_name: &str,
    ) -> BundleSyncOutcome {
        let staging_app = slot_dir.join("SnailDock.app");
        if !staging_app.is_dir() {
            return BundleSyncOutcome::NotApplicable;
        }
        let target_app = self.inner.resolved_app_bundle.clone();
        let Some(target_app) = target_app.filter(|p| p.is_dir()) else {
            let _ = fs::remove_dir_all(&staging_app);
            return BundleSyncOutcome::NotApplicable;
        };
        let lock_path = self.inner.cfg.data_dir.join("releases/shell-bundle-sync.lock");
        let sync_res = with_advisory_lock(&lock_path, || {
            if !staging_app.is_dir() {
                return Ok(None);
            }
            sync_staged_app_bundle_atomic(&staging_app, &target_app).map(Some)
        });
        match sync_res {
            Ok(Some(shell_binary_changed)) => {
                self.inner.slots.clear_pending_shell_swap();
                BundleSyncOutcome::Synced {
                    shell_binary_changed,
                }
            }
            Ok(None) => BundleSyncOutcome::NotApplicable,
            Err(err) => {
                eprintln!(
                    "[snaildock-shell] background .app bundle sync failed for {} (Tier 2 hot-swap preserved; staging kept for retry): {err}",
                    target_app.display()
                );
                let pending = PendingShellBundleSwap {
                    tx_id: tx_id.to_string(),
                    version: version.to_string(),
                    slot_name: slot_name.to_string(),
                    staging_app,
                    target_app,
                    shell_required: false,
                    created_at_epoch: chrono::Utc::now().timestamp(),
                };
                let _ = self.inner.slots.save_pending_shell_swap(&pending);
                BundleSyncOutcome::Failed(err.to_string())
            }
        }
    }

    fn stop_all_workers_only(&self) {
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

    pub fn shutdown_all(&self) {
        self.inner.shutdown.store(true, Ordering::SeqCst);
        if self.inner.control_socket_bound.swap(false, Ordering::AcqRel) {
            if let Some(ref sock) = self.inner.cfg.shell_control_socket {
                let _ = fs::remove_file(sock);
            }
        }
        self.stop_all_workers_only();
    }

    fn claim_cored_generation(&self, worker_pid: u32, fallback_without_cored: u64) -> Result<u64> {
        let Some(sock) = self.inner.cfg.cored_socket.as_ref() else {
            return Ok(fallback_without_cored);
        };
        CoredClient::new(sock.clone())
            .claim_active_generation(worker_pid)
            .with_context(|| format!("claim active generation from cored at {}", sock.display()))
    }

    fn release_input_barrier_to_active(&self) {
        let drained: Vec<_> = {
            let mut inter = self.inner.interaction.lock();
            inter.input_barrier_active = false;
            inter.barrier_overflowed = false;
            inter.barrier_buffer.drain(..).collect()
        };
        if let Some(active) = self.inner.active_worker.lock().clone() {
            for ev in drained {
                let _ = active.send(&ShellToWorker::Input(ev));
            }
        }
    }

    /// Wait until no mouse drag, no Chinese IME preedit, and input has been quiet for
    /// `quiescence_idle_window`. Returns `false` if a drag or IME composition is STILL active
    /// when `quiescence_max_wait` expires (caller must abort/defer instead of cutting mid-IME!).
    fn wait_for_micro_quiescence(&self) -> bool {
        let start = Instant::now();
        let max_wait = self.inner.cfg.quiescence_max_wait;
        let idle_win = self.inner.cfg.quiescence_idle_window;
        while start.elapsed() < max_wait {
            let quiet = {
                let inter = self.inner.interaction.lock();
                !inter.mouse_button_down
                    && !inter.ime_has_marked_text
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
        !inter.mouse_button_down && !inter.ime_has_marked_text
    }

    fn request_handoff_export(
        &self,
        worker: &Arc<WorkerProcess>,
        last_input_seq: u64,
        timeout: Duration,
    ) -> Option<HandoffEnvelope> {
        *worker.handoff_export.lock() = None;
        if worker
            .send(&ShellToWorker::FreezeAndExportHandoff { last_input_seq })
            .is_err()
        {
            return None;
        }
        let dl = Instant::now() + timeout;
        let mut g = worker.cv_lock.lock();
        while Instant::now() < dl {
            if let Some((_, env)) = worker.handoff_export.lock().take() {
                return Some(env);
            }
            if !worker.is_alive() {
                return None;
            }
            let rem = dl.saturating_duration_since(Instant::now());
            worker.cv.wait_for(&mut g, rem.min(Duration::from_millis(25)));
        }
        worker.handoff_export.lock().take().map(|(_, env)| env)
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
            // If a real GPUI worker hasn't pushed Frame 0 after 150ms (headless mocks finish in
            // <20ms), nudge it periodically with `RequestFrame` so both initial boot (before
            // `run_event_loop` starts the VSync timer) and Shadow warmup always produce Frame 0.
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

    fn wait_for_post_promote_frame(
        &self,
        worker: &Arc<WorkerProcess>,
        before: &HashMap<u64, u64>,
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
            let advanced = {
                let latest = worker.latest_frame_by_window.lock();
                expected.iter().all(|wid| {
                    latest
                        .get(wid)
                        .is_some_and(|&(_, seq, _, _, _)| seq > before.get(wid).copied().unwrap_or(0))
                })
            };
            if advanced {
                return Ok(());
            }
            if !worker.is_alive() {
                bail!(
                    "candidate worker {} exited before rendering post-promote frame",
                    worker.worker_id
                );
            }
            let rem = dl.saturating_duration_since(Instant::now());
            worker.cv.wait_for(&mut g, rem.min(Duration::from_millis(15)));
        }
        bail!(
            "timed out waiting for candidate worker {} to render post-promote frame for all visible windows",
            worker.worker_id
        )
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
            // macOS `sockaddr_un.sun_path` limit is 104 bytes; fall back to short per-user `/tmp` dir.
            if candidate.as_os_str().len() <= 68 {
                candidate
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

        // Pre-allocate swapchains for every existing Tier 1 window to discover actual backing kind.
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
                .arg("--worker-id")
                .arg(worker_id.to_string())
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

        // Wait up to 4s for Worker to connect on Unix socket.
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

        // Read Worker Hello handshake.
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
        let (supports_menus, supports_hot_update_v2) = parse_worker_caps(&build_id);

        #[cfg(target_os = "macos")]
        let mach_child_send_port = if let Some(srv) = mach_server {
            let (child_send, _pid_tag) = srv.accept_child_port(3000)?;
            Some(child_send)
        } else {
            None
        };

        // Send HelloAck with displays, windows, role, and backing kind.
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

        let now_inst = Instant::now();
        let worker = Arc::new(WorkerProcess {
            worker_id,
            version: version.to_string(),
            supports_menus,
            supports_hot_update_v2,
            role,
            generation_id,
            child: Mutex::new(child),
            tx: Mutex::new(stream),
            #[cfg(target_os = "macos")]
            mach_child_send_port,
            backing_kind,
            first_frame_windows: Mutex::new(HashSet::new()),
            latest_frame_by_window: Mutex::new(HashMap::new()),
            last_heartbeat_at: Mutex::new(now_inst),
            last_main_pong_at: Mutex::new(now_inst),
            last_main_pong_id: AtomicU64::new(0),
            last_applied_input_seq: AtomicU64::new(0),
            acked_op_ids: Mutex::new(HashSet::new()),
            frame_count: AtomicU64::new(0),
            exited: AtomicBool::new(false),
            handoff_export: Mutex::new(None),
            cv: Condvar::new(),
            cv_lock: Mutex::new(()),
        });
        self.inner
            .workers_by_id
            .lock()
            .insert(worker_id, Arc::clone(&worker));

        // Transfer initial swapchains for every open window.
        for w in &windows {
            self.send_allocated_surfaces(&worker, w.window_id, 0)?;
        }

        // Spawn reader thread pumping WorkerToShell commands.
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
        let (logical_w, logical_h, scale, metas, slots) = {
            let pool = self.inner.pool.lock();
            let sc: &WindowSwapchain = pool
                .get(worker.worker_id, window_id)
                .ok_or_else(|| anyhow::anyhow!("missing swapchain for window {window_id}"))?;
            (
                sc.logical_width,
                sc.logical_height,
                sc.scale_factor,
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
                Ok(None) | Err(_) => break,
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
                        (slot_index, frame_seq, logical_width, logical_height, resize_token),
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
                WorkerToShell::Heartbeat { .. } => {
                    *worker.last_heartbeat_at.lock() = Instant::now();
                }
                WorkerToShell::InputApplied {
                    last_applied_seq,
                    op_acks,
                } => {
                    worker
                        .last_applied_input_seq
                        .fetch_max(last_applied_seq, Ordering::AcqRel);
                    if !op_acks.is_empty() {
                        let mut acks = worker.acked_op_ids.lock();
                        for op in op_acks {
                            if acks.len() < 4096 {
                                acks.insert(op);
                            }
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
                    worker
                        .last_applied_input_seq
                        .fetch_max(last_applied_input_seq, Ordering::AcqRel);
                }
                WorkerToShell::HandoffExported {
                    last_input_seq,
                    envelope,
                } => {
                    *worker.handoff_export.lock() = Some((last_input_seq, envelope));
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
                    self.inner.interaction.lock().ime_has_marked_text = has_marked_text;
                    self.inner.presenter.update_ime_anchor(
                        window_id,
                        focused,
                        caret_x,
                        caret_y,
                        caret_w,
                        caret_h,
                        has_marked_text,
                    );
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
                WorkerToShell::RequestHotUpgrade {
                    release_dir,
                    manifest,
                } if is_active => {
                    let orch = self.clone();
                    let tx_id = format!("w-upd-{}-{}", std::process::id(), monotonic_ms());
                    let dir = PathBuf::from(release_dir);
                    let slot_name = dir
                        .file_name()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_else(|| manifest.version.clone());
                    let _ = thread::Builder::new()
                        .name("shell-hot-upgrade".into())
                        .spawn(move || {
                            if let Err(err) = orch.execute_hot_upgrade_with_tx(
                                &tx_id, &manifest, &slot_name, &dir, false,
                            ) {
                                eprintln!(
                                    "[snaildock-shell] hot-upgrade v{} failed: {err}",
                                    manifest.version
                                );
                            }
                        });
                }
                WorkerToShell::RequestHotUpgradeWithTx {
                    tx_id,
                    release_dir,
                    manifest,
                    force_fullscreen,
                } if is_active => {
                    let orch = self.clone();
                    let dir = PathBuf::from(release_dir);
                    let slot_name = dir
                        .file_name()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_else(|| manifest.version.clone());
                    let _ = thread::Builder::new()
                        .name("shell-hot-upgrade".into())
                        .spawn(move || {
                            if let Err(err) = orch.execute_hot_upgrade_with_tx(
                                &tx_id,
                                &manifest,
                                &slot_name,
                                &dir,
                                force_fullscreen,
                            ) {
                                eprintln!(
                                    "[snaildock-shell] hot-upgrade tx {tx_id} v{} failed: {err}",
                                    manifest.version
                                );
                            }
                        });
                }
                WorkerToShell::RequestUiReload { tx_id } if is_active => {
                    let orch = self.clone();
                    let _ = thread::Builder::new()
                        .name("shell-ui-reload".into())
                        .spawn(move || {
                            if let Err(err) = orch.execute_ui_reload(&tx_id) {
                                eprintln!("[snaildock-shell] UI reload tx {tx_id} failed: {err}");
                            }
                        });
                }
                WorkerToShell::RequestAppRestart {
                    tx_id,
                    target_app,
                    silent,
                } if is_active => {
                    let orch = self.clone();
                    let _ = thread::Builder::new()
                        .name("shell-app-restart".into())
                        .spawn(move || {
                            if let Err(err) = orch.execute_app_restart_with_options(
                                &tx_id,
                                target_app.as_deref().map(Path::new),
                                silent,
                            ) {
                                eprintln!(
                                    "[snaildock-shell] app restart tx {tx_id} (silent={silent}) failed: {err}"
                                );
                            }
                        });
                }
                WorkerToShell::SetMenus { menus } if is_active => {
                    self.inner.presenter.set_menus(&menus);
                }
                WorkerToShell::RequestQuit if is_active => {
                    // Mark shutdown immediately on the reader thread BEFORE dispatching async
                    // AppKit termination, so the worker closing its socket does not race into
                    // `schedule_active_worker_crash_recovery` and respawn a replacement worker.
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

    /// Automatically respawn a crashed Active Tier 2 UI Worker on the existing Immortal `NSWindow`s
    /// outside probation, preventing the UI from freezing permanently on its last `IOSurface` frame.
    fn schedule_active_worker_crash_recovery(&self, dead_worker_id: u64, crashed_version: String) {
        if self.inner.standby_worker.lock().is_some() {
            // Probation is active; `execute_hot_upgrade` handles instant rollback to Standby.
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
                let still_dead_active = orch
                    .inner
                    .active_worker
                    .lock()
                    .as_ref()
                    .is_some_and(|a| a.worker_id == dead_worker_id);
                if !still_dead_active || orch.inner.presenter.windows().is_empty() {
                    return;
                }

                orch.cleanup_worker(dead_worker_id);

                let (total_crashes, same_ver_crashes) = {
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
                    let same = st
                        .recent_crashes
                        .iter()
                        .filter(|(t, v)| {
                            now.duration_since(*t) <= Duration::from_secs(30)
                                && *v == crashed_version
                        })
                        .count();
                    (st.recent_crashes.len(), same)
                };

                if total_crashes > 6 {
                    eprintln!(
                        "[snaildock-shell] UI worker crashed {total_crashes} times in 60s; pausing auto-respawn"
                    );
                    return;
                }

                if same_ver_crashes >= 2
                    && orch.inner.cfg.bundled_worker_fallback.is_some()
                    && crashed_version != orch.inner.cfg.shell_version
                {
                    let _ = orch.inner.slots.blacklist_version(
                        &crashed_version,
                        "repeated UI worker crash outside probation",
                    );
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

                let target = if let Some(ref fb) = orch.inner.cfg.bundled_worker_fallback {
                    let bin = orch.inner.slots.resolve_binary("snaildock-ui-worker", fb);
                    let ver = if bin == *fb {
                        orch.inner.cfg.shell_version.clone()
                    } else {
                        let st = orch.inner.slots.load_active_state();
                        let slot_dir_name = bin
                            .parent()
                            .and_then(|p| p.file_name())
                            .and_then(|s| s.to_str());
                        if slot_dir_name.is_some() && slot_dir_name == st.active_slot.as_deref() {
                            st.active_version
                        } else if slot_dir_name.is_some()
                            && slot_dir_name == st.last_known_good_slot.as_deref()
                        {
                            st.last_known_good_version
                        } else {
                            None
                        }
                        .unwrap_or_else(|| orch.inner.cfg.shell_version.clone())
                    };
                    Some((bin, ver))
                } else {
                    orch.inner.active_worker_spec.lock().clone()
                };
                let Some((worker_bin, ver)) = target else {
                    return;
                };

                eprintln!(
                    "[snaildock-shell] active UI worker {dead_worker_id} (v{crashed_version}) exited unexpectedly; auto-respawning {} (v{ver})",
                    worker_bin.display()
                );
                let gen_id = match orch.claim_cored_generation(std::process::id(), 1) {
                    Ok(g) => g,
                    Err(e) => {
                        eprintln!("[snaildock-shell] crash recovery failed claiming cored generation: {e}");
                        return;
                    }
                };
                match orch.spawn_worker_process(&worker_bin, &ver, WorkerRole::Active, gen_id) {
                    Ok(new_worker) => {
                        *orch.inner.active_worker.lock() = Some(Arc::clone(&new_worker));
                        *orch.inner.active_worker_spec.lock() = Some((worker_bin, ver));
                        if let Err(e) =
                            orch.wait_for_first_frames(&new_worker, Duration::from_secs(6))
                        {
                            eprintln!("[snaildock-shell] recovered UI worker first frame timeout: {e}");
                        } else {
                            orch.present_all_windows_from_worker(&new_worker);
                        }
                    }
                    Err(e) => {
                        eprintln!("[snaildock-shell] failed to auto-respawn UI worker: {e}");
                    }
                }
            });
        if spawn_res.is_err() {
            self.inner.crash_recovery.lock().in_progress = false;
        }
    }
}

fn parse_worker_caps(build_id: &str) -> (bool, bool) {
    let caps = build_id
        .split_once("caps=")
        .map(|(_, rest)| rest.split(':').next().unwrap_or(rest))
        .unwrap_or("");
    let has = |name: &str| caps.split(',').any(|c| c.trim() == name);
    (has(SHELL_CAP_MENUS_V1), has(SHELL_CAP_HOT_UPDATE_V2))
}

/// Return true if replaying this input after a mid-probation worker crash could double-execute a
/// side-effecting command (e.g. submitting a terminal command, Agent prompt, or menu action).
fn is_side_effect_input(ev: &RemoteInputEvent) -> bool {
    match ev {
        RemoteInputEvent::KeyDown { key, key_char, .. } => {
            key.eq_ignore_ascii_case("enter")
                || key.eq_ignore_ascii_case("return")
                || key_char
                    .as_deref()
                    .is_some_and(|s| s.contains('\n') || s.contains('\r'))
        }
        RemoteInputEvent::Ime(snaildock_domain::RemoteImeEvent::InsertText { text }) => {
            text.contains('\n') || text.contains('\r')
        }
        RemoteInputEvent::MenuAction { .. } => true,
        _ => false,
    }
}
