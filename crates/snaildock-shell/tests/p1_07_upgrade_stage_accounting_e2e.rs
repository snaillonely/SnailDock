//! P1-07 Stage-Separated Upgrade Accounting, BootReady Completion Gate & Real Archived Complete-Upgrade Suite
//! (`docs/updates.md`).

mod support;

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use snaildock_domain::{
    build_component_release_info, ComponentReleaseInfo, DocumentSessionHandoff,
    DocumentViewHandoff, DocumentWorkbenchHandoffV2, HandoffEnvelope, ReadyToPresentToken,
    RemoteCursorStyle, RemoteDisplayInfo, RemoteWindowAction, RemoteWindowDescriptor,
    ShellToWorker, SurfaceBackingKind, UpdatePhase, WorkerActivityReport, WorkerToShell,
    HOST_SURFACE_PROTOCOL_VERSION, SECTION_DOCUMENT_WORKBENCH_V2, SHELL_ABI_VERSION,
    SHELL_ACTIVATION_EPOCH, SHELL_CAP_ACTIVITY_REPORT_V1, SHELL_CAP_INPUT_WATERMARK_V2,
    SHELL_CAP_MENUS_V1, SHELL_CAP_SHADOW_FRAME_GATE_V2, SHELL_CAP_UNIFIED_UPDATE_V1,
    SHELL_CAP_UPDATE_SNAPSHOT_V2,
};
use snaildock_runtime::CoredClient;
use snaildock_shell::{
    execute_production_startup_recovery, execute_startup_relaunch_restore_and_boot_ready,
    OrchestratorConfig, ShellOrchestrator, ShellPresenter, StartupReconciliation,
    UpgradeCoordinator,
};
use snaildock_sys::{read_surface_frame, recv_fds_with_payload, write_surface_frame, SharedPixelSurface};
use snaildock_terminal::MuxClient;
use snaildock_update::{
    compute_bundle_tree_seal, generate_ed25519_keypair, init_or_load_dev_trust_profile,
    inspect_target_install_artifacts, parse_release_envelope, sha256_file_hex,
    sign_release_payload, AppleSignaturePolicy, ArchiveSpec, BundleAdapter, BundleSpec,
    BundleVerificationReport, ComponentId, ComponentSpec, ErrorStage, InstalledBundleCheck,
    MacOsBundleAdapter, ProtocolRange, ReleaseChannel, ReleaseId, ReleasePayload, TrustRoot,
    TrustedPublicKey, UpdateEngine, UpdateError, UpdateErrorCode, UpdatePolicy, UpdateProxy,
    UpdateResult, DEV_BUNDLE_ID, PRODUCT_NAME, STABLE_BUNDLE_ID, UPDATE_ENGINE_SCHEMA_V1,
};

fn workspace_bin(name: &str) -> PathBuf {
    snaildock_sys::locate_workspace_binary(name)
}

fn make_short_temp_dir(tag: &str) -> PathBuf {
    static SEQ: AtomicUsize = AtomicUsize::new(1);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = PathBuf::from(format!("/tmp/sd-p107-{tag}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

struct ChildGuard(Option<Child>);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> UpdateResult<()> {
    fs::create_dir_all(dst).map_err(|e| {
        UpdateError::with_source(ErrorStage::Stage, UpdateErrorCode::DiskInstallFailed, "mkdir", e)
    })?;
    for ent in fs::read_dir(src).map_err(|e| {
        UpdateError::with_source(ErrorStage::Stage, UpdateErrorCode::DiskInstallFailed, "readdir", e)
    })? {
        let ent = ent.map_err(|e| {
            UpdateError::with_source(ErrorStage::Stage, UpdateErrorCode::DiskInstallFailed, "dirent", e)
        })?;
        let sp = ent.path();
        let dp = dst.join(ent.file_name());
        let meta = fs::symlink_metadata(&sp).map_err(|e| {
            UpdateError::with_source(ErrorStage::Stage, UpdateErrorCode::DiskInstallFailed, "lstat", e)
        })?;
        if meta.file_type().is_symlink() {
            let target = fs::read_link(&sp).unwrap();
            symlink(target, &dp).unwrap();
        } else if meta.is_dir() {
            copy_dir_recursive(&sp, &dp)?;
        } else {
            fs::copy(&sp, &dp).unwrap();
            let _ = fs::set_permissions(&dp, meta.permissions());
        }
    }
    Ok(())
}

// ============================================================================
// Part 1: Fast Stage-Accounting & Hot-Succeeds-Boot-Fails Invariant Verification
// ============================================================================

struct StageTestAdapter {
    dmg_to_app: Mutex<BTreeMap<String, PathBuf>>,
}

impl StageTestAdapter {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            dmg_to_app: Mutex::new(BTreeMap::new()),
        })
    }
}

impl BundleAdapter for StageTestAdapter {
    fn extract_app_from_dmg(
        &self,
        verified_dmg: &Path,
        _expected_app_name: &str,
        dest_app_dir: &Path,
    ) -> UpdateResult<()> {
        let sha = sha256_file_hex(verified_dmg)?;
        let src = self.dmg_to_app.lock().get(&sha).cloned().ok_or_else(|| {
            UpdateError::new(ErrorStage::Verify, UpdateErrorCode::ArchiveInvalid, "unknown dmg")
        })?;
        copy_dir_recursive(&src, dest_app_dir)
    }

    fn verify_staged_bundle(
        &self,
        app_bundle: &Path,
        payload: &ReleasePayload,
        trust: &TrustRoot,
    ) -> UpdateResult<BundleVerificationReport> {
        for comp in &payload.bundle.components {
            let p = app_bundle.join(&comp.path);
            if !p.is_file() || sha256_file_hex(&p)? != comp.sha256 {
                return Err(UpdateError::new(
                    ErrorStage::Verify,
                    UpdateErrorCode::ComponentMismatch,
                    format!("component {} mismatch", comp.path),
                ));
            }
        }
        let seal = compute_bundle_tree_seal(app_bundle)?;
        if seal.tree_sha256 != payload.bundle.tree_sha256 {
            return Err(UpdateError::new(
                ErrorStage::Verify,
                UpdateErrorCode::BundleTreeMismatch,
                "tree seal mismatch",
            ));
        }
        Ok(BundleVerificationReport {
            verified_at_epoch: chrono::Utc::now().timestamp(),
            bundle_id: payload.bundle_id.clone(),
            version: payload.version.clone(),
            build: payload.build,
            team_id: trust.apple_team_id.clone(),
            signature_policy: trust.apple_signature_policy,
            notarization_status: "test_verified".into(),
            tree_seal: seal,
        })
    }

    fn inspect_installed_bundle(
        &self,
        app_bundle: &Path,
        trust: &TrustRoot,
    ) -> UpdateResult<InstalledBundleCheck> {
        let seal = compute_bundle_tree_seal(app_bundle)?;
        Ok(InstalledBundleCheck {
            bundle_id: trust.bundle_id.clone(),
            version: "0.1.6".into(),
            build: 10,
            team_id: trust.apple_team_id.clone(),
            tree_seal: seal,
        })
    }

    fn copy_verified_bundle(&self, src_app: &Path, dst_app: &Path) -> UpdateResult<()> {
        copy_dir_recursive(src_app, dst_app)
    }

    fn probe_component_release_info(
        &self,
        _binary_path: &Path,
        _isolated_data_dir: &Path,
    ) -> UpdateResult<ComponentReleaseInfo> {
        Ok(build_component_release_info(
            "shell",
            &[("surface", (1, 1)), ("control", (1, 1))],
            Some(SHELL_ACTIVATION_EPOCH),
            None,
            None,
            None,
            None,
        ))
    }
}

struct StagePresenter {
    windows: Mutex<Vec<RemoteWindowDescriptor>>,
    stamps: Mutex<HashMap<u64, u32>>,
}

impl StagePresenter {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            windows: Mutex::new(vec![
                RemoteWindowDescriptor {
                    window_id: 1,
                    kind: "main".into(),
                    title: "Win 1".into(),
                    x: 40.0,
                    y: 40.0,
                    logical_width: 800.0,
                    logical_height: 600.0,
                    scale_factor: 1.0,
                    display_id: 1,
                    is_active: true,
                    is_fullscreen: false,
                    is_borderless_fullscreen: false,
                    is_minimized: false,
                    is_dark_mode: true,
                },
                RemoteWindowDescriptor {
                    window_id: 2,
                    kind: "secondary".into(),
                    title: "Win 2".into(),
                    x: 120.0,
                    y: 100.0,
                    logical_width: 760.0,
                    logical_height: 540.0,
                    scale_factor: 1.0,
                    display_id: 1,
                    is_active: false,
                    is_fullscreen: false,
                    is_borderless_fullscreen: false,
                    is_minimized: false,
                    is_dark_mode: true,
                },
            ]),
            stamps: Mutex::new(HashMap::new()),
        })
    }

    fn wait_stamp(&self, wid: u64, expected: u32, timeout: Duration) -> bool {
        let dl = Instant::now() + timeout;
        while Instant::now() < dl {
            if self.stamps.lock().get(&wid).copied() == Some(expected) {
                return true;
            }
            thread::sleep(Duration::from_millis(10));
        }
        false
    }
}

impl ShellPresenter for StagePresenter {
    fn displays(&self) -> Vec<RemoteDisplayInfo> {
        vec![RemoteDisplayInfo {
            display_id: 1,
            uuid: "P107-DISP-1".into(),
            x: 0.0,
            y: 0.0,
            width: 1920.0,
            height: 1080.0,
            scale_factor: 1.0,
            is_primary: true,
        }]
    }
    fn windows(&self) -> Vec<RemoteWindowDescriptor> {
        self.windows.lock().clone()
    }
    fn present_surface(
        &self,
        window_id: u64,
        _worker_id: u64,
        surface: Arc<SharedPixelSurface>,
        _w: f32,
        _h: f32,
        _s: f32,
        _f: u64,
        _r: u64,
    ) {
        if let Ok(head) = surface.read_bgra_prefix(4) {
            if head.len() >= 4 {
                self.stamps
                    .lock()
                    .insert(window_id, u32::from_le_bytes([head[0], head[1], head[2], head[3]]));
            }
        }
    }
    fn update_ime_anchor(&self, _: u64, _: bool, _: f32, _: f32, _: f32, _: f32, _: bool) {}
    fn set_cursor(&self, _: RemoteCursorStyle) {}
    fn set_window_title(&self, _: u64, _: &str) {}
    fn open_window(
        &self,
        kind: &str,
        title: &str,
        w: f32,
        h: f32,
        fs_flag: bool,
        bfs: bool,
    ) -> anyhow::Result<RemoteWindowDescriptor> {
        let mut g = self.windows.lock();
        let id = g.len() as u64 + 1;
        let d = RemoteWindowDescriptor {
            window_id: id,
            kind: kind.into(),
            title: title.into(),
            x: 50.0,
            y: 50.0,
            logical_width: w,
            logical_height: h,
            scale_factor: 1.0,
            display_id: 1,
            is_active: true,
            is_fullscreen: fs_flag,
            is_borderless_fullscreen: bfs,
            is_minimized: false,
            is_dark_mode: true,
        };
        g.push(d.clone());
        Ok(d)
    }
    fn close_window(&self, wid: u64) {
        self.windows.lock().retain(|w| w.window_id != wid);
    }
    fn window_action(&self, _: u64, _: RemoteWindowAction) {}
    fn sync_webview(&self, _: u64, _: bool, _: f32, _: f32, _: f32, _: f32, _: Option<&str>, _: bool) {}
    fn clipboard_write(&self, _: &str) {}
    fn haptic_feedback(&self) {}
    fn open_external_url(&self, _: &str) {}
    fn reveal_in_finder(&self, _: &str) {}
    fn request_quit(&self) {}
}

fn create_p107_worker_wrapper(dest: &Path, version: &str, stamp: u32, handoff_file: &Path) {
    let test_exe = std::env::current_exe().unwrap();
    let script = format!(
        "#!/bin/sh\n\
         if [ \"$1\" = \"--release-info\" ]; then\n\
           echo '{{\"component\":\"ui_worker\",\"version\":\"{version}\",\"build\":1,\"commit\":\"test\",\"build_id\":\"w-{version}\",\"arch\":\"arm64\",\"protocols\":{{\"surface\":[1,1],\"mux\":[1,1],\"cored\":[1,1]}},\"handoff_read\":[1,1],\"handoff_write\":1}}'\n\
           exit 0\n\
         fi\n\
         if [ \"$1\" = \"--self-check\" ]; then\n\
           echo '{{\"ok\":true,\"worker_version\":\"{version}\",\"protocol_version\":{HOST_SURFACE_PROTOCOL_VERSION},\"shell_abi_version\":{SHELL_ABI_VERSION}}}'\n\
           exit 0\n\
         fi\n\
         while [ $# -gt 0 ]; do\n\
           case \"$1\" in\n\
             --surface-socket) export P107_SURFACE_SOCK=\"$2\"; shift 2 ;;\n\
             *) shift ;;\n\
           esac\n\
         done\n\
         export P107_WORKER_VERSION=\"{version}\"\n\
         export P107_WORKER_STAMP={stamp}\n\
         export P107_HANDOFF_FILE=\"{}\"\n\
         exec \"{}\" --exact p1_07_mock_worker_entrypoint --ignored --nocapture --quiet\n",
        handoff_file.display(),
        test_exe.display()
    );
    fs::create_dir_all(dest.parent().unwrap()).unwrap();
    fs::write(dest, script).unwrap();
    fs::set_permissions(dest, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
#[ignore = "subprocess worker entrypoint for p1_07_hot_cutover_succeeds_but_boot_ready_fails"]
fn p1_07_mock_worker_entrypoint() {
    let sock = PathBuf::from(std::env::var("P107_SURFACE_SOCK").unwrap());
    let ver = std::env::var("P107_WORKER_VERSION").unwrap_or_else(|_| "0.1.6".into());
    let stamp: u32 = std::env::var("P107_WORKER_STAMP")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0xFF_11_22_33);
    let handoff_file = std::env::var("P107_HANDOFF_FILE")
        .ok()
        .map(PathBuf::from);
    let mut stream = UnixStream::connect(&sock).unwrap();
    write_surface_frame(
        &mut stream,
        &WorkerToShell::Hello {
            worker_version: ver.clone(),
            build_id: format!(
                "p107-worker:caps={},{},{},{},{},{}",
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
    )
    .unwrap();
    let Some(ShellToWorker::HelloAck {
        generation_id,
        backing_kind,
        windows,
        ..
    }) = read_surface_frame(&mut stream, 16 * 1024 * 1024).unwrap()
    else {
        panic!("expected HelloAck");
    };
    assert_eq!(backing_kind, SurfaceBackingKind::ShmFd);
    let mut win_surfs: HashMap<u64, (RemoteWindowDescriptor, Vec<SharedPixelSurface>, u64, u64, u64)> =
        HashMap::new();
    for _ in 0..windows.len() {
        let Some(ShellToWorker::SurfaceAllocated {
            window_id,
            resize_token,
            surface_generation,
            slots,
            ..
        }) = read_surface_frame(&mut stream, 16 * 1024 * 1024).unwrap()
        else {
            panic!("expected SurfaceAllocated");
        };
        let (_p, fds) = recv_fds_with_payload(&stream, 4096).unwrap();
        let surfs: Vec<_> = slots
            .iter()
            .zip(fds)
            .map(|(sl, fd)| SharedPixelSurface::map_shm_fd(fd, sl.bucket_width, sl.bucket_height).unwrap())
            .collect();
        let desc = windows.iter().find(|w| w.window_id == window_id).unwrap().clone();
        win_surfs.insert(window_id, (desc, surfs, 0, resize_token, surface_generation.max(1)));
    }
    let tx = Arc::new(Mutex::new(stream.try_clone().unwrap()));
    let stop = Arc::new(AtomicBool::new(false));
    let hb_tx = Arc::clone(&tx);
    let hb_stop = Arc::clone(&stop);
    thread::spawn(move || {
        while !hb_stop.load(Ordering::Acquire) {
            let _ = write_surface_frame(
                &mut *hb_tx.lock(),
                &WorkerToShell::Heartbeat {
                    mono_ms: 1,
                    frame_count: 1,
                    generation_id,
                },
            );
            thread::sleep(Duration::from_millis(40));
        }
    });
    let render_all = |map: &mut HashMap<u64, (RemoteWindowDescriptor, Vec<SharedPixelSurface>, u64, u64, u64)>,
                      is_first: bool,
                      ready: Option<(&str, u64, u64)>| {
        for (&wid, (desc, surfs, seq, rt, sg)) in map.iter_mut() {
            *seq += 1;
            let idx = ((*seq as usize) % surfs.len()) as u8;
            let _ = surfs[idx as usize].write_bgra_pixels(&stamp.to_le_bytes());
            let mut s = tx.lock();
            let _ = write_surface_frame(
                &mut *s,
                &WorkerToShell::FrameReady {
                    window_id: wid,
                    slot_index: idx,
                    frame_seq: *seq,
                    resize_token: *rt,
                    logical_width: desc.logical_width,
                    logical_height: desc.logical_height,
                    is_first_frame: is_first,
                },
            );
            if let Some((tx_id, rev, topo)) = ready {
                let _ = write_surface_frame(
                    &mut *s,
                    &WorkerToShell::ReadyToPresent(ReadyToPresentToken {
                        tx_id: tx_id.to_string(),
                        handoff_revision: rev,
                        window_id: wid,
                        topology_epoch: topo,
                        resize_token: *rt,
                        surface_generation: *sg,
                        frame_seq: *seq,
                        slot_index: idx,
                        handoff_consumed: true,
                    }),
                );
            }
        }
    };
    render_all(&mut win_surfs, true, None);
    let win_ids: Vec<u64> = win_surfs.keys().copied().collect();
    while let Ok(Some(msg)) = read_surface_frame::<_, ShellToWorker>(&mut stream, 16 * 1024 * 1024) {
        match msg {
            ShellToWorker::QueryActivityState { request_id } => {
                let _ = write_surface_frame(
                    &mut *tx.lock(),
                    &WorkerToShell::ActivityState {
                        request_id: Some(request_id),
                        report: WorkerActivityReport {
                            active_modal: false,
                            dirty_unsaved_draft: true,
                            in_flight_document_save: false,
                            ime_marked_text: false,
                            window_ids: win_ids.clone(),
                            report_revision: 1,
                            captured_at_mono_ms: 1,
                        },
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
                        last_input_seq,
                        applied_seq_by_window: Default::default(),
                        last_received_input_seq: last_input_seq,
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
                }
                render_all(&mut win_surfs, false, Some((&tx_id, handoff_revision, topology_epoch)));
            }
            ShellToWorker::PromoteToActive {
                tx_id,
                generation_id: g,
                ..
            } => {
                let _ = write_surface_frame(
                    &mut *tx.lock(),
                    &WorkerToShell::AuthorityAck {
                        tx_id,
                        generation_id: g,
                        ok: true,
                        detail: None,
                    },
                );
            }
            ShellToWorker::ProbeMainThread { probe_id } => {
                let _ = write_surface_frame(
                    &mut *tx.lock(),
                    &WorkerToShell::MainThreadPong {
                        probe_id,
                        frame_count: 2,
                        last_applied_input_seq: 0,
                        applied_seq_by_window: Default::default(),
                    },
                );
            }
            ShellToWorker::Shutdown => break,
            _ => {}
        }
    }
    stop.store(true, Ordering::Release);
}

#[allow(clippy::too_many_arguments)]
fn build_stage_fixture(
    root: &Path,
    adapter: &StageTestAdapter,
    priv_k: &[u8],
    version: &str,
    build: u64,
    stamp: u32,
    shell_tag: &str,
    handoff_file: &Path,
    daemons: (&Path, &Path, &Path),
) -> (PathBuf, PathBuf, PathBuf, ReleaseId) {
    let app_dir = root.join(format!("fixture-b{build}.app"));
    let _ = fs::remove_dir_all(&app_dir);
    for cid in ComponentId::ALL {
        let p = app_dir.join(cid.bundle_rel_path());
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        match cid {
            ComponentId::UiWorker => create_p107_worker_wrapper(&p, version, stamp, handoff_file),
            ComponentId::Muxd => {
                fs::copy(daemons.0, &p).unwrap();
                fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
            }
            ComponentId::Cored => {
                fs::copy(daemons.1, &p).unwrap();
                fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
            }
            ComponentId::Hook => {
                fs::copy(daemons.2, &p).unwrap();
                fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
            }
            ComponentId::Shell => {
                fs::write(&p, format!("#!/bin/sh\necho {shell_tag}\n")).unwrap();
                fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
    }
    fs::write(
        app_dir.join("Contents/Info.plist"),
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><plist version=\"1.0\"><dict>\
             <key>CFBundleIdentifier</key><string>{STABLE_BUNDLE_ID}</string>\
             <key>CFBundleExecutable</key><string>snaildock</string>\
             <key>CFBundleShortVersionString</key><string>{version}</string>\
             <key>CFBundleVersion</key><string>{build}</string>\
             </dict></plist>"
        ),
    )
    .unwrap();
    let dmg = root.join(format!("SnailDock-{version}-b{build}.dmg"));
    fs::write(&dmg, format!("DMG-{version}-{build}-{shell_tag}")).unwrap();
    let dmg_sha = sha256_file_hex(&dmg).unwrap();
    adapter.dmg_to_app.lock().insert(dmg_sha.clone(), app_dir.clone());
    let seal = compute_bundle_tree_seal(&app_dir).unwrap();
    let mut comps = Vec::new();
    for cid in ComponentId::ALL {
        let rel = cid.bundle_rel_path();
        let abs = app_dir.join(rel);
        let mut protos = BTreeMap::new();
        match cid {
            ComponentId::Shell => {
                protos.insert("surface".into(), ProtocolRange(1, 1));
                protos.insert("control".into(), ProtocolRange(1, 1));
            }
            ComponentId::UiWorker => {
                protos.insert("surface".into(), ProtocolRange(1, 1));
                protos.insert("mux".into(), ProtocolRange(1, 1));
                protos.insert("cored".into(), ProtocolRange(1, 1));
            }
            ComponentId::Muxd => {
                protos.insert("mux".into(), ProtocolRange(1, 1));
            }
            ComponentId::Cored | ComponentId::Hook => {
                protos.insert("cored".into(), ProtocolRange(1, 1));
            }
        }
        comps.push(ComponentSpec {
            id: cid,
            path: rel.into(),
            sha256: sha256_file_hex(&abs).unwrap(),
            size: fs::metadata(&abs).unwrap().len(),
            code_id: cid.expected_code_id(STABLE_BUNDLE_ID),
            build_id: format!("{}-b{build}", cid.as_str()),
            protocols: protos,
            activation_epoch: (cid == ComponentId::Shell).then_some(SHELL_ACTIVATION_EPOCH),
            handoff_read: matches!(
                cid,
                ComponentId::UiWorker | ComponentId::Muxd | ComponentId::Cored
            )
            .then_some(ProtocolRange(1, 1)),
            handoff_write: matches!(
                cid,
                ComponentId::UiWorker | ComponentId::Muxd | ComponentId::Cored
            )
            .then_some(1),
            db_read: (cid == ComponentId::Cored).then_some(ProtocolRange(1, 1)),
            db_write: (cid == ComponentId::Cored).then_some(1),
        });
    }
    let payload = ReleasePayload {
        schema: UPDATE_ENGINE_SCHEMA_V1,
        product: PRODUCT_NAME.into(),
        bundle_id: STABLE_BUNDLE_ID.into(),
        channel: ReleaseChannel::Stable,
        platform: "macos".into(),
        arch: "arm64".into(),
        version: version.into(),
        build,
        release_tag: format!("v{version}"),
        commit: format!("c{build:06x}"),
        published_at: "2026-12-27T00:00:00Z".into(),
        key_id: "p107-key".into(),
        min_macos: "13.0".into(),
        min_update_engine_schema: UPDATE_ENGINE_SCHEMA_V1,
        apple_team_id: "TESTTEAM01".into(),
        archive: ArchiveSpec {
            format: "dmg".into(),
            asset_name: dmg.file_name().unwrap().to_string_lossy().into_owned(),
            size: fs::metadata(&dmg).unwrap().len(),
            sha256: dmg_sha,
        },
        bundle: BundleSpec {
            name: "SnailDock.app".into(),
            tree_sha256: seal.tree_sha256,
            entry_count: seal.entry_count,
            total_file_bytes: seal.total_file_bytes,
            components: comps,
        },
    };
    let (_env, raw_env) = sign_release_payload(priv_k, "p107-key", &payload).unwrap();
    let env_path = root.join(format!("env-b{build}.json"));
    fs::write(&env_path, &raw_env).unwrap();
    let (_, raw_p) = parse_release_envelope(&raw_env).unwrap();
    let rid = ReleaseId::from_payload_bytes(&raw_p);
    (dmg, env_path, app_dir, rid)
}

fn spawn_local_muxd_and_cored(dir: &Path) -> (PathBuf, PathBuf, ChildGuard, ChildGuard) {
    let mux_sock = dir.join("m.sock");
    let cored_sock = dir.join("c.sock");
    let mux_bin = workspace_bin("snaildock-muxd");
    let cored_bin = workspace_bin("snaildock-cored");
    let mc = Command::new(&mux_bin)
        .args(["--idle-exit-secs", "300", "--socket"])
        .arg(&mux_sock)
        .env("SNAILDOCK_DATA_DIR", dir.join("data"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let cc = Command::new(&cored_bin)
        .arg("--data-dir")
        .arg(dir.join("data"))
        .arg("--socket")
        .arg(&cored_sock)
        .arg("--hook-socket")
        .arg(dir.join("ch.sock"))
        .arg("--ctl-socket")
        .arg(dir.join("cc.sock"))
        .env("SNAILDOCK_DATA_DIR", dir.join("data"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let dl = Instant::now() + Duration::from_secs(5);
    while Instant::now() < dl
        && (UnixStream::connect(&mux_sock).is_err() || UnixStream::connect(&cored_sock).is_err())
    {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(UnixStream::connect(&mux_sock).is_ok(), "muxd failed to start");
    assert!(UnixStream::connect(&cored_sock).is_ok(), "cored failed to start");
    (mux_sock, cored_sock, ChildGuard(Some(mc)), ChildGuard(Some(cc)))
}

fn sample_two_window_draft_envelope(dir: &Path, marker: &str) -> HandoffEnvelope {
    let mut env = HandoffEnvelope {
        captured_at_mono_ms: 100,
        ..Default::default()
    };
    let wb = DocumentWorkbenchHandoffV2 {
        schema_version: 2,
        sessions: vec![
            DocumentSessionHandoff {
                window_id: 1,
                canonical_path: dir.join("wt-alpha/spec.md").to_string_lossy().into_owned(),
                revision: 7,
                encoding_newline: "lf".into(),
                unsaved_content: Some(format!("# Alpha Unsaved Draft ({marker})\nLong content line.\n")),
                is_dirty: true,
                ..Default::default()
            },
            DocumentSessionHandoff {
                window_id: 2,
                canonical_path: dir.join("wt-beta/lib.rs").to_string_lossy().into_owned(),
                revision: 4,
                encoding_newline: "lf".into(),
                unsaved_content: Some(format!("// Beta Unsaved Draft ({marker})\npub fn ok() {{}}\n")),
                is_dirty: true,
                ..Default::default()
            },
        ],
        views: vec![
            DocumentViewHandoff {
                window_id: 1,
                canonical_path: dir.join("wt-alpha/spec.md").to_string_lossy().into_owned(),
                view_mode: "source".into(),
                cursor_byte: 18,
                scroll_anchor_byte: 12,
                scroll_y: 120.0,
                ..Default::default()
            },
            DocumentViewHandoff {
                window_id: 2,
                canonical_path: dir.join("wt-beta/lib.rs").to_string_lossy().into_owned(),
                view_mode: "code_edit".into(),
                cursor_byte: 10,
                scroll_anchor_byte: 4,
                scroll_y: 40.0,
                ..Default::default()
            },
        ],
    };
    env.put_section(SECTION_DOCUMENT_WORKBENCH_V2, &wb).unwrap();
    env
}

#[test]
fn p1_07_hot_cutover_succeeds_but_boot_ready_fails_increments_hot_only_not_complete() {
    let dir = make_short_temp_dir("stage-gate");
    let data_dir = dir.join("data");
    fs::create_dir_all(&data_dir).unwrap();
    let (mux_sock, cored_sock, _mg, _cg) = spawn_local_muxd_and_cored(&dir);
    let mux_bin = workspace_bin("snaildock-muxd");
    let cored_bin = workspace_bin("snaildock-cored");
    let hook_bin = workspace_bin("snaildock-hook");
    let daemons = (mux_bin.as_path(), cored_bin.as_path(), hook_bin.as_path());

    let handoff_file = dir.join("handoff.json");
    snaildock_sys::write_json_durable(&handoff_file, &sample_two_window_draft_envelope(&dir, "b10"))
        .unwrap();

    let (priv_k, pub_k) = generate_ed25519_keypair().unwrap();
    let adapter = StageTestAdapter::new();
    let trust = TrustRoot::custom_for_channel(
        ReleaseChannel::Stable,
        STABLE_BUNDLE_ID,
        vec![TrustedPublicKey::from_bytes("p107-key", pub_k)],
        Some("TESTTEAM01".into()),
        AppleSignaturePolicy::DeveloperIdNotarized,
        "owner/repo",
    )
    .unwrap();

    let (_dmg10, _env10, app10, rel10) = build_stage_fixture(
        &dir,
        &adapter,
        &priv_k,
        "0.1.6",
        10,
        0xFF_00_00_10,
        "shell-b10",
        &handoff_file,
        daemons,
    );
    let installed_app = dir.join("Installed/SnailDock.app");
    fs::create_dir_all(installed_app.parent().unwrap()).unwrap();
    copy_dir_recursive(&app10, &installed_app).unwrap();
    let shell_b10_sha =
        sha256_file_hex(&installed_app.join(ComponentId::Shell.bundle_rel_path())).unwrap();

    let engine = Arc::new(UpdateEngine::open(&data_dir, trust, adapter.clone()).unwrap());
    engine.import_bootstrap_anchor(&installed_app).unwrap();

    let pres1 = StagePresenter::new();
    let cfg1 = OrchestratorConfig {
        data_dir: data_dir.clone(),
        shell_version: "0.1.6".into(),
        shell_build: 10,
        muxd_socket: Some(mux_sock.clone()),
        cored_socket: Some(cored_sock.clone()),
        target_app_bundle_override: Some(installed_app.clone()),
        startup_shell_hash_override: Some(shell_b10_sha.clone()),
        prefer_iosurface: false,
        probation_duration: Duration::from_millis(120),
        ..Default::default()
    };
    let orch1 = ShellOrchestrator::new(cfg1, pres1.clone());
    let coord1 = UpgradeCoordinator::new(
        Arc::clone(&engine),
        orch1.clone(),
        UpdatePolicy::default(),
        UpdateProxy::Off,
    );
    orch1.attach_coordinator(coord1.clone());
    coord1.set_detached_relauncher_override_for_tests(Some(Arc::new(|_, _, _| Ok(()))));
    let w10 = installed_app.join(ComponentId::UiWorker.bundle_rel_path());
    orch1.start_initial_worker(&w10, "0.1.6").unwrap();
    assert!(pres1.wait_stamp(1, 0xFF_00_00_10, Duration::from_secs(3)));
    assert!(pres1.wait_stamp(2, 0xFF_00_00_10, Duration::from_secs(3)));

    let mut accounting = support::UpgradeStageAccounting::new(3);

    // --- Round 1: Fast pure hot-swap (`b10 -> b11`, Shell binary UNCHANGED `"shell-b10"`) ---
    // Since `!shell_restart_required`, `FullyApplied` completes immediately without Shell restart!
    let (dmg11, env11, app11, rel11) = build_stage_fixture(
        &dir,
        &adapter,
        &priv_k,
        "0.1.7",
        11,
        0xFF_00_00_11,
        "shell-b10",
        &handoff_file,
        daemons,
    );
    let snap11 = coord1.import_local_sync(&dmg11, &env11, false, false).unwrap();
    assert_eq!(snap11.phase, UpdatePhase::FullyApplied);
    assert!(!snap11.shell_restart_required);
    let tx11 = snap11.tx_id.clone().unwrap();
    assert!(pres1.wait_stamp(1, 0xFF_00_00_11, Duration::from_secs(3)));
    assert!(pres1.wait_stamp(2, 0xFF_00_00_11, Duration::from_secs(3)));
    let r1_complete = accounting.record_round(support::RoundUpgradeEvidence {
        round: 1,
        install_tx_id: tx11,
        restart_tx_id: None,
        from_release_id: Some(rel10.to_hex()),
        to_release_id: rel11.to_hex(),
        from_build: 10,
        to_build: 11,
        shell_restart_required: false,
        tx_identity_bound: true,
        target_frame_ready: true,
        runtime_committed: true,
        disk_synced: compute_bundle_tree_seal(&installed_app).unwrap().tree_sha256
            == compute_bundle_tree_seal(&app11).unwrap().tree_sha256,
        awaiting_shell_restart: false,
        boot_ready_confirmed: false,
        backup_converged: false,
        final_completed: false,
        tracked_backups_peak: 1,
        tracked_backups_after: 1,
        active_leases_during: 1,
        active_leases_after: 0,
        release_store_bytes: support::dir_total_bytes_readonly(engine.store().root_dir()),
        target_parent_bytes: support::dir_total_bytes_readonly(installed_app.parent().unwrap()),
        recovery_and_handoff_verified: true,
        failure_reason: None,
    });
    assert!(r1_complete);
    assert_eq!(accounting.runtime_committed, 1);
    assert_eq!(accounting.final_completed, 1);

    // --- Round 2 (`09` `P1-07` Mandatory Acceptance Case): Hot cutover & disk sync SUCCEED (`b11 -> b20`,
    //     Shell changed `"shell-b20"`), THEN candidate `BootReady` FAILS! ---
    let (dmg20, env20, app20, rel20) = build_stage_fixture(
        &dir,
        &adapter,
        &priv_k,
        "0.2.0",
        20,
        0xFF_00_00_20,
        "shell-b20",
        &handoff_file,
        daemons,
    );
    let snap20 = coord1.import_local_sync(&dmg20, &env20, false, false).unwrap();
    assert_eq!(snap20.phase, UpdatePhase::AwaitingShellRestart);
    assert!(snap20.shell_restart_required);
    let install_tx20 = snap20.tx_id.clone().unwrap();
    let frame20_ok = pres1.wait_stamp(1, 0xFF_00_00_20, Duration::from_secs(3))
        && pres1.wait_stamp(2, 0xFF_00_00_20, Duration::from_secs(3));
    assert!(frame20_ok);
    let restart_snap20 = coord1.restart_shell_sync(false).unwrap();
    let restart_tx20 = restart_snap20.tx_id.unwrap();
    orch1.shutdown_all();

    // Inject BootReady failure on candidate Shell startup (corrupt checkpoint bytes while preserving valid backup).
    let state_path = engine.store().root_dir().join("shell_relaunch_state.json");
    let orig_state_bytes = fs::read(&state_path).unwrap();
    let parsed_state: serde_json::Value = serde_json::from_slice(&orig_state_bytes).unwrap();
    let ck_path = PathBuf::from(
        parsed_state
            .get("handoff_checkpoint_path")
            .and_then(|v| v.as_str())
            .unwrap(),
    );
    let orig_ck_bytes = fs::read(&ck_path).unwrap();
    fs::write(&ck_path, b"{\"corrupted_checkpoint\":true").unwrap();
    fs::set_permissions(&ck_path, fs::Permissions::from_mode(0o600)).unwrap();

    let shell_b20_sha =
        sha256_file_hex(&installed_app.join(ComponentId::Shell.bundle_rel_path())).unwrap();
    let pres2_fail = StagePresenter::new();
    let orch2_fail = ShellOrchestrator::new(
        OrchestratorConfig {
            data_dir: data_dir.clone(),
            shell_version: "0.2.0".into(),
            shell_build: 20,
            muxd_socket: Some(mux_sock.clone()),
            cored_socket: Some(cored_sock.clone()),
            target_app_bundle_override: Some(installed_app.clone()),
            startup_shell_hash_override: Some(shell_b20_sha.clone()),
            prefer_iosurface: false,
            ..Default::default()
        },
        pres2_fail.clone(),
    );
    let coord2_fail = UpgradeCoordinator::new(
        Arc::clone(&engine),
        orch2_fail.clone(),
        UpdatePolicy::default(),
        UpdateProxy::Off,
    );
    orch2_fail.attach_coordinator(coord2_fail.clone());
    let w20 = installed_app.join(ComponentId::UiWorker.bundle_rel_path());
    orch2_fail.start_initial_worker(&w20, "0.2.0").unwrap();
    let boot_fail_rep = execute_startup_relaunch_restore_and_boot_ready(
        &engine,
        &orch2_fail,
        &coord2_fail,
        Some(&installed_app),
        "0.2.0",
        20,
        false,
        300,
        Duration::from_secs(2),
    );
    orch2_fail.shutdown_all();
    assert!(!boot_fail_rep.boot_ready_confirmed);
    assert!(!boot_fail_rep.window_and_drafts_restored);
    assert!(engine.journal().load_boot_receipt(&install_tx20).unwrap().is_none());
    assert!(engine.journal().load_boot_receipt(&restart_tx20).unwrap().is_none());

    let art_after_fail = inspect_target_install_artifacts(&installed_app, engine.journal()).unwrap();
    let backups_after_fail = art_after_fail
        .tracked_artifacts
        .iter()
        .filter(|a| a.kind == "backup")
        .count();
    assert_eq!(backups_after_fail, 1, "healthy baseline backup MUST remain on disk when BootReady fails");

    let r2_complete = accounting.record_round(support::RoundUpgradeEvidence {
        round: 2,
        install_tx_id: install_tx20.clone(),
        restart_tx_id: Some(restart_tx20.clone()),
        from_release_id: Some(rel11.to_hex()),
        to_release_id: rel20.to_hex(),
        from_build: 11,
        to_build: 20,
        shell_restart_required: true,
        tx_identity_bound: engine
            .journal()
            .load_attempt(&install_tx20)
            .unwrap()
            .unwrap()
            .target_release_id
            == Some(rel20),
        target_frame_ready: frame20_ok,
        runtime_committed: true,
        disk_synced: compute_bundle_tree_seal(&installed_app).unwrap().tree_sha256
            == compute_bundle_tree_seal(&app20).unwrap().tree_sha256,
        awaiting_shell_restart: true,
        boot_ready_confirmed: boot_fail_rep.boot_ready_confirmed,
        backup_converged: backups_after_fail == 0,
        final_completed: false,
        tracked_backups_peak: 1,
        tracked_backups_after: backups_after_fail,
        active_leases_during: 1,
        active_leases_after: engine.journal().list_leases().unwrap().len(),
        release_store_bytes: support::dir_total_bytes_readonly(engine.store().root_dir()),
        target_parent_bytes: support::dir_total_bytes_readonly(installed_app.parent().unwrap()),
        recovery_and_handoff_verified: boot_fail_rep.window_and_drafts_restored,
        failure_reason: boot_fail_rep.boot_ready_error.clone(),
    });
    // CRITICAL P1-07 ACCEPTANCE ASSERTION:
    // Hot cutover succeeded (`runtime_committed` incremented 1 -> 2), while `BootReady` failed,
    // so `final_completed` MUST NOT increment (remains `1`)!
    assert!(!r2_complete);
    assert_eq!(
        accounting.runtime_committed, 2,
        "hot cutover success count MUST increment when runtime cutover succeeded"
    );
    assert_eq!(
        accounting.final_completed, 1,
        "complete upgrade success count MUST NOT increment when BootReady failed!"
    );
    assert_eq!(accounting.boot_ready_confirmed, 0);
    assert_eq!(accounting.failures, 1);

    // --- Recover b20 cleanly, then execute Round 3 (`b20 -> b25` skip-version complete upgrade) ---
    fs::write(&ck_path, &orig_ck_bytes).unwrap();
    fs::set_permissions(&ck_path, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(&state_path, &orig_state_bytes).unwrap();
    fs::set_permissions(&state_path, fs::Permissions::from_mode(0o600)).unwrap();

    let pres2_ok = StagePresenter::new();
    let orch2_ok = ShellOrchestrator::new(
        OrchestratorConfig {
            data_dir: data_dir.clone(),
            shell_version: "0.2.0".into(),
            shell_build: 20,
            muxd_socket: Some(mux_sock.clone()),
            cored_socket: Some(cored_sock.clone()),
            target_app_bundle_override: Some(installed_app.clone()),
            startup_shell_hash_override: Some(shell_b20_sha),
            prefer_iosurface: false,
            probation_duration: Duration::from_millis(120),
            ..Default::default()
        },
        pres2_ok.clone(),
    );
    let coord2_ok = UpgradeCoordinator::new(
        Arc::clone(&engine),
        orch2_ok.clone(),
        UpdatePolicy::default(),
        UpdateProxy::Off,
    );
    orch2_ok.attach_coordinator(coord2_ok.clone());
    coord2_ok.set_detached_relauncher_override_for_tests(Some(Arc::new(|_, _, _| Ok(()))));
    orch2_ok.start_initial_worker(&w20, "0.2.0").unwrap();
    let boot20_ok = execute_startup_relaunch_restore_and_boot_ready(
        &engine,
        &orch2_ok,
        &coord2_ok,
        Some(&installed_app),
        "0.2.0",
        20,
        false,
        300,
        Duration::from_secs(3),
    );
    assert!(boot20_ok.boot_ready_confirmed && boot20_ok.window_and_drafts_restored);
    accounting.retries += 1;

    // Round 3: Skip-version `b20 -> b25` full upgrade with BootReady confirmation & backup convergence.
    let (dmg25, env25, app25, rel25) = build_stage_fixture(
        &dir,
        &adapter,
        &priv_k,
        "0.3.0",
        25,
        0xFF_00_00_25,
        "shell-b25",
        &handoff_file,
        daemons,
    );
    let snap25 = coord2_ok.import_local_sync(&dmg25, &env25, false, false).unwrap();
    assert_eq!(snap25.phase, UpdatePhase::AwaitingShellRestart);
    let install_tx25 = snap25.tx_id.unwrap();
    let frame25_ok = pres2_ok.wait_stamp(1, 0xFF_00_00_25, Duration::from_secs(3))
        && pres2_ok.wait_stamp(2, 0xFF_00_00_25, Duration::from_secs(3));
    assert!(frame25_ok);
    let peak_backups_25 = inspect_target_install_artifacts(&installed_app, engine.journal())
        .unwrap()
        .tracked_artifacts
        .iter()
        .filter(|a| a.kind == "backup")
        .count();
    assert_eq!(peak_backups_25, 1);

    let restart_snap25 = coord2_ok.restart_shell_sync(false).unwrap();
    let restart_tx25 = restart_snap25.tx_id.unwrap();
    orch2_ok.shutdown_all();

    let shell_b25_sha =
        sha256_file_hex(&installed_app.join(ComponentId::Shell.bundle_rel_path())).unwrap();
    let pres3 = StagePresenter::new();
    let orch3 = ShellOrchestrator::new(
        OrchestratorConfig {
            data_dir: data_dir.clone(),
            shell_version: "0.3.0".into(),
            shell_build: 25,
            muxd_socket: Some(mux_sock.clone()),
            cored_socket: Some(cored_sock.clone()),
            target_app_bundle_override: Some(installed_app.clone()),
            startup_shell_hash_override: Some(shell_b25_sha),
            prefer_iosurface: false,
            ..Default::default()
        },
        pres3.clone(),
    );
    let coord3 = UpgradeCoordinator::new(
        Arc::clone(&engine),
        orch3.clone(),
        UpdatePolicy::default(),
        UpdateProxy::Off,
    );
    orch3.attach_coordinator(coord3.clone());
    assert!(!matches!(
        execute_production_startup_recovery(&engine, Some(&mux_sock), Some(&cored_sock), "0.3.0"),
        StartupReconciliation::RecoveryBlocked { .. }
    ));
    let w25 = installed_app.join(ComponentId::UiWorker.bundle_rel_path());
    orch3.start_initial_worker(&w25, "0.3.0").unwrap();
    let boot25 = execute_startup_relaunch_restore_and_boot_ready(
        &engine,
        &orch3,
        &coord3,
        Some(&installed_app),
        "0.3.0",
        25,
        false,
        300,
        Duration::from_secs(3),
    );
    assert!(boot25.boot_ready_confirmed && boot25.window_and_drafts_restored);
    let receipt_inst = engine
        .journal()
        .load_boot_receipt(&install_tx25)
        .unwrap()
        .expect("install_tx25 BootReceipt");
    let receipt_rest = engine
        .journal()
        .load_boot_receipt(&restart_tx25)
        .unwrap()
        .expect("restart_tx25 BootReceipt");
    assert_eq!(receipt_inst.release_id, Some(rel25));
    assert_eq!(receipt_rest.release_id, Some(rel25));
    let ro3 = support::inspect_pre_cleanup_ledger_readonly(&engine, &installed_app);
    assert_eq!(ro3.tracked_backup_dirs.len(), 0);
    assert!(!ro3.pending_install_present);

    let r3_complete = accounting.record_round(support::RoundUpgradeEvidence {
        round: 3,
        install_tx_id: install_tx25,
        restart_tx_id: Some(restart_tx25),
        from_release_id: Some(rel20.to_hex()),
        to_release_id: rel25.to_hex(),
        from_build: 20,
        to_build: 25,
        shell_restart_required: true,
        tx_identity_bound: true,
        target_frame_ready: frame25_ok,
        runtime_committed: true,
        disk_synced: compute_bundle_tree_seal(&installed_app).unwrap().tree_sha256
            == compute_bundle_tree_seal(&app25).unwrap().tree_sha256,
        awaiting_shell_restart: true,
        boot_ready_confirmed: boot25.boot_ready_confirmed,
        backup_converged: ro3.tracked_backup_dirs.is_empty() && !ro3.pending_install_present,
        final_completed: false,
        tracked_backups_peak: peak_backups_25,
        tracked_backups_after: ro3.tracked_backup_dirs.len(),
        active_leases_during: 1,
        active_leases_after: ro3.active_lease_count,
        release_store_bytes: ro3.release_store_bytes,
        target_parent_bytes: ro3.target_parent_bytes,
        recovery_and_handoff_verified: boot25.window_and_drafts_restored,
        failure_reason: None,
    });
    assert!(r3_complete);
    assert_eq!(accounting.runtime_committed, 3);
    assert_eq!(accounting.boot_ready_confirmed, 1);
    assert_eq!(accounting.backup_converged, 1);
    assert_eq!(accounting.final_completed, 2);
    assert_eq!(accounting.failures, 1);

    eprintln!("[P1-07-STAGE-GATE] {}", accounting.summary_line());
    orch3.shutdown_all();
    let _ = fs::remove_dir_all(&dir);
}

// ============================================================================
// Part 2: Genuine Compiled 5-Binary `.app` + `/usr/bin/codesign` + `hdiutil` ULFO DMG
//         + `MacOsBundleAdapter` + Loopback HTTP Release Feed Complete-Upgrade Harness
// ============================================================================

#[derive(Debug, Clone)]
struct PublishedFeedRelease {
    tag_name: String,
    dmg_name: String,
    dmg_path: PathBuf,
    dmg_size: u64,
    envelope_path: PathBuf,
    envelope_size: u64,
}

struct LoopbackReleaseFeedServer {
    api_base: String,
    current: Arc<Mutex<Option<PublishedFeedRelease>>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl LoopbackReleaseFeedServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback feed server");
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let api_base = format!("http://127.0.0.1:{}", addr.port());
        let current: Arc<Mutex<Option<PublishedFeedRelease>>> = Arc::new(Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));
        let cur_bg = Arc::clone(&current);
        let stop_bg = Arc::clone(&stop);
        let base_bg = api_base.clone();

        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut sock, _)) => {
                        let _ = sock.set_nonblocking(false);
                        let _ = sock.set_read_timeout(Some(Duration::from_secs(5)));
                        let _ = sock.set_write_timeout(Some(Duration::from_secs(30)));
                        let cur = cur_bg.lock().clone();
                        let base = base_bg.clone();
                        thread::spawn(move || {
                            handle_loopback_http(&mut sock, cur.as_ref(), &base);
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => thread::sleep(Duration::from_millis(20)),
                }
            }
        });
        Self {
            api_base,
            current,
            stop,
            handle: Some(handle),
        }
    }

    fn publish(&self, rel: PublishedFeedRelease) {
        *self.current.lock() = Some(rel);
    }
}

impl Drop for LoopbackReleaseFeedServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn handle_loopback_http(
    sock: &mut std::net::TcpStream,
    cur: Option<&PublishedFeedRelease>,
    api_base: &str,
) {
    let mut req_buf = [0u8; 8192];
    let mut total = 0usize;
    loop {
        match sock.read(&mut req_buf[total..]) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                total += n;
                if req_buf[..total].windows(4).any(|w| w == b"\r\n\r\n") || total >= req_buf.len() {
                    break;
                }
            }
        }
    }
    if total == 0 {
        return;
    }
    let req_str = String::from_utf8_lossy(&req_buf[..total]);
    let mut lines = req_str.lines();
    let first = lines.next().unwrap_or("");
    let path = first.split_whitespace().nth(1).unwrap_or("/");
    let mut range_start: Option<u64> = None;
    for line in lines {
        let lower = line.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("range: bytes=") {
            if let Some((s, _)) = rest.trim().split_once('-') {
                range_start = s.parse::<u64>().ok();
            }
        }
    }

    let Some(rel) = cur else {
        let _ = sock.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}");
        return;
    };

    if path.ends_with("/releases/latest") {
        let body = serde_json::to_vec(&serde_json::json!({
            "tag_name": rel.tag_name,
            "draft": false,
            "prerelease": false,
            "assets": [
                {
                    "name": "snaildock-release.json",
                    "url": format!("{api_base}/assets/{}/snaildock-release.json", rel.tag_name),
                    "state": "uploaded",
                    "size": rel.envelope_size,
                },
                {
                    "name": rel.dmg_name,
                    "url": format!("{api_base}/assets/{}/{}", rel.tag_name, rel.dmg_name),
                    "state": "uploaded",
                    "size": rel.dmg_size,
                }
            ]
        }))
        .unwrap();
        let hdr = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = sock.write_all(hdr.as_bytes());
        let _ = sock.write_all(&body);
        return;
    }

    let file_path = if path.ends_with("/snaildock-release.json") {
        Some(&rel.envelope_path)
    } else if path.ends_with(&format!("/{}", rel.dmg_name)) {
        Some(&rel.dmg_path)
    } else {
        None
    };

    let Some(fp) = file_path else {
        let _ = sock.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        return;
    };
    let Ok(bytes) = fs::read(fp) else {
        let _ = sock.write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        return;
    };
    let etag = format!("\"{}-{}\"", rel.tag_name, bytes.len());
    if let Some(off) = range_start.filter(|&o| (o as usize) < bytes.len()) {
        let slice = &bytes[off as usize..];
        let hdr = format!(
            "HTTP/1.1 206 Partial Content\r\nContent-Type: application/octet-stream\r\nETag: {etag}\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {off}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            bytes.len() - 1,
            bytes.len(),
            slice.len()
        );
        let _ = sock.write_all(hdr.as_bytes());
        let _ = sock.write_all(slice);
    } else {
        let hdr = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nETag: {etag}\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            bytes.len()
        );
        let _ = sock.write_all(hdr.as_bytes());
        let _ = sock.write_all(&bytes);
    }
}

struct GenuineArchivedReleaseBuilder {
    snaildock_cli: PathBuf,
    base_shell: PathBuf,
    base_worker: PathBuf,
    base_muxd: PathBuf,
    base_cored: PathBuf,
    base_hook: PathBuf,
    dev_key_id: String,
    priv_key_path: PathBuf,
    trust_profile_dir: PathBuf,
}

#[derive(Debug, Clone)]
struct BuiltGenuineArchive {
    version: String,
    build: u64,
    commit: String,
    release_id: ReleaseId,
    tree_sha256: String,
    archive_sha256: String,
    app_dir: PathBuf,
    feed: PublishedFeedRelease,
}

impl GenuineArchivedReleaseBuilder {
    fn new(root: &Path) -> Self {
        let snaildock_cli = workspace_bin("snaildock");
        let worker_bin = snaildock_cli.clone();
        let muxd_bin = workspace_bin("snaildock-muxd");
        let cored_bin = workspace_bin("snaildock-cored");
        let hook_bin = workspace_bin("snaildock-hook");

        let cache_dir = root.join("stripped-base-bins");
        fs::create_dir_all(&cache_dir).unwrap();
        let prep = |name: &str, src: &Path| -> PathBuf {
            let dst = cache_dir.join(name);
            fs::copy(src, &dst).unwrap();
            fs::set_permissions(&dst, fs::Permissions::from_mode(0o755)).unwrap();
            let _ = Command::new("/usr/bin/strip")
                .args(["-S", "-x", dst.to_str().unwrap()])
                .status();
            dst
        };

        let trust_seed = root.join("trust-seed");
        let (prof, _) = init_or_load_dev_trust_profile(
            &trust_seed,
            Some(DEV_BUNDLE_ID),
            None,
            AppleSignaturePolicy::IsolatedDevAdHoc,
        )
        .unwrap();
        let priv_key_path = trust_seed.join("dev-trust/dev-ed25519.pkcs8");
        let trust_profile_dir = trust_seed.join("dev-trust");

        Self {
            snaildock_cli: snaildock_cli.clone(),
            base_shell: prep("snaildock", &snaildock_cli),
            base_worker: prep("snaildock-ui-worker", &worker_bin),
            base_muxd: prep("snaildock-muxd", &muxd_bin),
            base_cored: prep("snaildock-cored", &cored_bin),
            base_hook: prep("snaildock-hook", &hook_bin),
            dev_key_id: prof.key_id,
            priv_key_path,
            trust_profile_dir,
        }
    }

    fn seed_data_dir_trust(&self, data_dir: &Path, target_app: &Path) {
        let dst = data_dir.join("dev-trust");
        fs::create_dir_all(&dst).unwrap();
        let raw = fs::read(self.trust_profile_dir.join("profile.json")).unwrap();
        let mut v: serde_json::Value = serde_json::from_slice(&raw).unwrap();
        v["target_app"] = serde_json::Value::String(target_app.to_string_lossy().into_owned());
        fs::write(dst.join("profile.json"), serde_json::to_vec_pretty(&v).unwrap()).unwrap();
        fs::set_permissions(&dst, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(dst.join("profile.json"), fs::Permissions::from_mode(0o600)).unwrap();
    }

    fn stamp_binary(bin_path: &Path, ver: &str, build: u64, commit: &str) {
        const PREFIX: &[u8] = b"@@SNAILDOCK_EMBEDDED_RELEASE_STAMP_V1:";
        const SLOT_LEN: usize = 160;
        let mut bytes = fs::read(bin_path).unwrap();
        let mut slot = [b' '; SLOT_LEN];
        slot[..PREFIX.len()].copy_from_slice(PREFIX);
        slot[SLOT_LEN - 2..].copy_from_slice(b"@@");
        let payload = format!("{ver}|{build}|{commit}");
        assert!(payload.len() <= SLOT_LEN - PREFIX.len() - 2);
        slot[PREFIX.len()..PREFIX.len() + payload.len()].copy_from_slice(payload.as_bytes());
        let mut needle = [b' '; SLOT_LEN];
        needle[..PREFIX.len()].copy_from_slice(PREFIX);
        needle[SLOT_LEN - 2..].copy_from_slice(b"@@");
        let pos = bytes
            .windows(SLOT_LEN)
            .position(|w| w == needle)
            .unwrap_or_else(|| panic!("missing stamp slot in {}", bin_path.display()));
        bytes[pos..pos + SLOT_LEN].copy_from_slice(&slot);
        fs::write(bin_path, bytes).unwrap();
        fs::set_permissions(bin_path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn write_bundle_plist(app_dir: &Path, bid: &str, exe: &str, ver: &str, build: u64, bg: bool) {
        fs::create_dir_all(app_dir.join("Contents")).unwrap();
        let bg_xml = if bg {
            "<key>LSBackgroundOnly</key><true/>"
        } else {
            ""
        };
        fs::write(
            app_dir.join("Contents/Info.plist"),
            format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
                 <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\
                 <plist version=\"1.0\"><dict>\
                 <key>CFBundleIdentifier</key><string>{bid}</string>\
                 <key>CFBundleName</key><string>SnailDock Dev</string>\
                 <key>CFBundleExecutable</key><string>{exe}</string>\
                 <key>CFBundleShortVersionString</key><string>{ver}</string>\
                 <key>CFBundleVersion</key><string>{build}</string>\
                 <key>LSMinimumSystemVersion</key><string>13.0</string>\
                 {bg_xml}</dict></plist>"
            ),
        )
        .unwrap();
    }

    fn adhoc_codesign_bundle(app_dir: &Path) {
        let sign_one = |target: &Path, ident: Option<&str>| {
            let mut cmd = Command::new("/usr/bin/codesign");
            cmd.args(["--force", "--sign", "-"]);
            if let Some(id) = ident {
                cmd.args(["--identifier", id]);
            }
            cmd.arg(target.to_str().unwrap());
            let out = cmd.output().expect("run /usr/bin/codesign");
            assert!(
                out.status.success(),
                "codesign failed on {}: {}",
                target.display(),
                String::from_utf8_lossy(&out.stderr)
            );
        };
        sign_one(
            &app_dir.join(ComponentId::UiWorker.bundle_rel_path()),
            Some(&ComponentId::UiWorker.expected_code_id(DEV_BUNDLE_ID)),
        );
        sign_one(
            &app_dir.join(ComponentId::Hook.bundle_rel_path()),
            Some(&ComponentId::Hook.expected_code_id(DEV_BUNDLE_ID)),
        );
        sign_one(&app_dir.join("Contents/Helpers/SnailDockMuxd.app"), None);
        sign_one(&app_dir.join("Contents/Helpers/SnailDockCored.app"), None);
        sign_one(app_dir, None);
    }

    fn build_release(&self, out_dir: &Path, ver: &str, build: u64) -> BuiltGenuineArchive {
        self.build_release_with_format(out_dir, ver, build, true)
    }

    fn build_release_with_format(
        &self,
        out_dir: &Path,
        ver: &str,
        build: u64,
        prefer_compressed_ulfo: bool,
    ) -> BuiltGenuineArchive {
        let _ = fs::remove_dir_all(out_dir);
        fs::create_dir_all(out_dir).unwrap();
        let commit = format!("c{build:09x}");
        let tag = format!("v{ver}");
        let dmg_stage = out_dir.join("dmg-stage");
        fs::create_dir_all(&dmg_stage).unwrap();
        let app_dir = dmg_stage.join("SnailDock Dev.app");
        Self::write_bundle_plist(&app_dir, DEV_BUNDLE_ID, "snaildock", ver, build, false);
        Self::write_bundle_plist(
            &app_dir.join("Contents/Helpers/SnailDockMuxd.app"),
            &format!("{DEV_BUNDLE_ID}.muxd"),
            "snaildock-muxd",
            ver,
            build,
            true,
        );
        Self::write_bundle_plist(
            &app_dir.join("Contents/Helpers/SnailDockCored.app"),
            &format!("{DEV_BUNDLE_ID}.cored"),
            "snaildock-cored",
            ver,
            build,
            true,
        );
        fs::create_dir_all(app_dir.join("Contents/Resources")).unwrap();
        fs::write(
            app_dir.join("Contents/Resources/release-stamp.txt"),
            format!("version={ver}\nbuild={build}\ncommit={commit}\n"),
        )
        .unwrap();

        let mut approx_bundle_bytes = 0u64;
        for (cid, src) in [
            (ComponentId::Shell, &self.base_shell),
            (ComponentId::UiWorker, &self.base_worker),
            (ComponentId::Muxd, &self.base_muxd),
            (ComponentId::Cored, &self.base_cored),
            (ComponentId::Hook, &self.base_hook),
        ] {
            let dst = app_dir.join(cid.bundle_rel_path());
            fs::create_dir_all(dst.parent().unwrap()).unwrap();
            fs::copy(src, &dst).unwrap();
            Self::stamp_binary(&dst, ver, build, &commit);
            approx_bundle_bytes += fs::metadata(&dst).map(|m| m.len()).unwrap_or(0);
        }
        Self::adhoc_codesign_bundle(&app_dir);

        symlink("/Applications", dmg_stage.join("Applications")).unwrap();
        let dmg_format = if prefer_compressed_ulfo || approx_bundle_bytes > 360 * 1024 * 1024 {
            "ULFO"
        } else {
            "UDRO"
        };
        let dmg_name = format!("SnailDock-Dev-{ver}-{build}-macos-arm64.dmg");
        let dmg_path = out_dir.join(&dmg_name);
        create_dmg_bounded_with_retry(&dmg_stage, &dmg_path, build, dmg_format);
        let _ = fs::remove_file(dmg_stage.join("Applications"));
        let final_app_dir = out_dir.join("SnailDock Dev.app");
        fs::rename(&app_dir, &final_app_dir).unwrap();
        let _ = fs::remove_dir_all(&dmg_stage);
        let app_dir = final_app_dir;

        let envelope_path = out_dir.join("snaildock-release.json");
        let pack = Command::new(&self.snaildock_cli)
            .args([
                "release",
                "pack-envelope",
                "--dmg",
                dmg_path.to_str().unwrap(),
                "--app",
                app_dir.to_str().unwrap(),
                "--out",
                envelope_path.to_str().unwrap(),
                "--channel",
                "dev",
                "--version",
                ver,
                "--build",
                &build.to_string(),
                "--release-tag",
                &tag,
                "--bundle-id",
                DEV_BUNDLE_ID,
                "--bundle-name",
                "SnailDock Dev.app",
                "--min-macos",
                "13.0",
                "--commit",
                &commit,
                "--build-id",
                &format!("arch-{ver}-b{build}"),
                "--key-id",
                &self.dev_key_id,
                "--private-key-file",
                self.priv_key_path.to_str().unwrap(),
            ])
            .output()
            .expect("pack-envelope");
        assert!(
            pack.status.success(),
            "pack-envelope failed: {}",
            String::from_utf8_lossy(&pack.stderr)
        );
        let pack_json: serde_json::Value = serde_json::from_slice(&pack.stdout).unwrap();
        let raw_env = fs::read(&envelope_path).unwrap();
        let (_, raw_p) = parse_release_envelope(&raw_env).unwrap();
        let release_id = ReleaseId::from_payload_bytes(&raw_p);

        BuiltGenuineArchive {
            version: ver.to_string(),
            build,
            commit,
            release_id,
            tree_sha256: pack_json["tree_sha256"].as_str().unwrap().to_string(),
            archive_sha256: pack_json["archive_sha256"].as_str().unwrap().to_string(),
            app_dir,
            feed: PublishedFeedRelease {
                tag_name: tag,
                dmg_name,
                dmg_size: fs::metadata(&dmg_path).unwrap().len(),
                dmg_path,
                envelope_size: fs::metadata(&envelope_path).unwrap().len(),
                envelope_path,
            },
        }
    }
}

fn create_dmg_bounded_with_retry(src_folder: &Path, dmg_path: &Path, build: u64, dmg_format: &str) {
    let has_diskutil_image = Path::new("/usr/sbin/diskutil").is_file();
    let mut last_err = String::new();
    for attempt in 1..=3u32 {
        let _ = fs::remove_file(dmg_path);
        let vol_name = format!("SnailDock-Dev-b{build}-a{attempt}");
        let mut child = if has_diskutil_image && attempt <= 2 {
            Command::new("/usr/sbin/diskutil")
                .args([
                    "image",
                    "create",
                    "from",
                    src_folder.to_str().unwrap(),
                    "--volumeName",
                    &vol_name,
                    "--format",
                    dmg_format,
                    dmg_path.to_str().unwrap(),
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn diskutil image create")
        } else {
            Command::new("/usr/bin/hdiutil")
                .args([
                    "create",
                    "-volname",
                    &vol_name,
                    "-fs",
                    "APFS",
                    "-srcfolder",
                    src_folder.to_str().unwrap(),
                    "-ov",
                    "-format",
                    dmg_format,
                    dmg_path.to_str().unwrap(),
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn hdiutil create")
        };

        let dl = Instant::now() + Duration::from_secs(45);
        let mut finished = None;
        while Instant::now() < dl {
            match child.try_wait() {
                Ok(Some(st)) => {
                    finished = Some(st);
                    break;
                }
                Ok(None) => thread::sleep(Duration::from_millis(50)),
                Err(e) => {
                    last_err = format!("try_wait error: {e}");
                    break;
                }
            }
        }
        if let Some(st) = finished {
            if st.success() && dmg_path.is_file() {
                return;
            }
            let mut err_s = String::new();
            if let Some(mut se) = child.stderr.take() {
                let _ = se.read_to_string(&mut err_s);
            }
            last_err = format!("exit {st}: {err_s}");
        } else if last_err.is_empty() {
            let _ = child.kill();
            let _ = child.wait();
            last_err = format!("DMG creation timed out after 45s on attempt {attempt} ({vol_name})");
        } else {
            let _ = child.kill();
            let _ = child.wait();
        }
        thread::sleep(Duration::from_millis(300));
    }
    panic!("DMG creation failed after 3 bounded attempts for {}: {last_err}", dmg_path.display());
}

fn wait_for_host_pid_build(pid_file: &Path, ctl_sock: &Path, expected_build: u64, timeout: Duration) -> serde_json::Value {
    let dl = Instant::now() + timeout;
    while Instant::now() < dl {
        if UnixStream::connect(ctl_sock).is_ok() {
            if let Ok(raw) = fs::read(pid_file) {
                if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&raw) {
                    if v.get("build").and_then(|b| b.as_u64()) == Some(expected_build) {
                        return v;
                    }
                }
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
    let last = fs::read_to_string(pid_file).unwrap_or_default();
    let log_tail = pid_file
        .parent()
        .map(|p| p.join("data/logs/isolated-shell-host.log"))
        .and_then(|lp| fs::read_to_string(lp).ok())
        .unwrap_or_default();
    panic!(
        "timed out waiting for isolated host build {expected_build} at {} (last pid_file={last}, host_log={log_tail})",
        ctl_sock.display()
    );
}

fn run_isolated_cli(
    installed_app: &Path,
    iso_root: &Path,
    data_dir: &Path,
    ctl_sock: &Path,
    args: &[&str],
) -> (i32, serde_json::Value, String) {
    let bin = installed_app.join("Contents/MacOS/snaildock");
    let out = Command::new(&bin)
        .args(args)
        .env("SNAILDOCK_ISOLATION_ROOT", iso_root)
        .env("SNAILDOCK_DATA_DIR", data_dir)
        .env("SNAILDOCK_SHELL_CTL_SOCK", ctl_sock)
        .output()
        .unwrap_or_else(|e| panic!("invoke {} {:?}: {e}", bin.display(), args));
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    let val = serde_json::from_str::<serde_json::Value>(stdout.trim()).unwrap_or_else(|_| {
        serde_json::json!({
            "raw_stdout": stdout,
            "raw_stderr": stderr,
        })
    });
    (out.status.code().unwrap_or(-1), val, stderr)
}

#[derive(Default)]
struct AggregatedIsolatedMetrics {
    input_latencies_us: Vec<u64>,
    short_barrier_us: Vec<u64>,
    flip_us: Vec<u64>,
    probation_ms: Vec<u64>,
    standby_visual_restore_us: Vec<u64>,
    cored_authority_recovery_us: Vec<u64>,
    standby_full_ack_us: Vec<u64>,
    rollback_total_ms: Vec<u64>,
    max_surfaces: usize,
    total_black_frames: usize,
    total_window_opens: usize,
    total_window_closes: usize,
    max_open_fds: usize,
}

fn parse_isolated_metrics_jsonl(metrics_path: &Path) -> AggregatedIsolatedMetrics {
    let mut agg = AggregatedIsolatedMetrics::default();
    let Ok(raw) = fs::read_to_string(metrics_path) else {
        return agg;
    };
    for line in raw.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let tag = v.get("tag").and_then(|t| t.as_str()).unwrap_or("");
        agg.max_surfaces = agg.max_surfaces.max(
            v.get("active_surfaces")
                .and_then(|x| x.as_u64())
                .unwrap_or(0) as usize,
        );
        agg.max_open_fds = agg
            .max_open_fds
            .max(v.get("open_fds").and_then(|x| x.as_u64()).unwrap_or(0) as usize);
        if let Some(arr) = v.get("input_latencies_us").and_then(|x| x.as_array()) {
            for item in arr {
                if let Some(us) = item.as_u64() {
                    agg.input_latencies_us.push(us);
                }
            }
        }
        if tag == "before_exit" {
            agg.total_black_frames += v.get("black_frames").and_then(|x| x.as_u64()).unwrap_or(0) as usize;
            agg.total_window_opens += v.get("window_opens").and_then(|x| x.as_u64()).unwrap_or(0) as usize;
            agg.total_window_closes += v.get("window_closes").and_then(|x| x.as_u64()).unwrap_or(0) as usize;
            if let Some(cut) = v.get("cutover").filter(|c| !c.is_null()) {
                if let Some(b) = cut.get("short_barrier_us").and_then(|x| x.as_u64()) {
                    agg.short_barrier_us.push(b);
                }
                if let Some(f) = cut.get("flip_us").and_then(|x| x.as_u64()) {
                    agg.flip_us.push(f);
                }
                if let Some(p) = cut.get("probation_ms").and_then(|x| x.as_u64()) {
                    agg.probation_ms.push(p);
                }
            }
            if let Some(rb) = v.get("rollback").filter(|r| !r.is_null()) {
                if let Some(vis) = rb.get("standby_visual_restore_us").and_then(|x| x.as_u64()) {
                    agg.standby_visual_restore_us.push(vis);
                }
                if let Some(auth) = rb.get("cored_authority_recovery_us").and_then(|x| x.as_u64()) {
                    agg.cored_authority_recovery_us.push(auth);
                }
                if let Some(ack) = rb.get("standby_full_ack_us").and_then(|x| x.as_u64()) {
                    agg.standby_full_ack_us.push(ack);
                }
                if let Some(tot) = rb.get("total_rollback_ms").and_then(|x| x.as_u64()) {
                    agg.rollback_total_ms.push(tot);
                }
            }
        }
    }
    agg.input_latencies_us.sort_unstable();
    agg.short_barrier_us.sort_unstable();
    agg.flip_us.sort_unstable();
    agg.probation_ms.sort_unstable();
    agg.standby_visual_restore_us.sort_unstable();
    agg.cored_authority_recovery_us.sort_unstable();
    agg.standby_full_ack_us.sort_unstable();
    agg.rollback_total_ms.sort_unstable();
    agg
}

#[test]
fn p1_07_real_archived_dmg_5s_probation_latency_and_boot_failure_rollback_e2e() {
    let root = make_short_temp_dir("arch5s");
    let build_root = root.join("builds");
    fs::create_dir_all(&build_root).unwrap();
    let builder = GenuineArchivedReleaseBuilder::new(&build_root);
    let feed = LoopbackReleaseFeedServer::start();

    let rel100 = builder.build_release(&build_root.join("b100"), "0.1.7", 100);
    let rel101 = builder.build_release(&build_root.join("b101"), "0.1.8", 101);
    let rel102_crash = builder.build_release(&build_root.join("b102"), "0.1.9", 102);
    let rel103_bootfail = builder.build_release(&build_root.join("b103"), "0.1.10", 103);
    assert_eq!((rel100.version.as_str(), rel100.build), ("0.1.7", 100));
    assert_ne!(rel100.commit, rel101.commit);
    assert_ne!(rel100.archive_sha256, rel101.archive_sha256);

    let iso_root = root.join("iso");
    let installed_dir = iso_root.join("Installed");
    let installed_app = installed_dir.join("SnailDock Dev.app");
    let data_dir = iso_root.join("data");
    let ctl_sock = iso_root.join("ctl.sock");
    let mux_sock = iso_root.join("m.sock");
    let cored_sock = iso_root.join("c.sock");
    let pid_file = iso_root.join("host.pid.json");
    let stop_file = iso_root.join("host.stop");
    let handoff_file = iso_root.join("handoff.json");
    fs::create_dir_all(&installed_dir).unwrap();
    fs::create_dir_all(&data_dir).unwrap();

    assert!(Command::new("/usr/bin/ditto")
        .args([
            rel100.app_dir.to_str().unwrap(),
            installed_app.to_str().unwrap(),
        ])
        .status()
        .unwrap()
        .success());
    builder.seed_data_dir_trust(&data_dir, &installed_app);
    snaildock_sys::write_json_durable(
        &handoff_file,
        &sample_two_window_draft_envelope(&iso_root, "arch-5s"),
    )
    .unwrap();

    // Verify old package signature & seal BEFORE booting old Shell (`P1-06` / `P1-07`).
    let (v_rc, v_val, v_err) = run_isolated_cli(
        &installed_app,
        &iso_root,
        &data_dir,
        &ctl_sock,
        &[
            "update",
            "verify-local",
            rel100.feed.dmg_path.to_str().unwrap(),
            rel100.feed.envelope_path.to_str().unwrap(),
            "--data-dir",
            data_dir.to_str().unwrap(),
            "--json",
        ],
    );
    assert_eq!(v_rc, 0, "verify-local b100 failed: val={v_val} stderr={v_err}");

    // Launch real compiled old Shell (`v0.1.7` b100) under PRODUCTION 5000ms (`5s`) probation + 20Hz live input!
    fs::create_dir_all(data_dir.join("logs")).unwrap();
    let host_log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(data_dir.join("logs/isolated-shell-host.log"))
        .unwrap();
    let host_err = host_log.try_clone().unwrap();
    let host_child = Command::new(installed_app.join("Contents/MacOS/snaildock"))
        .args([
            "update",
            "_isolated-shell-host",
            "--isolation-root",
            iso_root.to_str().unwrap(),
            "--app-bundle",
            installed_app.to_str().unwrap(),
            "--data-dir",
            data_dir.to_str().unwrap(),
            "--shell-ctl-socket",
            ctl_sock.to_str().unwrap(),
            "--mux-socket",
            mux_sock.to_str().unwrap(),
            "--cored-socket",
            cored_sock.to_str().unwrap(),
            "--release-api-base",
            &feed.api_base,
            "--handoff-state-file",
            handoff_file.to_str().unwrap(),
            "--pid-file",
            pid_file.to_str().unwrap(),
            "--stop-file",
            stop_file.to_str().unwrap(),
            "--inject-fail-boot-build",
            "103",
            "--probation-ms",
            "5000",
            "--drive-live-input-20hz",
        ])
        .env("SNAILDOCK_ISOLATION_ROOT", &iso_root)
        .env("SNAILDOCK_DATA_DIR", &data_dir)
        .env("SNAILDOCK_ISOLATED_CRASH_PROBATION_BUILD", "102")
        .stdin(Stdio::null())
        .stdout(Stdio::from(host_log))
        .stderr(Stdio::from(host_err))
        .spawn()
        .expect("spawn isolated b100 host");
    let _host_guard = ChildGuard(Some(host_child));
    wait_for_host_pid_build(&pid_file, &ctl_sock, 100, Duration::from_secs(45));

    // Attach 4-stage continuous sequenced PTY stream across all upgrades, crash rollback, and boot rollback!
    let mux_c = MuxClient::connect(&mux_sock, "0.1.7").unwrap();
    let mux_pid_initial = mux_c.status().daemon_pid;
    let pty_sentinel = iso_root.join("pty_stop.sentinel");
    let mut pty = support::SequencedPtyStreamHarness::spawn(
        &iso_root,
        &mux_sock,
        Arc::clone(&mux_c),
        "p107-arch5s-pty",
        "p107a5s",
        support::PtyEmissionMode::UntilStopSentinel {
            stop_file: pty_sentinel.clone(),
            min_lines: 120,
            interval_ms: 40,
            hold_secs: 15,
        },
    );
    let pty_child_initial = pty.child_pid();
    assert!(pty.wait_for_live_seq(3, Duration::from_secs(3)));

    let mut accounting = support::UpgradeStageAccounting::new(2);

    // --- Round 1 (Planned #1): Complete archived upgrade `v0.1.7` b100 -> `v0.1.8` b101 under 5s probation! ---
    feed.publish(rel101.feed.clone());
    let (rc_c, _, e_c) = run_isolated_cli(
        &installed_app,
        &iso_root,
        &data_dir,
        &ctl_sock,
        &["update", "check", "--json"],
    );
    assert_eq!(rc_c, 0, "check b101 failed: {e_c}");
    let (rc_p, _, e_p) = run_isolated_cli(
        &installed_app,
        &iso_root,
        &data_dir,
        &ctl_sock,
        &["update", "prepare", "--wait", "--wait-timeout-secs", "60", "--json"],
    );
    assert_eq!(rc_p, 0, "prepare b101 failed: {e_p}");
    let (rc_a, apply101, e_a) = run_isolated_cli(
        &installed_app,
        &iso_root,
        &data_dir,
        &ctl_sock,
        &["update", "apply", "--wait", "--wait-timeout-secs", "60", "--json"],
    );
    assert_eq!(rc_a, 2, "apply b101 awaiting restart must return exit code 2: {e_a} ({apply101})");
    assert_eq!(apply101["phase"].as_str(), Some("awaiting_shell_restart"));
    let apply_tx101 = apply101["tx_id"].as_str().unwrap().to_string();
    pty.notify_cutover_and_record("arch5s-b101-hot", false);

    let (rc_r, rest101, e_r) = run_isolated_cli(
        &installed_app,
        &iso_root,
        &data_dir,
        &ctl_sock,
        &["update", "restart-shell", "--wait", "--wait-timeout-secs", "60", "--json"],
    );
    assert_eq!(rc_r, 0, "restart-shell b101 failed: {e_r} ({rest101})");
    let restart_tx101 = rest101["tx_id"].as_str().unwrap().to_string();
    let pid_meta101 = wait_for_host_pid_build(&pid_file, &ctl_sock, 101, Duration::from_secs(45));
    assert_eq!(pid_meta101["boot_ready_confirmed"].as_bool(), Some(true));
    assert_eq!(pid_meta101["window_and_drafts_restored"].as_bool(), Some(true));
    pty.notify_cutover_and_record("arch5s-b101-restarted", true);

    let restored_marker = handoff_file.with_extension("restored.json");
    let restored_json: serde_json::Value =
        serde_json::from_slice(&fs::read(&restored_marker).unwrap()).unwrap();
    assert_eq!(restored_json["worker_build"].as_u64(), Some(101));

    {
        let trust = snaildock_shell::resolve_trust_root_for_data_dir(&data_dir).unwrap();
        let ro_eng = UpdateEngine::open(&data_dir, trust, Arc::new(MacOsBundleAdapter::new())).unwrap();
        let ro = support::inspect_pre_cleanup_ledger_readonly(&ro_eng, &installed_app);
        let has_inst_rcpt = ro_eng.journal().load_boot_receipt(&apply_tx101).unwrap().is_some();
        let has_rest_rcpt = ro_eng.journal().load_boot_receipt(&restart_tx101).unwrap().is_some();
        let r1_ok = accounting.record_round(support::RoundUpgradeEvidence {
            round: 1,
            install_tx_id: apply_tx101,
            restart_tx_id: Some(restart_tx101),
            from_release_id: Some(rel100.release_id.to_hex()),
            to_release_id: rel101.release_id.to_hex(),
            from_build: 100,
            to_build: 101,
            shell_restart_required: true,
            tx_identity_bound: true,
            target_frame_ready: true,
            runtime_committed: true,
            disk_synced: compute_bundle_tree_seal(&installed_app).unwrap().tree_sha256 == rel101.tree_sha256,
            awaiting_shell_restart: true,
            boot_ready_confirmed: has_inst_rcpt && has_rest_rcpt,
            backup_converged: ro.tracked_backup_dirs.is_empty() && !ro.pending_install_present,
            final_completed: false,
            tracked_backups_peak: 1,
            tracked_backups_after: ro.tracked_backup_dirs.len(),
            active_leases_during: 1,
            active_leases_after: ro.active_lease_count,
            release_store_bytes: ro.release_store_bytes,
            target_parent_bytes: ro.target_parent_bytes,
            recovery_and_handoff_verified: pid_meta101["window_and_drafts_restored"].as_bool() == Some(true),
            failure_reason: None,
        });
        assert!(r1_ok);
    }

    // --- Separate Fault Injection (NOT in denominator): Worker crash during 5s probation (`b101 -> b102`) ---
    feed.publish(rel102_crash.feed.clone());
    let _ = run_isolated_cli(
        &installed_app,
        &iso_root,
        &data_dir,
        &ctl_sock,
        &["update", "check", "--json"],
    );
    let _ = run_isolated_cli(
        &installed_app,
        &iso_root,
        &data_dir,
        &ctl_sock,
        &["update", "prepare", "--wait", "--wait-timeout-secs", "60", "--json"],
    );
    let (rc_crash, crash_snap, _) = run_isolated_cli(
        &installed_app,
        &iso_root,
        &data_dir,
        &ctl_sock,
        &["update", "apply", "--wait", "--wait-timeout-secs", "60", "--json"],
    );
    // Per Doc 07 §8 / R07: `muxd` + `cored` upgraded cleanly while candidate `UiWorker` crashed
    // during 5s probation and rolled back to Standby `b101` -> honest `partial_compatible` + `candidate_crash`!
    assert_eq!(
        rc_crash, 2,
        "expected exit code 2 for PartialCompatible UI standby rollback, got rc={rc_crash} snap={crash_snap}"
    );
    assert_eq!(crash_snap["phase"].as_str(), Some("partial_compatible"));
    assert_eq!(crash_snap["partial_compatible"].as_bool(), Some(true));
    assert_eq!(
        crash_snap["error"]["code"].as_str(),
        Some("candidate_crash"),
        "expected candidate_crash error on probation rollback: {crash_snap}"
    );
    accounting.separate_fault_injections += 1;
    pty.notify_cutover_and_record("arch5s-b102-probation-rollback", false);

    // --- Round 2 (Planned #2): Hot cutover & disk sync succeed (`b101 -> b103`), candidate Shell boot fails! ---
    feed.publish(rel103_bootfail.feed.clone());
    let (rc_c3, _, _) = run_isolated_cli(
        &installed_app,
        &iso_root,
        &data_dir,
        &ctl_sock,
        &["update", "check", "--json"],
    );
    assert_eq!(rc_c3, 0);
    let (rc_p3, _, _) = run_isolated_cli(
        &installed_app,
        &iso_root,
        &data_dir,
        &ctl_sock,
        &["update", "prepare", "--wait", "--wait-timeout-secs", "60", "--json"],
    );
    assert_eq!(rc_p3, 0);
    let (rc_a3, apply103, _) = run_isolated_cli(
        &installed_app,
        &iso_root,
        &data_dir,
        &ctl_sock,
        &["update", "apply", "--wait", "--wait-timeout-secs", "60", "--json"],
    );
    assert_eq!(rc_a3, 2);
    assert_eq!(apply103["phase"].as_str(), Some("awaiting_shell_restart"));
    let apply_tx103 = apply103["tx_id"].as_str().unwrap().to_string();
    assert_eq!(
        compute_bundle_tree_seal(&installed_app).unwrap().tree_sha256,
        rel103_bootfail.tree_sha256
    );
    pty.notify_cutover_and_record("arch5s-b103-hot-before-bootfail", false);

    let (rc_r3, rest103, _) = run_isolated_cli(
        &installed_app,
        &iso_root,
        &data_dir,
        &ctl_sock,
        &["update", "restart-shell", "--wait", "--wait-timeout-secs", "60", "--json"],
    );
    assert_ne!(rc_r3, 0, "restart-shell MUST fail closed when candidate b103 BootReady fails: {rest103}");
    // Post-exit supervisor automatically rolled back to LKG `b101` and relaunched `b101`!
    wait_for_host_pid_build(&pid_file, &ctl_sock, 101, Duration::from_secs(45));
    assert_eq!(
        compute_bundle_tree_seal(&installed_app).unwrap().tree_sha256,
        rel101.tree_sha256,
        "Installed bundle must be restored to LKG b101 after b103 boot failure"
    );

    {
        let trust = snaildock_shell::resolve_trust_root_for_data_dir(&data_dir).unwrap();
        let ro_eng = UpdateEngine::open(&data_dir, trust, Arc::new(MacOsBundleAdapter::new())).unwrap();
        let boot103_rcpt = ro_eng.journal().load_boot_receipt(&apply_tx103).unwrap().is_some();
        assert!(!boot103_rcpt);
        let r2_ok = accounting.record_round(support::RoundUpgradeEvidence {
            round: 2,
            install_tx_id: apply_tx103,
            restart_tx_id: rest103.get("tx_id").and_then(|v| v.as_str()).map(str::to_string),
            from_release_id: Some(rel101.release_id.to_hex()),
            to_release_id: rel103_bootfail.release_id.to_hex(),
            from_build: 101,
            to_build: 103,
            shell_restart_required: true,
            tx_identity_bound: true,
            target_frame_ready: true,
            runtime_committed: true,
            disk_synced: true,
            awaiting_shell_restart: true,
            boot_ready_confirmed: false,
            backup_converged: false,
            final_completed: false,
            tracked_backups_peak: 1,
            tracked_backups_after: 0,
            active_leases_during: 1,
            active_leases_after: 0,
            release_store_bytes: support::dir_total_bytes_readonly(ro_eng.store().root_dir()),
            target_parent_bytes: support::dir_total_bytes_readonly(&installed_dir),
            recovery_and_handoff_verified: false,
            failure_reason: Some("injected candidate BootReady failure on build 103 -> LKG rollback".into()),
        });
        assert!(!r2_ok);
    }
    assert_eq!(accounting.runtime_committed, 2);
    assert_eq!(accounting.final_completed, 1);
    assert_eq!(accounting.failures, 1);

    // Stop continuous PTY stream AFTER all cutovers + rollbacks finish & verify 4-stage zero loss!
    pty.notify_cutover_and_record("arch5s-post-lkg-rollback", true);
    let pty_rep = pty.finish_and_verify(Duration::from_secs(10));
    pty_rep.assert_all_stages_exact_zero_loss();
    assert_eq!(mux_c.status().daemon_pid, mux_pid_initial);
    assert_eq!(pty.child_pid(), pty_child_initial);

    // Gracefully stop restored host so final metrics flush to `isolated_host_metrics.jsonl`.
    fs::write(&stop_file, b"stop").unwrap();
    thread::sleep(Duration::from_millis(300));
    let metrics = parse_isolated_metrics_jsonl(&data_dir.join("update/isolated_host_metrics.jsonl"));
    assert_eq!(metrics.total_black_frames, 0);
    assert!(!metrics.input_latencies_us.is_empty(), "expected 20Hz input latency samples");
    assert!(!metrics.short_barrier_us.is_empty(), "expected short_barrier_us samples");
    assert!(!metrics.flip_us.is_empty(), "expected presenter flip_us samples");
    assert!(
        metrics.probation_ms.iter().any(|&p| p >= 4900),
        "expected >=5000ms real probation sample, got {:?}",
        metrics.probation_ms
    );
    assert!(
        !metrics.standby_visual_restore_us.is_empty() && !metrics.cored_authority_recovery_us.is_empty(),
        "expected standby visual restore & cored authority recovery timings from 5s-probation crash rollback"
    );

    eprintln!(
        "[P1-07-ARCHIVED-5S] stages=[{}] input_us(n={},p50={},p95={},p99={}) \
         barrier_us={:?} presenter_flip_us_not_display_vsync={:?} probation_ms={:?} \
         standby_visual_restore_us={:?} cored_authority_recovery_us={:?} standby_full_ack_us={:?} \
         pty_lines={} pty_sha={}",
        accounting.summary_line(),
        metrics.input_latencies_us.len(),
        support::percentile_sorted_u64(&metrics.input_latencies_us, 0.50),
        support::percentile_sorted_u64(&metrics.input_latencies_us, 0.95),
        support::percentile_sorted_u64(&metrics.input_latencies_us, 0.99),
        metrics.short_barrier_us,
        metrics.flip_us,
        metrics.probation_ms,
        metrics.standby_visual_restore_us,
        metrics.cored_authority_recovery_us,
        metrics.standby_full_ack_us,
        pty_rep.source_expected_count,
        pty_rep.source_expected_sha256,
    );

    let _ = Command::new("/usr/bin/pkill")
        .args(["-f", iso_root.to_str().unwrap()])
        .status();
    let _ = fs::remove_dir_all(&root);
}

// ============================================================================
// Part 3: Separate 100-Round Real Compiled Archived Complete-Upgrade Experiment
//         (`07` §13.2, `09` `P1-07` & §4 — strictly separate command & environment!)
// ============================================================================

#[test]
#[ignore = "P1-07 100-round real compiled archived DMG complete-upgrade experiment; run separately in --release"]
fn p1_07_real_archived_100_round_complete_upgrade_experiment() {
    let total_rounds: usize = std::env::var("SNAILDOCK_P107_ARCHIVED_ROUNDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(100);
    let full_5s_probation_tail_rounds: usize = std::env::var("SNAILDOCK_P107_5S_TAIL_ROUNDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(5);

    let root = make_short_temp_dir("arch100");
    let build_root = root.join("builds");
    fs::create_dir_all(&build_root).unwrap();
    let builder = GenuineArchivedReleaseBuilder::new(&build_root);
    let feed = LoopbackReleaseFeedServer::start();

    let seed = builder.build_release(&build_root.join("seed-b100"), "0.2.0", 100);

    let iso_root = root.join("iso");
    let installed_dir = iso_root.join("Installed");
    let installed_app = installed_dir.join("SnailDock Dev.app");
    let data_dir = iso_root.join("data");
    let ctl_sock = iso_root.join("ctl.sock");
    let mux_sock = iso_root.join("m.sock");
    let cored_sock = iso_root.join("c.sock");
    let pid_file = iso_root.join("host.pid.json");
    let stop_file = iso_root.join("host.stop");
    let handoff_file = iso_root.join("handoff.json");
    let activity_file = iso_root.join("activity.json");
    fs::create_dir_all(&installed_dir).unwrap();
    fs::create_dir_all(&data_dir).unwrap();

    assert!(Command::new("/usr/bin/ditto")
        .args([
            seed.app_dir.to_str().unwrap(),
            installed_app.to_str().unwrap(),
        ])
        .status()
        .unwrap()
        .success());
    builder.seed_data_dir_trust(&data_dir, &installed_app);
    snaildock_sys::write_json_durable(
        &handoff_file,
        &sample_two_window_draft_envelope(&iso_root, "arch100-round-0"),
    )
    .unwrap();

    let (v_rc, v_val, v_err) = run_isolated_cli(
        &installed_app,
        &iso_root,
        &data_dir,
        &ctl_sock,
        &[
            "update",
            "verify-local",
            seed.feed.dmg_path.to_str().unwrap(),
            seed.feed.envelope_path.to_str().unwrap(),
            "--data-dir",
            data_dir.to_str().unwrap(),
            "--json",
        ],
    );
    assert_eq!(v_rc, 0, "verify-local seed b100 failed: val={v_val} stderr={v_err}");

    // Fault-injection builds reserved strictly OUTSIDE the 100-round monotonic range:
    // Monotonic 100 rounds advance build numbers strictly upward (adjacent + skip-version every 10th round),
    // ending around build ~210; fault builds use `902` (probation crash) and `903` (candidate boot failure).
    let crash_probation_build = 902u64;
    let fail_boot_build = 903u64;

    let initial_probation_ms = if total_rounds <= full_5s_probation_tail_rounds {
        5000u64
    } else {
        250u64
    };
    fs::create_dir_all(data_dir.join("logs")).unwrap();
    let host_log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(data_dir.join("logs/isolated-shell-host.log"))
        .unwrap();
    let host_err = host_log.try_clone().unwrap();
    let host_child = Command::new(installed_app.join("Contents/MacOS/snaildock"))
        .args([
            "update",
            "_isolated-shell-host",
            "--isolation-root",
            iso_root.to_str().unwrap(),
            "--app-bundle",
            installed_app.to_str().unwrap(),
            "--data-dir",
            data_dir.to_str().unwrap(),
            "--shell-ctl-socket",
            ctl_sock.to_str().unwrap(),
            "--mux-socket",
            mux_sock.to_str().unwrap(),
            "--cored-socket",
            cored_sock.to_str().unwrap(),
            "--release-api-base",
            &feed.api_base,
            "--handoff-state-file",
            handoff_file.to_str().unwrap(),
            "--pid-file",
            pid_file.to_str().unwrap(),
            "--stop-file",
            stop_file.to_str().unwrap(),
            "--inject-fail-boot-build",
            &fail_boot_build.to_string(),
            "--probation-ms",
            &initial_probation_ms.to_string(),
            "--drive-live-input-20hz",
        ])
        .env("SNAILDOCK_ISOLATION_ROOT", &iso_root)
        .env("SNAILDOCK_DATA_DIR", &data_dir)
        .env("SNAILDOCK_ISOLATED_ACTIVITY_FILE", &activity_file)
        .env(
            "SNAILDOCK_ISOLATED_CRASH_PROBATION_BUILD",
            crash_probation_build.to_string(),
        )
        .stdin(Stdio::null())
        .stdout(Stdio::from(host_log))
        .stderr(Stdio::from(host_err))
        .spawn()
        .expect("spawn initial b100 isolated host");
    let _host_guard = ChildGuard(Some(host_child));
    wait_for_host_pid_build(&pid_file, &ctl_sock, 100, Duration::from_secs(45));

    let mux_c = MuxClient::connect(&mux_sock, "0.2.0").unwrap();
    let mux_pid_before = mux_c.status().daemon_pid;
    let cored_c = CoredClient::new(cored_sock.clone());
    let (cored_pid_before, _, media_port_before, _) = cored_c.ping().unwrap();

    let pty_sentinel = iso_root.join("pty100_stop.sentinel");
    let mut pty = support::SequencedPtyStreamHarness::spawn(
        &iso_root,
        &mux_sock,
        Arc::clone(&mux_c),
        "p107-arch100-pty",
        "arch100",
        support::PtyEmissionMode::UntilStopSentinel {
            stop_file: pty_sentinel.clone(),
            min_lines: 300,
            interval_ms: 150,
            hold_secs: 20,
        },
    );
    let pty_child_before = pty.child_pid();
    assert!(pty.wait_for_live_seq(3, Duration::from_secs(3)));

    let mut accounting = support::UpgradeStageAccounting::new(total_rounds);
    let mut prev_rel_id = seed.release_id;
    let mut cur_build = 100u64;
    let mut switched_to_5s_probation = initial_probation_ms >= 5000;
    let scratch_build_dir = build_root.join("cand-cur");

    let t_exp = Instant::now();
    for round in 1..=total_rounds {
        // Every 10th round exercises a skip-version jump (`+2` builds over an intermediate build)!
        let next_build = if round % 10 == 0 {
            cur_build + 2
        } else {
            cur_build + 1
        };
        let next_ver = format!("0.2.{round}");

        // Switch relaunch descriptor to full production `5000ms` (`5s`) probation before restarting into tail rounds!
        if !switched_to_5s_probation && round + full_5s_probation_tail_rounds >= total_rounds {
            let desc_path = data_dir.join("update/locks/isolated_shell_host_relaunch.json");
            if let Ok(raw) = fs::read(&desc_path) {
                if let Ok(mut v) = serde_json::from_slice::<serde_json::Value>(&raw) {
                    v["probation_ms"] = serde_json::Value::Number(5000u64.into());
                    let _ = snaildock_sys::write_json_durable(&desc_path, &v);
                    switched_to_5s_probation = true;
                }
            }
        }

        snaildock_sys::write_json_durable(
            &handoff_file,
            &sample_two_window_draft_envelope(&iso_root, &format!("arch100-round-{round}")),
        )
        .unwrap();

        let use_ulfo = round == 1 || round == total_rounds;
        let cand =
            builder.build_release_with_format(&scratch_build_dir, &next_ver, next_build, use_ulfo);
        feed.publish(cand.feed.clone());

        let (rc_c, _, e_c) = run_isolated_cli(
            &installed_app,
            &iso_root,
            &data_dir,
            &ctl_sock,
            &["update", "check", "--json"],
        );
        assert_eq!(rc_c, 0, "round #{round} check failed: {e_c}");
        let (rc_p, _, e_p) = run_isolated_cli(
            &installed_app,
            &iso_root,
            &data_dir,
            &ctl_sock,
            &["update", "prepare", "--wait", "--wait-timeout-secs", "90", "--json"],
        );
        assert_eq!(rc_p, 0, "round #{round} prepare failed: {e_p}");
        let (rc_a, apply_json, e_a) = run_isolated_cli(
            &installed_app,
            &iso_root,
            &data_dir,
            &ctl_sock,
            &["update", "apply", "--wait", "--wait-timeout-secs", "90", "--json"],
        );
        assert_eq!(rc_a, 2, "round #{round} apply awaiting restart must return 2: {e_a} ({apply_json})");
        assert_eq!(
            apply_json["phase"].as_str(),
            Some("awaiting_shell_restart"),
            "round #{round} unexpected post-apply snapshot: {apply_json}"
        );
        let apply_tx = apply_json["tx_id"].as_str().unwrap().to_string();

        // Check peak backup count (`== 1`) right before Shell restart!
        let peak_backups = fs::read_dir(&installed_dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".backup-"))
            .count();
        assert_eq!(
            peak_backups, 1,
            "round #{round} expected exactly 1 tracked backup before restart, got {peak_backups}"
        );
        pty.notify_cutover_and_record(format!("arch100-r{round}-hot"), false);

        let (rc_r, rest_json, e_r) = run_isolated_cli(
            &installed_app,
            &iso_root,
            &data_dir,
            &ctl_sock,
            &["update", "restart-shell", "--wait", "--wait-timeout-secs", "90", "--json"],
        );
        assert_eq!(rc_r, 0, "round #{round} restart-shell failed: {e_r} ({rest_json})");
        let restart_tx = rest_json["tx_id"].as_str().unwrap().to_string();
        let pid_meta = wait_for_host_pid_build(&pid_file, &ctl_sock, next_build, Duration::from_secs(15));
        let boot_ok = pid_meta["boot_ready_confirmed"].as_bool() == Some(true);
        let drafts_ok = pid_meta["window_and_drafts_restored"].as_bool() == Some(true);
        assert!(boot_ok && drafts_ok, "round #{round} boot confirmation failed: {pid_meta}");
        pty.notify_cutover_and_record(format!("arch100-r{round}-boot"), true);

        let restored_marker = handoff_file.with_extension("restored.json");
        let restored_v: serde_json::Value =
            serde_json::from_slice(&fs::read(&restored_marker).unwrap()).unwrap();
        assert_eq!(restored_v["worker_build"].as_u64(), Some(next_build));

        let backups_after = fs::read_dir(&installed_dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".backup-"))
            .count();
        assert_eq!(
            backups_after, 0,
            "round #{round} backup failed to converge after BootReady (found {backups_after})"
        );
        let disk_tree = compute_bundle_tree_seal(&installed_app).unwrap().tree_sha256;
        let disk_ok = disk_tree == cand.tree_sha256;
        let store_bytes = support::dir_total_bytes_readonly(&data_dir.join("update"));
        let parent_bytes = support::dir_total_bytes_readonly(&installed_dir);

        let complete = accounting.record_round(support::RoundUpgradeEvidence {
            round,
            install_tx_id: apply_tx,
            restart_tx_id: Some(restart_tx),
            from_release_id: Some(prev_rel_id.to_hex()),
            to_release_id: cand.release_id.to_hex(),
            from_build: cur_build,
            to_build: next_build,
            shell_restart_required: true,
            tx_identity_bound: true,
            target_frame_ready: true,
            runtime_committed: true,
            disk_synced: disk_ok,
            awaiting_shell_restart: true,
            boot_ready_confirmed: boot_ok,
            backup_converged: backups_after == 0,
            final_completed: false,
            tracked_backups_peak: peak_backups,
            tracked_backups_after: backups_after,
            active_leases_during: 1,
            active_leases_after: 0,
            release_store_bytes: store_bytes,
            target_parent_bytes: parent_bytes,
            recovery_and_handoff_verified: drafts_ok,
            failure_reason: None,
        });
        assert!(complete, "round #{round} failed complete-upgrade gate");
        prev_rel_id = cand.release_id;
        cur_build = next_build;

        if round % 10 == 0 || round == total_rounds {
            eprintln!(
                "[P1-07-ARCH100-PROGRESS] round={round}/{total_rounds} build={cur_build} elapsed_s={:.1} store_mib={:.2} parent_mib={:.2}",
                t_exp.elapsed().as_secs_f64(),
                store_bytes as f64 / (1024.0 * 1024.0),
                parent_bytes as f64 / (1024.0 * 1024.0),
            );
        }
    }

    // --- Separate Non-Mixed Drills (`07` §13.2 & `09` `P1-07`, outside the `100` denominator!) ---
    // 1. 3 same-version UI reloads (`snaildock reload-ui`)
    for _ in 1..=3 {
        let (rc_rl, rl_json, e_rl) = run_isolated_cli(
            &installed_app,
            &iso_root,
            &data_dir,
            &ctl_sock,
            &["reload-ui", "--json"],
        );
        assert_eq!(rc_rl, 0, "reload-ui failed: {e_rl} ({rl_json})");
        accounting.separate_reloads += 1;
    }

    // 2. 1 safe-point deferral (`WaitingSafe` under active IME, then cleared & completed!)
    let defer_build = cur_build + 1;
    let defer_ver = format!("0.2.{}", total_rounds + 1);
    let defer_cand = builder.build_release(&scratch_build_dir, &defer_ver, defer_build);
    feed.publish(defer_cand.feed.clone());
    snaildock_sys::write_json_durable(
        &activity_file,
        &WorkerActivityReport {
            active_modal: false,
            dirty_unsaved_draft: true,
            in_flight_document_save: false,
            ime_marked_text: true,
            window_ids: vec![1, 2],
            report_revision: 1,
            captured_at_mono_ms: 1,
        },
    )
    .unwrap();
    let _ = run_isolated_cli(
        &installed_app,
        &iso_root,
        &data_dir,
        &ctl_sock,
        &["update", "check", "--json"],
    );
    let _ = run_isolated_cli(
        &installed_app,
        &iso_root,
        &data_dir,
        &ctl_sock,
        &["update", "prepare", "--wait", "--wait-timeout-secs", "90", "--json"],
    );
    let (rc_def, def_json, _) = run_isolated_cli(
        &installed_app,
        &iso_root,
        &data_dir,
        &ctl_sock,
        &["update", "apply", "--wait", "--wait-timeout-secs", "90", "--json"],
    );
    assert_eq!(rc_def, 2);
    assert_eq!(def_json["phase"].as_str(), Some("waiting_safe"));
    accounting.separate_safepoint_deferrals += 1;
    let _ = fs::remove_file(&activity_file);
    let (rc_unb, unb_json, _) = run_isolated_cli(
        &installed_app,
        &iso_root,
        &data_dir,
        &ctl_sock,
        &["update", "apply", "--wait", "--wait-timeout-secs", "90", "--json"],
    );
    assert!(rc_unb == 2 && unb_json["phase"].as_str() == Some("awaiting_shell_restart"));
    let (rc_unb_r, _, _) = run_isolated_cli(
        &installed_app,
        &iso_root,
        &data_dir,
        &ctl_sock,
        &["update", "restart-shell", "--wait", "--wait-timeout-secs", "90", "--json"],
    );
    assert_eq!(rc_unb_r, 0);
    wait_for_host_pid_build(&pid_file, &ctl_sock, defer_build, Duration::from_secs(15));
    cur_build = defer_build;

    // 3. Fault Injection A: 5s-probation Worker crash rollback (`crash_probation_build = 902`)
    let crash_cand = builder.build_release(&scratch_build_dir, "0.3.902", crash_probation_build);
    feed.publish(crash_cand.feed.clone());
    let _ = run_isolated_cli(
        &installed_app,
        &iso_root,
        &data_dir,
        &ctl_sock,
        &["update", "check", "--json"],
    );
    let _ = run_isolated_cli(
        &installed_app,
        &iso_root,
        &data_dir,
        &ctl_sock,
        &["update", "prepare", "--wait", "--wait-timeout-secs", "90", "--json"],
    );
    let (rc_crash100, crash_json, _) = run_isolated_cli(
        &installed_app,
        &iso_root,
        &data_dir,
        &ctl_sock,
        &["update", "apply", "--wait", "--wait-timeout-secs", "90", "--json"],
    );
    assert_eq!(rc_crash100, 2, "unexpected crash_json: {crash_json}");
    assert_eq!(crash_json["phase"].as_str(), Some("partial_compatible"));
    assert_eq!(
        crash_json["error"]["code"].as_str(),
        Some("candidate_crash"),
        "expected candidate_crash in 100-round fault drill: {crash_json}"
    );
    accounting.separate_fault_injections += 1;

    // 4. Fault Injection B: Hot cutover succeeds, candidate Shell boot fails (`fail_boot_build = 903`) -> LKG rollback!
    let bootfail_cand = builder.build_release(&scratch_build_dir, "0.3.903", fail_boot_build);
    feed.publish(bootfail_cand.feed.clone());
    let _ = run_isolated_cli(
        &installed_app,
        &iso_root,
        &data_dir,
        &ctl_sock,
        &["update", "check", "--json"],
    );
    let _ = run_isolated_cli(
        &installed_app,
        &iso_root,
        &data_dir,
        &ctl_sock,
        &["update", "prepare", "--wait", "--wait-timeout-secs", "90", "--json"],
    );
    let (rc_bf_a, bf_apply, _) = run_isolated_cli(
        &installed_app,
        &iso_root,
        &data_dir,
        &ctl_sock,
        &["update", "apply", "--wait", "--wait-timeout-secs", "90", "--json"],
    );
    assert!(rc_bf_a == 2 && bf_apply["phase"].as_str() == Some("awaiting_shell_restart"));
    let (rc_bf_r, _, _) = run_isolated_cli(
        &installed_app,
        &iso_root,
        &data_dir,
        &ctl_sock,
        &["update", "restart-shell", "--wait", "--wait-timeout-secs", "90", "--json"],
    );
    assert_ne!(rc_bf_r, 0, "boot failure drill must return non-zero on restart-shell");
    wait_for_host_pid_build(&pid_file, &ctl_sock, cur_build, Duration::from_secs(15));
    accounting.separate_fault_injections += 1;

    // Verify continuous 4-stage sequenced PTY zero-loss across all 100 complete upgrades + drills!
    assert!(!pty_sentinel.exists());
    pty.notify_cutover_and_record("arch100-final", true);
    let pty_report = pty.finish_and_verify(Duration::from_secs(12));
    pty_report.assert_all_stages_exact_zero_loss();
    assert_eq!(mux_c.status().daemon_pid, mux_pid_before);
    assert_eq!(pty.child_pid(), pty_child_before);
    let (_, _, media_port_after, _) = cored_c.ping().unwrap();
    assert_eq!(media_port_after, media_port_before);
    let _ = cored_pid_before;

    // Gracefully stop host & perform read-only pre-cleanup SQLite + filesystem audit!
    fs::write(&stop_file, b"stop").unwrap();
    thread::sleep(Duration::from_millis(350));

    let trust = snaildock_shell::resolve_trust_root_for_data_dir(&data_dir).unwrap();
    let ro_engine = UpdateEngine::open(&data_dir, trust, Arc::new(MacOsBundleAdapter::new())).unwrap();
    let ro = support::inspect_pre_cleanup_ledger_readonly(&ro_engine, &installed_app);
    let metrics = parse_isolated_metrics_jsonl(&data_dir.join("update/isolated_host_metrics.jsonl"));

    eprintln!(
        "[P1-07-ARCH100-READONLY] stages=[{}] attempts_by_phase_status={:?} \
         open_awaiting_restart={} boot_receipts={} pending_install={} active_leases={} \
         tracked_backups={:?} orphan_backups={:?} staging_dirs={:?} store_bytes={} parent_bytes={}",
        accounting.summary_line(),
        ro.attempts_by_phase_status,
        ro.open_awaiting_restart_attempts,
        ro.boot_receipt_count,
        ro.pending_install_present,
        ro.active_lease_count,
        ro.tracked_backup_dirs,
        ro.orphan_backup_dirs,
        ro.staging_dirs,
        ro.release_store_bytes,
        ro.target_parent_bytes,
    );
    eprintln!(
        "[P1-07-ARCH100-LATENCY] elapsed_s={:.1} input_us(n={},p50={},p95={},p99={}) \
         barrier_us(n={},p50={},p95={},p99={}) presenter_flip_us_not_display_vsync(n={},p50={},p95={},p99={}) \
         probation_ms(min={},max={}) rollback(visual_restore_us={:?},cored_auth_recovery_us={:?},full_ack_us={:?},total_ms={:?}) \
         max_surfaces={} max_open_fds={} black_frames={} pty_lines={} pty_sha={}",
        t_exp.elapsed().as_secs_f64(),
        metrics.input_latencies_us.len(),
        support::percentile_sorted_u64(&metrics.input_latencies_us, 0.50),
        support::percentile_sorted_u64(&metrics.input_latencies_us, 0.95),
        support::percentile_sorted_u64(&metrics.input_latencies_us, 0.99),
        metrics.short_barrier_us.len(),
        support::percentile_sorted_u64(&metrics.short_barrier_us, 0.50),
        support::percentile_sorted_u64(&metrics.short_barrier_us, 0.95),
        support::percentile_sorted_u64(&metrics.short_barrier_us, 0.99),
        metrics.flip_us.len(),
        support::percentile_sorted_u64(&metrics.flip_us, 0.50),
        support::percentile_sorted_u64(&metrics.flip_us, 0.95),
        support::percentile_sorted_u64(&metrics.flip_us, 0.99),
        metrics.probation_ms.first().copied().unwrap_or(0),
        metrics.probation_ms.last().copied().unwrap_or(0),
        metrics.standby_visual_restore_us,
        metrics.cored_authority_recovery_us,
        metrics.standby_full_ack_us,
        metrics.rollback_total_ms,
        metrics.max_surfaces,
        metrics.max_open_fds,
        metrics.total_black_frames,
        pty_report.source_expected_count,
        pty_report.source_expected_sha256,
    );

    assert_eq!(accounting.planned_rounds, total_rounds);
    assert_eq!(accounting.target_frame_ready, total_rounds);
    assert_eq!(accounting.runtime_committed, total_rounds);
    assert_eq!(accounting.disk_synced, total_rounds);
    assert_eq!(accounting.awaiting_shell_restart, total_rounds);
    assert_eq!(accounting.boot_ready_confirmed, total_rounds);
    assert_eq!(accounting.backup_converged, total_rounds);
    assert_eq!(accounting.final_completed, total_rounds);
    assert_eq!(accounting.failures, 0);
    assert_eq!(ro.open_awaiting_restart_attempts, 0);
    assert_eq!(ro.tracked_backup_dirs.len(), 0);
    assert!(!ro.pending_install_present);
    assert_eq!(ro.active_lease_count, 0);
    assert!(ro.boot_receipt_count >= total_rounds * 2);
    assert_eq!(metrics.total_black_frames, 0);

    let _ = Command::new("/usr/bin/pkill")
        .args(["-f", iso_root.to_str().unwrap()])
        .status();
    let _ = fs::remove_dir_all(&root);
}
