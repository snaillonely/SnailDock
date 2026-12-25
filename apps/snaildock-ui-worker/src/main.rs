//! Tier 2 stateless UI Worker (`snaildock-ui-worker`).
//!
//! Renders GPUI via Metal directly into cross-process `IOSurface` (or `ShmFd`) swapchains owned by
//! Tier 1 `SnailDockShell`, without creating a Dock icon or owning any `NSWindow`.

mod bridge;

use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use snaildock_domain::{
    ComposerDraftSnapshot, DeckDraftSnapshot, DocumentSessionHandoff, DocumentViewHandoff,
    DocumentWorkbenchHandoffV2, HandoffEnvelope, RemoteInputEvent, RemoteWindowDescriptor,
    SequencedInputEvent, ShellToWorker, WorkerRole, WorkerToShell, HOST_SURFACE_PROTOCOL_VERSION,
    SECTION_COMPOSER_DRAFTS, SECTION_DECK_DRAFTS, SECTION_DOCUMENT_WORKBENCH_V2, SHELL_ABI_VERSION,
    SHELL_CAP_HOT_UPDATE_V2, SHELL_CAP_MENUS_V1,
};
use snaildock_sys::{
    monotonic_ms, read_surface_frame, write_surface_frame, SharedPixelSurface,
};
use parking_lot::Mutex;

const MAX_HSP_FRAME_BYTES: usize = 32 * 1024 * 1024;

fn arg_value(args: &[String], flag: &str) -> Option<String> {
    args.windows(2)
        .find(|w| w[0] == flag)
        .map(|w| w[1].clone())
}

fn env_u64(key: &str) -> Option<u64> {
    std::env::var(key).ok()?.trim().parse().ok()
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let version = std::env::var("SNAILDOCK_WORKER_VERSION_OVERRIDE")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| arg_value(&args, "--version"))
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string());

    match args.first().map(String::as_str) {
        Some("--version" | "-V") => {
            println!("snaildock-ui-worker {version}");
            return;
        }
        Some("--self-check") => {
            println!(
                "{{\"ok\":true,\"worker_version\":\"{version}\",\"protocol_version\":{HOST_SURFACE_PROTOCOL_VERSION},\"shell_abi_version\":{SHELL_ABI_VERSION}}}"
            );
            return;
        }
        _ => {}
    }

    let surface_sock = arg_value(&args, "--surface-socket")
        .or_else(|| std::env::var("SNAILDOCK_SURFACE_SOCK").ok())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            eprintln!("snaildock-ui-worker requires --surface-socket <path> or SNAILDOCK_SURFACE_SOCK");
            std::process::exit(2);
        });

    let chaos_panic_frame = arg_value(&args, "--chaos-panic-after-frames")
        .and_then(|s| s.parse().ok())
        .or_else(|| env_u64("SNAILDOCK_CHAOS_PANIC_FRAME"));
    let chaos_hang_frame = arg_value(&args, "--chaos-hang-after-frames")
        .and_then(|s| s.parse().ok())
        .or_else(|| env_u64("SNAILDOCK_CHAOS_HANG_FRAME"));

    let headless_mock = args.iter().any(|a| a == "--headless-mock")
        || std::env::var("SNAILDOCK_WORKER_HEADLESS_MOCK")
            .ok()
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));

    if headless_mock {
        if let Err(e) = run_headless_surface_worker(
            &surface_sock,
            version,
            chaos_panic_frame,
            chaos_hang_frame,
        ) {
            eprintln!("[snaildock-ui-worker] headless worker error: {e:#}");
            std::process::exit(1);
        }
        return;
    }

    #[cfg(target_os = "macos")]
    {
        snaildock_platform::set_remote_worker_mode(true);
        snaildock_sys::install_crash_log_panic_hook(
            snaildock_sys::app_data_dir().join("logs/crash.log"),
            "snaildock-ui-worker",
            None,
        );
        let b = match bridge::WorkerBridge::connect_and_handshake(
            &surface_sock,
            version,
            chaos_panic_frame,
            chaos_hang_frame,
        ) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("[snaildock-ui-worker] failed to connect to Tier 1 Shell: {e:#}");
                std::process::exit(1);
            }
        };
        let gpui_bridge: Arc<dyn gpui::remote_surface::RemoteSurfaceBridge> = b.clone();
        let ui_cb: Arc<dyn snaildock_ui::remote_hooks::RemoteUiHostCallbacks> = b;
        snaildock_ui::run_app_with_remote_surface(gpui_bridge, ui_cb);
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = (surface_sock, version, chaos_panic_frame, chaos_hang_frame);
        eprintln!("snaildock-ui-worker GPUI remote_mac backend is macOS-only");
        std::process::exit(1);
    }
}

/// Deterministic headless surface-rendering loop speaking the exact same `HostSurfaceProtocol v1`
/// wire protocol, Mach `IOSurface` / `ShmFd` zero-copy buffers, `HandoffEnvelope` state transfer,
/// sequenced input replay, heartbeat, and chaos fault injection. Used by automated SLO & chaos E2E
/// tests in headless CI environments without a Metal display.
fn run_headless_surface_worker(
    surface_sock: &Path,
    worker_version: String,
    chaos_panic_frame: Option<u64>,
    chaos_hang_frame: Option<u64>,
) -> Result<()> {
    let pixel_stamp: u32 = env_u64("SNAILDOCK_WORKER_PIXEL_STAMP")
        .map(|v| v as u32)
        .unwrap_or(0xFF_22_88_EE);
    let audit_log = std::env::var("SNAILDOCK_WORKER_AUDIT_LOG")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from);
    let cmd_counter_file = std::env::var("SNAILDOCK_WORKER_CMD_COUNTER_FILE")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from);
    let chaos_export_timeout = std::env::var("SNAILDOCK_CHAOS_EXPORT_TIMEOUT")
        .ok()
        .is_some_and(|v| matches!(v.trim(), "1" | "true" | "yes"));
    let chaos_hang_main = std::env::var("SNAILDOCK_CHAOS_HANG_MAIN_THREAD")
        .ok()
        .is_some_and(|v| matches!(v.trim(), "1" | "true" | "yes"));
    let legacy_worker_mode = std::env::var("SNAILDOCK_LEGACY_WORKER_MODE")
        .ok()
        .is_some_and(|v| matches!(v.trim(), "1" | "true" | "yes"));
    let shell_supports_hot_update_v2 = !legacy_worker_mode
        && std::env::var("SNAILDOCK_SHELL_CAPS")
            .unwrap_or_default()
            .split(',')
            .any(|c| c.trim() == SHELL_CAP_HOT_UPDATE_V2);
    let log_event = |line: &str| {
        if let Some(ref p) = audit_log {
            if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(p) {
                let _ = writeln!(f, "{line}");
            }
        }
    };

    let build_id = if legacy_worker_mode {
        format!("headless-{}:caps={SHELL_CAP_MENUS_V1}", std::process::id())
    } else {
        format!(
            "headless-{}:caps={SHELL_CAP_MENUS_V1},{SHELL_CAP_HOT_UPDATE_V2}",
            std::process::id()
        )
    };
    let mut stream = UnixStream::connect(surface_sock)
        .with_context(|| format!("connect surface socket {}", surface_sock.display()))?;
    write_surface_frame(
        &mut stream,
        &WorkerToShell::Hello {
            worker_version: worker_version.clone(),
            build_id,
            protocol_version: HOST_SURFACE_PROTOCOL_VERSION,
            worker_pid: std::process::id(),
        },
    )?;

    #[cfg(target_os = "macos")]
    let mach_client =
        snaildock_sys::MachRendezvousClient::connect_from_inherited(std::process::id()).ok();

    let ack: ShellToWorker = read_surface_frame(&mut stream, MAX_HSP_FRAME_BYTES)?
        .ok_or_else(|| anyhow::anyhow!("closed before HelloAck"))?;
    let ShellToWorker::HelloAck {
        protocol_version,
        worker_role,
        generation_id,
        backing_kind,
        windows,
        ..
    } = ack
    else {
        bail!("unexpected message instead of HelloAck");
    };
    ensure!(protocol_version == HOST_SURFACE_PROTOCOL_VERSION);

    struct HeadlessWin {
        desc: RemoteWindowDescriptor,
        surfaces: Vec<Arc<SharedPixelSurface>>,
        resize_token: u64,
        frame_seq: u64,
    }

    let mut wins: HashMap<u64, HeadlessWin> = windows
        .iter()
        .map(|w| {
            (
                w.window_id,
                HeadlessWin {
                    desc: w.clone(),
                    surfaces: Vec::new(),
                    resize_token: 0,
                    frame_seq: 0,
                },
            )
        })
        .collect();

    for _ in 0..windows.len() {
        let msg: ShellToWorker = read_surface_frame(&mut stream, MAX_HSP_FRAME_BYTES)?
            .ok_or_else(|| anyhow::anyhow!("closed before initial SurfaceAllocated"))?;
        let ShellToWorker::SurfaceAllocated {
            window_id,
            resize_token,
            slots,
            ..
        } = msg
        else {
            bail!("expected initial SurfaceAllocated");
        };
        let surfaces = bridge::recv_surface_slots(
            &stream,
            backing_kind,
            &slots,
            #[cfg(target_os = "macos")]
            mach_client.as_ref(),
        )?;
        if let Some(w) = wins.get_mut(&window_id) {
            w.surfaces = surfaces;
            w.resize_token = resize_token;
        }
    }

    let tx = Arc::new(Mutex::new(stream.try_clone()?));
    let shutdown = Arc::new(AtomicBool::new(false));
    let total_frames = Arc::new(AtomicU64::new(0));
    let current_gen = Arc::new(AtomicU64::new(generation_id));
    let mut _role = worker_role;

    // Heartbeat background thread.
    let hb_tx = Arc::clone(&tx);
    let hb_stop = Arc::clone(&shutdown);
    let hb_frames = Arc::clone(&total_frames);
    let hb_gen = Arc::clone(&current_gen);
    thread::Builder::new()
        .name("headless-worker-hb".into())
        .spawn(move || {
            while !hb_stop.load(Ordering::Acquire) {
                let mut s = hb_tx.lock();
                let _ = write_surface_frame(
                    &mut *s,
                    &WorkerToShell::Heartbeat {
                        mono_ms: monotonic_ms(),
                        frame_count: hb_frames.load(Ordering::Relaxed),
                        generation_id: hb_gen.load(Ordering::Acquire),
                    },
                );
                drop(s);
                thread::sleep(Duration::from_millis(80));
            }
        })?;

    let mut composer_text = String::new();
    let mut deck_draft = String::new();
    let mut last_input_seq: u64 = 0;

    let render_window = |w: &mut HeadlessWin,
                         is_first: bool,
                         tx: &Arc<Mutex<UnixStream>>,
                         total_frames: &Arc<AtomicU64>|
     -> Result<()> {
        if w.surfaces.is_empty() {
            return Ok(());
        }
        w.frame_seq += 1;
        let slot_idx = ((w.frame_seq as usize) % w.surfaces.len()) as u8;
        let surf = &w.surfaces[slot_idx as usize];
        // Write deterministic 16-byte header stamp into pixel row 0: [pixel_stamp LE, frame_seq LE, wid LE]
        let mut stamp = [0u8; 16];
        stamp[0..4].copy_from_slice(&pixel_stamp.to_le_bytes());
        stamp[4..8].copy_from_slice(&(w.frame_seq as u32).to_le_bytes());
        stamp[8..16].copy_from_slice(&w.desc.window_id.to_le_bytes());
        let _ = surf.write_bgra_pixels(&stamp);

        let n = total_frames.fetch_add(1, Ordering::AcqRel) + 1;
        if chaos_panic_frame.is_some_and(|lim| n >= lim) {
            log_event(&format!("PANIC version={worker_version} frame={n}"));
            std::process::exit(101);
        }
        if chaos_hang_frame.is_some_and(|lim| n >= lim) {
            log_event(&format!("HANG version={worker_version} frame={n}"));
            loop {
                thread::sleep(Duration::from_secs(60));
            }
        }
        let mut s = tx.lock();
        write_surface_frame(
            &mut *s,
            &WorkerToShell::FrameReady {
                window_id: w.desc.window_id,
                slot_index: slot_idx,
                frame_seq: w.frame_seq,
                resize_token: w.resize_token,
                logical_width: w.desc.logical_width,
                logical_height: w.desc.logical_height,
                is_first_frame: is_first,
            },
        )?;
        Ok(())
    };

    // Paint initial Frame 0 for every window (both Active and Shadow warmup!).
    let init_wids: Vec<u64> = wins.keys().copied().collect();
    for wid in init_wids {
        if let Some(w) = wins.get_mut(&wid) {
            render_window(w, true, &tx, &total_frames)?;
        }
    }
    log_event(&format!(
        "READY version={worker_version} role={_role:?} gen={generation_id} windows={}",
        wins.len()
    ));

    let apply_input = |ev: SequencedInputEvent,
                       composer_text: &mut String,
                       deck_draft: &mut String,
                       last_seq: &mut u64|
     -> Option<String> {
        *last_seq = (*last_seq).max(ev.input_seq);
        let mut op_ack = None;
        match ev.event {
            RemoteInputEvent::KeyDown { key, key_char, .. } => {
                let is_submit = key.eq_ignore_ascii_case("enter")
                    || key_char
                        .as_deref()
                        .is_some_and(|s| s.contains('\n') || s.contains('\r'));
                if is_submit {
                    let op_id = format!("input-seq-{}", ev.input_seq);
                    if let Some(ref cp) = cmd_counter_file {
                        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(cp) {
                            let _ = writeln!(f, "EXEC version={worker_version} op={op_id}");
                        }
                    }
                    log_event(&format!(
                        "SUBMIT version={worker_version} seq={} op={op_id}",
                        ev.input_seq
                    ));
                    op_ack = Some(op_id);
                } else {
                    let ch = key_char.unwrap_or(key);
                    composer_text.push_str(&ch);
                    log_event(&format!(
                        "INPUT version={worker_version} seq={} key={ch} text={composer_text}",
                        ev.input_seq
                    ));
                }
            }
            RemoteInputEvent::Ime(snaildock_domain::RemoteImeEvent::InsertText { text }) => {
                deck_draft.push_str(&text);
                log_event(&format!(
                    "IME version={worker_version} seq={} insert={text} draft={deck_draft}",
                    ev.input_seq
                ));
            }
            RemoteInputEvent::MenuAction { action_id } => {
                let op_id = format!("menu-seq-{}-{action_id}", ev.input_seq);
                if let Some(ref cp) = cmd_counter_file {
                    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(cp) {
                        let _ = writeln!(f, "EXEC version={worker_version} op={op_id}");
                    }
                }
                log_event(&format!(
                    "MENU version={worker_version} seq={} op={op_id}",
                    ev.input_seq
                ));
                op_ack = Some(op_id);
            }
            _ => {
                log_event(&format!("EV version={worker_version} seq={}", ev.input_seq));
            }
        }
        op_ack
    };

    loop {
        let msg: ShellToWorker = match read_surface_frame(&mut stream, MAX_HSP_FRAME_BYTES)? {
            Some(m) => m,
            None => break,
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
                let surfaces = bridge::recv_surface_slots(
                    &stream,
                    backing_kind,
                    &slots,
                    #[cfg(target_os = "macos")]
                    mach_client.as_ref(),
                )?;
                if let Some(w) = wins.get_mut(&window_id) {
                    w.surfaces = surfaces;
                    w.resize_token = resize_token;
                    w.desc.logical_width = logical_width;
                    w.desc.logical_height = logical_height;
                    w.desc.scale_factor = scale_factor;
                    render_window(w, false, &tx, &total_frames)?;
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
                if let Some(w) = wins.get_mut(&window_id) {
                    w.desc.logical_width = logical_width;
                    w.desc.logical_height = logical_height;
                    w.desc.scale_factor = scale_factor;
                    w.resize_token = resize_token;
                    render_window(w, false, &tx, &total_frames)?;
                }
            }
            ShellToWorker::RequestFrame { window_id, .. } => {
                if let Some(w) = wins.get_mut(&window_id) {
                    render_window(w, false, &tx, &total_frames)?;
                }
            }
            ShellToWorker::Input(ev) => {
                let wid = ev.window_id;
                let op_ack = apply_input(ev, &mut composer_text, &mut deck_draft, &mut last_input_seq);
                if let Some(w) = wins.get_mut(&wid) {
                    render_window(w, false, &tx, &total_frames)?;
                }
                if shell_supports_hot_update_v2 {
                    let mut s = tx.lock();
                    let _ = write_surface_frame(
                        &mut *s,
                        &WorkerToShell::InputApplied {
                            last_applied_seq: last_input_seq,
                            op_acks: op_ack.into_iter().collect(),
                        },
                    );
                }
            }
            ShellToWorker::FreezeAndExportHandoff { last_input_seq: lim } => {
                if chaos_export_timeout {
                    log_event(&format!("EXPORT_TIMEOUT version={worker_version}"));
                    continue;
                }
                let mut env = HandoffEnvelope {
                    captured_at_mono_ms: monotonic_ms(),
                    ..Default::default()
                };
                if !composer_text.is_empty() {
                    let _ = env.put_section(
                        SECTION_COMPOSER_DRAFTS,
                        &vec![ComposerDraftSnapshot {
                            session_id: "default".into(),
                            text: composer_text.clone(),
                            cursor_byte: composer_text.len(),
                            selection_start: None,
                            history_index: None,
                        }],
                    );
                }
                if !deck_draft.is_empty() {
                    let _ = env.put_section(
                        SECTION_DECK_DRAFTS,
                        &vec![DeckDraftSnapshot {
                            window_id: 1,
                            file_path: "README.md".into(),
                            unsaved_content: deck_draft.clone(),
                            cursor_offset: deck_draft.chars().count(),
                            scroll_y: 0.0,
                        }],
                    );
                    let _ = env.put_section(
                        SECTION_DOCUMENT_WORKBENCH_V2,
                        &DocumentWorkbenchHandoffV2 {
                            schema_version: 2,
                            sessions: vec![DocumentSessionHandoff {
                                window_id: 1,
                                canonical_path: "README.md".into(),
                                revision: 2,
                                encoding_newline: "lf".into(),
                                unsaved_content: Some(deck_draft.clone()),
                                is_dirty: true,
                                ..Default::default()
                            }],
                            views: vec![DocumentViewHandoff {
                                window_id: 1,
                                canonical_path: "README.md".into(),
                                view_mode: "source".into(),
                                cursor_byte: deck_draft.len(),
                                scroll_anchor_byte: deck_draft.len(),
                                ..Default::default()
                            }],
                        },
                    );
                }
                let seq = last_input_seq.max(lim);
                let mut s = tx.lock();
                write_surface_frame(
                    &mut *s,
                    &WorkerToShell::HandoffExported {
                        last_input_seq: seq,
                        envelope: env,
                    },
                )?;
            }
            ShellToWorker::PromoteToActive {
                generation_id: gen_id,
                handoff,
                replay_inputs,
            } => {
                _role = WorkerRole::Active;
                current_gen.store(gen_id, Ordering::Release);
                if let Some(env) = handoff {
                    if let Some(drafts) =
                        env.get_section::<Vec<ComposerDraftSnapshot>>(SECTION_COMPOSER_DRAFTS)
                    {
                        if let Some(d) = drafts.first() {
                            composer_text = d.text.clone();
                        }
                    }
                    if let Some(v2) =
                        env.get_section::<DocumentWorkbenchHandoffV2>(SECTION_DOCUMENT_WORKBENCH_V2)
                    {
                        if let Some(s) = v2.sessions.first() {
                            if let Some(ref unsaved) = s.unsaved_content {
                                deck_draft = unsaved.clone();
                            }
                        }
                    } else if let Some(dd) =
                        env.get_section::<Vec<DeckDraftSnapshot>>(SECTION_DECK_DRAFTS)
                    {
                        if let Some(d) = dd.first() {
                            deck_draft = d.unsaved_content.clone();
                        }
                    }
                }
                log_event(&format!(
                    "PROMOTED version={worker_version} gen={gen_id} composer={composer_text} deck={deck_draft} replay={}",
                    replay_inputs.len()
                ));
                let mut op_acks = Vec::new();
                for ev in replay_inputs {
                    if let Some(op) =
                        apply_input(ev, &mut composer_text, &mut deck_draft, &mut last_input_seq)
                    {
                        op_acks.push(op);
                    }
                }
                let wids: Vec<u64> = wins.keys().copied().collect();
                for wid in wids {
                    if let Some(w) = wins.get_mut(&wid) {
                        render_window(w, false, &tx, &total_frames)?;
                    }
                }
                if shell_supports_hot_update_v2 && (last_input_seq > 0 || !op_acks.is_empty()) {
                    let mut s = tx.lock();
                    let _ = write_surface_frame(
                        &mut *s,
                        &WorkerToShell::InputApplied {
                            last_applied_seq: last_input_seq,
                            op_acks,
                        },
                    );
                }
                if chaos_hang_main {
                    // Simulate frozen GPUI main loop while background heartbeat thread keeps running!
                    log_event(&format!("HANG_MAIN version={worker_version}"));
                    loop {
                        thread::sleep(Duration::from_secs(60));
                    }
                }
            }
            ShellToWorker::ProbeMainThread { probe_id } => {
                if shell_supports_hot_update_v2 {
                    let mut s = tx.lock();
                    let _ = write_surface_frame(
                        &mut *s,
                        &WorkerToShell::MainThreadPong {
                            probe_id,
                            frame_count: total_frames.load(Ordering::Relaxed),
                            last_applied_input_seq: last_input_seq,
                        },
                    );
                }
            }
            ShellToWorker::EnterStandby => {
                _role = WorkerRole::Standby;
                log_event(&format!("STANDBY version={worker_version}"));
            }
            ShellToWorker::RestoreFromStandby {
                generation_id: gen_id,
                replay_inputs,
            } => {
                _role = WorkerRole::Active;
                current_gen.store(gen_id, Ordering::Release);
                log_event(&format!(
                    "RESTORED version={worker_version} gen={gen_id} replay={}",
                    replay_inputs.len()
                ));
                for ev in replay_inputs {
                    let _ = apply_input(ev, &mut composer_text, &mut deck_draft, &mut last_input_seq);
                }
                let wids: Vec<u64> = wins.keys().copied().collect();
                for wid in wids {
                    if let Some(w) = wins.get_mut(&wid) {
                        render_window(w, false, &tx, &total_frames)?;
                    }
                }
            }
            ShellToWorker::Shutdown => {
                log_event(&format!("SHUTDOWN version={worker_version}"));
                break;
            }
            _ => {}
        }
    }

    shutdown.store(true, Ordering::Release);
    Ok(())
}
