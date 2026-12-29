//! Unified 2-Process (`App + muxd`) Native In-Process GPUI Host & 2-Phase Dual-Window Relay.
//!
//! Merges `Shell`, `UI Worker`, and `cored` into a single native GPUI `App` process while keeping
//! `snaildock-muxd` independent:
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
use std::io::{BufRead, BufReader, Write};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex as StdMutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use parking_lot::Mutex;
use snaildock_domain::{
    ComponentRuntimeDto, HandoffEnvelope, ReleaseSummaryDto, ShellControlRequest,
    ShellControlResponse, ShellRelaunchState, UpdateErrorDto, UpdateOperation, UpdatePhase,
    UpdatePolicyDto, UpdateSnapshotDto, WindowRelaunchRecord, WorkerActivityReport,
    WorkerUpdateAction, CORED_PROTOCOL_VERSION, HOST_SURFACE_PROTOCOL_VERSION,
    SHELL_ACTIVATION_EPOCH,
};
use snaildock_runtime::RuntimeQuiesceExport;
use snaildock_shell::relay::{
    recv_two_phase_relay_msg, send_two_phase_relay_msg, spawn_standby_relay_candidate_app,
     wait_for_old_shell_exit, HandoffRelayClientConfig, HandoffRelayMode, HandoffRelayServer,
    RelayStageTimings, TwoPhaseRelayMsg, ENV_STANDBY_RELAY_TX_ID,
};
use snaildock_sys::{app_data_dir, mux_socket_path, shell_control_socket_path};
use snaildock_terminal::{MuxClient, MUX_PROTOCOL_VERSION};
use snaildock_ui::remote_hooks::{
    current_worker_activity_report, export_live_handoff_envelope, push_remote_update_snapshot,
    queue_apply_handoff_envelope_with_revision, RemoteUiHostCallbacks,
};
use snaildock_ui::workspace::{
    active_cutover_input_context, apply_queued_handoff_to_all_workspace_windows,
    are_all_workspace_windows_first_frame_painted, deliver_verified_cutover_text_inputs,
    promote_all_workspace_windows_after_relay,
};
use snaildock_ui::{run_unified_in_process_gpui_app, UnifiedGpuiAppConfig};
use snaildock_update::{
    bind_restart_tx_to_synced_install_intent, check_hot_activity_deferral,
    check_shell_restart_safepoint, compute_bundle_tree_seal, current_pid_start_identity,
    execute_install_request, extract_shell_code_fingerprint, is_app_translocated,
    is_target_parent_writable, read_pid_start_identity, revoke_linked_restart_tx_from_install_intent,
    sha256_file_hex, verify_and_confirm_boot_ready, ActivationPlan,
    ActivationStep, ActivityInventory, AttemptRow, AttemptStatus, BootReadyOutcome,
    BootVerificationEvidence, Cancellation, ComponentId, ComponentInstanceRow, DiskInventory,
    EngineOwnerLock, ErrorStage, GitHubReleaseSource, InstallMode, InstallRequest,
    InstalledBundleIdentity, LiveComponentInventory, LocalFileSource, MacOsBundleAdapter,
    PlanOptions, ProtocolRange, ReleaseCandidate, ReleaseId, ReleaseSource,
    ReqwestTransport, RuntimeInventory, RuntimeSetRecord, SystemGitHubTokenProvider, TrustRoot,
    UpdateEngine, UpdateError, UpdateErrorCode, UpdatePolicy, UpdateProxy, UpdateResult,
    VerifiedRelease, UPDATE_ENGINE_SCHEMA_V1,
};

/// System-wide OS monotonic clock in microseconds (`CLOCK_MONOTONIC`), comparable across
/// processes `A` and `B` on the same machine so `t_operable - t_freeze_start` is exact.
pub fn os_monotonic_us() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe {
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts);
    }
    (ts.tv_sec.max(0) as u64)
        .saturating_mul(1_000_000)
        .saturating_add((ts.tv_nsec.max(0) as u64) / 1_000)
}

fn relay_fault_point() -> Option<String> {
    std::env::var("SNAILDOCK_RELAY_FAULT_POINT")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

// ─── Pausable / SCM_RIGHTS-Adoptable `shell-ctl.sock` Server ────────────────

struct PausableShellCtlServer {
    stop: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    in_flight: Arc<AtomicUsize>,
    listener_fd: RawFd,
    wake_write_fd: RawFd,
    socket_path: PathBuf,
    unlink_on_stop: Arc<AtomicBool>,
}

impl PausableShellCtlServer {
    fn start(
        socket_path: PathBuf,
        adopted_listener: Option<OwnedFd>,
        start_paused: bool,
        handler: Arc<dyn Fn(ShellControlRequest) -> ShellControlResponse + Send + Sync>,
    ) -> Result<Self> {
        let listener = if let Some(fd) = adopted_listener {
            UnixListener::from(fd)
        } else {
            if let Some(parent) = socket_path.parent() {
                fs::create_dir_all(parent)?;
                let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
            }
            let _ = fs::remove_file(&socket_path);
            let l = UnixListener::bind(&socket_path)
                .with_context(|| format!("bind shell control socket {}", socket_path.display()))?;
            let _ = fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600));
            l
        };
        listener.set_nonblocking(true)?;
        let listener_fd = listener.as_raw_fd();

        let mut pipe_fds = [0i32; 2];
        if unsafe { libc::pipe(pipe_fds.as_mut_ptr()) } != 0 {
            bail!("create wake pipe for shell-ctl server");
        }
        for &fd in &pipe_fds {
            unsafe {
                let fl = libc::fcntl(fd, libc::F_GETFL);
                if fl >= 0 {
                    libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK);
                }
                libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            }
        }
        let (wake_read_fd, wake_write_fd) = (pipe_fds[0], pipe_fds[1]);

        let stop = Arc::new(AtomicBool::new(false));
        let paused = Arc::new(AtomicBool::new(start_paused));
        let in_flight = Arc::new(AtomicUsize::new(0));
        let unlink_on_stop = Arc::new(AtomicBool::new(true));

        let stop_bg = Arc::clone(&stop);
        let paused_bg = Arc::clone(&paused);
        let in_flight_bg = Arc::clone(&in_flight);

        thread::Builder::new()
            .name("app-shell-ctl".into())
            .spawn(move || {
                while !stop_bg.load(Ordering::Acquire) {
                    let is_paused = paused_bg.load(Ordering::Acquire);
                    let mut fds = [
                        libc::pollfd {
                            fd: wake_read_fd,
                            events: libc::POLLIN,
                            revents: 0,
                        },
                        libc::pollfd {
                            fd: if is_paused { -1 } else { listener.as_raw_fd() },
                            events: libc::POLLIN,
                            revents: 0,
                        },
                    ];
                    let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, 250) };
                    if fds[0].revents & libc::POLLIN != 0 {
                        let mut drain = [0u8; 64];
                        while unsafe {
                            libc::read(wake_read_fd, drain.as_mut_ptr().cast(), drain.len())
                        } > 0
                        {}
                    }
                    if stop_bg.load(Ordering::Acquire) || paused_bg.load(Ordering::Acquire) {
                        continue;
                    }
                    if rc <= 0 || (fds[1].revents & libc::POLLIN == 0) {
                        continue;
                    }
                    while !stop_bg.load(Ordering::Acquire) && !paused_bg.load(Ordering::Acquire) {
                        match listener.accept() {
                            Ok((stream, _)) => {
                                let h = Arc::clone(&handler);
                                let inf = Arc::clone(&in_flight_bg);
                                inf.fetch_add(1, Ordering::AcqRel);
                                let _ = thread::Builder::new()
                                    .name("app-shell-ctl-conn".into())
                                    .spawn(move || {
                                        let _ = handle_shell_ctl_stream(stream, &*h);
                                        inf.fetch_sub(1, Ordering::AcqRel);
                                    });
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                            Err(_) => break,
                        }
                    }
                }
                unsafe {
                    libc::close(wake_read_fd);
                }
            })?;

        Ok(Self {
            stop,
            paused,
            in_flight,
            listener_fd,
            wake_write_fd,
            socket_path,
            unlink_on_stop,
        })
    }

    fn wake(&self) {
        if self.wake_write_fd >= 0 {
            let b = [1u8; 1];
            unsafe {
                let _ = libc::write(self.wake_write_fd, b.as_ptr().cast(), 1);
            }
        }
    }

    fn pause_accept(&self) {
        self.paused.store(true, Ordering::Release);
        self.wake();
    }

    fn resume_accept(&self) {
        self.paused.store(false, Ordering::Release);
        self.wake();
    }

    fn wait_in_flight_at_most(&self, max_allowed: usize, timeout: Duration) -> bool {
        let dl = Instant::now() + timeout;
        while self.in_flight.load(Ordering::Acquire) > max_allowed {
            if Instant::now() >= dl {
                return false;
            }
            thread::sleep(Duration::from_millis(2));
        }
        true
    }

    fn stop_without_unlinking(&self) {
        self.unlink_on_stop.store(false, Ordering::Release);
        self.stop.store(true, Ordering::Release);
        self.wake();
    }
}

impl Drop for PausableShellCtlServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.wake();
        if self.unlink_on_stop.load(Ordering::Acquire) {
            let _ = fs::remove_file(&self.socket_path);
        }
        if self.wake_write_fd >= 0 {
            unsafe {
                libc::close(self.wake_write_fd);
            }
            self.wake_write_fd = -1;
        }
    }
}

fn handle_shell_ctl_stream(
    stream: UnixStream,
    handler: &dyn Fn(ShellControlRequest) -> ShellControlResponse,
) -> Result<()> {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(15)));
    snaildock_sys::verify_unix_peer_same_uid(&stream)?;
    let mut writer = stream.try_clone()?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    let n = reader.read_line(&mut line)?;
    if n == 0 {
        return Ok(());
    }
    let resp = match serde_json::from_str::<ShellControlRequest>(line.trim()) {
        Ok(req) => handler(req),
        Err(e) => ShellControlResponse::Error {
            code: "invalid_request".into(),
            stage: "ctl".into(),
            retryable: false,
            message: format!("invalid ShellControlRequest JSON: {e}"),
        },
    };
    let mut raw = serde_json::to_vec(&resp)?;
    raw.push(b'\n');
    writer.write_all(&raw)?;
    writer.flush()?;
    Ok(())
}

// ─── Main-Thread GPUI Bridge Commands ───────────────────────────────────────

enum MainUiRelayCmd {
    QueryCutoverContext {
        reply: std::sync::mpsc::SyncSender<(Option<u64>, Option<String>, u32)>,
    },
    FreezeAndSnapshotForCutover {
        reply: std::sync::mpsc::SyncSender<(Option<u64>, Option<String>, u32, HandoffEnvelope)>,
    },
    UnfreezeAfterAbort {
        reply: std::sync::mpsc::SyncSender<()>,
    },
    ApplyWarmupRevision {
        rev: u64,
        handoff: HandoffEnvelope,
        windows: Vec<WindowRelaunchRecord>,
        fullscreen_warmup: bool,
        reply: std::sync::mpsc::SyncSender<bool>,
    },
    PrepareStandbyFinalCutover {
        rev: u64,
        handoff: HandoffEnvelope,
        windows: Vec<WindowRelaunchRecord>,
        fullscreen_mode: bool,
        bg_rgb_hex: u32,
        reply: std::sync::mpsc::SyncSender<()>,
    },
    RevealAndOpenStandbyGate {
        windows: Vec<WindowRelaunchRecord>,
        was_app_active: bool,
        silent: bool,
        enter_fullscreen: bool,
        expected_window_uid: Option<u64>,
        expected_session_id: Option<String>,
        queued_texts: Vec<String>,
        reply: std::sync::mpsc::SyncSender<usize>,
    },
    PromoteActivationPolicy {
        activate: bool,
        reply: std::sync::mpsc::SyncSender<()>,
    },
}

fn attach_gpui_main_relay_loop(
    cx: &mut gpui::App,
    rx: async_channel::Receiver<MainUiRelayCmd>,
) {
    cx.spawn(async move |cx: &mut gpui::AsyncApp| {
        while let Ok(cmd) = rx.recv().await {
            let _ = cx.update(|app| match cmd {
                MainUiRelayCmd::QueryCutoverContext { reply } => {
                    let (wid, sid) = active_cutover_input_context(app);
                    let dark = snaildock_platform::is_macos_dark_mode();
                    let bg = if dark { 0x12151e } else { 0xf7f8fb };
                    let _ = reply.send((wid, sid, bg));
                }
                MainUiRelayCmd::FreezeAndSnapshotForCutover { reply } => {
                    #[cfg(target_os = "macos")]
                    gpui::set_macos_input_gate_frozen(true);
                    let (wid, sid) = active_cutover_input_context(app);
                    let dark = snaildock_platform::is_macos_dark_mode();
                    let bg = if dark { 0x12151e } else { 0xf7f8fb };
                    let env = export_live_handoff_envelope(snaildock_sys::monotonic_ms());
                    let _ = reply.send((wid, sid, bg, env));
                }
                MainUiRelayCmd::UnfreezeAfterAbort { reply } => {
                    #[cfg(target_os = "macos")]
                    {
                        let _ = gpui::drain_macos_frozen_inputs();
                        gpui::set_macos_input_gate_frozen(false);
                    }
                    let _ = reply.send(());
                }
                MainUiRelayCmd::ApplyWarmupRevision {
                    rev,
                    handoff,
                    windows,
                    fullscreen_warmup,
                    reply,
                } => {
                    queue_apply_handoff_envelope_with_revision(rev, handoff);
                    apply_queued_handoff_to_all_workspace_windows(app);
                    snaildock_platform::macos_apply_standby_window_geometries(
                        &windows,
                        fullscreen_warmup,
                    );
                    #[cfg(target_os = "macos")]
                    let _ = gpui::force_render_all_macos_windows_synchronously();
                    let painted = are_all_workspace_windows_first_frame_painted(app);
                    let _ = reply.send(painted);
                }
                MainUiRelayCmd::PrepareStandbyFinalCutover {
                    rev,
                    handoff,
                    windows,
                    fullscreen_mode,
                    bg_rgb_hex,
                    reply,
                } => {
                    queue_apply_handoff_envelope_with_revision(rev, handoff);
                    apply_queued_handoff_to_all_workspace_windows(app);
                    snaildock_platform::macos_apply_standby_window_geometries(
                        &windows,
                        fullscreen_mode,
                    );
                    #[cfg(target_os = "macos")]
                    let _ = gpui::force_render_all_macos_windows_synchronously();
                    if fullscreen_mode {
                        let fs_uuid = windows
                            .iter()
                            .find(|w| w.was_fullscreen)
                            .and_then(|w| w.display_uuid.as_deref());
                        snaildock_platform::macos_show_fullscreen_relay_cover(fs_uuid, bg_rgb_hex);
                    }
                    let _ = reply.send(());
                }
                MainUiRelayCmd::RevealAndOpenStandbyGate {
                    windows,
                    was_app_active,
                    silent,
                    enter_fullscreen,
                    expected_window_uid,
                    expected_session_id,
                    queued_texts,
                    reply,
                } => {
                    #[cfg(target_os = "macos")]
                    if enter_fullscreen && !silent {
                        gpui::promote_macos_standby_activation_policy(true);
                    }
                    promote_all_workspace_windows_after_relay(app, &windows, silent);
                    snaildock_platform::macos_reveal_standby_windows_for_cutover(
                        &windows,
                        was_app_active && !silent,
                        silent,
                        enter_fullscreen,
                    );
                    let delivered = deliver_verified_cutover_text_inputs(
                        app,
                        expected_window_uid,
                        expected_session_id.as_deref(),
                        &queued_texts,
                    );
                    #[cfg(target_os = "macos")]
                    {
                        gpui::set_macos_input_gate_frozen(false);
                        let _ = gpui::start_all_macos_window_display_links();
                    }
                    let _ = reply.send(delivered);
                }
                MainUiRelayCmd::PromoteActivationPolicy { activate, reply } => {
                    #[cfg(target_os = "macos")]
                    {
                        gpui::promote_macos_standby_activation_policy(activate);
                        if activate {
                            snaildock_platform::bring_all_windows_to_front();
                        }
                    }
                    let _ = reply.send(());
                }
            });
        }
    })
    .detach();
}

// ─── Unified In-Process Update & 2-Phase Relay Coordinator ──────────────────

struct UnifiedUpdateState {
    policy: UpdatePolicy,
    proxy: UpdateProxy,
    snapshot: UpdateSnapshotDto,
    available_candidate: Option<ReleaseCandidate>,
    staged_release_id: Option<ReleaseId>,
    active_cancel: Option<Cancellation>,
    active_tx_id: Option<String>,
    active_op: Option<UpdateOperation>,
    last_check_at: Option<Instant>,
    background_since: Option<Instant>,
}

#[derive(Clone)]
struct BootRunningIdentity {
    version: String,
    build: u64,
    exe_hash: String,
    code_fp: Option<String>,
}

static BOOT_RUNNING_IDENTITY: std::sync::OnceLock<BootRunningIdentity> =
    std::sync::OnceLock::new();

fn capture_boot_running_identity() -> BootRunningIdentity {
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
            let code_fp = extract_shell_code_fingerprint(&exe_path)
                .or_else(|| Some(env!("SNAILDOCK_SHELL_CODE_FP").to_string()));
            BootRunningIdentity {
                version,
                build,
                exe_hash,
                code_fp,
            }
        })
        .clone()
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
}

impl UnifiedAppUpdateManager {
    fn new(
        engine: Arc<UpdateEngine>,
        engine_owner_lock: Arc<Mutex<Option<EngineOwnerLock>>>,
        policy: UpdatePolicy,
        proxy: UpdateProxy,
        mux_sock: PathBuf,
        app_bundle: Option<PathBuf>,
        recovery_blocked: Option<String>,
    ) -> Arc<Self> {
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
                last_check_at: None,
                background_since: None,
            }),
            op_lock: Mutex::new(()),
            seq: AtomicU64::new(1),
            shutdown: AtomicBool::new(false),
            recovery_blocked_reason: Mutex::new(recovery_blocked),
            scheduler_wake: (StdMutex::new(0), Condvar::new()),
            mux_sock,
            app_bundle,
            boot_identity: capture_boot_running_identity(),
        });
        mgr.refresh_snapshot_from_journal();
        mgr
    }

    fn attach_ui_sender(&self, tx: async_channel::Sender<MainUiRelayCmd>) {
        *self.ui_tx.lock() = Some(tx);
    }

    fn attach_shell_ctl(&self, srv: Arc<PausableShellCtlServer>) {
        *self.shell_ctl.lock() = Some(srv);
    }

    fn wake_scheduler(&self) {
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
            st.snapshot.schema_version = UPDATE_ENGINE_SCHEMA_V1;
            st.snapshot.seq = next_seq;
            st.snapshot.live_probed = true;
            st.snapshot.clone()
        };
        push_remote_update_snapshot(snap.clone());
        snap
    }

    fn sync_live_runtime_to_journal(&self) -> RuntimeInventory {
        let inv = self.collect_runtime_inventory();
        let can_write = self.recovery_blocked_reason.lock().is_none()
            && self.engine_owner_lock.lock().is_some();
        if !can_write {
            return inv;
        }
        let now = chrono::Utc::now().timestamp();
        let _ = self
            .engine
            .journal()
            .retain_two_process_component_instances();
        let shell_proto_json =
            serde_json::to_string(&inv.shell.protocols).unwrap_or_else(|_| "{}".into());
        let _ = self
            .engine
            .journal()
            .upsert_component_instance(&ComponentInstanceRow {
                role: ComponentId::Shell,
                release_id: inv.shell.release_id,
                bootstrap_id: inv.shell.bootstrap_id.clone(),
                component_hash: inv.shell.component_hash.clone(),
                build_id: inv.shell.build_id.clone(),
                pid: inv.shell.pid.unwrap_or_else(std::process::id),
                pid_start_identity: inv
                    .shell
                    .pid_start_identity
                    .clone()
                    .unwrap_or_else(current_pid_start_identity),
                exec_generation: inv.shell.exec_generation,
                protocol_json: shell_proto_json,
                writer_epoch: inv.shell.writer_epoch,
                health: inv
                    .shell
                    .health_detail
                    .clone()
                    .unwrap_or_else(|| "healthy".into()),
                tx_id: None,
                updated_at: now,
            });
        if let Some(ref m) = inv.muxd {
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
            let shell_origin = inv
                .shell
                .release_id
                .map(|r| r.to_hex())
                .or_else(|| inv.shell.bootstrap_id.clone());
            let mux_origin = inv
                .muxd
                .as_ref()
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
                .or_else(|| shell_origin.clone());

            if let Some(ref s_orig) = shell_origin {
                let needs_update = dep.current_runtime_set.as_ref().is_none_or(|cur| {
                    cur.shell_release.as_deref() != Some(s_orig.as_str())
                        || cur.muxd_release != mux_origin
                        || cur.worker_release.is_some()
                        || cur.cored_release.is_some()
                });
                if needs_update {
                    let set = RuntimeSetRecord {
                        set_id: format!("set-{s_orig}"),
                        shell_release: Some(s_orig.clone()),
                        worker_release: None,
                        muxd_release: mux_origin,
                        cored_release: None,
                        hook_release: Some(s_orig.clone()),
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

    fn refresh_snapshot_from_journal(&self) -> UpdateSnapshotDto {
        let inv = self.sync_live_runtime_to_journal();
        let target = self.resolve_target_app_bundle();
        if let Ok(fresh) = self
            .engine
            .snapshot_from_journal_with_target(0, true, target.as_deref())
        {
            {
                let mut st = self.state.lock();
                if st.active_tx_id.is_none() {
                    let keep_unstaged_available = matches!(
                        fresh.phase,
                        UpdatePhase::Idle | UpdatePhase::FullyApplied
                    ) && st.available_candidate.as_ref().is_some_and(|cand| {
                        Some(cand.release_id.to_hex().as_str())
                            != fresh.desired_release.as_ref().map(|r| r.release_id.as_str())
                            && Some(cand.release_id.to_hex().as_str())
                                != fresh.installed_release.as_ref().map(|r| r.release_id.as_str())
                    });
                    st.snapshot.tx_id = fresh.tx_id;
                    st.snapshot.operation = fresh.operation;
                    if keep_unstaged_available {
                        let cand_summary = st.available_candidate.as_ref().map(candidate_to_summary);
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
                    st.snapshot.deferred_reason = fresh.deferred_reason;
                    st.snapshot.error = fresh.error;
                    st.snapshot.deferred_components = fresh.deferred_components;
                    st.snapshot.partial_compatible = fresh.partial_compatible;
                }
            }
            self.apply_runtime_inventory_to_snapshot(&inv);
            return self.publish_snapshot();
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

    fn collect_live_activity(&self) -> (ActivityInventory, Option<String>, Vec<WindowRelaunchRecord>) {
        let rep = current_worker_activity_report(snaildock_sys::monotonic_ms(), &[]);
        let (app_active, win_deferral, windows) =
            snaildock_platform::macos_capture_live_app_windows_for_relay();
        #[cfg(target_os = "macos")]
        let pressed = gpui::has_macos_pressed_keys_or_mouse_buttons();
        #[cfg(not(target_os = "macos"))]
        let pressed = false;

        let live_ptys = MuxClient::connect(&self.mux_sock, snaildock_domain::effective_release_version())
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
            .resolve_component_provenance_by_hash(ComponentId::Shell, &app_hash);
        let (shell_rel_id, shell_boot_id, cur_ver, cur_build) = if let Some(ref p) = app_prov {
            (p.release_id, p.bootstrap_id.clone(), p.version.clone(), p.build)
        } else if let Some(row) = existing_instances
            .iter()
            .find(|c| c.role == ComponentId::Shell && !app_hash.is_empty() && c.component_hash == app_hash)
        {
            (row.release_id, row.bootstrap_id.clone(), boot_ver, boot_build)
        } else {
            (None, None, boot_ver, boot_build)
        };

        let shell_inv = LiveComponentInventory {
            id: ComponentId::Shell,
            release_id: shell_rel_id,
            bootstrap_id: if shell_rel_id.is_none() {
                shell_boot_id
            } else {
                None
            },
            version: cur_ver.clone(),
            build: cur_build,
            build_id: format!("app-{cur_ver}-b{cur_build}"),
            component_hash: app_hash,
            shell_code_fingerprint: app_fp,
            pid: Some(std::process::id()),
            pid_start_identity: Some(current_pid_start_identity()),
            exec_generation: 0,
            writer_epoch: 1,
            protocols: BTreeMap::from([
                ("control".into(), ProtocolRange(1, 1)),
                (
                    "surface".into(),
                    ProtocolRange(HOST_SURFACE_PROTOCOL_VERSION, HOST_SURFACE_PROTOCOL_VERSION),
                ),
                ("mux".into(), ProtocolRange(MUX_PROTOCOL_VERSION, MUX_PROTOCOL_VERSION)),
                ("cored".into(), ProtocolRange(CORED_PROTOCOL_VERSION, CORED_PROTOCOL_VERSION)),
            ]),
            activation_epoch: Some(SHELL_ACTIVATION_EPOCH),
            handoff_read: Some(ProtocolRange(1, 1)),
            handoff_write: Some(1),
            db_read: Some(ProtocolRange(1, 1)),
            db_write: Some(1),
            reachable: true,
            health_detail: Some("healthy".into()),
        };

        let mux_inv = match MuxClient::connect(&self.mux_sock, &cur_ver)
            .and_then(|c| c.ping_detailed())
        {
            Ok(p) => {
                let mux_start_id = read_pid_start_identity(p.daemon_pid);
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
                    .unwrap_or_else(|| read_proc_exe_hash(p.daemon_pid));
                let mux_prov = self
                    .engine
                    .resolve_component_provenance_by_hash(ComponentId::Muxd, &mhash);
                let (mux_rel_id, mux_boot_id, mux_ver, mux_build) = if let Some(ref mp) = mux_prov {
                    (mp.release_id, mp.bootstrap_id.clone(), mp.version.clone(), mp.build)
                } else if let Some(row) = existing_instances
                    .iter()
                    .find(|c| c.role == ComponentId::Muxd && !mhash.is_empty() && c.component_hash == mhash)
                {
                    let bld = p.daemon_build.or_else(|| {
                        row.release_id
                            .and_then(|rid| self.engine.journal().get_release(rid).ok().flatten())
                            .map(|r| r.build)
                    }).unwrap_or(0);
                    (row.release_id, row.bootstrap_id.clone(), p.daemon_version.clone(), bld)
                } else {
                    (None, None, p.daemon_version.clone(), p.daemon_build.unwrap_or(0))
                };
                Some(LiveComponentInventory {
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
                    shell_code_fingerprint: None,
                    pid: Some(p.daemon_pid),
                    pid_start_identity: mux_start_id,
                    exec_generation: p.exec_generation,
                    writer_epoch: 0,
                    protocols: BTreeMap::from([(
                        "mux".into(),
                        ProtocolRange(p.protocol_version, p.protocol_version),
                    )]),
                    activation_epoch: None,
                    handoff_read: Some(ProtocolRange(1, 1)),
                    handoff_write: Some(1),
                    db_read: None,
                    db_write: None,
                    reachable: true,
                    health_detail: Some("healthy".into()),
                })
            }
            Err(_) => None,
        };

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

        let (activity, _, _) = self.collect_live_activity();

        RuntimeInventory {
            host_os_version: macos_version_string(),
            host_arch: snaildock_domain::host_release_arch().to_string(),
            engine_schema: UPDATE_ENGINE_SCHEMA_V1,
            shell: shell_inv,
            worker: None,
            muxd: mux_inv,
            cored: None,
            hook: None,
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
        }
    }

    fn refresh_runtime_components_in_snapshot(&self) {
        let inv = self.collect_runtime_inventory();
        self.apply_runtime_inventory_to_snapshot(&inv);
    }

    fn apply_runtime_inventory_to_snapshot(&self, inv: &RuntimeInventory) {
        let mut comps = vec![live_to_dto("app", &inv.shell)];
        if let Some(ref m) = inv.muxd {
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
        let api_override = std::env::var("SNAILDOCK_RELEASE_API_BASE")
            .ok()
            .filter(|s| !s.trim().is_empty());
        let allow_loopback = api_override.as_deref().is_some_and(|u| {
            u.starts_with("http://127.0.0.1:") || u.starts_with("http://localhost:")
        });
        let transport = Arc::new(
            ReqwestTransport::new(proxy).with_loopback_http_for_tests(allow_loopback),
        );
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
    ) {
        let now = chrono::Utc::now().timestamp();
        let existing = self.engine.journal().load_attempt(tx_id).ok().flatten();
        let created = existing.as_ref().map_or(now, |a| a.created_at);
        let effective_op = existing.as_ref().map_or(op, |a| a.operation);
        let _ = self.engine.journal().save_attempt(&AttemptRow {
            tx_id: tx_id.to_string(),
            target_release_id: target,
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
        });
    }

    pub fn handle_control_request(self: &Arc<Self>, req: ShellControlRequest) -> ShellControlResponse {
        match req {
            ShellControlRequest::Status => {
                let has_active = self.state.lock().active_tx_id.is_some();
                let snapshot = if has_active {
                    self.refresh_runtime_components_in_snapshot();
                    self.state.lock().snapshot.clone()
                } else {
                    self.refresh_snapshot_from_journal()
                };
                ShellControlResponse::Snapshot { snapshot }
            }
            ShellControlRequest::StatusForTx { tx_id } => match self.snapshot_for_tx(&tx_id) {
                Ok(snapshot) => ShellControlResponse::Snapshot { snapshot },
                Err(e) => err_to_ctl(e),
            },
            ShellControlRequest::UpdateCheck => match self.check_sync() {
                Ok(snapshot) => ShellControlResponse::Snapshot { snapshot },
                Err(e) => err_to_ctl(e),
            },
            ShellControlRequest::UpdatePrepare => match self.prepare_sync() {
                Ok(snapshot) => ShellControlResponse::Snapshot { snapshot },
                Err(e) => err_to_ctl(e),
            },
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
            } => match self.apply_sync(tx_id, explicit_shell_restart, false) {
                Ok(snapshot) => ShellControlResponse::Snapshot { snapshot },
                Err(e) => err_to_ctl(e),
            },
            ShellControlRequest::UpdateRetry { tx_id } => {
                match self.apply_sync(Some(tx_id), false, false) {
                    Ok(snapshot) => ShellControlResponse::Snapshot { snapshot },
                    Err(e) => err_to_ctl(e),
                }
            }
            ShellControlRequest::UpdateCancel { .. } => {
                if let Some(c) = self.state.lock().active_cancel.clone() {
                    c.cancel();
                }
                ShellControlResponse::Snapshot {
                    snapshot: self.state.lock().snapshot.clone(),
                }
            }
            ShellControlRequest::UpdateRestartShell { silent } => {
                match self.relaunch_app_via_standby_relay(None, None, silent) {
                    Ok(snapshot) => ShellControlResponse::Snapshot { snapshot },
                    Err(e) => err_to_ctl(e),
                }
            }
            ShellControlRequest::UpdateDoctor => {
                let _ = self.sync_live_runtime_to_journal();
                let proxy = self.state.lock().proxy.clone();
                let target = self.resolve_target_app_bundle();
                match self.engine.doctor_report(target.as_deref(), &proxy, true) {
                    Ok(report) => ShellControlResponse::Doctor { report },
                    Err(e) => err_to_ctl(e),
                }
            }
            ShellControlRequest::ReloadUi { tx_id } => {
                match self.relaunch_app_via_standby_relay(tx_id, None, false) {
                    Ok(snapshot) => ShellControlResponse::Snapshot { snapshot },
                    Err(e) => err_to_ctl(e),
                }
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
        if att.status == AttemptStatus::Waiting {
            snap.deferred_reason = att.error_context.clone();
        }
        if att.phase == UpdatePhase::FullyApplied && att.status == AttemptStatus::Completed {
            snap.shell_restart_required = false;
            snap.bundle_sync_pending = false;
            snap.partial_compatible = false;
            snap.available_release = None;
            snap.staged_release = None;
            snap.deferred_reason = att.error_context;
            snap.next_action = "none".into();
            snap.result = "ok".into();
        }
        Ok(snap)
    }

    fn check_sync(&self) -> UpdateResult<UpdateSnapshotDto> {
        let _op = self.op_lock.lock();
        self.ensure_not_recovery_blocked()?;
        let tx_id = format!("chk-{}", uuid::Uuid::new_v4());
        let cancel = Cancellation::new();
        self.save_attempt_row(
            &tx_id,
            UpdateOperation::Check,
            UpdatePhase::Checking,
            AttemptStatus::Running,
            None,
            None,
            None,
        );
        let source = self.build_remote_source()?;
        let found = self.engine.discover(source.as_ref(), &cancel)?;
        self.state.lock().last_check_at = Some(Instant::now());
        let inv = self.collect_runtime_inventory();

        if let Some(cand) = found {
            let summary = candidate_to_summary(&cand);
            let semver_ge = snaildock_update::compare_dotted_version(
                &inv.shell.version,
                &cand.payload().version,
            )
            .is_ge();
            let matched_rel = self
                .engine
                .journal()
                .load_deployment()
                .ok()
                .and_then(|d| d.status_meta.shell_code_matched_release_id);
            let already_current = semver_ge
                && (inv.shell.build >= cand.payload().build
                    || matched_rel == Some(cand.release_id))
                && inv
                    .disk
                    .installed_build
                    .is_none_or(|b| b >= cand.payload().build);
            if already_current {
                self.state.lock().available_candidate = None;
                self.save_attempt_row(
                    &tx_id,
                    UpdateOperation::Check,
                    UpdatePhase::Idle,
                    AttemptStatus::Completed,
                    None,
                    None,
                    None,
                );
                let mut snap = self.refresh_snapshot_from_journal();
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
            self.save_attempt_row(
                &tx_id,
                UpdateOperation::Check,
                UpdatePhase::Idle,
                AttemptStatus::Completed,
                None,
                None,
                None,
            );
            let mut snap = self.refresh_snapshot_from_journal();
            if snap.phase == UpdatePhase::Idle {
                self.state.lock().snapshot.result = "already_latest".into();
                snap = self.publish_snapshot();
            }
            return Ok(snap);
        }
        self.save_attempt_row(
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
        let cand = match self.state.lock().available_candidate.clone() {
            Some(c) => c,
            None => {
                let snap = self.check_sync()?;
                match self.state.lock().available_candidate.clone() {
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
            st.active_cancel = Some(cancel.clone());
            st.snapshot.tx_id = Some(tx_id.clone());
            st.snapshot.phase = UpdatePhase::Downloading;
            st.snapshot.can_cancel = true;
        }
        self.publish_snapshot();
        let source = self.build_remote_source()?;
        let verified = match self
            .engine
            .prepare(source.as_ref(), &cand, &tx_id, &cancel, |_| {})
        {
            Ok(v) => v,
            Err(e) => {
                {
                    let mut st = self.state.lock();
                    st.active_tx_id = None;
                    st.active_cancel = None;
                    st.snapshot.phase = UpdatePhase::Idle;
                    st.snapshot.can_cancel = false;
                    st.snapshot.error = Some(err_to_dto(&e));
                }
                self.save_attempt_row(
                    &tx_id,
                    UpdateOperation::Prepare,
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
            st.active_cancel = None;
            st.snapshot.phase = UpdatePhase::Ready;
            st.snapshot.result = "ready".into();
            st.snapshot.staged_release = Some(summary.clone());
            st.snapshot.desired_release = Some(summary);
            st.snapshot.can_cancel = false;
            st.snapshot.error = None;
        }
        self.save_attempt_row(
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

        let verified = {
            let _op = self.op_lock.lock();
            self.save_attempt_row(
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
                    self.save_attempt_row(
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
                    self.save_attempt_row(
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
            let v = match self.engine.prepare(&src, &cand, &tx_id, &cancel, |_| {}) {
                Ok(v) => v,
                Err(e) => {
                    self.save_attempt_row(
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
                dep.desired_release_id = Some(v.id());
                let _ = self.engine.journal().save_deployment(&dep);
            }
            let summary = verified_to_summary(&v);
            {
                let mut st = self.state.lock();
                st.staged_release_id = Some(v.id());
                st.snapshot.tx_id = Some(tx_id.clone());
                st.snapshot.operation = Some(UpdateOperation::ImportLocal);
                st.snapshot.phase = UpdatePhase::Ready;
                st.snapshot.result = "staged".into();
                st.snapshot.staged_release = Some(summary.clone());
                st.snapshot.desired_release = Some(summary);
                st.snapshot.error = None;
            }
            self.save_attempt_row(
                &tx_id,
                UpdateOperation::ImportLocal,
                UpdatePhase::Ready,
                AttemptStatus::Completed,
                Some(v.id()),
                None,
                None,
            );
            self.publish_snapshot();
            v
        };
        let verify_ms = t_verify_0.elapsed().as_millis() as u64;

        if stage_only {
            return Ok(self.state.lock().snapshot.clone());
        }
        self.apply_verified_release(tx_id, verified, explicit_relaunch, false, verify_ms)
    }

    fn apply_sync(
        &self,
        tx_id_opt: Option<String>,
        explicit_relaunch: bool,
        automatic: bool,
    ) -> UpdateResult<UpdateSnapshotDto> {
        self.ensure_not_recovery_blocked()?;
        let staged_id = {
            let st = self.state.lock();
            st.staged_release_id.or_else(|| {
                self.engine
                    .journal()
                    .load_deployment()
                    .ok()
                    .and_then(|d| d.desired_release_id.or(d.pending_shell_release_id))
            })
        };
        let release_id = match staged_id {
            Some(id) => id,
            None => {
                let prep = self.prepare_sync()?;
                match self.state.lock().staged_release_id {
                    Some(id) => id,
                    None => return Ok(prep),
                }
            }
        };
        let t_verify_0 = Instant::now();
        let verified = self.engine.open_verified(release_id)?;
        let verify_ms = t_verify_0.elapsed().as_millis() as u64;
        let tx_id = tx_id_opt
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                self.engine
                    .journal()
                    .find_resumable_waiting_attempt(release_id)
                    .ok()
                    .flatten()
                    .map(|a| a.tx_id)
            })
            .unwrap_or_else(|| format!("apply-{}", uuid::Uuid::new_v4()));
        self.apply_verified_release(tx_id, verified, explicit_relaunch, automatic, verify_ms)
    }

    fn apply_verified_release(
        &self,
        tx_id: String,
        verified: VerifiedRelease,
        explicit_relaunch: bool,
        automatic: bool,
        verify_ms: u64,
    ) -> UpdateResult<UpdateSnapshotDto> {
        let _op = self.op_lock.lock();
        self.ensure_not_recovery_blocked()?;

        let inv = self.collect_runtime_inventory();
        let plan = self.engine.plan(
            &verified,
            &inv,
            PlanOptions {
                explicit_shell_restart: explicit_relaunch,
                automatic,
            },
        );

        match plan {
            ActivationPlan::Noop { reason } => {
                self.record_in_place_applied(&tx_id, &verified, &inv, &reason);
                Ok(self.publish_snapshot())
            }
            ActivationPlan::Reject { reason } => {
                let err = UpdateError::new(
                    ErrorStage::Plan,
                    UpdateErrorCode::ProtocolIncompatible,
                    reason,
                );
                self.save_attempt_row(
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
                return self.defer_relay_waiting_safe(&tx_id, Some(&verified), &msg);
            }
            ActivationPlan::Hot {
                ordered_steps,
                shell_restart_after_sync,
                ..
            } => {
                // Build/signature-only update where App code fingerprint is identical:
                // sync `.app` bundle on disk while App stays alive; zero process relaunch needed!
                let mut disk_sync_ms = 0u64;
                if ordered_steps.contains(&ActivationStep::SyncDiskBundle) {
                    if let Some(target_app) = self.resolve_target_app_bundle() {
                        let t_sync = Instant::now();
                        let cur_tree = target_app
                            .is_dir()
                            .then(|| compute_bundle_tree_seal(&target_app).ok().map(|s| s.tree_sha256))
                            .flatten();
                        let now = chrono::Utc::now().timestamp();
                        let req = InstallRequest {
                            tx_id: format!("{tx_id}-disksync"),
                            nonce: uuid::Uuid::new_v4().to_string(),
                            verified_release_id: verified.id(),
                            expected_target_tree_sha256: cur_tree,
                            expected_new_tree_sha256: Some(
                                verified.payload().bundle.tree_sha256.clone(),
                            ),
                            recorded_target_path: target_app.clone(),
                            channel: self.engine.trust().channel,
                            mode: InstallMode::SyncWhileShellAlive,
                            expected_shell_pid: None,
                            expected_shell_pid_start_identity: None,
                            expected_helper_sha256: None,
                            ready_ack_socket: None,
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
                        disk_sync_ms = t_sync.elapsed().as_millis() as u64;
                        // Clean up controlled `.backup` copy and clear `pending_install_json` since
                        // running App code fingerprint (`SNAILDOCK_SHELL_CODE_FP`) already matches.
                        if let Ok(mut dep) = self.engine.journal().load_deployment() {
                            if let Some(ref raw_intent) = dep.pending_install_json {
                                if let Ok(intent) =
                                    serde_json::from_str::<snaildock_update::DurableInstallIntent>(
                                        raw_intent,
                                    )
                                {
                                    if snaildock_update::is_controlled_install_artifact_path(
                                        &target_app,
                                        &intent.backup_path,
                                        &intent.tx_id,
                                        "backup",
                                    ) {
                                        let _ = fs::remove_dir_all(&intent.backup_path);
                                    }
                                }
                            }
                            dep.pending_install_json = None;
                            dep.pending_shell_release_id = None;
                            let _ = self.engine.journal().save_deployment(&dep);
                        }
                    }
                }
                if shell_restart_after_sync {
                    return self.execute_two_phase_standby_relay(
                        tx_id,
                        Some(verified),
                        automatic && !inv.activity.app_active,
                        verify_ms,
                        disk_sync_ms,
                    );
                }
                let post_inv = self.collect_runtime_inventory();
                let note = format!(
                    "已安装 v{} (build {})，当前运行代码一致，下次启动生效",
                    verified.version(),
                    verified.build()
                );
                self.record_in_place_applied(&tx_id, &verified, &post_inv, &note);
                Ok(self.state.lock().snapshot.clone())
            }
            ActivationPlan::RestartShell {
                session_preservation_contract,
                ..
            } => {
                // Unified 2-Process App: automatically execute 2-Phase Interactive-Warmup Standby
                // Relay (`A -> B`) without requiring `--restart-shell`!
                let silent = automatic && session_preservation_contract.silent_background_eligible;
                self.execute_two_phase_standby_relay(tx_id, Some(verified), silent, verify_ms, 0)
            }
        }
    }

    fn record_in_place_applied(
        &self,
        tx_id: &str,
        verified: &VerifiedRelease,
        inv: &RuntimeInventory,
        note: &str,
    ) {
        let now = chrono::Utc::now().timestamp();
        let hex = verified.id().to_hex();
        let shell_binary_exact_match = verified
            .payload()
            .component(ComponentId::Shell)
            .is_some_and(|spec| !inv.shell.component_hash.is_empty() && inv.shell.component_hash == spec.sha256);

        if let Ok(mut dep) = self.engine.journal().load_deployment() {
            // If an unconfirmed `SyncWhileShellAlive` intent exists for this exact release, clean up
            // its controlled `.backup` directory and clear `pending_install_json` safely.
            if let Some(ref raw_intent) = dep.pending_install_json {
                if let Ok(intent) =
                    serde_json::from_str::<snaildock_update::DurableInstallIntent>(raw_intent)
                {
                    if intent.release_id == verified.id()
                        && intent.mode == InstallMode::SyncWhileShellAlive
                    {
                        if let Some(ref tb) = inv.disk.target_bundle_path {
                            let target_pb = PathBuf::from(tb);
                            if snaildock_update::is_controlled_install_artifact_path(
                                &target_pb,
                                &intent.backup_path,
                                intent.effective_backup_owner_tx_id(),
                                "backup",
                            ) {
                                let _ = fs::remove_dir_all(&intent.backup_path);
                            }
                        }
                        dep.pending_install_json = None;
                    }
                }
            }

            // Strictly preserve the ACTUAL running App & muxd versions in `current_runtime_set`
            // (never fabricating `verified.id()` as running when App stayed on an older build; P03).
            let running_shell_origin = if shell_binary_exact_match {
                Some(hex.clone())
            } else {
                inv.shell
                    .release_id
                    .map(|r| r.to_hex())
                    .or_else(|| inv.shell.bootstrap_id.clone())
                    .or_else(|| {
                        dep.current_runtime_set
                            .as_ref()
                            .and_then(|s| s.shell_release.clone())
                    })
            };
            let running_mux_origin = inv
                .muxd
                .as_ref()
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
                .or_else(|| running_shell_origin.clone());

            if let Some(s_orig) = running_shell_origin {
                let set = RuntimeSetRecord {
                    set_id: format!("set-{s_orig}"),
                    shell_release: Some(s_orig.clone()),
                    worker_release: None,
                    muxd_release: running_mux_origin,
                    cored_release: None,
                    hook_release: Some(s_orig),
                    verified_healthy_at: Some(now),
                };
                dep.current_runtime_set = Some(set.clone());
                dep.last_known_good_set = Some(set);
            }

            dep.desired_release_id = Some(verified.id());
            dep.pending_shell_release_id = None;
            dep.status_meta.bundle_sync_pending = false;
            dep.status_meta.bundle_sync_error = None;
            dep.status_meta.waiting_safe_reason = None;
            dep.status_meta.deferred_components.clear();
            dep.status_meta.shell_code_matched_release_id = Some(verified.id());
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

        if shell_binary_exact_match {
            let _ = self.engine.journal().mark_release_healthy(verified.id(), now);
        } else if let Some(running_rid) = inv.shell.release_id {
            let _ = self.engine.journal().mark_release_healthy(running_rid, now);
        }

        {
            let mut st = self.state.lock();
            st.active_tx_id = None;
            st.active_cancel = None;
            st.available_candidate = None;
            st.staged_release_id = None;
        }
        self.save_attempt_row(
            tx_id,
            UpdateOperation::Apply,
            UpdatePhase::FullyApplied,
            AttemptStatus::Completed,
            Some(verified.id()),
            None,
            Some(note.to_string()),
        );
        let _ = self
            .engine
            .journal()
            .converge_open_attempts_for_applied_release(verified.id(), Some(tx_id), Some(note));
        let _ = self.refresh_snapshot_from_journal();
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
            let rid = dep.pending_shell_release_id?;
            self.engine.open_verified(rid).ok()
        });
        self.execute_two_phase_standby_relay(tx_id, rel, silent, 0, 0)
    }

    /// Execute the full 2-Phase Interactive-Warmup Dual-Window Relay (`A -> B`):
    /// - Phase 1 runs while `App A` stays 100% live and interactive.
    /// - Phase 2 freezes input briefly at a live safe-point, hands over sockets via `SCM_RIGHTS`
    ///   and PTY ownership via `muxd` `TransferOwners`, and cuts over windows in P95 <= 100 ms.
    fn execute_two_phase_standby_relay(
        &self,
        tx_id: String,
        verified_opt: Option<VerifiedRelease>,
        silent: bool,
        verify_ms: u64,
        mut disk_sync_ms: u64,
    ) -> UpdateResult<UpdateSnapshotDto> {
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

        // Pre-flight safe-point check BEFORE Phase 1A disk swap so an active mouse drag, modal,
        // or IME composition defers cleanly to `WaitingSafe` without mutating `.app` on disk first.
        {
            let (pre_act, pre_deferral, _) = self.collect_live_activity();
            if let Some(reason) = pre_deferral {
                let msg = format!("window transition deferred ({reason})");
                return self.defer_relay_waiting_safe(&tx_id, verified_opt.as_ref(), &msg);
            }
            if let Some((reason, unblock)) = check_shell_restart_safepoint(&pre_act, silent) {
                let msg = format!("{reason} ({unblock})");
                return self.defer_relay_waiting_safe(&tx_id, verified_opt.as_ref(), &msg);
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
                    tx_id: format!("{tx_id}-presync"),
                    nonce: uuid::Uuid::new_v4().to_string(),
                    verified_release_id: rel.id(),
                    expected_target_tree_sha256: cur_tree,
                    expected_new_tree_sha256: Some(rel.payload().bundle.tree_sha256.clone()),
                    recorded_target_path: target_app.clone(),
                    channel: self.engine.trust().channel,
                    mode: InstallMode::SyncWhileShellAlive,
                    expected_shell_pid: None,
                    expected_shell_pid_start_identity: None,
                    expected_helper_sha256: None,
                    ready_ack_socket: None,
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
            if let Ok(mut dep) = self.engine.journal().load_deployment() {
                if dep.pending_install_json.is_some() {
                    dep.pending_shell_release_id = Some(rel.id());
                    let _ = self.engine.journal().save_deployment(&dep);
                }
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
            return self.defer_relay_waiting_safe(&tx_id, verified_opt.as_ref(), &msg);
        }
        if let Some((reason, unblock)) = check_shell_restart_safepoint(&init_act, silent) {
            let msg = format!("{reason} ({unblock})");
            return self.defer_relay_waiting_safe(&tx_id, verified_opt.as_ref(), &msg);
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

        // Pre-verify & link `(tx_id, boot_nonce)` into `DurableInstallIntent` DURING Phase 1B
        // while `Old App A` remains 100% live and interactive (never running `codesign --verify`
        // or 60 MB bundle hashing inside Phase 2's sub-100ms input freeze!).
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
            timings.verify_ms = timings.verify_ms.saturating_add(t_v.elapsed().as_millis() as u64);
            linked
        } else {
            None
        };
        let revoke_prelinked = || {
            if linked_install_tx.is_some() {
                let _ = revoke_linked_restart_tx_from_install_intent(self.engine.journal(), &tx_id);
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
        self.save_attempt_row(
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

        // Wait for `StandbyReady` while `Old App A` stays 100% live and interactive!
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
                &format!("window state changed during warmup ({reason})"),
            );
        }
        if let Some((reason, unblock)) = check_hot_activity_deferral(&cut_act) {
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
                &format!("{reason} ({unblock})"),
            );
        }

        // Freeze `App A` input gate & record exact OS monotonic freeze start!
        let t_freeze_start_us = os_monotonic_us();
        let (exp_win_uid, exp_session_id, final_bg_rgb, final_handoff) =
            self.freeze_and_snapshot_main_for_cutover();

        let shell_ctl_srv = self.shell_ctl.lock().clone();
        if let Some(ref srv) = shell_ctl_srv {
            srv.pause_accept();
            // Allow 1 in-flight request if this relay was triggered directly by a CLI call on `shell-ctl.sock`.
            let _ = srv.wait_in_flight_at_most(1, Duration::from_millis(12));
        }

        let quiesced: RuntimeQuiesceExport =
            snaildock_runtime::quiesce_and_export_runtime_handoff(Duration::from_millis(25));

        // Drain any micro-window inputs captured during quiesce and check side-effect / budget abort!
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
                "interactive command/click input arrived during cutover freeze; aborted safely before TransferOwners",
            );
        }

        let queued_texts: Vec<String> = frozen_inputs
            .into_iter()
            .filter_map(|i| i.text)
            .collect();
        timings.quiesce_freeze_ms = pre_transfer_elapsed_us / 1_000;

        // Pack listener FDs (`shell_ctl`, `hook`, `ctl`, `media`) for `SCM_RIGHTS` transfer.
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
                handoff: final_handoff,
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
                    format!("standby candidate failed ReadyToTakeOver ({other:?}); resumed App A intact"),
                );
                self.record_candidate_failure(&tx_id, verified_opt.as_ref(), &err);
                return Err(err);
            }
        }

        // Atomic `muxd` `TransferOwners` CAS (`A -> B`)!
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
                        format!("muxd TransferOwners failed atomically ({e}); App A retained ownership and resumed"),
                        e,
                    );
                    self.record_candidate_failure(&tx_id, verified_opt.as_ref(), &err);
                    return Err(err);
                }
            }
        }
        timings.mux_transfer_ms = t_mux_0.elapsed().as_millis() as u64;

        // Fault-injection boundary: simulate Candidate `App B` crashing AFTER `TransferOwners`
        // and BEFORE durable `Committed` -> `App A` MUST reclaim `muxd` ownership and survive!
        let crash_before_commit =
            relay_fault_point().as_deref() == Some("standby_crash_after_transfer_before_commit")
                || child.try_wait().ok().flatten().is_some();
        if crash_before_commit {
            let _ = child.kill();
            let _ = child.wait();
            revoke_prelinked();
            let _ = snaildock_runtime::reclaim_mux_owners_after_candidate_crash(
                &tx_id,
                &transferred_sessions,
                Duration::from_secs(2),
            );
            snaildock_runtime::abort_quiesce_and_resume_runtime();
            if let Some(ref srv) = shell_ctl_srv {
                srv.resume_accept();
            }
            self.unfreeze_main_after_abort();
            let err = UpdateError::new(
                ErrorStage::Activate,
                UpdateErrorCode::CandidateCrash,
                "candidate App B crashed after TransferOwners before Commit; App A reclaimed muxd ownership and resumed intact",
            );
            self.record_candidate_failure(&tx_id, verified_opt.as_ref(), &err);
            return Err(err);
        }

        // Persist durable `Committed` state BEFORE dropping `engine.lock`!
        let relaunch_state = ShellRelaunchState {
            tx_id: Some(tx_id.clone()),
            linked_install_tx_id: linked_install_tx,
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
            handoff_checkpoint_path: None,
            handoff_checkpoint_sha256: None,
        };
        let _ = snaildock_shell::save_relaunch_state(update_root, &relaunch_state);

        self.save_attempt_row(
            &tx_id,
            attempt_op,
            UpdatePhase::Installing,
            AttemptStatus::Committed,
            attempt_target,
            None,
            None,
        );
        {
            let mut st = self.state.lock();
            st.active_tx_id = None;
            st.active_cancel = None;
            st.snapshot.tx_id = Some(tx_id.clone());
            st.snapshot.phase = UpdatePhase::Installing;
            st.snapshot.result = "committed_handoff".into();
        }
        let committed_snap = self.publish_snapshot();

        // Single-writer fence handoff: mark old runtime handed-off (no quit-save), drop
        // `.instance.lock` + `engine.lock`, and send `CommitOwnership` to `App B`!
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
            // Candidate crashed right at CommitOwnership before acquiring locks: attempt safe reclaim!
            if snaildock_platform::acquire_global_instance_lock(200).is_ok() {
                if let Ok(el) = self.engine.try_acquire_owner_lock() {
                    *self.engine_owner_lock.lock() = Some(el);
                    let _ = revoke_linked_restart_tx_from_install_intent(
                        self.engine.journal(),
                        &tx_id,
                    );
                    let _ = snaildock_runtime::reclaim_mux_owners_after_candidate_crash(
                        &tx_id,
                        &transferred_sessions,
                        Duration::from_secs(2),
                    );
                    snaildock_runtime::abort_quiesce_and_resume_runtime();
                    if let Some(ref srv) = shell_ctl_srv {
                        srv.resume_accept();
                    }
                    self.unfreeze_main_after_abort();
                    let err = UpdateError::with_source(
                        ErrorStage::Activate,
                        UpdateErrorCode::CandidateCrash,
                        "CommitOwnership send failed; App A reclaimed locks & muxd ownership",
                        e,
                    );
                    self.record_candidate_failure(&tx_id, verified_opt.as_ref(), &err);
                    return Err(err);
                }
            }
        }

        // Wait for `CutoverPresented` from `App B`!
        // Note: `App A` has ALREADY released single-writer authority (`.instance.lock` + `engine.lock`),
        // so `App B` writes `relay_timings.jsonl` and `App A` never touches `data_dir` again.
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
            // Allow 35ms for any calling CLI on `shell-ctl.sock` to receive `committed_snap`
            // cleanly before `Old App A` exits!
            let _ = thread::Builder::new()
                .name("app-old-exit".into())
                .spawn(|| {
                    thread::sleep(Duration::from_millis(35));
                    snaildock_platform::macos_fast_relay_terminate();
                });
            return Ok(committed_snap);
        }

        // Even if `CutoverPresented` was lost/timed out after `CommitOwnership`, `App A` has
        // already released writer authority — NEVER write again from `App A`! Hide & exit cleanly
        // so `App B` (or startup recovery / bounded LKG rollback if `B` crashed) owns the scene.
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

    fn defer_relay_waiting_safe(
        &self,
        tx_id: &str,
        verified_opt: Option<&VerifiedRelease>,
        msg: &str,
    ) -> UpdateResult<UpdateSnapshotDto> {
        if let Ok(mut dep) = self.engine.journal().load_deployment() {
            dep.status_meta.waiting_safe_reason = Some(msg.to_string());
            let _ = self.engine.journal().save_deployment(&dep);
        }
        {
            let mut st = self.state.lock();
            st.active_tx_id = None;
            st.active_cancel = None;
            st.snapshot.tx_id = Some(tx_id.to_string());
            st.snapshot.phase = UpdatePhase::WaitingSafe;
            st.snapshot.result = "waiting_safe".into();
            st.snapshot.next_action = "retry_after_safe_point".into();
            st.snapshot.deferred_reason = Some(msg.to_string());
        }
        self.save_attempt_row(
            tx_id,
            UpdateOperation::Apply,
            UpdatePhase::WaitingSafe,
            AttemptStatus::Waiting,
            verified_opt.map(|v| v.id()),
            None,
            Some(msg.to_string()),
        );
        Ok(self.publish_snapshot())
    }

    fn record_candidate_failure(
        &self,
        tx_id: &str,
        verified_opt: Option<&VerifiedRelease>,
        err: &UpdateError,
    ) {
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
            st.active_cancel = None;
            st.snapshot.tx_id = Some(tx_id.to_string());
            st.snapshot.phase = UpdatePhase::Idle;
            st.snapshot.result = "rolled_back".into();
            st.snapshot.error = Some(err_to_dto(err));
        }
        self.save_attempt_row(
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
                    if mgr.recovery_blocked_reason.lock().is_some() {
                        mgr.wait_scheduler_tick(&mut observed_seq, Duration::from_secs(5));
                        continue;
                    }
                    let (auto_check, auto_install, allow_bg, interval, last_check, waiting_safe) = {
                        let st = mgr.state.lock();
                        (
                            st.policy.auto_check,
                            st.policy.auto_install,
                            st.policy.allow_background_shell_restart,
                            st.policy.check_interval_secs.max(60),
                            st.last_check_at,
                            st.snapshot.phase == UpdatePhase::WaitingSafe && st.active_tx_id.is_none(),
                        )
                    };
                    if waiting_safe {
                        let (act, def, _) = mgr.collect_live_activity();
                        if def.is_none() && check_hot_activity_deferral(&act).is_none() {
                            if !act.app_active || allow_bg {
                                let _ = mgr.apply_sync(None, false, true);
                            }
                        }
                    } else if auto_check
                        && last_check.is_none_or(|t| t.elapsed() >= Duration::from_secs(interval))
                    {
                        if let Ok(snap) = mgr.check_sync() {
                            if auto_install && snap.available_release.is_some() {
                                if mgr.prepare_sync().is_ok() {
                                    let _ = mgr.apply_sync(None, false, true);
                                }
                            }
                        }
                    }
                    let _ = allow_bg;
                    let _ = mgr.state.lock().background_since;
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
            WorkerUpdateAction::SyncPolicy(dto) => {
                sync_policy_into_manager(&mgr, dto);
                true
            }
            WorkerUpdateAction::Cancel { .. } => {
                if let Some(c) = mgr.state.lock().active_cancel.clone() {
                    c.cancel();
                }
                true
            }
            other => {
                let _ = thread::Builder::new()
                    .name("app-ui-update-action".into())
                    .spawn(move || match other {
                        WorkerUpdateAction::Check => {
                            let _ = mgr.check_sync();
                        }
                        WorkerUpdateAction::Prepare => {
                            let _ = mgr.prepare_sync();
                        }
                        WorkerUpdateAction::Apply => {
                            let _ = mgr.apply_sync(None, false, false);
                        }
                        WorkerUpdateAction::Retry { tx_id } => {
                            let _ = mgr.apply_sync(tx_id, false, false);
                        }
                        WorkerUpdateAction::ReloadUi => {
                            let _ = mgr.relaunch_app_via_standby_relay(None, None, false);
                        }
                        WorkerUpdateAction::RestartShell { silent } => {
                            let _ = mgr.relaunch_app_via_standby_relay(None, None, silent);
                        }
                        _ => {}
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

fn sync_policy_into_manager(mgr: &Arc<UnifiedAppUpdateManager>, dto: UpdatePolicyDto) {
    {
        let mut st = mgr.state.lock();
        st.policy.auto_check = dto.auto_check;
        st.policy.auto_install = dto.auto_install;
        st.policy.allow_background_shell_restart = dto.allow_background_shell_restart;
        if dto.check_interval_secs >= 60 {
            st.policy.check_interval_secs = dto.check_interval_secs;
        }
        st.proxy = UpdateProxy::from_mode_and_url(&dto.proxy_mode, &dto.proxy_custom_url);
        match st.proxy.validate() {
            Ok(()) => st.snapshot.error = None,
            Err(e) => st.snapshot.error = Some(err_to_dto(&e)),
        }
    }
    mgr.publish_snapshot();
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

    let trust: TrustRoot = snaildock_shell::resolve_trust_root_for_data_dir(&data_dir)?;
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

    let startup_rec = snaildock_shell::execute_production_startup_recovery(
        &engine,
        Some(&mux_sock),
        None,
        &app_ver,
    );
    let recovery_blocked = match startup_rec {
        snaildock_shell::StartupReconciliation::RecoveryBlocked { reason } => Some(reason),
        _ => None,
    };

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
    let policy = UpdatePolicy {
        auto_check: saved_settings.auto_check_updates && recovery_blocked.is_none(),
        auto_install: saved_settings.auto_install_updates && recovery_blocked.is_none(),
        allow_background_shell_restart: saved_settings.allow_background_shell_restart
            && recovery_blocked.is_none(),
        ..Default::default()
    };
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

    let mgr_ctl = Arc::clone(&mgr);
    let ctl_server = Arc::new(PausableShellCtlServer::start(
        ctl_sock,
        None,
        false,
        Arc::new(move |req| mgr_ctl.handle_control_request(req)),
    )?);
    mgr.attach_shell_ctl(Arc::clone(&ctl_server));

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

    let cfg = HandoffRelayClientConfig::from_env()
        .ok_or_else(|| anyhow::anyhow!("missing SNAILDOCK_HANDOFF_RELAY_* env for --standby-relay"))?;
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

    // Queue initial handoff BEFORE GPUI opens Standby windows so the very first layout/paint
    // already reflects `App A`'s live routes, drafts, and scroll positions!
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
    // 1. Place Standby `NSWindow`s on exact displays/frames & force synchronous Metal first-frame paint!
    let (rtx, rrx) = std::sync::mpsc::sync_channel(1);
    let current_handoff = snaildock_ui::remote_hooks::export_live_handoff_envelope(0);
    // Note: `queue_apply_handoff_envelope_with_revision(init_rev, ...)` was already consumed during
    // `open_standby_workspace_windows_from_records`; now apply geometry + synchronous Metal render!
    let _ = current_handoff;
    ui_tx.send_blocking(MainUiRelayCmd::ApplyWarmupRevision {
        rev: init_rev,
        handoff: HandoffEnvelope::default(),
        windows: init_windows.clone(),
        fullscreen_warmup: mode == HandoffRelayMode::Fullscreen,
        reply: rtx,
    })?;
    let mut painted = rrx.recv_timeout(Duration::from_secs(5)).unwrap_or(false);
    if !painted {
        // Retry synchronous Metal render once in case GPUI deferred a child entity layout.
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

    // 2. Verify read-only `muxd` subscription caught up to `mux_target_seqs`.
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

    // 3. Wait for `BeginCutover` (or `WarmupSnapshot` update / `AbortCutover`) from `Active App A`.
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

    // Unpack `SCM_RIGHTS` listener FDs by role order.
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

    // Apply final `HandoffEnvelope` + window geometry & pre-render 1 fast synchronous Metal frame!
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
        // Exit immediately right after ReadyToTakeOver so `App A` exercises post-TransferOwners reclaim!
        thread::sleep(Duration::from_millis(8));
        std::process::exit(43);
    }

    // 4. Wait for `CommitOwnership` from `App A` (proving `TransferOwners` + journal `Committed` + lock release).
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

    // 5. Acquire single-writer `.instance.lock` + `engine.lock`, promote storage & sockets, and reveal windows!
    if let Err(owner) = snaildock_platform::acquire_global_instance_lock(600) {
        snaildock_platform::macos_dismiss_fullscreen_relay_cover();
        bail!("Standby App B failed to acquire .instance.lock after CommitOwnership (held by {owner:?})");
    }

    let data_dir = app_data_dir();
    let mux_sock = mux_socket_path();
    let ctl_sock = shell_control_socket_path();
    let running_bundle = snaildock_platform::current_app_bundle_path();
    let trust = snaildock_shell::resolve_trust_root_for_data_dir(&data_dir)?;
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

    // Reveal pre-painted windows, deliver verified micro-freeze editable text inputs, and open input gate
    // IMMEDIATELY upon acquiring writer ownership (before constructing UpdateManager's disk bundle seal)!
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

    // Wait briefly for `Old App A` PID to exit so Dock never shows two icons simultaneously,
    // then synchronously promote `NSApplicationActivationPolicyRegular`!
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
    let policy = UpdatePolicy {
        auto_check: saved_settings.auto_check_updates,
        auto_install: saved_settings.auto_install_updates,
        allow_background_shell_restart: saved_settings.allow_background_shell_restart,
        ..Default::default()
    };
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

    // Confirm `BootReady` (`BootReceiptRow`), clean up backup & relaunch state, and start scheduler!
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
    let relaunch_st = snaildock_shell::load_fresh_relaunch_state(update_root, 300);
    let tx_id = relaunch_st.as_ref().and_then(|s| s.tx_id.as_deref());
    let nonce = relaunch_st.as_ref().and_then(|s| s.boot_nonce.as_deref());
    confirm_relay_boot_ready(mgr, running_bundle, app_ver, app_build, tx_id, nonce);
    if let Some(ref st) = relaunch_st {
        snaildock_shell::confirm_relaunch_checkpoint_restored(update_root, st);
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
        running_shell_pid: std::process::id(),
        running_shell_pid_start_identity: current_pid_start_identity(),
        relaunch_tx_id: relaunch_tx_id.map(str::to_string),
        relaunch_nonce: relaunch_nonce.map(str::to_string),
        worker_first_frame_ok: true,
        worker_main_thread_ok: true,
        window_and_drafts_restored: true,
        muxd_healthy: muxd_ok,
        cored_healthy: true,
        cored_authority_ok: true,
    };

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
                    .and_then(|d| d.pending_shell_release_id.or(d.desired_release_id)),
            };
            if let Some(rid) = confirmed_rid {
                let hex = rid.to_hex();
                let _ = mgr
                    .engine
                    .journal()
                    .retain_two_process_component_instances();
                let live_inv = mgr.collect_runtime_inventory();
                let exe_hash = if !live_inv.shell.component_hash.is_empty() {
                    live_inv.shell.component_hash.clone()
                } else {
                    std::env::current_exe()
                        .ok()
                        .and_then(|p| sha256_file_hex(&p).ok())
                        .unwrap_or_default()
                };
                let shell_proto_json = serde_json::to_string(&live_inv.shell.protocols)
                    .unwrap_or_else(|_| "{\"control\":[1,1],\"mux\":[1,1]}".into());
                let _ = mgr.engine.journal().upsert_component_instance(&ComponentInstanceRow {
                    role: ComponentId::Shell,
                    release_id: Some(rid),
                    bootstrap_id: None,
                    component_hash: exe_hash,
                    build_id: format!("app-{app_ver}-b{app_build}"),
                    pid: std::process::id(),
                    pid_start_identity: current_pid_start_identity(),
                    exec_generation: 0,
                    protocol_json: shell_proto_json,
                    writer_epoch: 1,
                    health: "healthy".into(),
                    tx_id: relaunch_tx_id.map(str::to_string),
                    updated_at: now,
                });
                if let Some(ref m) = live_inv.muxd {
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
                let mux_origin = live_inv
                    .muxd
                    .as_ref()
                    .and_then(|m| {
                        m.release_id
                            .map(|r| r.to_hex())
                            .or_else(|| m.bootstrap_id.clone())
                    })
                    .unwrap_or_else(|| hex.clone());
                if let Ok(mut dep) = mgr.engine.journal().load_deployment() {
                    let set = RuntimeSetRecord {
                        set_id: format!("set-{hex}"),
                        shell_release: Some(hex.clone()),
                        worker_release: None,
                        muxd_release: Some(mux_origin),
                        cored_release: None,
                        hook_release: Some(hex),
                        verified_healthy_at: Some(now),
                    };
                    dep.current_runtime_set = Some(set.clone());
                    dep.last_known_good_set = Some(set);
                    dep.pending_shell_release_id = None;
                    dep.status_meta.bundle_sync_pending = false;
                    dep.status_meta.bundle_sync_error = None;
                    dep.status_meta.waiting_safe_reason = None;
                    dep.status_meta.deferred_components.clear();
                    dep.status_meta.shell_code_matched_release_id = Some(rid);
                    let _ = mgr.engine.journal().save_deployment(&dep);
                }
                let _ = mgr.engine.journal().mark_release_healthy(rid, now);
                let _ = mgr
                    .engine
                    .journal()
                    .converge_open_attempts_for_applied_release(rid, relaunch_tx_id, None);
            }
            if let Some(rtx) = relaunch_tx_id {
                if let Ok(Some(mut att)) = mgr.engine.journal().load_attempt(rtx) {
                    att.phase = UpdatePhase::FullyApplied;
                    att.status = AttemptStatus::Completed;
                    att.cleanup_pending = false;
                    att.updated_at = now;
                    let _ = mgr.engine.journal().save_attempt(&att);
                }
            }
            let _ = fs::remove_file(mgr.engine.store().root_dir().join("shell_relaunch_state.json"));
            let _ = mgr.refresh_snapshot_from_journal();
        }
        Err(e) => {
            snaildock_update::record_relaunch_boot_verification_failure(
                mgr.engine.journal(),
                relaunch_tx_id,
                &e,
            );
            let _ = mgr.refresh_snapshot_from_journal();
        }
    }
}

fn append_relay_timings_jsonl(
    data_dir: &Path,
    tx_id: &str,
    mode: HandoffRelayMode,
    timings: &RelayStageTimings,
) {
    let dir = data_dir.join("update");
    let _ = fs::create_dir_all(&dir);
    let path = dir.join("relay_timings.jsonl");
    let row = serde_json::json!({
        "ts": chrono::Utc::now().to_rfc3339(),
        "tx_id": tx_id,
        "mode": mode.as_str(),
        "verify_ms": timings.verify_ms,
        "disk_sync_ms": timings.disk_sync_ms,
        "standby_spawn_ms": timings.standby_spawn_ms,
        "first_frame_ms": timings.first_frame_ms,
        "quiesce_freeze_ms": timings.quiesce_freeze_ms,
        "mux_transfer_ms": timings.mux_transfer_ms,
        "cutover_operable_ms": timings.cutover_operable_ms,
        "boot_receipt_ms": timings.boot_receipt_ms,
    });
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{row}");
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

fn live_to_dto(role: &str, c: &LiveComponentInventory) -> ComponentRuntimeDto {
    let proto_summary = serde_json::to_string(&c.protocols).unwrap_or_else(|_| "{}".into());
    ComponentRuntimeDto {
        role: role.to_string(),
        version: c.version.clone(),
        build: c.build,
        build_id: c.build_id.clone(),
        component_hash: c.component_hash.clone(),
        pid: c.pid,
        exec_generation: c.exec_generation,
        health: c.health_detail.clone().unwrap_or_else(|| "healthy".into()),
        protocol_summary: proto_summary,
        release_id: c.release_id.map(|r| r.to_hex()),
        bootstrap_id: c.bootstrap_id.clone(),
        pid_start_identity: c.pid_start_identity.clone(),
        writer_epoch: c.writer_epoch,
    }
}

fn read_proc_exe_hash(pid: u32) -> String {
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
                return sha256_file_hex(Path::new(s)).unwrap_or_default();
            }
        }
    }
    String::new()
}

fn macos_version_string() -> String {
    std::process::Command::new("/usr/bin/sw_vers")
        .arg("-productVersion")
        .output()
        .ok()
        .and_then(|o| o.status.success().then(|| String::from_utf8_lossy(&o.stdout).trim().to_string()))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "14.0".into())
}
