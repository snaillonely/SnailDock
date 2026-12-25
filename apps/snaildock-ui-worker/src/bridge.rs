//! Tier 2 `HostSurfaceProtocol v1` transport bridge implementing both GPUI's
//! [`RemoteSurfaceBridge`] and `snaildock-ui`'s [`RemoteUiHostCallbacks`].

use std::collections::{HashMap, HashSet, VecDeque};
use std::os::unix::net::UnixStream;
use std::path::Path;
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
    MouseUpEvent, NavigationDirection, Pixels, PlatformInput, ScrollDelta, ScrollWheelEvent,
    TouchPhase, WindowAppearance,
};
use snaildock_domain::{
    ReleaseManifestV2, RemoteCursorStyle, RemoteDisplayInfo, RemoteImeEvent, RemoteInputEvent,
    RemoteMenu, RemoteMenuItem, RemoteModifiers, RemoteMouseButton, RemoteWindowAction,
    RemoteWindowDescriptor, SequencedInputEvent, ShellToWorker, SurfaceBackingKind,
    SurfaceSlotMeta, WorkerRole, WorkerToShell, HOST_SURFACE_PROTOCOL_VERSION,
    SHELL_CAP_BUNDLE_SYNC_V1, SHELL_CAP_HOT_UPDATE_V2, SHELL_CAP_MENUS_V1,
    SHELL_CAP_SILENT_RELAUNCH_V1,
};
use snaildock_sys::{
    monotonic_ms, read_surface_frame, recv_fds_with_payload, write_surface_frame,
    SharedPixelSurface,
};
use snaildock_ui::remote_hooks::{
    export_live_handoff_envelope, has_any_in_flight_document_save, queue_apply_handoff_envelope,
    RemoteUiHostCallbacks,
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

struct WorkerBridgeState {
    displays: Vec<RemoteDisplayInfo>,
    initial_dark: bool,
    role: WorkerRole,
    generation_id: u64,
    backing_kind: SurfaceBackingKind,
    /// Initial windows sent by Tier 1 during `HelloAck` + `SurfaceAllocated`, consumed by GPUI's
    /// first `open_remote_window()` calls without creating duplicate OS windows!
    unclaimed_initial_windows: VecDeque<PreallocatedWindow>,
    /// Retained surfaces per active window so raw `IOSurfaceRef` / `mmap` pointers passed into
    /// GPUI stay alive until replaced by a newer resize allocation.
    retained_surfaces: HashMap<u64, Vec<Arc<SharedPixelSurface>>>,
    sinks: HashMap<u64, RemoteWindowEventSink>,
    active_windows: HashSet<u64>,
    pending_opens: HashMap<u64, PendingOpen>,
    clipboard_cache: Option<String>,
    cached_menus: Option<Vec<RemoteMenu>>,
    menu_action_handler: Option<Arc<dyn Fn(u32) + Send + Sync>>,
}

pub struct WorkerBridge {
    tx: Mutex<UnixStream>,
    state: Mutex<WorkerBridgeState>,
    cv: Condvar,
    next_open_req_id: AtomicU64,
    last_input_seq: AtomicU64,
    last_applied_input_seq: AtomicU64,
    frame_count: AtomicU64,
    generation_id: AtomicU64,
    shutdown: AtomicBool,
    shell_version: String,
    shell_supports_menus: bool,
    shell_supports_hot_update_v2: bool,
    shell_supports_bundle_sync: bool,
    shell_supports_silent_relaunch: bool,
    chaos_panic_frame: Option<u64>,
    chaos_hang_frame: Option<u64>,
}

impl WorkerBridge {
    /// Connect to Tier 1 Shell over `surface_sock`, complete `Hello`/`HelloAck` + Mach port
    /// rendezvous + initial `SurfaceAllocated` exchange, and start the reader & heartbeat threads.
    pub fn connect_and_handshake(
        surface_sock: &Path,
        worker_version: String,
        chaos_panic_frame: Option<u64>,
        chaos_hang_frame: Option<u64>,
    ) -> Result<Arc<Self>> {
        let mut stream = UnixStream::connect(surface_sock).with_context(|| {
            format!(
                "connect Tier 1 surface socket at {}",
                surface_sock.display()
            )
        })?;
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

        write_surface_frame(
            &mut stream,
            &WorkerToShell::Hello {
                worker_version,
                build_id: format!(
                    "pid-{}:caps={},{}",
                    std::process::id(),
                    SHELL_CAP_MENUS_V1,
                    SHELL_CAP_HOT_UPDATE_V2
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
        for _ in 0..windows.len() {
            let msg: ShellToWorker = read_surface_frame(&mut stream, MAX_HSP_FRAME_BYTES)?
                .ok_or_else(|| anyhow::anyhow!("Tier 1 closed socket before initial surfaces"))?;
            let ShellToWorker::SurfaceAllocated {
                window_id,
                resize_token,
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

        let shell_caps = std::env::var("SNAILDOCK_SHELL_CAPS").unwrap_or_default();
        let has_cap = |name: &str| shell_caps.split(',').any(|cap| cap.trim() == name);
        let shell_supports_menus = has_cap(SHELL_CAP_MENUS_V1);
        let shell_supports_hot_update_v2 = has_cap(SHELL_CAP_HOT_UPDATE_V2);
        let shell_supports_bundle_sync = has_cap(SHELL_CAP_BUNDLE_SYNC_V1);
        let shell_supports_silent_relaunch = has_cap(SHELL_CAP_SILENT_RELAUNCH_V1);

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
                sinks: HashMap::new(),
                active_windows,
                pending_opens: HashMap::new(),
                clipboard_cache: None,
                cached_menus: None,
                menu_action_handler: None,
            }),
            cv: Condvar::new(),
            next_open_req_id: AtomicU64::new(1),
            last_input_seq: AtomicU64::new(0),
            last_applied_input_seq: AtomicU64::new(0),
            frame_count: AtomicU64::new(0),
            generation_id: AtomicU64::new(generation_id),
            shutdown: AtomicBool::new(false),
            shell_version,
            shell_supports_menus,
            shell_supports_hot_update_v2,
            shell_supports_bundle_sync,
            shell_supports_silent_relaunch,
            chaos_panic_frame,
            chaos_hang_frame,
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
                    let _ = b_hb.send(&WorkerToShell::Heartbeat {
                        mono_ms: monotonic_ms(),
                        frame_count: b_hb.frame_count.load(Ordering::Relaxed),
                        generation_id: b_hb.generation_id.load(Ordering::Acquire),
                    });
                    thread::sleep(Duration::from_millis(120));
                }
            })?;

        Ok(bridge)
    }

    pub fn send(&self, msg: &WorkerToShell) -> Result<()> {
        let mut s = self.tx.lock();
        write_surface_frame(&mut *s, msg).context("write WorkerToShell frame")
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
                Ok(None) | Err(_) => break,
            };
            match msg {
                ShellToWorker::SurfaceAllocated {
                    window_id,
                    logical_width,
                    logical_height,
                    scale_factor,
                    resize_token,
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
                    let sink = self.state.lock().sinks.get(&window_id).cloned();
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
                ShellToWorker::WindowClosed { window_id } => {
                    let mut st = self.state.lock();
                    st.sinks.remove(&window_id);
                    st.retained_surfaces.remove(&window_id);
                    st.active_windows.remove(&window_id);
                }
                ShellToWorker::FreezeAndExportHandoff { last_input_seq } => {
                    // Barrier onto GPUI's macOS GCD main queue so all previously queued inputs
                    // finish mutating live drafts/layout before exporting HandoffEnvelope.
                    let (done_tx, done_rx) = std::sync::mpsc::sync_channel::<()>(1);
                    dispatch_remote_main_callback(move || {
                        let _ = done_tx.send(());
                    });
                    let _ = done_rx.recv_timeout(Duration::from_millis(250));
                    // Wait briefly for any in-flight atomic document save to finish before cutover
                    // (Doc 06 §6 / HOT-001: never cut over mid-disk-write without draining).
                    let save_wait_start = std::time::Instant::now();
                    while has_any_in_flight_document_save()
                        && save_wait_start.elapsed() < Duration::from_millis(1500)
                    {
                        thread::sleep(Duration::from_millis(10));
                    }
                    let env = export_live_handoff_envelope(monotonic_ms());
                    let seq = self
                        .last_applied_input_seq
                        .load(Ordering::Acquire)
                        .max(self.last_input_seq.load(Ordering::Acquire))
                        .max(last_input_seq);
                    let _ = self.send(&WorkerToShell::HandoffExported {
                        last_input_seq: seq,
                        envelope: env,
                    });
                }
                ShellToWorker::PromoteToActive {
                    generation_id,
                    handoff,
                    replay_inputs,
                } => {
                    self.generation_id.store(generation_id, Ordering::Release);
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
                    if let Some(env) = handoff {
                        queue_apply_handoff_envelope(env);
                    }
                    for ev in replay_inputs {
                        self.dispatch_sequenced_input(ev);
                    }
                    let sinks: Vec<_> = self.state.lock().sinks.values().cloned().collect();
                    for sink in sinks {
                        sink.push_request_frame(true);
                    }
                }
                ShellToWorker::EnterStandby => {
                    self.state.lock().role = WorkerRole::Standby;
                    snaildock_runtime::enter_tier2_standby_mode();
                }
                ShellToWorker::RestoreFromStandby {
                    generation_id,
                    replay_inputs,
                } => {
                    self.generation_id.store(generation_id, Ordering::Release);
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
                    if self.shell_supports_hot_update_v2 {
                        // Dispatch onto GPUI's main thread so a frozen/deadlocked main thread
                        // fails probation even while the background heartbeat thread is alive.
                        let weak = Arc::downgrade(&self);
                        dispatch_remote_main_callback(move || {
                            if let Some(b) = weak.upgrade() {
                                let _ = b.send(&WorkerToShell::MainThreadPong {
                                    probe_id,
                                    frame_count: b.frame_count.load(Ordering::Relaxed),
                                    last_applied_input_seq: b
                                        .last_applied_input_seq
                                        .load(Ordering::Acquire),
                                });
                            }
                        });
                    }
                }
                ShellToWorker::Shutdown => {
                    self.shutdown.store(true, Ordering::Release);
                    std::process::exit(0);
                }
                ShellToWorker::HelloAck { .. } => {}
            }
        }
        self.shutdown.store(true, Ordering::Release);
        std::process::exit(0);
    }

    fn dispatch_sequenced_input(self: &Arc<Self>, ev: SequencedInputEvent) {
        let seq = ev.input_seq;
        self.last_input_seq.fetch_max(seq, Ordering::AcqRel);
        let Some(sink) = self.state.lock().sinks.get(&ev.window_id).cloned() else {
            return;
        };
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
                        st.active_windows.insert(ev.window_id);
                    } else {
                        st.active_windows.remove(&ev.window_id);
                    }
                }
                sink.push_focus(active);
            }
            RemoteInputEvent::HoverChanged { hovered } => {
                sink.push_hover(hovered);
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
            RemoteInputEvent::AppearanceChanged { dark } => {
                sink.push_appearance(if dark {
                    WindowAppearance::Dark
                } else {
                    WindowAppearance::Light
                });
            }
            other => {
                if let Some(pi) = to_gpui_input(other) {
                    sink.push_input(pi);
                }
            }
        }
        // Strictly FIFO on GPUI's main queue behind the pushed input above: confirm applied seq.
        let weak = Arc::downgrade(self);
        sink.run_on_main_callback(move || {
            if let Some(b) = weak.upgrade() {
                b.last_applied_input_seq.fetch_max(seq, Ordering::AcqRel);
                if b.shell_supports_hot_update_v2 {
                    let _ = b.send(&WorkerToShell::InputApplied {
                        last_applied_seq: seq,
                        op_acks: Vec::new(),
                    });
                }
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
        let total = self.frame_count.fetch_add(1, Ordering::AcqRel) + 1;
        if self.chaos_panic_frame.is_some_and(|n| total >= n) {
            panic!("SNAILDOCK_CHAOS_PANIC_FRAME triggered at frame {total}");
        }
        if self.chaos_hang_frame.is_some_and(|n| total >= n) {
            loop {
                thread::sleep(Duration::from_secs(60));
            }
        }
        let _ = self.send(&WorkerToShell::FrameReady {
            window_id,
            slot_index,
            frame_seq,
            resize_token,
            logical_width,
            logical_height,
            is_first_frame,
        });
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
        let _ = self.send(&WorkerToShell::ClipboardWrite {
            text: text.to_string(),
        });
    }

    fn read_clipboard(&self) -> Option<String> {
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

    fn request_hot_upgrade(&self, release_dir: String, manifest: ReleaseManifestV2) {
        let _ = self.send(&WorkerToShell::RequestHotUpgrade {
            release_dir,
            manifest,
        });
    }

    fn request_hot_upgrade_with_tx(
        &self,
        tx_id: String,
        release_dir: String,
        manifest: ReleaseManifestV2,
        force_fullscreen: bool,
    ) {
        if self.shell_supports_hot_update_v2 {
            let _ = self.send(&WorkerToShell::RequestHotUpgradeWithTx {
                tx_id,
                release_dir,
                manifest,
                force_fullscreen,
            });
        } else {
            self.request_hot_upgrade(release_dir, manifest);
        }
    }

    fn request_ui_reload(&self, tx_id: String) -> bool {
        if !self.shell_supports_hot_update_v2 {
            return false;
        }
        self.send(&WorkerToShell::RequestUiReload { tx_id }).is_ok()
    }

    fn request_app_restart(&self, tx_id: String, target_app: Option<String>) -> bool {
        self.request_app_restart_with_mode(tx_id, target_app, false)
    }

    fn request_app_restart_with_mode(
        &self,
        tx_id: String,
        target_app: Option<String>,
        silent: bool,
    ) -> bool {
        if !self.shell_supports_hot_update_v2 {
            return false;
        }
        if silent && !self.shell_supports_silent_relaunch {
            return false;
        }
        self.send(&WorkerToShell::RequestAppRestart {
            tx_id,
            target_app,
            silent,
        })
        .is_ok()
    }

    fn shell_supports_hot_update_v2(&self) -> bool {
        self.shell_supports_hot_update_v2
    }

    fn shell_supports_bundle_sync(&self) -> bool {
        self.shell_supports_bundle_sync
    }

    fn shell_supports_silent_relaunch(&self) -> bool {
        self.shell_supports_silent_relaunch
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
}

pub fn recv_surface_slots(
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
