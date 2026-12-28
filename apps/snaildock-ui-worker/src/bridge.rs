//! Tier 2 `HostSurfaceProtocol v1` transport bridge implementing both GPUI's
//! [`RemoteSurfaceBridge`] and `snaildock-ui`'s [`RemoteUiHostCallbacks`].

use std::collections::{HashMap, HashSet, VecDeque};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use gpui::remote_surface::{
    dispatch_remote_main_callback, RemoteBridgeWindowAction, RemoteDisplaySpec,
    RemoteMenuItemSpec, RemoteMenuSpec, RemoteSurfaceBridge, RemoteSurfaceSlot,
    RemoteWindowEventSink, RemoteWindowInit, RemoteWindowOpenSpec,
};
use gpui::{
    point, px, size, Bounds, Capslock, CursorStyle, KeyDownEvent, KeyUpEvent, Keystroke, Modifiers,
    ModifiersChangedEvent, MouseButton, MouseDownEvent, MouseExitEvent, MouseMoveEvent,
    MouseUpEvent, NavigationDirection, PathPromptOptions, Pixels, PlatformInput, ScrollDelta,
    ScrollWheelEvent, TouchPhase, WindowAppearance,
};
use snaildock_domain::{
    ContiguousInputTracker, OpCommitStatus, ReadyToPresentToken, RemoteCursorStyle,
    RemoteDisplayInfo, RemoteImeEvent, RemoteInputEvent, RemoteMenu, RemoteMenuItem,
    RemoteModifiers, RemoteMouseButton, RemoteWindowAction, RemoteWindowDescriptor,
    SequencedInputEvent, ShellToWorker, SurfaceBackingKind, SurfaceSlotMeta, WorkerActivityReport,
    WorkerRole, WorkerToShell, WorkerUpdateAction, HOST_SURFACE_PROTOCOL_VERSION,
    SHELL_CAP_ACTIVITY_REPORT_V1, SHELL_CAP_FILE_DIALOG_V1, SHELL_CAP_INPUT_WATERMARK_V2,
    SHELL_CAP_MENUS_V1, SHELL_CAP_SHADOW_FRAME_GATE_V2, SHELL_CAP_UNIFIED_UPDATE_V1,
    SHELL_CAP_UPDATE_SNAPSHOT_V2,
};
use snaildock_sys::{
    monotonic_ms, read_surface_frame, recv_fds_with_payload, write_surface_frame,
    SharedPixelSurface,
};
use snaildock_ui::remote_hooks::{
    begin_active_input_op, current_worker_activity_report, export_live_handoff_envelope,
    finish_active_input_op, has_any_in_flight_document_save, push_remote_update_snapshot,
    queue_apply_handoff_envelope_with_revision, recent_worker_op_acks,
    window_consumed_handoff_revision, RemoteUiHostCallbacks,
};
use parking_lot::{Condvar, Mutex};
use uuid::Uuid;

const MAX_HSP_FRAME_BYTES: usize = 32 * 1024 * 1024;

struct PreallocatedWindow {
    descriptor: RemoteWindowDescriptor,
    surfaces: Vec<Arc<SharedPixelSurface>>,
    resize_token: u64,
}

struct PendingOpen {
    descriptor: Option<RemoteWindowDescriptor>,
    surfaces: Option<(Vec<Arc<SharedPixelSurface>>, u64)>,
}

struct PendingReadyProof {
    tx_id: String,
    handoff_revision: u64,
    topology_epoch: u64,
    pending_windows: HashSet<u64>,
    min_frame_seq_by_window: HashMap<u64, u64>,
}

impl PendingReadyProof {
    fn arm(
        tx_id: String,
        handoff_revision: u64,
        topology_epoch: u64,
        sinks: &HashMap<u64, RemoteWindowEventSink>,
    ) -> Self {
        let pending_windows: HashSet<u64> = sinks.keys().copied().collect();
        let min_frame_seq_by_window: HashMap<u64, u64> = sinks
            .iter()
            .map(|(&wid, sink)| (wid, sink.current_frame_seq()))
            .collect();
        Self {
            tx_id,
            handoff_revision,
            topology_epoch,
            pending_windows,
            min_frame_seq_by_window,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn try_complete_window(
        &mut self,
        window_id: u64,
        slot_index: u8,
        frame_seq: u64,
        resize_token: u64,
        expected_resize: u64,
        surface_generation: u64,
        consumed_rev: u64,
    ) -> Option<ReadyToPresentToken> {
        let min_seq = self
            .min_frame_seq_by_window
            .get(&window_id)
            .copied()
            .unwrap_or(0);
        // Only emit ReadyToPresent AFTER this window actually consumed the queued
        // `handoff_revision` via `take_pending_handoff_for_window`, drew a fresh post-handoff
        // frame (`frame_seq > min_seq`, ignoring stale in-flight GPU callbacks from prior frames),
        // AND rendered against the current resize_token (R05)!
        let handoff_consumed =
            self.handoff_revision == 0 || consumed_rev >= self.handoff_revision;
        if frame_seq > min_seq
            && handoff_consumed
            && resize_token == expected_resize
            && self.pending_windows.remove(&window_id)
        {
            Some(ReadyToPresentToken {
                tx_id: self.tx_id.clone(),
                handoff_revision: self.handoff_revision,
                window_id,
                topology_epoch: self.topology_epoch,
                resize_token,
                surface_generation,
                frame_seq,
                slot_index,
                handoff_consumed: true,
            })
        } else {
            None
        }
    }
}

type PathPromptCallback = Box<dyn FnOnce(Result<Option<Vec<PathBuf>>>) + Send + 'static>;
type NewPathPromptCallback = Box<dyn FnOnce(Result<Option<PathBuf>>) + Send + 'static>;

struct WorkerBridgeState {
    displays: Vec<RemoteDisplayInfo>,
    initial_dark: bool,
    role: WorkerRole,
    generation_id: u64,
    backing_kind: SurfaceBackingKind,
    unclaimed_initial_windows: VecDeque<PreallocatedWindow>,
    retained_surfaces: HashMap<u64, Vec<Arc<SharedPixelSurface>>>,
    surface_generation_by_window: HashMap<u64, u64>,
    resize_token_by_window: HashMap<u64, u64>,
    sinks: HashMap<u64, RemoteWindowEventSink>,
    active_windows: HashSet<u64>,
    pending_opens: HashMap<u64, PendingOpen>,
    clipboard_cache: Option<String>,
    cached_menus: Option<Vec<RemoteMenu>>,
    menu_action_handler: Option<Arc<dyn Fn(u32) + Send + Sync>>,
    pending_ready_proof: Option<PendingReadyProof>,
    pending_path_prompts: HashMap<u64, PathPromptCallback>,
    pending_new_path_prompts: HashMap<u64, NewPathPromptCallback>,
}

pub struct WorkerBridge {
    tx: Mutex<UnixStream>,
    state: Mutex<WorkerBridgeState>,
    input_tracker: Mutex<ContiguousInputTracker>,
    cv: Condvar,
    next_open_req_id: AtomicU64,
    next_dialog_req_id: AtomicU64,
    frame_count: AtomicU64,
    generation_id: AtomicU64,
    shutdown: AtomicBool,
    shell_version: String,
    shell_supports_menus: bool,
    shell_supports_file_dialog: bool,
}

impl WorkerBridge {
    /// Connect to Tier 1 Shell over `surface_sock`, complete `Hello`/`HelloAck` + Mach port
    /// rendezvous + initial `SurfaceAllocated` exchange, and start the reader & heartbeat threads.
    pub fn connect_and_handshake(
        surface_sock: &Path,
        worker_version: String,
    ) -> Result<Arc<Self>> {
        let stream = UnixStream::connect(surface_sock).with_context(|| {
            format!(
                "connect Tier 1 surface socket at {}",
                surface_sock.display()
            )
        })?;
        let shell_caps = std::env::var("SNAILDOCK_SHELL_CAPS").unwrap_or_default();
        Self::connect_and_handshake_stream(stream, worker_version, &shell_caps)
    }

    fn connect_and_handshake_stream(
        mut stream: UnixStream,
        worker_version: String,
        shell_caps: &str,
    ) -> Result<Arc<Self>> {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

        write_surface_frame(
            &mut stream,
            &WorkerToShell::Hello {
                worker_version,
                build_id: format!(
                    "pid-{}:caps={},{},{},{},{},{},{}",
                    std::process::id(),
                    SHELL_CAP_MENUS_V1,
                    SHELL_CAP_UNIFIED_UPDATE_V1,
                    SHELL_CAP_INPUT_WATERMARK_V2,
                    SHELL_CAP_SHADOW_FRAME_GATE_V2,
                    SHELL_CAP_ACTIVITY_REPORT_V1,
                    SHELL_CAP_UPDATE_SNAPSHOT_V2,
                    SHELL_CAP_FILE_DIALOG_V1,
                ),
                protocol_version: HOST_SURFACE_PROTOCOL_VERSION,
                worker_pid: std::process::id(),
            },
        )?;

        #[cfg(target_os = "macos")]
        let mach_client =
            snaildock_sys::MachRendezvousClient::connect_from_inherited(std::process::id()).ok();

        let ack: ShellToWorker = read_surface_frame(&mut stream, MAX_HSP_FRAME_BYTES)?
            .ok_or_else(|| anyhow::anyhow!("Tier 1 closed socket before HelloAck"))?;
        let ShellToWorker::HelloAck {
            protocol_version,
            shell_version,
            worker_role,
            generation_id,
            backing_kind,
            displays,
            windows,
            ..
        } = ack
        else {
            bail!("expected HelloAck from Tier 1 Shell, got {ack:?}");
        };
        ensure!(
            protocol_version == HOST_SURFACE_PROTOCOL_VERSION,
            "protocol mismatch: shell={protocol_version}, worker={HOST_SURFACE_PROTOCOL_VERSION}"
        );

        // Configure Tier 3b `snaildock-cored` fencing & Shadow read-only guard immediately!
        let cored_sock = std::env::var_os("SNAILDOCK_CORED_SOCK").map(std::path::PathBuf::from);
        snaildock_runtime::configure_tier2_worker_mode(
            cored_sock,
            worker_role != WorkerRole::Active,
            generation_id,
        );

        let initial_dark = windows.first().map(|w| w.is_dark_mode).unwrap_or(true);
        let mut initial_by_wid: HashMap<u64, PreallocatedWindow> = windows
            .iter()
            .map(|w| {
                (
                    w.window_id,
                    PreallocatedWindow {
                        descriptor: w.clone(),
                        surfaces: Vec::new(),
                        resize_token: 0,
                    },
                )
            })
            .collect();

        // Receive initial `SurfaceAllocated` frames for every window announced in `HelloAck`.
        let mut initial_surface_gens: HashMap<u64, u64> = HashMap::new();
        let mut initial_resize_tokens: HashMap<u64, u64> = HashMap::new();
        for _ in 0..windows.len() {
            let msg: ShellToWorker = read_surface_frame(&mut stream, MAX_HSP_FRAME_BYTES)?
                .ok_or_else(|| anyhow::anyhow!("Tier 1 closed socket before initial surfaces"))?;
            let ShellToWorker::SurfaceAllocated {
                window_id,
                resize_token,
                surface_generation,
                slots,
                ..
            } = msg
            else {
                bail!("expected initial SurfaceAllocated, got {msg:?}");
            };
            let received = recv_surface_slots(
                &stream,
                backing_kind,
                &slots,
                #[cfg(target_os = "macos")]
                mach_client.as_ref(),
            )?;
            initial_surface_gens.insert(window_id, surface_generation.max(1));
            initial_resize_tokens.insert(window_id, resize_token);
            if let Some(entry) = initial_by_wid.get_mut(&window_id) {
                entry.surfaces = received;
                entry.resize_token = resize_token;
            }
        }

        let mut unclaimed = VecDeque::new();
        let mut active_windows = HashSet::new();
        for w in &windows {
            if w.is_active {
                active_windows.insert(w.window_id);
            }
            if let Some(entry) = initial_by_wid.remove(&w.window_id) {
                unclaimed.push_back(entry);
            }
        }

        let _ = stream.set_read_timeout(None);
        let rx_stream = stream.try_clone()?;

        let has_cap = |name: &str| shell_caps.split(',').any(|cap| cap.trim() == name);
        let shell_supports_menus = has_cap(SHELL_CAP_MENUS_V1);
        let shell_supports_file_dialog = has_cap(SHELL_CAP_FILE_DIALOG_V1);

        let bridge = Arc::new(Self {
            tx: Mutex::new(stream),
            state: Mutex::new(WorkerBridgeState {
                displays,
                initial_dark,
                role: worker_role,
                generation_id,
                backing_kind,
                unclaimed_initial_windows: unclaimed,
                retained_surfaces: HashMap::new(),
                surface_generation_by_window: initial_surface_gens,
                resize_token_by_window: initial_resize_tokens,
                sinks: HashMap::new(),
                active_windows,
                pending_opens: HashMap::new(),
                clipboard_cache: None,
                cached_menus: None,
                menu_action_handler: None,
                pending_ready_proof: None,
                pending_path_prompts: HashMap::new(),
                pending_new_path_prompts: HashMap::new(),
            }),
            input_tracker: Mutex::new(ContiguousInputTracker::default()),
            cv: Condvar::new(),
            next_open_req_id: AtomicU64::new(1),
            next_dialog_req_id: AtomicU64::new(1),
            frame_count: AtomicU64::new(0),
            generation_id: AtomicU64::new(generation_id),
            shutdown: AtomicBool::new(false),
            shell_version,
            shell_supports_menus,
            shell_supports_file_dialog,
        });

        // Spawn reader loop for live Shell -> Worker frames.
        let b_rx = Arc::clone(&bridge);
        thread::Builder::new()
            .name("worker-hsp-rx".into())
            .spawn(move || {
                b_rx.rx_loop(
                    rx_stream,
                    #[cfg(target_os = "macos")]
                    mach_client,
                );
            })?;

        // Spawn 120ms heartbeat loop so Tier 1's probation monitor sees continuous liveness.
        let b_hb = Arc::clone(&bridge);
        thread::Builder::new()
            .name("worker-hsp-hb".into())
            .spawn(move || {
                while !b_hb.shutdown.load(Ordering::Acquire) {
                    if b_hb
                        .send(&WorkerToShell::Heartbeat {
                            mono_ms: monotonic_ms(),
                            frame_count: b_hb.frame_count.load(Ordering::Relaxed),
                            generation_id: b_hb.generation_id.load(Ordering::Acquire),
                        })
                        .is_err()
                    {
                        #[cfg(not(test))]
                        {
                            thread::sleep(Duration::from_millis(100));
                            std::process::exit(1);
                        }
                        #[cfg(test)]
                        break;
                    }
                    thread::sleep(Duration::from_millis(120));
                }
            })?;

        Ok(bridge)
    }

    pub fn send(&self, msg: &WorkerToShell) -> Result<()> {
        if self.shutdown.load(Ordering::Acquire) {
            bail!("WorkerBridge surface stream already closed");
        }
        let mut s = self.tx.lock();
        if let Err(err) = write_surface_frame(&mut *s, msg) {
            if !self.shutdown.swap(true, Ordering::AcqRel) {
                eprintln!(
                    "[snaildock-ui-worker] HSP tx write failed ({err}); closing surface stream"
                );
                let _ = s.shutdown(std::net::Shutdown::Both);
            }
            return Err(err).context("write WorkerToShell frame");
        }
        Ok(())
    }

    fn rx_loop(
        self: Arc<Self>,
        mut rx: UnixStream,
        #[cfg(target_os = "macos")] mach_client: Option<snaildock_sys::MachRendezvousClient>,
    ) {
        let backing_kind = self.state.lock().backing_kind;
        while !self.shutdown.load(Ordering::Acquire) {
            let msg: ShellToWorker = match read_surface_frame(&mut rx, MAX_HSP_FRAME_BYTES) {
                Ok(Some(m)) => m,
                Ok(None) => break,
                Err(err) => {
                    if !self.shutdown.load(Ordering::Acquire) {
                        eprintln!("[snaildock-ui-worker] HSP rx loop aborted: {err}");
                    }
                    break;
                }
            };
            match msg {
                ShellToWorker::SurfaceAllocated {
                    window_id,
                    logical_width,
                    logical_height,
                    scale_factor,
                    resize_token,
                    surface_generation,
                    slots,
                } => {
                    let Ok(surfaces) = recv_surface_slots(
                        &rx,
                        backing_kind,
                        &slots,
                        #[cfg(target_os = "macos")]
                        mach_client.as_ref(),
                    ) else {
                        break;
                    };
                    let mut st = self.state.lock();
                    st.surface_generation_by_window
                        .insert(window_id, surface_generation.max(1));
                    st.resize_token_by_window.insert(window_id, resize_token);
                    // Invalidate any stale pending proof on surface reallocation!
                    st.pending_ready_proof = None;
                    // Check if this surface allocation completes an in-flight `OpenWindow`.
                    let mut fulfilled_open = false;
                    for pending in st.pending_opens.values_mut() {
                        if pending
                            .descriptor
                            .as_ref()
                            .is_some_and(|d| d.window_id == window_id)
                        {
                            pending.surfaces = Some((surfaces.clone(), resize_token));
                            fulfilled_open = true;
                            break;
                        }
                    }
                    if fulfilled_open {
                        self.cv.notify_all();
                        continue;
                    }
                    let gpui_slots = to_gpui_slots(&surfaces);
                    st.retained_surfaces.insert(window_id, surfaces);
                    let sink = st.sinks.get(&window_id).cloned();
                    drop(st);
                    if let Some(sink) = sink {
                        sink.push_resize(
                            size(px(logical_width), px(logical_height)),
                            scale_factor,
                            resize_token,
                            Some(gpui_slots),
                        );
                    }
                }
                ShellToWorker::Resize {
                    window_id,
                    logical_width,
                    logical_height,
                    scale_factor,
                    resize_token,
                    ..
                } => {
                    let sink = {
                        let mut st = self.state.lock();
                        st.resize_token_by_window.insert(window_id, resize_token);
                        st.pending_ready_proof = None;
                        st.sinks.get(&window_id).cloned()
                    };
                    if let Some(sink) = sink {
                        sink.push_resize(
                            size(px(logical_width), px(logical_height)),
                            scale_factor,
                            resize_token,
                            None,
                        );
                    }
                }
                ShellToWorker::RequestFrame { window_id, .. } => {
                    let sink = self.state.lock().sinks.get(&window_id).cloned();
                    if let Some(sink) = sink {
                        sink.push_request_frame(false);
                    }
                }
                ShellToWorker::Input(ev) => {
                    self.dispatch_sequenced_input(ev);
                }
                ShellToWorker::WindowOpened {
                    request_id,
                    descriptor,
                } => {
                    let mut st = self.state.lock();
                    if descriptor.is_active {
                        st.active_windows.insert(descriptor.window_id);
                    }
                    let entry = st.pending_opens.entry(request_id).or_insert(PendingOpen {
                        descriptor: None,
                        surfaces: None,
                    });
                    entry.descriptor = Some(descriptor);
                    self.cv.notify_all();
                }
                ShellToWorker::FreezeAndExportHandoff {
                    tx_id,
                    handoff_revision,
                    last_input_seq,
                    expected_window_seqs,
                } => {
                    // Genuine GPUI main-queue barrier (Doc 07 §9.1 step 5, R04):
                    // NEVER mask unapplied inputs by taking `.max(last_input_seq)` or `.max(received)`!
                    let (done_tx, done_rx) = std::sync::mpsc::sync_channel::<()>(1);
                    dispatch_remote_main_callback(move || {
                        let _ = done_tx.send(());
                    });
                    let main_flushed = done_rx.recv_timeout(Duration::from_millis(450)).is_ok();

                    let drain_start = std::time::Instant::now();
                    while drain_start.elapsed() < Duration::from_millis(450) {
                        let saves_done = !has_any_in_flight_document_save();
                        let caught_up = self
                            .input_tracker
                            .lock()
                            .is_caught_up(last_input_seq, &expected_window_seqs);
                        if saves_done && caught_up {
                            break;
                        }
                        thread::sleep(Duration::from_millis(10));
                    }
                    let saves_drained = !has_any_in_flight_document_save();
                    let (actual_applied, applied_by_window, received_max, inputs_caught_up) = {
                        let tr = self.input_tracker.lock();
                        (
                            tr.global_contiguous_applied(),
                            tr.window_contiguous_applied_map(),
                            tr.global_received_max(),
                            tr.is_caught_up(last_input_seq, &expected_window_seqs),
                        )
                    };
                    let coherent = main_flushed && saves_drained && inputs_caught_up;
                    let incoherence_reason = if !main_flushed {
                        Some("main_queue_flush_timeout".into())
                    } else if !saves_drained {
                        Some("in_flight_document_save".into())
                    } else if !inputs_caught_up {
                        Some(format!(
                            "unapplied_inputs(applied={actual_applied},expected={last_input_seq},received={received_max})"
                        ))
                    } else {
                        None
                    };
                    let env = export_live_handoff_envelope(monotonic_ms());
                    let _ = self.send(&WorkerToShell::HandoffExported {
                        tx_id,
                        handoff_revision,
                        last_input_seq: actual_applied,
                        applied_seq_by_window: applied_by_window,
                        last_received_input_seq: received_max,
                        coherent,
                        incoherence_reason,
                        op_acks: recent_worker_op_acks(),
                        envelope: env,
                    });
                }
                ShellToWorker::PrepareShadowHandoff {
                    tx_id,
                    handoff_revision,
                    topology_epoch,
                    handoff,
                } => {
                    queue_apply_handoff_envelope_with_revision(handoff_revision, handoff);
                    let sinks = {
                        let mut st = self.state.lock();
                        st.pending_ready_proof = Some(PendingReadyProof::arm(
                            tx_id,
                            handoff_revision,
                            topology_epoch,
                            &st.sinks,
                        ));
                        st.sinks.values().cloned().collect::<Vec<_>>()
                    };
                    for sink in sinks {
                        sink.push_request_frame(true);
                    }
                }
                ShellToWorker::PromoteToActive {
                    tx_id,
                    handoff_revision,
                    topology_epoch,
                    generation_id,
                    handoff,
                    replay_inputs,
                    baseline_input_seq,
                    baseline_window_seqs,
                } => {
                    self.generation_id.store(generation_id, Ordering::Release);
                    self.input_tracker
                        .lock()
                        .seed_baseline(baseline_input_seq, &baseline_window_seqs);
                    let has_handoff = handoff.is_some();
                    if let Some(env) = handoff {
                        queue_apply_handoff_envelope_with_revision(handoff_revision, env);
                    }
                    let (cached_menus, sinks) = {
                        let mut st = self.state.lock();
                        st.role = WorkerRole::Active;
                        st.generation_id = generation_id;
                        if has_handoff {
                            st.pending_ready_proof = Some(PendingReadyProof::arm(
                                tx_id.clone(),
                                handoff_revision,
                                topology_epoch,
                                &st.sinks,
                            ));
                        }
                        (
                            st.cached_menus.clone(),
                            st.sinks.values().cloned().collect::<Vec<_>>(),
                        )
                    };
                    if self.shell_supports_menus {
                        if let Some(menus) = cached_menus {
                            let _ = self.send(&WorkerToShell::SetMenus { menus });
                        }
                    }
                    snaildock_runtime::promote_tier2_worker_generation(generation_id);
                    // Send explicit AuthorityAck on GPUI main thread BEFORE processing buffered inputs (R05).
                    let weak = Arc::downgrade(&self);
                    let ack_tx_id = tx_id;
                    dispatch_remote_main_callback(move || {
                        if let Some(b) = weak.upgrade() {
                            let _ = b.send(&WorkerToShell::AuthorityAck {
                                tx_id: ack_tx_id,
                                generation_id,
                                ok: true,
                                detail: None,
                            });
                        }
                    });
                    for ev in replay_inputs {
                        self.dispatch_sequenced_input(ev);
                    }
                    for sink in sinks {
                        sink.push_request_frame(true);
                    }
                }
                ShellToWorker::DeliverBufferedInputs {
                    replay_inputs, ..
                } => {
                    for ev in replay_inputs {
                        self.dispatch_sequenced_input(ev);
                    }
                }
                ShellToWorker::QueryActivityState { request_id } => {
                    let window_ids: Vec<u64> = self.state.lock().sinks.keys().copied().collect();
                    let report = current_worker_activity_report(monotonic_ms(), &window_ids);
                    let _ = self.send(&WorkerToShell::ActivityState {
                        request_id: Some(request_id),
                        report,
                    });
                }
                ShellToWorker::EnterStandby => {
                    self.state.lock().role = WorkerRole::Standby;
                    snaildock_runtime::enter_tier2_standby_mode();
                }
                ShellToWorker::RestoreFromStandby {
                    generation_id,
                    replay_inputs,
                    settled_skipped_seqs,
                } => {
                    self.generation_id.store(generation_id, Ordering::Release);
                    {
                        let mut tr = self.input_tracker.lock();
                        for (wid, seq) in settled_skipped_seqs {
                            tr.record_settled_skipped(wid, seq);
                        }
                    }
                    let cached_menus = {
                        let mut st = self.state.lock();
                        st.role = WorkerRole::Active;
                        st.generation_id = generation_id;
                        st.cached_menus.clone()
                    };
                    if self.shell_supports_menus {
                        if let Some(menus) = cached_menus {
                            let _ = self.send(&WorkerToShell::SetMenus { menus });
                        }
                    }
                    snaildock_runtime::promote_tier2_worker_generation(generation_id);
                    snaildock_ui::remote_hooks::record_standby_restored();
                    for ev in replay_inputs {
                        self.dispatch_sequenced_input(ev);
                    }
                    let sinks: Vec<_> = self.state.lock().sinks.values().cloned().collect();
                    for sink in sinks {
                        sink.push_request_frame(true);
                    }
                }
                ShellToWorker::InvokeMenuAction { action_id } => {
                    let handler = self.state.lock().menu_action_handler.clone();
                    if let Some(h) = handler {
                        h(action_id);
                    }
                }
                ShellToWorker::ProbeMainThread { probe_id } => {
                    let weak = Arc::downgrade(&self);
                    dispatch_remote_main_callback(move || {
                        if let Some(b) = weak.upgrade() {
                            let (applied, by_win) = {
                                let tr = b.input_tracker.lock();
                                (
                                    tr.global_contiguous_applied(),
                                    tr.window_contiguous_applied_map(),
                                )
                            };
                            let _ = b.send(&WorkerToShell::MainThreadPong {
                                probe_id,
                                frame_count: b.frame_count.load(Ordering::Relaxed),
                                last_applied_input_seq: applied,
                                applied_seq_by_window: by_win,
                            });
                        }
                    });
                }
                ShellToWorker::UpdateSnapshot(snap) => {
                    push_remote_update_snapshot(snap);
                }
                ShellToWorker::PromptForPathsResult { request_id, paths } => {
                    let cb = self.state.lock().pending_path_prompts.remove(&request_id);
                    if let Some(cb) = cb {
                        cb(Ok(paths.map(|ps| ps.into_iter().map(PathBuf::from).collect())));
                    }
                }
                ShellToWorker::PromptForNewPathResult { request_id, path } => {
                    let cb = self
                        .state
                        .lock()
                        .pending_new_path_prompts
                        .remove(&request_id);
                    if let Some(cb) = cb {
                        cb(Ok(path.map(PathBuf::from)));
                    }
                }
                ShellToWorker::Shutdown => {
                    self.shutdown.store(true, Ordering::Release);
                    self.cancel_pending_dialogs();
                    #[cfg(not(test))]
                    std::process::exit(0);
                    #[cfg(test)]
                    return;
                }
                ShellToWorker::HelloAck { .. } => {}
            }
        }
        self.shutdown.store(true, Ordering::Release);
        self.cancel_pending_dialogs();
        #[cfg(not(test))]
        std::process::exit(0);
    }

    fn cancel_pending_dialogs(&self) {
        let (open_cbs, save_cbs) = {
            let mut st = self.state.lock();
            (
                st.pending_path_prompts
                    .drain()
                    .map(|(_, cb)| cb)
                    .collect::<Vec<_>>(),
                st.pending_new_path_prompts
                    .drain()
                    .map(|(_, cb)| cb)
                    .collect::<Vec<_>>(),
            )
        };
        for cb in open_cbs {
            cb(Ok(None));
        }
        for cb in save_cbs {
            cb(Ok(None));
        }
    }

    fn dispatch_sequenced_input(self: &Arc<Self>, ev: SequencedInputEvent) {
        let seq = ev.input_seq;
        let window_id = ev.window_id;
        let event_id = ev.event_id;
        self.input_tracker.lock().record_dispatched(window_id, seq);
        let Some(sink) = self.state.lock().sinks.get(&window_id).cloned() else {
            return;
        };
        let eid_begin = event_id.clone();
        sink.run_on_main_callback(move || {
            begin_active_input_op(eid_begin, seq, window_id);
        });
        match ev.event {
            RemoteInputEvent::Ime(RemoteImeEvent::SetMarkedText {
                text,
                selected_start,
                selected_end,
            }) => {
                sink.push_ime_marked_text(text, selected_start..selected_end);
            }
            RemoteInputEvent::Ime(RemoteImeEvent::InsertText { text }) => {
                sink.push_ime_insert_text(text);
            }
            RemoteInputEvent::Ime(RemoteImeEvent::UnmarkText) => {
                sink.push_ime_unmark();
            }
            RemoteInputEvent::FocusChanged { active } => {
                {
                    let mut st = self.state.lock();
                    if active {
                        st.active_windows.insert(window_id);
                    } else {
                        st.active_windows.remove(&window_id);
                    }
                }
                sink.push_focus(active);
            }
            RemoteInputEvent::FullscreenChanged { fullscreen, .. } => {
                sink.push_fullscreen(fullscreen);
            }
            RemoteInputEvent::WindowMoved { x, y, display_id } => {
                sink.push_moved(point(px(x), px(y)), display_id);
            }
            RemoteInputEvent::CloseRequested => {
                sink.push_close_requested();
            }
            other => {
                if let Some(pi) = to_gpui_input(other) {
                    sink.push_input(pi);
                }
            }
        }
        let weak = Arc::downgrade(self);
        sink.run_on_main_callback(move || {
            let op_outcomes = finish_active_input_op();
            let op_acks: Vec<String> = op_outcomes
                .iter()
                .filter(|r| r.status == OpCommitStatus::Committed)
                .map(|r| r.op_id.clone())
                .collect();
            if let Some(b) = weak.upgrade() {
                let (global_contig, win_contig) = {
                    let mut tr = b.input_tracker.lock();
                    tr.record_applied(Some(window_id), seq);
                    (
                        tr.global_contiguous_applied(),
                        tr.window_contiguous_applied(window_id),
                    )
                };
                let _ = b.send(&WorkerToShell::InputApplied {
                    last_applied_seq: global_contig,
                    window_id: Some(window_id),
                    applied_seq: Some(seq),
                    applied_window_seq: Some(win_contig),
                    op_acks,
                    op_outcomes,
                });
            }
        });
    }
}

impl RemoteSurfaceBridge for WorkerBridge {
    fn initial_displays(&self) -> Vec<RemoteDisplaySpec> {
        self.state
            .lock()
            .displays
            .iter()
            .map(|d| RemoteDisplaySpec {
                display_id: d.display_id,
                uuid: Uuid::parse_str(&d.uuid).unwrap_or_else(|_| Uuid::nil()),
                bounds: Bounds {
                    origin: point(px(d.x), px(d.y)),
                    size: size(px(d.width), px(d.height)),
                },
                scale_factor: d.scale_factor,
                is_primary: d.is_primary,
            })
            .collect()
    }

    fn initial_appearance(&self) -> WindowAppearance {
        if self.state.lock().initial_dark {
            WindowAppearance::Dark
        } else {
            WindowAppearance::Light
        }
    }

    fn open_remote_window(&self, spec: RemoteWindowOpenSpec) -> Result<RemoteWindowInit> {
        {
            let mut st = self.state.lock();
            if let Some(pre) = st.unclaimed_initial_windows.pop_front() {
                let wid = pre.descriptor.window_id;
                let gpui_slots = to_gpui_slots(&pre.surfaces);
                st.retained_surfaces.insert(wid, pre.surfaces);
                return Ok(RemoteWindowInit {
                    window_id: wid,
                    bounds: Bounds {
                        origin: point(px(pre.descriptor.x), px(pre.descriptor.y)),
                        size: size(
                            px(pre.descriptor.logical_width),
                            px(pre.descriptor.logical_height),
                        ),
                    },
                    scale_factor: pre.descriptor.scale_factor,
                    appearance: if pre.descriptor.is_dark_mode {
                        WindowAppearance::Dark
                    } else {
                        WindowAppearance::Light
                    },
                    is_active: pre.descriptor.is_active,
                    is_fullscreen: pre.descriptor.is_fullscreen,
                    display_id: pre.descriptor.display_id,
                    slots: gpui_slots,
                    resize_token: pre.resize_token,
                });
            }
        }

        // Open a brand-new Tier 1 OS window and await `WindowOpened` + `SurfaceAllocated`.
        let req_id = self.next_open_req_id.fetch_add(1, Ordering::AcqRel);
        let title = spec.title.unwrap_or_else(|| "SnailDock".into());
        let kind = if !spec.is_resizable && !spec.is_minimizable {
            "dialog"
        } else {
            "secondary"
        };
        self.send(&WorkerToShell::OpenWindow {
            request_id: req_id,
            kind: kind.into(),
            title,
            width: f32::from(spec.bounds.size.width).max(320.0),
            height: f32::from(spec.bounds.size.height).max(240.0),
            fullscreen: false,
            borderless_fullscreen: false,
        })?;

        let mut st = self.state.lock();
        let deadline = std::time::Instant::now() + Duration::from_secs(4);
        loop {
            let ready = st
                .pending_opens
                .get(&req_id)
                .is_some_and(|p| p.descriptor.is_some() && p.surfaces.is_some());
            if ready {
                let p = st.pending_opens.remove(&req_id).unwrap();
                let desc = p.descriptor.unwrap();
                let (surfaces, resize_token) = p.surfaces.unwrap();
                let wid = desc.window_id;
                let gpui_slots = to_gpui_slots(&surfaces);
                st.retained_surfaces.insert(wid, surfaces);
                return Ok(RemoteWindowInit {
                    window_id: wid,
                    bounds: Bounds {
                        origin: point(px(desc.x), px(desc.y)),
                        size: size(px(desc.logical_width), px(desc.logical_height)),
                    },
                    scale_factor: desc.scale_factor,
                    appearance: if desc.is_dark_mode {
                        WindowAppearance::Dark
                    } else {
                        WindowAppearance::Light
                    },
                    is_active: desc.is_active,
                    is_fullscreen: desc.is_fullscreen,
                    display_id: desc.display_id,
                    slots: gpui_slots,
                    resize_token,
                });
            }
            if self.cv.wait_until(&mut st, deadline).timed_out() {
                st.pending_opens.remove(&req_id);
                bail!("timed out waiting for Tier 1 Shell to open window {req_id}");
            }
        }
    }

    fn attach_event_sink(&self, window_id: u64, sink: RemoteWindowEventSink) {
        self.state.lock().sinks.insert(window_id, sink);
    }

    fn frame_ready(
        &self,
        window_id: u64,
        slot_index: u8,
        frame_seq: u64,
        resize_token: u64,
        logical_width: f32,
        logical_height: f32,
        is_first_frame: bool,
    ) {
        self.frame_count.fetch_add(1, Ordering::AcqRel);
        let _ = self.send(&WorkerToShell::FrameReady {
            window_id,
            slot_index,
            frame_seq,
            resize_token,
            logical_width,
            logical_height,
            is_first_frame,
        });
        let ready_token = {
            let mut st = self.state.lock();
            let surf_gen = st
                .surface_generation_by_window
                .get(&window_id)
                .copied()
                .unwrap_or(1);
            let expected_resize = st
                .resize_token_by_window
                .get(&window_id)
                .copied()
                .unwrap_or(resize_token);
            let consumed_rev = window_consumed_handoff_revision(window_id);
            if let Some(ref mut proof) = st.pending_ready_proof {
                let tok = proof.try_complete_window(
                    window_id,
                    slot_index,
                    frame_seq,
                    resize_token,
                    expected_resize,
                    surf_gen,
                    consumed_rev,
                );
                if proof.pending_windows.is_empty() {
                    st.pending_ready_proof = None;
                }
                tok
            } else {
                None
            }
        };
        if let Some(tok) = ready_token {
            let _ = self.send(&WorkerToShell::ReadyToPresent(tok));
        }
    }

    fn update_ime_anchor(
        &self,
        window_id: u64,
        focused: bool,
        bounds: Bounds<Pixels>,
        has_marked_text: bool,
    ) {
        let _ = self.send(&WorkerToShell::UpdateImeAnchor {
            window_id,
            focused,
            caret_x: f32::from(bounds.origin.x),
            caret_y: f32::from(bounds.origin.y),
            caret_w: f32::from(bounds.size.width),
            caret_h: f32::from(bounds.size.height),
            has_marked_text,
        });
    }

    fn set_cursor_style(&self, style: CursorStyle) {
        let mapped = match style {
            CursorStyle::IBeam | CursorStyle::IBeamCursorForVerticalLayout => {
                RemoteCursorStyle::IBeam
            }
            CursorStyle::PointingHand => RemoteCursorStyle::PointingHand,
            CursorStyle::ClosedHand => RemoteCursorStyle::ClosedHand,
            CursorStyle::OpenHand => RemoteCursorStyle::OpenHand,
            CursorStyle::ResizeLeftRight | CursorStyle::ResizeLeft | CursorStyle::ResizeRight => {
                RemoteCursorStyle::ResizeLeftRight
            }
            CursorStyle::ResizeUpDown | CursorStyle::ResizeUp | CursorStyle::ResizeDown => {
                RemoteCursorStyle::ResizeUpDown
            }
            CursorStyle::ResizeColumn => RemoteCursorStyle::ResizeColumn,
            CursorStyle::ResizeRow => RemoteCursorStyle::ResizeRow,
            CursorStyle::OperationNotAllowed => RemoteCursorStyle::OperationNotAllowed,
            _ => RemoteCursorStyle::Arrow,
        };
        let _ = self.send(&WorkerToShell::SetCursor { style: mapped });
    }

    fn set_window_title(&self, window_id: u64, title: &str) {
        let _ = self.send(&WorkerToShell::SetWindowTitle {
            window_id,
            title: title.to_string(),
        });
    }

    fn close_window(&self, window_id: u64) {
        {
            let mut st = self.state.lock();
            st.sinks.remove(&window_id);
            st.active_windows.remove(&window_id);
            st.retained_surfaces.remove(&window_id);
            st.surface_generation_by_window.remove(&window_id);
            st.resize_token_by_window.remove(&window_id);
            if let Some(ref mut proof) = st.pending_ready_proof {
                proof.pending_windows.remove(&window_id);
                proof.min_frame_seq_by_window.remove(&window_id);
                if proof.pending_windows.is_empty() {
                    st.pending_ready_proof = None;
                }
            }
        }
        let _ = self.send(&WorkerToShell::CloseWindow { window_id });
    }

    fn window_action(&self, window_id: u64, action: RemoteBridgeWindowAction) {
        let mapped = match action {
            RemoteBridgeWindowAction::Activate => RemoteWindowAction::Activate,
            RemoteBridgeWindowAction::Minimize => RemoteWindowAction::Minimize,
            RemoteBridgeWindowAction::Zoom => RemoteWindowAction::Zoom,
            RemoteBridgeWindowAction::ToggleFullscreen => RemoteWindowAction::ToggleFullscreen,
            RemoteBridgeWindowAction::StartMove => RemoteWindowAction::StartMove,
        };
        let _ = self.send(&WorkerToShell::WindowAction {
            window_id,
            action: mapped,
        });
    }

    fn write_clipboard(&self, text: &str) {
        self.state.lock().clipboard_cache = Some(text.to_string());
        let _ = snaildock_platform::write_system_clipboard_text(text);
        let _ = self.send(&WorkerToShell::ClipboardWrite {
            text: text.to_string(),
        });
    }

    fn read_clipboard(&self) -> Option<String> {
        if let Some(sys_clip) = snaildock_platform::try_read_system_clipboard_text() {
            return sys_clip;
        }
        self.state.lock().clipboard_cache.clone()
    }

    fn open_url(&self, url: &str) {
        let _ = self.send(&WorkerToShell::OpenExternalUrl {
            url: url.to_string(),
        });
    }

    fn reveal_path(&self, path: &Path) {
        let _ = self.send(&WorkerToShell::RevealInFinder {
            path: path.to_string_lossy().into_owned(),
        });
    }

    fn prompt_for_paths(
        &self,
        options: PathPromptOptions,
        on_done: Box<dyn FnOnce(Result<Option<Vec<PathBuf>>>) + Send + 'static>,
    ) {
        if self.shell_supports_file_dialog {
            let req_id = self.next_dialog_req_id.fetch_add(1, Ordering::AcqRel);
            self.state
                .lock()
                .pending_path_prompts
                .insert(req_id, on_done);
            if let Err(err) = self.send(&WorkerToShell::PromptForPaths {
                request_id: req_id,
                files: options.files,
                directories: options.directories,
                multiple: options.multiple,
                prompt: options.prompt.map(|s| s.to_string()),
            }) {
                if let Some(cb) = self.state.lock().pending_path_prompts.remove(&req_id) {
                    cb(Err(err));
                }
            }
            return;
        }
        fallback_prompt_for_paths_osascript(options, on_done);
    }

    fn prompt_for_new_path(
        &self,
        directory: &Path,
        suggested_name: Option<&str>,
        on_done: Box<dyn FnOnce(Result<Option<PathBuf>>) + Send + 'static>,
    ) {
        if self.shell_supports_file_dialog {
            let req_id = self.next_dialog_req_id.fetch_add(1, Ordering::AcqRel);
            self.state
                .lock()
                .pending_new_path_prompts
                .insert(req_id, on_done);
            if let Err(err) = self.send(&WorkerToShell::PromptForNewPath {
                request_id: req_id,
                directory: directory.to_string_lossy().into_owned(),
                suggested_name: suggested_name.map(str::to_string),
            }) {
                if let Some(cb) = self.state.lock().pending_new_path_prompts.remove(&req_id) {
                    cb(Err(err));
                }
            }
            return;
        }
        fallback_prompt_for_new_path_osascript(
            directory.to_path_buf(),
            suggested_name.map(str::to_string),
            on_done,
        );
    }

    fn set_menus(&self, menus: Vec<RemoteMenuSpec>) {
        fn conv_item(it: RemoteMenuItemSpec) -> RemoteMenuItem {
            match it {
                RemoteMenuItemSpec::Separator => RemoteMenuItem::Separator,
                RemoteMenuItemSpec::Action {
                    name,
                    action_id,
                    key_equivalent,
                    modifiers,
                } => RemoteMenuItem::Action {
                    name,
                    action_id,
                    key_equivalent,
                    modifiers: RemoteModifiers {
                        control: modifiers.control,
                        alt: modifiers.alt,
                        shift: modifiers.shift,
                        platform: modifiers.platform,
                        function: modifiers.function,
                    },
                },
                RemoteMenuItemSpec::Submenu(sub) => RemoteMenuItem::Submenu(conv_menu(sub)),
            }
        }
        fn conv_menu(m: RemoteMenuSpec) -> RemoteMenu {
            RemoteMenu {
                name: m.name,
                items: m.items.into_iter().map(conv_item).collect(),
            }
        }
        let converted: Vec<RemoteMenu> = menus.into_iter().map(conv_menu).collect();
        let is_active = {
            let mut st = self.state.lock();
            st.cached_menus = Some(converted.clone());
            st.role == WorkerRole::Active
        };
        if self.shell_supports_menus && is_active {
            let _ = self.send(&WorkerToShell::SetMenus { menus: converted });
        }
    }

    fn attach_menu_action_handler(&self, handler: Box<dyn Fn(u32) + Send + Sync>) {
        self.state.lock().menu_action_handler = Some(Arc::from(handler));
    }

    fn on_quit(&self) {
        let _ = self.send(&WorkerToShell::RequestQuit);
    }
}

impl RemoteUiHostCallbacks for WorkerBridge {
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
        let _ = self.send(&WorkerToShell::SyncWebView {
            window_id,
            visible,
            x,
            y,
            w,
            h,
            url: url.map(str::to_string),
            dark,
        });
    }

    fn send_update_action(&self, action: WorkerUpdateAction) -> bool {
        self.send(&WorkerToShell::UpdateAction(action)).is_ok()
    }

    fn any_remote_window_active(&self) -> bool {
        !self.state.lock().active_windows.is_empty()
    }

    fn haptic_feedback(&self) {
        let _ = self.send(&WorkerToShell::HapticFeedback);
    }

    fn is_shadow_role(&self) -> bool {
        self.state.lock().role != WorkerRole::Active
    }

    fn shell_version(&self) -> Option<String> {
        (!self.shell_version.trim().is_empty()).then(|| self.shell_version.clone())
    }

    fn request_quit(&self) {
        let _ = self.send(&WorkerToShell::RequestQuit);
    }

    fn on_activity_state_changed(&self, report: WorkerActivityReport) {
        if self.state.lock().role == WorkerRole::Active {
            let _ = self.send(&WorkerToShell::ActivityState {
                request_id: None,
                report,
            });
        }
    }
}

fn recv_surface_slots(
    stream: &UnixStream,
    backing_kind: SurfaceBackingKind,
    metas: &[SurfaceSlotMeta],
    #[cfg(target_os = "macos")] mach_client: Option<&snaildock_sys::MachRendezvousClient>,
) -> Result<Vec<Arc<SharedPixelSurface>>> {
    match backing_kind {
        SurfaceBackingKind::IoSurfaceMachPort => {
            #[cfg(target_os = "macos")]
            {
                let client =
                    mach_client.ok_or_else(|| anyhow::anyhow!("missing MachRendezvousClient"))?;
                let mut out = Vec::with_capacity(metas.len());
                for _ in metas {
                    let (_tag, surf) = client.recv_iosurface(3000)?;
                    out.push(Arc::new(surf));
                }
                Ok(out)
            }
            #[cfg(not(target_os = "macos"))]
            bail!("IoSurfaceMachPort unsupported on non-macOS")
        }
        SurfaceBackingKind::ShmFd => {
            let (_payload, fds) = recv_fds_with_payload(stream, 64 * 1024)?;
            ensure!(
                fds.len() == metas.len(),
                "ShmFd slot count mismatch: expected {}, got {}",
                metas.len(),
                fds.len()
            );
            let mut out = Vec::with_capacity(fds.len());
            for (fd, meta) in fds.into_iter().zip(metas.iter()) {
                let surf =
                    SharedPixelSurface::map_shm_fd(fd, meta.bucket_width, meta.bucket_height)?;
                out.push(Arc::new(surf));
            }
            Ok(out)
        }
    }
}

fn to_gpui_slots(surfaces: &[Arc<SharedPixelSurface>]) -> Vec<RemoteSurfaceSlot> {
    surfaces
        .iter()
        .filter_map(|s| {
            #[cfg(target_os = "macos")]
            if let Some(ptr) = s.iosurface_raw_ptr() {
                return Some(RemoteSurfaceSlot::IoSurface {
                    ptr,
                    width: s.width(),
                    height: s.height(),
                });
            }
            s.shm_ptr_and_len().map(|(ptr, len)| RemoteSurfaceSlot::Shm {
                ptr,
                len,
                width: s.width(),
                height: s.height(),
            })
        })
        .collect()
}

fn to_gpui_modifiers(m: RemoteModifiers) -> Modifiers {
    Modifiers {
        control: m.control,
        alt: m.alt,
        shift: m.shift,
        platform: m.platform,
        function: m.function,
    }
}

fn to_gpui_button(b: RemoteMouseButton) -> MouseButton {
    match b {
        RemoteMouseButton::Left => MouseButton::Left,
        RemoteMouseButton::Right => MouseButton::Right,
        RemoteMouseButton::Middle => MouseButton::Middle,
        RemoteMouseButton::NavigateBack => MouseButton::Navigate(NavigationDirection::Back),
        RemoteMouseButton::NavigateForward => MouseButton::Navigate(NavigationDirection::Forward),
    }
}

fn to_gpui_input(ev: RemoteInputEvent) -> Option<PlatformInput> {
    match ev {
        RemoteInputEvent::MouseDown {
            button,
            x,
            y,
            click_count,
            modifiers,
        } => Some(PlatformInput::MouseDown(MouseDownEvent {
            button: to_gpui_button(button),
            position: point(px(x), px(y)),
            modifiers: to_gpui_modifiers(modifiers),
            click_count,
            first_mouse: false,
        })),
        RemoteInputEvent::MouseUp {
            button,
            x,
            y,
            click_count,
            modifiers,
        } => Some(PlatformInput::MouseUp(MouseUpEvent {
            button: to_gpui_button(button),
            position: point(px(x), px(y)),
            modifiers: to_gpui_modifiers(modifiers),
            click_count,
        })),
        RemoteInputEvent::MouseMove {
            x,
            y,
            pressed_button,
            modifiers,
        } => Some(PlatformInput::MouseMove(MouseMoveEvent {
            position: point(px(x), px(y)),
            pressed_button: pressed_button.map(to_gpui_button),
            modifiers: to_gpui_modifiers(modifiers),
        })),
        RemoteInputEvent::MouseExited { x, y, modifiers } => {
            Some(PlatformInput::MouseExited(MouseExitEvent {
                position: point(px(x), px(y)),
                pressed_button: None,
                modifiers: to_gpui_modifiers(modifiers),
            }))
        }
        RemoteInputEvent::ScrollWheel {
            x,
            y,
            delta_x,
            delta_y,
            precise,
            modifiers,
        } => Some(PlatformInput::ScrollWheel(ScrollWheelEvent {
            position: point(px(x), px(y)),
            delta: if precise {
                ScrollDelta::Pixels(point(px(delta_x), px(delta_y)))
            } else {
                ScrollDelta::Lines(point(delta_x, delta_y))
            },
            modifiers: to_gpui_modifiers(modifiers),
            touch_phase: TouchPhase::Moved,
        })),
        RemoteInputEvent::KeyDown {
            key,
            key_char,
            is_held,
            modifiers,
        } => Some(PlatformInput::KeyDown(KeyDownEvent {
            keystroke: Keystroke {
                modifiers: to_gpui_modifiers(modifiers),
                key,
                key_char,
            },
            is_held,
        })),
        RemoteInputEvent::KeyUp { key, modifiers } => Some(PlatformInput::KeyUp(KeyUpEvent {
            keystroke: Keystroke {
                modifiers: to_gpui_modifiers(modifiers),
                key,
                key_char: None,
            },
        })),
        RemoteInputEvent::ModifiersChanged {
            modifiers,
            caps_lock,
        } => Some(PlatformInput::ModifiersChanged(ModifiersChangedEvent {
            modifiers: to_gpui_modifiers(modifiers),
            capslock: Capslock { on: caps_lock },
        })),
        _ => None,
    }
}

fn normalize_osascript_posix_path(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
        return None;
    }
    let clean = if trimmed.len() > 1 {
        trimmed.trim_end_matches('/')
    } else {
        trimmed
    };
    (!clean.is_empty()).then(|| PathBuf::from(clean))
}

fn fallback_prompt_for_paths_osascript(
    options: PathPromptOptions,
    on_done: PathPromptCallback,
) {
    let prompt = options.prompt.map(|s| s.to_string()).unwrap_or_default();
    let pick_folder = options.directories && !options.files;
    let multiple = options.multiple;
    let spawned = thread::Builder::new()
        .name("worker-osascript-open".into())
        .spawn(move || {
            let chooser = if pick_folder {
                "choose folder"
            } else {
                "choose file"
            };
            let script = if multiple {
                format!(
                    "on run argv\n\
                     set p to item 1 of argv\n\
                     activate\n\
                     if p is \"\" then\n\
                       set chosen to {chooser} with multiple selections allowed\n\
                     else\n\
                       set chosen to {chooser} with prompt p with multiple selections allowed\n\
                     end if\n\
                     set out to {{}}\n\
                     repeat with f in chosen\n\
                       set end of out to POSIX path of f\n\
                     end repeat\n\
                     set AppleScript's text item delimiters to linefeed\n\
                     return out as text\n\
                     end run"
                )
            } else {
                format!(
                    "on run argv\n\
                     set p to item 1 of argv\n\
                     activate\n\
                     if p is \"\" then\n\
                       return POSIX path of ({chooser})\n\
                     else\n\
                       return POSIX path of ({chooser} with prompt p)\n\
                     end if\n\
                     end run"
                )
            };
            let out = std::process::Command::new("/usr/bin/osascript")
                .args(["-e", &script, "--", &prompt])
                .output();
            let result = match out {
                Ok(o) if o.status.success() => {
                    let stdout = String::from_utf8_lossy(&o.stdout);
                    let paths: Vec<PathBuf> = stdout
                        .lines()
                        .filter_map(normalize_osascript_posix_path)
                        .collect();
                    if paths.is_empty() {
                        None
                    } else {
                        Some(paths)
                    }
                }
                _ => None,
            };
            on_done(Ok(result));
        });
    if spawned.is_err() {
        // Thread spawn failed; nothing left to invoke because on_done moved into the builder.
    }
}

fn fallback_prompt_for_new_path_osascript(
    directory: PathBuf,
    suggested_name: Option<String>,
    on_done: NewPathPromptCallback,
) {
    let dir_str = directory.to_string_lossy().into_owned();
    let name_str = suggested_name.unwrap_or_default();
    let _ = thread::Builder::new()
        .name("worker-osascript-save".into())
        .spawn(move || {
            let script = "on run argv\n\
                set d to item 1 of argv\n\
                set n to item 2 of argv\n\
                activate\n\
                if d is not \"\" and n is not \"\" then\n\
                  return POSIX path of (choose file name default location (POSIX file d) default name n)\n\
                else if d is not \"\" then\n\
                  return POSIX path of (choose file name default location (POSIX file d))\n\
                else if n is not \"\" then\n\
                  return POSIX path of (choose file name default name n)\n\
                else\n\
                  return POSIX path of (choose file name)\n\
                end if\n\
                end run";
            let out = std::process::Command::new("/usr/bin/osascript")
                .args(["-e", script, "--", &dir_str, &name_str])
                .output();
            let result = match out {
                Ok(o) if o.status.success() => {
                    normalize_osascript_posix_path(&String::from_utf8_lossy(&o.stdout))
                }
                _ => None,
            };
            on_done(Ok(result));
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn normalize_osascript_posix_path_trims_trailing_slash_and_newlines() {
        assert_eq!(
            normalize_osascript_posix_path("/Users/demo/projects/repo/\n"),
            Some(PathBuf::from("/Users/demo/projects/repo"))
        );
        assert_eq!(
            normalize_osascript_posix_path("/Users/demo/projects/repo\r\n"),
            Some(PathBuf::from("/Users/demo/projects/repo"))
        );
        assert_eq!(normalize_osascript_posix_path("/\n"), Some(PathBuf::from("/")));
        assert_eq!(normalize_osascript_posix_path(""), None);
        assert_eq!(normalize_osascript_posix_path("\n"), None);
    }

    #[test]
    fn worker_bridge_prompt_for_paths_and_new_path_roundtrip_over_hsp1() {
        let (mut server_stream, client_stream) = UnixStream::pair().unwrap();

        let srv = thread::spawn(move || {
            let hello: WorkerToShell = read_surface_frame(&mut server_stream, MAX_HSP_FRAME_BYTES)
                .unwrap()
                .unwrap();
            match hello {
                WorkerToShell::Hello { build_id, .. } => {
                    assert!(build_id.contains(SHELL_CAP_FILE_DIALOG_V1));
                }
                other => panic!("expected Hello, got {other:?}"),
            }
            write_surface_frame(
                &mut server_stream,
                &ShellToWorker::HelloAck {
                    protocol_version: HOST_SURFACE_PROTOCOL_VERSION,
                    shell_version: "0.1.7".into(),
                    shell_abi_version: 1,
                    worker_role: WorkerRole::Active,
                    generation_id: 1,
                    backing_kind: SurfaceBackingKind::ShmFd,
                    displays: vec![],
                    windows: vec![],
                },
            )
            .unwrap();

            let mut handled = 0usize;
            while handled < 2 {
                let msg: WorkerToShell =
                    read_surface_frame(&mut server_stream, MAX_HSP_FRAME_BYTES)
                        .unwrap()
                        .unwrap();
                match msg {
                    WorkerToShell::Heartbeat { .. } => {}
                    WorkerToShell::PromptForPaths {
                        request_id,
                        files,
                        directories,
                        multiple,
                        prompt,
                    } => {
                        assert!(!files);
                        assert!(directories);
                        assert!(!multiple);
                        assert_eq!(prompt.as_deref(), Some("选择已有项目文件夹"));
                        write_surface_frame(
                            &mut server_stream,
                            &ShellToWorker::PromptForPathsResult {
                                request_id,
                                paths: Some(vec!["/Users/demo/projects/existing".into()]),
                            },
                        )
                        .unwrap();
                        handled += 1;
                    }
                    WorkerToShell::PromptForNewPath {
                        request_id,
                        directory,
                        suggested_name,
                    } => {
                        assert_eq!(directory, "/Users/demo/projects");
                        assert_eq!(suggested_name.as_deref(), Some("out.md"));
                        write_surface_frame(
                            &mut server_stream,
                            &ShellToWorker::PromptForNewPathResult {
                                request_id,
                                path: Some("/Users/demo/projects/out.md".into()),
                            },
                        )
                        .unwrap();
                        handled += 1;
                    }
                    other => panic!("unexpected frame: {other:?}"),
                }
            }
            thread::sleep(Duration::from_millis(50));
        });

        let bridge = WorkerBridge::connect_and_handshake_stream(
            client_stream,
            "0.1.7".into(),
            snaildock_domain::SHELL_DEFAULT_CAPS,
        )
        .unwrap();

        let (tx1, rx1) = mpsc::channel();
        bridge.prompt_for_paths(
            PathPromptOptions {
                files: false,
                directories: true,
                multiple: false,
                prompt: Some(gpui::SharedString::from("选择已有项目文件夹")),
            },
            Box::new(move |res| {
                let _ = tx1.send(res);
            }),
        );
        let picked = rx1.recv_timeout(Duration::from_secs(2)).unwrap().unwrap();
        assert_eq!(
            picked,
            Some(vec![PathBuf::from("/Users/demo/projects/existing")])
        );

        let (tx2, rx2) = mpsc::channel();
        bridge.prompt_for_new_path(
            Path::new("/Users/demo/projects"),
            Some("out.md"),
            Box::new(move |res| {
                let _ = tx2.send(res);
            }),
        );
        let saved = rx2.recv_timeout(Duration::from_secs(2)).unwrap().unwrap();
        assert_eq!(saved, Some(PathBuf::from("/Users/demo/projects/out.md")));

        bridge.shutdown.store(true, Ordering::Release);
        srv.join().unwrap();
    }

    #[test]
    fn pending_ready_proof_rejects_stale_or_unconsumed_frames_and_emits_on_fresh_consumed_frame() {
        let mut proof = PendingReadyProof {
            tx_id: "restart-1".into(),
            handoff_revision: 7,
            topology_epoch: 3,
            pending_windows: HashSet::from([1, 2]),
            min_frame_seq_by_window: HashMap::from([(1, 5), (2, 2)]),
        };

        // Frame rendered before handoff revision 7 was consumed must NOT emit ReadyToPresent.
        assert!(proof.try_complete_window(1, 0, 6, 4, 4, 1, 6).is_none());
        assert!(proof.pending_windows.contains(&1));

        // Stale pre-handoff GPU callback (`frame_seq == min_seq`) arriving AFTER handoff was
        // consumed on the main thread must NOT prematurely consume `pending_windows`!
        assert!(proof.try_complete_window(1, 0, 5, 4, 4, 1, 7).is_none());
        assert!(proof.pending_windows.contains(&1));

        // Mismatched resize_token must NOT emit ReadyToPresent.
        assert!(proof.try_complete_window(1, 0, 6, 3, 4, 1, 7).is_none());
        assert!(proof.pending_windows.contains(&1));

        // Fresh post-handoff frame with consumed_rev >= 7 and matching resize_token succeeds.
        let tok1 = proof
            .try_complete_window(1, 1, 6, 4, 4, 2, 7)
            .expect("window 1 should emit ReadyToPresent on fresh post-handoff frame");
        assert_eq!(tok1.tx_id, "restart-1");
        assert_eq!(tok1.handoff_revision, 7);
        assert_eq!(tok1.window_id, 1);
        assert_eq!(tok1.frame_seq, 6);
        assert_eq!(tok1.slot_index, 1);
        assert_eq!(tok1.surface_generation, 2);
        assert!(tok1.handoff_consumed);
        assert!(!proof.pending_windows.contains(&1));
        assert!(proof.pending_windows.contains(&2));

        // Second completion for window 1 is ignored; window 2 completes the proof.
        assert!(proof.try_complete_window(1, 1, 7, 4, 4, 2, 7).is_none());
        let tok2 = proof
            .try_complete_window(2, 0, 3, 9, 9, 1, 8)
            .expect("window 2 should emit ReadyToPresent on fresh post-handoff frame");
        assert_eq!(tok2.window_id, 2);
        assert_eq!(tok2.frame_seq, 3);
        assert!(proof.pending_windows.is_empty());
    }

    #[test]
    fn worker_bridge_emits_ready_to_present_after_window_consumes_handoff_on_fresh_frame() {
        let (mut server_stream, client_stream) = UnixStream::pair().unwrap();
        server_stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let (ready_tx, ready_rx) = mpsc::channel::<ReadyToPresentToken>();

        let srv = thread::spawn(move || {
            let hello: WorkerToShell = read_surface_frame(&mut server_stream, MAX_HSP_FRAME_BYTES)
                .unwrap()
                .unwrap();
            assert!(matches!(hello, WorkerToShell::Hello { .. }));
            write_surface_frame(
                &mut server_stream,
                &ShellToWorker::HelloAck {
                    protocol_version: HOST_SURFACE_PROTOCOL_VERSION,
                    shell_version: "0.1.7".into(),
                    shell_abi_version: 1,
                    worker_role: WorkerRole::Active,
                    generation_id: 1,
                    backing_kind: SurfaceBackingKind::ShmFd,
                    displays: vec![],
                    windows: vec![],
                },
            )
            .unwrap();

            loop {
                match read_surface_frame::<_, WorkerToShell>(
                    &mut server_stream,
                    MAX_HSP_FRAME_BYTES,
                ) {
                    Ok(Some(WorkerToShell::ReadyToPresent(tok))) => {
                        let _ = ready_tx.send(tok);
                        break;
                    }
                    Ok(Some(WorkerToShell::FrameReady { .. }))
                    | Ok(Some(WorkerToShell::Heartbeat { .. })) => {}
                    Ok(Some(other)) => panic!("unexpected frame: {other:?}"),
                    Ok(None) | Err(_) => break,
                }
            }
        });

        let bridge = WorkerBridge::connect_and_handshake_stream(
            client_stream,
            "0.1.7".into(),
            snaildock_domain::SHELL_DEFAULT_CAPS,
        )
        .unwrap();

        let wid = 42u64;
        let rev = 999_001u64;
        queue_apply_handoff_envelope_with_revision(
            rev,
            snaildock_domain::HandoffEnvelope::default(),
        );
        {
            let mut st = bridge.state.lock();
            st.surface_generation_by_window.insert(wid, 1);
            st.resize_token_by_window.insert(wid, 1);
            st.pending_ready_proof = Some(PendingReadyProof {
                tx_id: "restart-test-42".into(),
                handoff_revision: rev,
                topology_epoch: 1,
                pending_windows: HashSet::from([wid]),
                min_frame_seq_by_window: HashMap::from([(wid, 1)]),
            });
        }

        // Frame 2 rendered WITHOUT consuming handoff does not emit ReadyToPresent.
        bridge.frame_ready(wid, 0, 2, 1, 800.0, 600.0, false);
        assert!(ready_rx.recv_timeout(Duration::from_millis(80)).is_err());

        // Simulate `Ws::render` consuming the queued handoff envelope for `wid`.
        assert!(snaildock_ui::remote_hooks::take_pending_handoff_for_window(wid).is_some());

        // Stale GPU callback from pre-handoff frame 1 must still NOT emit ReadyToPresent.
        bridge.frame_ready(wid, 0, 1, 1, 800.0, 600.0, true);
        assert!(ready_rx.recv_timeout(Duration::from_millis(80)).is_err());

        // Post-handoff frame 3 emits ReadyToPresent immediately!
        bridge.frame_ready(wid, 1, 3, 1, 800.0, 600.0, false);
        let tok = ready_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("bridge must emit ReadyToPresent on post-handoff frame");
        assert_eq!(tok.tx_id, "restart-test-42");
        assert_eq!(tok.window_id, wid);
        assert_eq!(tok.handoff_revision, rev);
        assert_eq!(tok.frame_seq, 3);
        assert!(tok.handoff_consumed);

        bridge.shutdown.store(true, Ordering::Release);
        srv.join().unwrap();
    }
}
