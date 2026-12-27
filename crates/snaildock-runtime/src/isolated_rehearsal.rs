use std::collections::HashMap;
use std::fs;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};
use snaildock_domain::{
    HandoffEnvelope, ReadyToPresentToken, RemoteWindowDescriptor, ShellToWorker,
    SurfaceBackingKind, WorkerActivityReport, WorkerToShell, HOST_SURFACE_PROTOCOL_VERSION,
    SHELL_CAP_ACTIVITY_REPORT_V1, SHELL_CAP_INPUT_WATERMARK_V2, SHELL_CAP_MENUS_V1,
    SHELL_CAP_SHADOW_FRAME_GATE_V2, SHELL_CAP_UNIFIED_UPDATE_V1, SHELL_CAP_UPDATE_SNAPSHOT_V2,
};
use snaildock_sys::{
    monotonic_ms, read_surface_frame, recv_fds_with_payload, write_surface_frame,
    SharedPixelSurface,
};

const MAX_HSP_FRAME_BYTES: usize = 32 * 1024 * 1024;

/// Prove that `isolation_root` is a dedicated ephemeral directory (never `/`, `/Applications`,
/// `/Users`, or an ancestor of the user's real `~/Applications` or `~/Library`) and that every
/// runtime path (`app_bundle`, `data_dir`, sockets, and optionally `current_exe`) is strictly
/// contained inside `isolation_root` (`P1-06`).
pub fn verify_isolated_rehearsal_containment(
    isolation_root: &Path,
    contained_paths: &[(&str, &Path)],
    require_exe_inside_bundle: Option<&Path>,
) -> Result<PathBuf> {
    let canon_root = fs::canonicalize(isolation_root).with_context(|| {
        format!(
            "canonicalize isolation_root '{}'",
            isolation_root.display()
        )
    })?;
    let comp_count = canon_root.components().count();
    anyhow::ensure!(
        comp_count >= 4,
        "refusing shallow isolation_root '{}' (must be a dedicated temporary directory)",
        canon_root.display()
    );
    for forbidden in [
        Path::new("/"),
        Path::new("/Applications"),
        Path::new("/Users"),
        Path::new("/System"),
        Path::new("/Library"),
    ] {
        anyhow::ensure!(
            canon_root != forbidden,
            "refusing forbidden isolation_root '{}'",
            canon_root.display()
        );
    }
    if let Ok(home) = std::env::var("HOME") {
        if let Ok(canon_home) = fs::canonicalize(&home) {
            if !canon_home.starts_with(&canon_root) {
                anyhow::ensure!(
                    canon_root != canon_home
                        && !canon_home.join("Applications").starts_with(&canon_root)
                        && !canon_home.join("Library").starts_with(&canon_root),
                    "isolation_root '{}' overlaps real HOME Applications/Library!",
                    canon_root.display()
                );
            }
        }
    }
    for (label, p) in contained_paths {
        anyhow::ensure!(
            p.is_absolute()
                && !p
                    .components()
                    .any(|c| matches!(c, std::path::Component::ParentDir)),
            "isolated path '{label}' ({}) must be absolute without '..'",
            p.display()
        );
        let check_target = if p.exists() {
            fs::canonicalize(p)
                .with_context(|| format!("canonicalize isolated '{label}' ({})", p.display()))?
        } else {
            let parent = p.parent().ok_or_else(|| {
                anyhow::anyhow!("isolated '{label}' ({}) has no parent directory", p.display())
            })?;
            fs::create_dir_all(parent).with_context(|| {
                format!("create parent for isolated '{label}' ({})", parent.display())
            })?;
            fs::canonicalize(parent).with_context(|| {
                format!("canonicalize parent for isolated '{label}' ({})", p.display())
            })?
        };
        anyhow::ensure!(
            check_target.starts_with(&canon_root),
            "isolated path '{label}' ({}) escapes isolation_root ({})",
            check_target.display(),
            canon_root.display()
        );
    }
    if let Some(bundle) = require_exe_inside_bundle {
        let canon_bundle = fs::canonicalize(bundle)
            .with_context(|| format!("canonicalize app_bundle {}", bundle.display()))?;
        anyhow::ensure!(
            canon_bundle.starts_with(&canon_root),
            "app_bundle ({}) escapes isolation_root ({})",
            canon_bundle.display(),
            canon_root.display()
        );
        let canon_exe =
            fs::canonicalize(std::env::current_exe().context("resolve current_exe")?)?;
        anyhow::ensure!(
            canon_exe.starts_with(&canon_bundle),
            "running executable ({}) is NOT inside isolated target app_bundle ({})",
            canon_exe.display(),
            canon_bundle.display()
        );
    }
    Ok(canon_root)
}

/// Run an isolated, headless HSPv1 UI Worker loop strictly inside `SNAILDOCK_ISOLATION_ROOT`
/// (`P1-06`). Preserves and exports real `HandoffEnvelope` state across hot worker swaps and
/// controlled Shell restarts without creating GUI windows or touching host sessions.
pub fn run_isolated_headless_worker_from_env(
    surface_sock: &Path,
    worker_version: &str,
) -> Result<()> {
    let iso_root = std::env::var("SNAILDOCK_ISOLATION_ROOT")
        .context("SNAILDOCK_ISOLATED_HEADLESS_WORKER requires SNAILDOCK_ISOLATION_ROOT")?;
    let iso_root_path = PathBuf::from(iso_root);
    let data_dir = snaildock_sys::app_data_dir();
    let cur_exe = std::env::current_exe().context("resolve worker current_exe")?;
    verify_isolated_rehearsal_containment(
        &iso_root_path,
        &[
            ("worker_exe", &cur_exe),
            ("surface_sock", surface_sock),
            ("data_dir", &data_dir),
        ],
        None,
    )?;

    let handoff_file = std::env::var("SNAILDOCK_ISOLATED_HANDOFF_STATE_FILE")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from);
    if let Some(ref hf) = handoff_file {
        verify_isolated_rehearsal_containment(
            &iso_root_path,
            &[("handoff_state_file", hf)],
            None,
        )?;
    }
    let activity_override_file = std::env::var("SNAILDOCK_ISOLATED_ACTIVITY_FILE")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from);
    if let Some(ref af) = activity_override_file {
        verify_isolated_rehearsal_containment(
            &iso_root_path,
            &[("activity_override_file", af)],
            None,
        )?;
    }
    let crash_probation_build = std::env::var("SNAILDOCK_ISOLATED_CRASH_PROBATION_BUILD")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok());

    let mut stream = UnixStream::connect(surface_sock)
        .with_context(|| format!("connect surface socket {}", surface_sock.display()))?;
    write_surface_frame(
        &mut stream,
        &WorkerToShell::Hello {
            worker_version: worker_version.to_string(),
            build_id: format!(
                "isolated-worker-{}:caps={},{},{},{},{},{}",
                std::process::id(),
                SHELL_CAP_MENUS_V1,
                SHELL_CAP_UNIFIED_UPDATE_V1,
                SHELL_CAP_INPUT_WATERMARK_V2,
                SHELL_CAP_SHADOW_FRAME_GATE_V2,
                SHELL_CAP_ACTIVITY_REPORT_V1,
                SHELL_CAP_UPDATE_SNAPSHOT_V2,
            ),
            protocol_version: HOST_SURFACE_PROTOCOL_VERSION,
            worker_pid: std::process::id(),
        },
    )?;

    #[cfg(target_os = "macos")]
    let mach_client =
        snaildock_sys::MachRendezvousClient::connect_from_inherited(std::process::id()).ok();

    let ack: ShellToWorker = read_surface_frame(&mut stream, MAX_HSP_FRAME_BYTES)?
        .ok_or_else(|| anyhow::anyhow!("surface socket closed before HelloAck"))?;
    let ShellToWorker::HelloAck {
        generation_id,
        backing_kind,
        windows,
        ..
    } = ack
    else {
        anyhow::bail!("expected HelloAck from Shell");
    };

    struct WinState {
        desc: RemoteWindowDescriptor,
        surfaces: Vec<SharedPixelSurface>,
        frame_seq: u64,
        resize_token: u64,
        surface_generation: u64,
    }
    let mut wins: HashMap<u64, WinState> = windows
        .into_iter()
        .map(|d| {
            (
                d.window_id,
                WinState {
                    desc: d,
                    surfaces: Vec::new(),
                    frame_seq: 0,
                    resize_token: 0,
                    surface_generation: 1,
                },
            )
        })
        .collect();

    for _ in 0..wins.len() {
        let msg: ShellToWorker = read_surface_frame(&mut stream, MAX_HSP_FRAME_BYTES)?
            .ok_or_else(|| anyhow::anyhow!("surface socket closed during SurfaceAllocated"))?;
        let ShellToWorker::SurfaceAllocated {
            window_id,
            resize_token,
            surface_generation,
            slots,
            ..
        } = msg
        else {
            anyhow::bail!("expected SurfaceAllocated");
        };
        let mut surfs = Vec::with_capacity(slots.len());
        match backing_kind {
            SurfaceBackingKind::ShmFd => {
                let (_payload, fds) = recv_fds_with_payload(&stream, 4096)?;
                for (sl, fd) in slots.iter().zip(fds.into_iter()) {
                    surfs.push(SharedPixelSurface::map_shm_fd(
                        fd,
                        sl.bucket_width,
                        sl.bucket_height,
                    )?);
                }
            }
            SurfaceBackingKind::IoSurfaceMachPort => {
                #[cfg(target_os = "macos")]
                {
                    let cli = mach_client
                        .as_ref()
                        .ok_or_else(|| anyhow::anyhow!("missing MachRendezvousClient"))?;
                    for _ in &slots {
                        let (_tag, surf) = cli.recv_iosurface(3000)?;
                        surfs.push(surf);
                    }
                }
                #[cfg(not(target_os = "macos"))]
                anyhow::bail!("IoSurfaceMachPort unsupported");
            }
        }
        if let Some(w) = wins.get_mut(&window_id) {
            w.surfaces = surfs;
            w.resize_token = resize_token;
            w.surface_generation = surface_generation.max(1);
        }
    }

    let tx = Arc::new(parking_lot::Mutex::new(stream.try_clone()?));
    let total_frames = Arc::new(AtomicU64::new(0));
    let current_gen = Arc::new(AtomicU64::new(generation_id));
    let shutdown = Arc::new(AtomicBool::new(false));
    let win_ids: Vec<u64> = wins.keys().copied().collect();

    let tx_hb = Arc::clone(&tx);
    let tf_hb = Arc::clone(&total_frames);
    let cg_hb = Arc::clone(&current_gen);
    let sd_hb = Arc::clone(&shutdown);
    thread::spawn(move || {
        while !sd_hb.load(Ordering::Acquire) {
            let _ = write_surface_frame(
                &mut *tx_hb.lock(),
                &WorkerToShell::Heartbeat {
                    mono_ms: monotonic_ms(),
                    frame_count: tf_hb.load(Ordering::Relaxed),
                    generation_id: cg_hb.load(Ordering::Acquire),
                },
            );
            thread::sleep(Duration::from_millis(40));
        }
    });

    let render_win = |w: &mut WinState, is_first: bool, ready_ctx: Option<(&str, u64, u64)>| {
        if w.surfaces.is_empty() {
            return;
        }
        w.frame_seq += 1;
        let idx = ((w.frame_seq as usize) % w.surfaces.len()) as u8;
        let _ = w.surfaces[idx as usize].write_bgra_pixels(&[0x33, 0x66, 0x99, 0xFF]);
        total_frames.fetch_add(1, Ordering::AcqRel);
        let mut s = tx.lock();
        let _ = write_surface_frame(
            &mut *s,
            &WorkerToShell::FrameReady {
                window_id: w.desc.window_id,
                slot_index: idx,
                frame_seq: w.frame_seq,
                resize_token: w.resize_token,
                logical_width: w.desc.logical_width,
                logical_height: w.desc.logical_height,
                is_first_frame: is_first,
            },
        );
        if let Some((tx_id, rev, topo)) = ready_ctx {
            let _ = write_surface_frame(
                &mut *s,
                &WorkerToShell::ReadyToPresent(ReadyToPresentToken {
                    tx_id: tx_id.to_string(),
                    handoff_revision: rev,
                    window_id: w.desc.window_id,
                    topology_epoch: topo,
                    resize_token: w.resize_token,
                    surface_generation: w.surface_generation,
                    frame_seq: w.frame_seq,
                    slot_index: idx,
                    handoff_consumed: true,
                }),
            );
        }
    };

    for w in wins.values_mut() {
        render_win(w, true, None);
    }

    let mut act_rev = 1u64;
    let mut last_seq = 0u64;
    while let Ok(Some(msg)) = read_surface_frame::<_, ShellToWorker>(&mut stream, MAX_HSP_FRAME_BYTES)
    {
        match msg {
            ShellToWorker::Input(ev) => {
                last_seq = last_seq.max(ev.input_seq);
                let _ = write_surface_frame(
                    &mut *tx.lock(),
                    &WorkerToShell::InputApplied {
                        last_applied_seq: last_seq,
                        window_id: Some(ev.window_id),
                        applied_seq: Some(ev.input_seq),
                        applied_window_seq: Some(ev.input_seq),
                        op_acks: vec![],
                        op_outcomes: vec![],
                    },
                );
            }
            ShellToWorker::DeliverBufferedInputs { replay_inputs, .. } => {
                for ev in replay_inputs {
                    last_seq = last_seq.max(ev.input_seq);
                    let _ = write_surface_frame(
                        &mut *tx.lock(),
                        &WorkerToShell::InputApplied {
                            last_applied_seq: last_seq,
                            window_id: Some(ev.window_id),
                            applied_seq: Some(ev.input_seq),
                            applied_window_seq: Some(ev.input_seq),
                            op_acks: vec![],
                            op_outcomes: vec![],
                        },
                    );
                }
            }
            ShellToWorker::QueryActivityState { request_id } => {
                act_rev += 1;
                let override_rep = activity_override_file
                    .as_ref()
                    .and_then(|f| fs::read(f).ok())
                    .and_then(|b| serde_json::from_slice::<WorkerActivityReport>(&b).ok());
                let report = if let Some(mut r) = override_rep {
                    r.window_ids = win_ids.clone();
                    r.report_revision = act_rev;
                    r.captured_at_mono_ms = monotonic_ms();
                    r
                } else {
                    let has_dirty = handoff_file
                        .as_ref()
                        .and_then(|f| fs::read(f).ok())
                        .is_some_and(|b| !b.is_empty());
                    WorkerActivityReport {
                        active_modal: false,
                        dirty_unsaved_draft: has_dirty,
                        in_flight_document_save: false,
                        ime_marked_text: false,
                        window_ids: win_ids.clone(),
                        report_revision: act_rev,
                        captured_at_mono_ms: monotonic_ms(),
                    }
                };
                let _ = write_surface_frame(
                    &mut *tx.lock(),
                    &WorkerToShell::ActivityState {
                        request_id: Some(request_id),
                        report,
                    },
                );
            }
            ShellToWorker::FreezeAndExportHandoff {
                tx_id,
                handoff_revision,
                last_input_seq,
                ..
            } => {
                let env = handoff_file
                    .as_ref()
                    .and_then(|f| fs::read(f).ok())
                    .and_then(|b| serde_json::from_slice::<HandoffEnvelope>(&b).ok())
                    .unwrap_or_default();
                let _ = write_surface_frame(
                    &mut *tx.lock(),
                    &WorkerToShell::HandoffExported {
                        tx_id,
                        handoff_revision,
                        last_input_seq: last_seq.max(last_input_seq),
                        applied_seq_by_window: Default::default(),
                        last_received_input_seq: last_seq.max(last_input_seq),
                        coherent: true,
                        incoherence_reason: None,
                        op_acks: vec![],
                        envelope: env,
                    },
                );
            }
            ShellToWorker::PrepareShadowHandoff {
                tx_id,
                handoff_revision,
                topology_epoch,
                handoff,
            } => {
                if let Some(ref hf) = handoff_file {
                    let _ = snaildock_sys::write_json_durable(hf, &handoff);
                    let marker = hf.with_extension("restored.json");
                    let _ = snaildock_sys::write_json_durable(
                        &marker,
                        &serde_json::json!({
                            "restored_by_worker_pid": std::process::id(),
                            "worker_version": worker_version,
                            "worker_build": snaildock_domain::compiled_build_number(),
                            "tx_id": tx_id,
                            "envelope": handoff,
                        }),
                    );
                }
                for w in wins.values_mut() {
                    render_win(w, false, Some((&tx_id, handoff_revision, topology_epoch)));
                }
            }
            ShellToWorker::PromoteToActive {
                tx_id,
                generation_id,
                ..
            } => {
                current_gen.store(generation_id, Ordering::Release);
                let _ = write_surface_frame(
                    &mut *tx.lock(),
                    &WorkerToShell::AuthorityAck {
                        tx_id,
                        generation_id,
                        ok: true,
                        detail: None,
                    },
                );
                if crash_probation_build == Some(snaildock_domain::compiled_build_number()) {
                    thread::spawn(|| {
                        thread::sleep(Duration::from_millis(50));
                        std::process::exit(101);
                    });
                }
            }
            ShellToWorker::RequestFrame { window_id, .. } => {
                if let Some(w) = wins.get_mut(&window_id) {
                    render_win(w, false, None);
                }
            }
            ShellToWorker::RestoreFromStandby {
                generation_id,
                replay_inputs,
                ..
            } => {
                current_gen.store(generation_id, Ordering::Release);
                for ev in replay_inputs {
                    last_seq = last_seq.max(ev.input_seq);
                    let _ = write_surface_frame(
                        &mut *tx.lock(),
                        &WorkerToShell::InputApplied {
                            last_applied_seq: last_seq,
                            window_id: Some(ev.window_id),
                            applied_seq: Some(ev.input_seq),
                            applied_window_seq: Some(ev.input_seq),
                            op_acks: vec![],
                            op_outcomes: vec![],
                        },
                    );
                }
                for w in wins.values_mut() {
                    render_win(w, false, None);
                }
            }
            ShellToWorker::ProbeMainThread { probe_id } => {
                let _ = write_surface_frame(
                    &mut *tx.lock(),
                    &WorkerToShell::MainThreadPong {
                        probe_id,
                        frame_count: total_frames.load(Ordering::Relaxed),
                        last_applied_input_seq: last_seq,
                        applied_seq_by_window: Default::default(),
                    },
                );
            }
            ShellToWorker::Shutdown => break,
            _ => {}
        }
    }
    shutdown.store(true, Ordering::Release);
    Ok(())
}
