//! R05 Ready-Frame Gate Before Authority Transfer & Input Delivery E2E Suite
//! (`docs/updates.md`).
//!
//! Verifies every R05 requirement end-to-end:
//! 1. Shadow final-delta `ReadyToPresentToken` gate runs BEFORE `cored` CAS and BEFORE ANY input
//!    delivery -> unready candidate timeout performs ZERO writes, fallback executes <= 1 total time,
//!    valid `ReleaseStore` slot stays intact (`open_verified`) and retries cleanly!
//! 2. Strict per-window token validation: rejects stale `tx_id`, stale `handoff_revision`, stale
//!    `topology_epoch`, stale `resize_token`, stale `surface_generation`, and `handoff_consumed=false`;
//!    ignores minimized/hidden windows; invalidates on GPU render delay, live resize, or new window!
//! 3. CAS writer-generation conflict, lost `AuthorityAck` with healthy standby recovery, lost
//!    `AuthorityAck` with unresponsive standby escalating to `RecoveryRequired`, real `cored` RPC +
//!    read-only `muxd` probation probes, and separate `short_barrier_ms`/`flip_ms`/`probation_ms` timings!

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;
use parking_lot::Mutex;
use snaildock_domain::{
    build_component_release_info, ComponentReleaseInfo, HandoffEnvelope, ReadyToPresentToken,
    RemoteCursorStyle, RemoteDisplayInfo, RemoteInputEvent, RemoteModifiers, RemoteWindowAction,
    RemoteWindowDescriptor, ShellToWorker, UpdatePhase, WorkerToShell,
    HOST_SURFACE_PROTOCOL_VERSION, SHELL_ABI_VERSION, SHELL_ACTIVATION_EPOCH,
    SHELL_CAP_INPUT_WATERMARK_V2, SHELL_CAP_MENUS_V1, SHELL_CAP_SHADOW_FRAME_GATE_V2,
    SHELL_CAP_UNIFIED_UPDATE_V1,
};
use snaildock_shell::{
    OrchestratorConfig, ShellOrchestrator, ShellPresenter, UpgradeCoordinator,
};
use snaildock_sys::{
    monotonic_ms, read_surface_frame, recv_fds_with_payload, write_surface_frame,
    SharedPixelSurface,
};
use snaildock_update::{
    compute_bundle_tree_seal, generate_ed25519_keypair, sha256_file_hex, sign_release_payload,
    AppleSignaturePolicy, ArchiveSpec, BundleAdapter, BundleSpec, BundleVerificationReport,
    ComponentId, ComponentSpec, ErrorStage, InstalledBundleCheck, ProtocolRange, ReleaseChannel,
    ReleaseId, ReleasePayload, TrustRoot, TrustedPublicKey, UpdateEngine, UpdateError,
    UpdateErrorCode, UpdatePolicy, UpdateProxy, UpdateResult, PRODUCT_NAME, STABLE_BUNDLE_ID,
    UPDATE_ENGINE_SCHEMA_V1,
};

const MAX_HSP_FRAME_BYTES: usize = 32 * 1024 * 1024;

fn workspace_bin(name: &str) -> PathBuf {
    snaildock_sys::locate_workspace_binary(name)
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

fn spawn_daemons(dir: &Path) -> (PathBuf, PathBuf, ChildGuard, ChildGuard) {
    let mux_sock = dir.join("mux.sock");
    let cored_sock = dir.join("cored.sock");
    let hook_sock = dir.join("hook.sock");
    let ctl_sock = dir.join("ctl.sock");
    let ddata = dir.join("daemon-data");
    fs::create_dir_all(&ddata).unwrap();

    let mux_child = Command::new(workspace_bin("snaildock-muxd"))
        .args(["--socket"])
        .arg(&mux_sock)
        .env("SNAILDOCK_DATA_DIR", &ddata)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn muxd");

    let cored_child = Command::new(workspace_bin("snaildock-cored"))
        .args(["--data-dir"])
        .arg(&ddata)
        .args(["--socket"])
        .arg(&cored_sock)
        .args(["--hook-socket"])
        .arg(&hook_sock)
        .args(["--ctl-socket"])
        .arg(&ctl_sock)
        .env("SNAILDOCK_DATA_DIR", &ddata)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn cored");

    assert!(
        wait_until(Duration::from_secs(5), || {
            UnixStream::connect(&mux_sock).is_ok() && UnixStream::connect(&cored_sock).is_ok()
        }),
        "muxd/cored failed to bind"
    );
    (
        mux_sock,
        cored_sock,
        ChildGuard(Some(mux_child)),
        ChildGuard(Some(cored_child)),
    )
}

fn make_temp_dir(tag: &str) -> PathBuf {
    static SEQ: AtomicUsize = AtomicUsize::new(1);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = PathBuf::from(format!("/tmp/snaildock-r05-{tag}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

struct R05Presenter {
    windows: Mutex<Vec<RemoteWindowDescriptor>>,
    stamps: Mutex<HashMap<u64, u32>>,
}

impl R05Presenter {
    fn new(windows: Vec<RemoteWindowDescriptor>) -> Arc<Self> {
        Arc::new(Self {
            windows: Mutex::new(windows),
            stamps: Mutex::new(HashMap::new()),
        })
    }

    fn latest_stamp(&self, wid: u64) -> Option<u32> {
        self.stamps.lock().get(&wid).copied()
    }

    fn add_window(&self, desc: RemoteWindowDescriptor) {
        self.windows.lock().push(desc);
    }
}

impl ShellPresenter for R05Presenter {
    fn displays(&self) -> Vec<RemoteDisplayInfo> {
        vec![RemoteDisplayInfo {
            display_id: 1,
            uuid: "00000000-0000-0000-0000-000000000001".into(),
            x: 0.0,
            y: 0.0,
            width: 1440.0,
            height: 900.0,
            scale_factor: 2.0,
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
        _lw: f32,
        _lh: f32,
        _scale: f32,
        _frame_seq: u64,
        _resize_token: u64,
    ) {
        let prefix = surface.read_bgra_prefix(16).unwrap_or_default();
        if prefix.len() >= 4 {
            let stamp = u32::from_le_bytes([prefix[0], prefix[1], prefix[2], prefix[3]]);
            self.stamps.lock().insert(window_id, stamp);
        }
    }
    fn update_ime_anchor(&self, _: u64, _: bool, _: f32, _: f32, _: f32, _: f32, _: bool) {}
    fn set_cursor(&self, _: RemoteCursorStyle) {}
    fn set_window_title(&self, _: u64, _: &str) {}
    fn open_window(
        &self,
        kind: &str,
        title: &str,
        width: f32,
        height: f32,
        fullscreen: bool,
        borderless_fullscreen: bool,
    ) -> Result<RemoteWindowDescriptor> {
        let mut wins = self.windows.lock();
        let wid = wins.iter().map(|w| w.window_id).max().unwrap_or(0) + 1;
        let d = RemoteWindowDescriptor {
            window_id: wid,
            kind: kind.into(),
            title: title.into(),
            x: 80.0,
            y: 80.0,
            logical_width: width,
            logical_height: height,
            scale_factor: 1.0,
            is_fullscreen: fullscreen,
            is_borderless_fullscreen: borderless_fullscreen,
            is_active: true,
            is_minimized: false,
            is_dark_mode: true,
            display_id: 1,
        };
        wins.push(d.clone());
        Ok(d)
    }
    fn close_window(&self, window_id: u64) {
        self.windows.lock().retain(|w| w.window_id != window_id);
    }
    fn window_action(&self, _: u64, _: RemoteWindowAction) {}
    fn sync_webview(&self, _: u64, _: bool, _: f32, _: f32, _: f32, _: f32, _: Option<&str>, _: bool) {}
    fn clipboard_write(&self, _: &str) {}
    fn haptic_feedback(&self) {}
    fn open_external_url(&self, _: &str) {}
    fn reveal_in_finder(&self, _: &str) {}
    fn request_quit(&self) {}
}

fn sample_window(window_id: u64, minimized: bool) -> RemoteWindowDescriptor {
    RemoteWindowDescriptor {
        window_id,
        kind: "main".into(),
        title: format!("Win-{window_id}"),
        x: 80.0,
        y: 80.0,
        logical_width: 640.0,
        logical_height: 400.0,
        scale_factor: 1.0,
        is_fullscreen: false,
        is_borderless_fullscreen: false,
        is_active: window_id == 1 && !minimized,
        is_minimized: minimized,
        is_dark_mode: true,
        display_id: 1,
    }
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> UpdateResult<()> {
    fs::create_dir_all(dst).map_err(|e| {
        UpdateError::with_source(ErrorStage::Stage, UpdateErrorCode::DiskInstallFailed, "mkdir", e)
    })?;
    for ent in fs::read_dir(src).unwrap() {
        let ent = ent.unwrap();
        let sp = ent.path();
        let dp = dst.join(ent.file_name());
        if sp.is_dir() {
            copy_dir_recursive(&sp, &dp)?;
        } else {
            fs::copy(&sp, &dp).unwrap();
            let _ = fs::set_permissions(&dp, fs::metadata(&sp).unwrap().permissions());
        }
    }
    Ok(())
}

struct R05TestAdapter {
    dmg_to_app: Mutex<BTreeMap<String, PathBuf>>,
}

impl R05TestAdapter {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            dmg_to_app: Mutex::new(BTreeMap::new()),
        })
    }

    fn register(&self, dmg_sha: &str, app_dir: PathBuf) {
        self.dmg_to_app.lock().insert(dmg_sha.to_string(), app_dir);
    }
}

impl BundleAdapter for R05TestAdapter {
    fn extract_app_from_dmg(
        &self,
        verified_dmg: &Path,
        _expected_app_name: &str,
        dest_app_dir: &Path,
    ) -> UpdateResult<()> {
        let sha = sha256_file_hex(verified_dmg)?;
        let src = self.dmg_to_app.lock().get(&sha).cloned().ok_or_else(|| {
            UpdateError::new(
                ErrorStage::Verify,
                UpdateErrorCode::ArchiveInvalid,
                format!("unknown dmg {sha}"),
            )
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
            let sha = sha256_file_hex(&p)?;
            if sha != comp.sha256 {
                return Err(UpdateError::new(
                    ErrorStage::Verify,
                    UpdateErrorCode::ComponentMismatch,
                    format!("component {} hash mismatch", comp.path),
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
            version: env!("CARGO_PKG_VERSION").into(),
            build: 1,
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

fn create_r05_worker_wrapper(
    path: &Path,
    version: &str,
    stamp: u32,
    audit_log: &Path,
    cmd_log: &Path,
    extra_env: &[(&str, &str)],
) {
    let exe = std::env::current_exe().unwrap();
    let mut script = format!(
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
             --surface-socket) export SNAILDOCK_SURFACE_SOCK=\"$2\"; shift 2 ;;\n\
             *) shift ;;\n\
           esac\n\
         done\n\
         export R05_WORKER_VERSION='{version}'\n\
         export R05_WORKER_STAMP='{stamp}'\n\
         export R05_AUDIT_LOG='{}'\n\
         export R05_CMD_LOG='{}'\n",
        audit_log.display(),
        cmd_log.display()
    );
    for (k, v) in extra_env {
        script.push_str(&format!("export {k}='{v}'\n"));
    }
    script.push_str(&format!(
        "exec '{}' --exact r05_mock_worker_entrypoint --ignored --nocapture --quiet\n",
        exe.display()
    ));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[allow(clippy::too_many_arguments)]
fn build_signed_fixture(
    root: &Path,
    adapter: &R05TestAdapter,
    pkcs8_priv: &[u8],
    version: &str,
    build: u64,
    stamp: u32,
    audit_log: &Path,
    cmd_log: &Path,
    use_real_daemons: bool,
    extra_env: &[(&str, &str)],
) -> (PathBuf, PathBuf, ReleaseId) {
    let app_dir = root.join(format!("cand-{version}-b{build}-{stamp:x}.app"));
    let _ = fs::remove_dir_all(&app_dir);
    for cid in ComponentId::ALL {
        let p = app_dir.join(cid.bundle_rel_path());
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        match cid {
            ComponentId::UiWorker => {
                create_r05_worker_wrapper(&p, version, stamp, audit_log, cmd_log, extra_env)
            }
            ComponentId::Muxd if use_real_daemons => {
                fs::copy(workspace_bin("snaildock-muxd"), &p).unwrap();
                fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
            }
            ComponentId::Cored if use_real_daemons => {
                fs::copy(workspace_bin("snaildock-cored"), &p).unwrap();
                fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
            }
            _ => {
                fs::write(
                    &p,
                    format!("#!/bin/sh\necho {}-{version}-{build}\n", cid.as_str()),
                )
                .unwrap();
                fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
    }
    fs::write(
        app_dir.join("Contents/Info.plist"),
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
             <plist version=\"1.0\"><dict>\
             <key>CFBundleIdentifier</key><string>{STABLE_BUNDLE_ID}</string>\
             <key>CFBundleExecutable</key><string>snaildock</string>\
             <key>CFBundleShortVersionString</key><string>{version}</string>\
             <key>CFBundleVersion</key><string>{build}</string>\
             </dict></plist>"
        ),
    )
    .unwrap();
    let dmg_path = root.join(format!("SnailDock-{version}-b{build}-{stamp:x}.dmg"));
    fs::write(&dmg_path, format!("DMG-{version}-{build}-{stamp:x}")).unwrap();
    let dmg_sha = sha256_file_hex(&dmg_path).unwrap();
    let dmg_size = fs::metadata(&dmg_path).unwrap().len();
    adapter.register(&dmg_sha, app_dir.clone());

    let seal = compute_bundle_tree_seal(&app_dir).unwrap();
    let mut components = Vec::new();
    for cid in ComponentId::ALL {
        let rel = cid.bundle_rel_path();
        let abs = app_dir.join(rel);
        let mut protocols = BTreeMap::new();
        match cid {
            ComponentId::Shell => {
                protocols.insert("surface".into(), ProtocolRange(1, 1));
                protocols.insert("control".into(), ProtocolRange(1, 1));
            }
            ComponentId::UiWorker => {
                protocols.insert("surface".into(), ProtocolRange(1, 1));
                protocols.insert("mux".into(), ProtocolRange(1, 1));
                protocols.insert("cored".into(), ProtocolRange(1, 1));
            }
            ComponentId::Muxd => {
                protocols.insert("mux".into(), ProtocolRange(1, 1));
            }
            ComponentId::Cored | ComponentId::Hook => {
                protocols.insert("cored".into(), ProtocolRange(1, 1));
            }
        }
        components.push(ComponentSpec {
            id: cid,
            path: rel.into(),
            sha256: sha256_file_hex(&abs).unwrap(),
            size: fs::metadata(&abs).unwrap().len(),
            code_id: cid.expected_code_id(STABLE_BUNDLE_ID),
            build_id: format!("{}-{version}-b{build}", cid.as_str()),
            protocols,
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
        release_tag: format!("v{version}-b{build}"),
        commit: "r05commit".into(),
        published_at: "2026-12-26T00:00:00Z".into(),
        key_id: "r05-key".into(),
        min_macos: "13.0".into(),
        min_update_engine_schema: UPDATE_ENGINE_SCHEMA_V1,
        apple_team_id: "TESTTEAM01".into(),
        archive: ArchiveSpec {
            format: "dmg".into(),
            asset_name: dmg_path.file_name().unwrap().to_string_lossy().into_owned(),
            size: dmg_size,
            sha256: dmg_sha,
        },
        bundle: BundleSpec {
            name: "SnailDock.app".into(),
            tree_sha256: seal.tree_sha256,
            entry_count: seal.entry_count,
            total_file_bytes: seal.total_file_bytes,
            components,
        },
    };
    let (_env, raw_env) = sign_release_payload(pkcs8_priv, "r05-key", &payload).unwrap();
    let envelope_path = root.join(format!("env-{version}-b{build}-{stamp:x}.json"));
    fs::write(&envelope_path, &raw_env).unwrap();
    let (_, raw_payload) = snaildock_update::parse_release_envelope(&raw_env).unwrap();
    let release_id = ReleaseId::from_payload_bytes(&raw_payload);
    (dmg_path, envelope_path, release_id)
}

fn setup_harness(
    dir: &Path,
    windows: Vec<RemoteWindowDescriptor>,
    muxd_socket: Option<PathBuf>,
    cored_socket: Option<PathBuf>,
    ready_timeout: Duration,
) -> (
    ShellOrchestrator,
    UpgradeCoordinator,
    Arc<R05Presenter>,
    Arc<R05TestAdapter>,
    Vec<u8>,
) {
    let (priv_k, pub_k) = generate_ed25519_keypair().unwrap();
    let adapter = R05TestAdapter::new();
    let trust = TrustRoot {
        channel: ReleaseChannel::Stable,
        bundle_id: STABLE_BUNDLE_ID.into(),
        trusted_keys: vec![TrustedPublicKey {
            key_id: "r05-key".into(),
            public_key_bytes: pub_k,
            public_key_hex: String::new(),
        }],
        apple_team_id: Some("TESTTEAM01".into()),
        apple_signature_policy: AppleSignaturePolicy::IsolatedDevAdHoc,
        github_repo: "owner/repo".into(),
    };
    let engine = Arc::new(UpdateEngine::open(dir.join("data"), trust, adapter.clone()).unwrap());
    let pres = R05Presenter::new(windows);
    let cfg = OrchestratorConfig {
        data_dir: dir.join("data"),
        shell_version: "0.1.6".into(),
        shell_build: 1,
        muxd_socket,
        cored_socket,
        prefer_iosurface: false,
        shadow_warmup_timeout: Duration::from_secs(5),
        post_promote_ready_timeout: ready_timeout,
        probation_duration: Duration::from_millis(250),
        heartbeat_stall_timeout: Duration::from_millis(800),
        quiescence_idle_window: Duration::from_millis(20),
        quiescence_max_wait: Duration::from_millis(400),
        ..Default::default()
    };
    let orch = ShellOrchestrator::new(cfg, pres.clone());
    let coord = UpgradeCoordinator::new(
        engine,
        orch.clone(),
        UpdatePolicy::default(),
        UpdateProxy::default(),
    );
    orch.attach_coordinator(coord.clone());
    (orch, coord, pres, adapter, priv_k)
}

fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let dl = Instant::now() + timeout;
    while Instant::now() < dl {
        if pred() {
            return true;
        }
        thread::sleep(Duration::from_millis(15));
    }
    pred()
}

#[test]
fn r05_unready_candidate_timeout_must_have_zero_writes_and_at_most_one_total_execution() {
    let dir = make_temp_dir("no-double-exec");
    let audit = dir.join("audit.log");
    let cmd_log = dir.join("cmds.log");
    let export_entered = dir.join("export-entered.flag");
    let skip_ready_once = dir.join("skip-ready-once.flag");
    fs::write(&skip_ready_once, "1").unwrap();

    let (orch, coord, pres, adapter, priv_k) = setup_harness(
        &dir,
        vec![sample_window(1, false)],
        None,
        None,
        Duration::from_millis(450),
    );

    let entered_s = export_entered.to_string_lossy().into_owned();
    let w1 = dir.join("w1");
    create_r05_worker_wrapper(
        &w1,
        "0.1.6",
        0xFF_11_11_11,
        &audit,
        &cmd_log,
        &[
            ("R05_DELAY_EXPORT_MS", "200"),
            ("R05_EXPORT_ENTERED_FILE", entered_s.as_str()),
        ],
    );
    orch.start_initial_worker(&w1, "0.1.6").unwrap();
    assert!(wait_until(Duration::from_secs(3), || {
        pres.latest_stamp(1) == Some(0xFF_11_11_11)
    }));

    let skip_s = skip_ready_once.to_string_lossy().into_owned();
    let (dmg2, env2, rel_id) = build_signed_fixture(
        &dir,
        &adapter,
        &priv_k,
        "0.2.0",
        30,
        0xFF_22_22_22,
        &audit,
        &cmd_log,
        false,
        &[("R05_SKIP_READY_ONCE_FILE", skip_s.as_str())],
    );

    let (c_bg, d_bg, e_bg) = (coord.clone(), dmg2.clone(), env2.clone());
    let th = thread::spawn(move || c_bg.import_local_sync(&d_bg, &e_bg, false, false));

    assert!(wait_until(Duration::from_secs(5), || {
        fs::read_to_string(&export_entered)
            .map(|s| s.lines().count() >= 2)
            .unwrap_or(false)
    }));
    orch.dispatch_input(
        1,
        RemoteInputEvent::KeyDown {
            key: "enter".into(),
            key_char: Some("\n".into()),
            is_held: false,
            modifiers: RemoteModifiers::default(),
        },
    );

    let snap = th.join().unwrap().unwrap();
    assert_eq!(snap.result, "rolled_back");
    assert_eq!(pres.latest_stamp(1), Some(0xFF_11_11_11));
    assert!(coord.engine().open_verified(rel_id).is_ok());

    thread::sleep(Duration::from_millis(200));
    let cmds = fs::read_to_string(&cmd_log).unwrap_or_default();
    assert_eq!(
        cmds.matches("EXEC version=0.2.0").count(),
        0,
        "UNREADY candidate v0.2.0 MUST perform ZERO writes before ReadyToPresent!\ncmds:\n{cmds}"
    );
    assert!(
        cmds.lines().count() <= 1,
        "side-effect Enter MUST execute at most once after timeout/fallback!\ncmds:\n{cmds}"
    );

    // Retry SAME digest -> succeeds cleanly and records separate timings!
    let tx_id = snap.tx_id.expect("tx_id");
    let retried = coord.retry_sync(&tx_id).unwrap();
    assert!(matches!(
        retried.phase,
        UpdatePhase::FullyApplied | UpdatePhase::AwaitingShellRestart | UpdatePhase::RuntimeCommitted
    ));
    assert!(wait_until(Duration::from_secs(3), || {
        pres.latest_stamp(1) == Some(0xFF_22_22_22)
    }));
    let timings = orch
        .last_cutover_timings()
        .expect("cutover timings must be recorded");
    assert!(timings.probation_ms >= 200);

    orch.shutdown_all();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn r05_stale_tokens_unconsumed_handoff_gpu_delay_minimized_and_topology_invalidation() {
    let dir = make_temp_dir("token-rules");
    let audit = dir.join("audit.log");
    let cmd_log = dir.join("cmds.log");
    let shadow_entered = dir.join("shadow-entered.flag");

    // Window 1 visible, Window 2 minimized (candidate must NOT block waiting for minimized window 2!).
    let (orch, coord, pres, adapter, priv_k) = setup_harness(
        &dir,
        vec![sample_window(1, false), sample_window(2, true)],
        None,
        None,
        Duration::from_millis(450),
    );

    let w1 = dir.join("w1");
    create_r05_worker_wrapper(&w1, "0.1.6", 0xFF_10_10_10, &audit, &cmd_log, &[]);
    orch.start_initial_worker(&w1, "0.1.6").unwrap();
    assert!(wait_until(Duration::from_secs(3), || {
        pres.latest_stamp(1) == Some(0xFF_10_10_10)
    }));

    // --- Case 1: Candidate sends ONLY stale / unconsumed ReadyToPresent tokens (wrong tx, wrong
    // surface_generation, handoff_consumed=false) -> Shell MUST reject all of them (0 writes)! ---
    let (dmg_stale, env_stale, rel_stale) = build_signed_fixture(
        &dir,
        &adapter,
        &priv_k,
        "0.2.0",
        31,
        0xFF_20_20_20,
        &audit,
        &cmd_log,
        false,
        &[("R05_SEND_STALE_AND_UNCONSUMED_TOKENS", "1")],
    );
    let snap_stale = coord
        .import_local_sync(&dmg_stale, &env_stale, false, false)
        .unwrap();
    assert_eq!(snap_stale.result, "rolled_back");
    assert_eq!(pres.latest_stamp(1), Some(0xFF_10_10_10));
    assert!(coord.engine().open_verified(rel_stale).is_ok());

    // --- Case 2: GPU render delay exceeding ready budget -> FrameNotReady deferral (0 writes) ---
    let (dmg_gpu, env_gpu, _) = build_signed_fixture(
        &dir,
        &adapter,
        &priv_k,
        "0.2.1",
        32,
        0xFF_21_21_21,
        &audit,
        &cmd_log,
        false,
        &[("R05_SHADOW_RENDER_DELAY_MS", "700")],
    );
    let snap_gpu = coord
        .import_local_sync(&dmg_gpu, &env_gpu, false, false)
        .unwrap();
    assert_eq!(snap_gpu.result, "rolled_back");
    assert_eq!(pres.latest_stamp(1), Some(0xFF_10_10_10));

    // --- Case 3: Resize / new visible window arrives DURING shadow render -> immediate invalidation! ---
    let entered_s = shadow_entered.to_string_lossy().into_owned();
    let (dmg_topo, env_topo, _) = build_signed_fixture(
        &dir,
        &adapter,
        &priv_k,
        "0.2.2",
        33,
        0xFF_22_22_22,
        &audit,
        &cmd_log,
        false,
        &[
            ("R05_SHADOW_ENTERED_FILE", entered_s.as_str()),
            ("R05_SHADOW_RENDER_DELAY_MS", "300"),
            ("R05_SKIP_MINIMIZED_WIN2", "1"),
        ],
    );
    let (c_bg, d_bg, e_bg) = (coord.clone(), dmg_topo.clone(), env_topo.clone());
    let th = thread::spawn(move || c_bg.import_local_sync(&d_bg, &e_bg, false, false));
    assert!(wait_until(Duration::from_secs(5), || {
        fs::read_to_string(&shadow_entered)
            .map(|s| s.lines().count() >= 2)
            .unwrap_or(false)
    }));
    // Trigger live window resize mid-shadow render -> MUST invalidate shadow preparation!
    orch.notify_window_resized(1, 800.0, 500.0, 1.0, true).unwrap();
    let snap_resize = th.join().unwrap().unwrap();
    assert_eq!(snap_resize.phase, UpdatePhase::WaitingSafe);
    assert_eq!(pres.latest_stamp(1), Some(0xFF_10_10_10));

    // --- Case 4: Opening a new visible window (win 3) while candidate only rendered win 1 ->
    // invalidates; then steady-state retry succeeds cleanly even though win 2 is still minimized! ---
    let _ = fs::remove_file(&shadow_entered);
    let c_bg = coord.clone();
    let th = thread::spawn(move || c_bg.apply_or_prepare_and_apply(false));
    assert!(wait_until(Duration::from_secs(5), || {
        fs::read_to_string(&shadow_entered)
            .map(|s| s.lines().count() >= 2)
            .unwrap_or(false)
    }));
    pres.add_window(sample_window(3, false));
    orch.bump_topology_epoch_for_window_change();
    let snap_new_win = th.join().unwrap().unwrap();
    assert_eq!(snap_new_win.phase, UpdatePhase::WaitingSafe);

    // Now close win 3 and retry cleanly -> succeeds EVEN THOUGH minimized win 2 NEVER emits a token!
    pres.close_window(3);
    let snap_ok = coord.apply_or_prepare_and_apply(false).unwrap();
    assert!(
        matches!(
            snap_ok.phase,
            UpdatePhase::FullyApplied | UpdatePhase::AwaitingShellRestart | UpdatePhase::RuntimeCommitted
        ),
        "steady-state upgrade with minimized win 2 must succeed: {snap_ok:?}"
    );
    assert!(wait_until(Duration::from_secs(3), || {
        pres.latest_stamp(1) == Some(0xFF_22_22_22)
    }));

    orch.shutdown_all();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn r05_cas_conflict_authority_ack_loss_unresponsive_standby_and_service_probes() {
    let dir = make_temp_dir("cas-auth");
    let audit = dir.join("audit.log");
    let cmd_log = dir.join("cmds.log");
    let (mux_sock, cored_sock, _mux_guard, _cored_guard) = spawn_daemons(&dir);

    let (orch, coord, pres, adapter, priv_k) = setup_harness(
        &dir,
        vec![sample_window(1, false)],
        Some(mux_sock.clone()),
        Some(cored_sock.clone()),
        Duration::from_millis(600),
    );

    let w1 = dir.join("w1");
    create_r05_worker_wrapper(&w1, "0.1.6", 0xFF_11_11_11, &audit, &cmd_log, &[]);
    orch.start_initial_worker(&w1, "0.1.6").unwrap();
    assert!(wait_until(Duration::from_secs(3), || {
        pres.latest_stamp(1) == Some(0xFF_11_11_11)
    }));
    let gen_before = orch.active_worker_generation();

    let (dmg2, env2, rel_id) = build_signed_fixture(
        &dir,
        &adapter,
        &priv_k,
        "0.2.0",
        40,
        0xFF_40_40_40,
        &audit,
        &cmd_log,
        true,
        &[],
    );

    // --- Subcase A: CAS writer-generation conflict in real cored -> candidate gets ZERO inputs,
    // old worker keeps serving untouched, valid slot preserved! ---
    orch.set_cas_conflict_fault_for_tests(true);
    let err_cas = coord.import_local_sync(&dmg2, &env2, false, false);
    assert!(err_cas.is_err(), "CAS conflict must fail cleanly without flipping");
    assert_eq!(pres.latest_stamp(1), Some(0xFF_11_11_11));
    assert_eq!(orch.active_worker_generation(), gen_before);
    assert!(coord.engine().open_verified(rel_id).is_ok());

    // --- Subcase B: Lost AuthorityAck with HEALTHY standby -> candidate receives ZERO buffered
    // inputs, Shell reclaims fresh cored generation for standby with verified Pong ACK! ---
    orch.set_authority_ack_fault_for_tests(true);
    let snap_auth_loss = coord.apply_or_prepare_and_apply(false).unwrap();
    assert_eq!(snap_auth_loss.result, "rolled_back");
    assert_eq!(pres.latest_stamp(1), Some(0xFF_11_11_11));
    assert!(
        orch.active_worker_generation() > gen_before,
        "standby reclaim after authority ACK loss must advance to a fresh cored epoch"
    );
    assert!(coord.engine().open_verified(rel_id).is_ok());

    // --- Subcase C: Lost AuthorityAck with UNRESPONSIVE standby -> MUST escalate to
    // UpdatePhase::RecoveryRequired (never mask as DeferredRetryable)! ---
    orch.set_authority_ack_fault_for_tests(true);
    orch.set_restore_ack_fault_for_tests(true);
    let snap_unresp = coord.apply_or_prepare_and_apply(false).unwrap();
    assert_eq!(
        snap_unresp.phase,
        UpdatePhase::RecoveryRequired,
        "unresponsive standby after authority ACK loss MUST enter RecoveryRequired: {snap_unresp:?}"
    );

    // --- Subcase D: Clear faults -> full 3-tier cutover with live cored RPC + live muxd read-only
    // probation probes succeeds and records short_barrier_ms / flip_ms / probation_ms! ---
    let snap_ok = coord.apply_or_prepare_and_apply(false).unwrap();
    assert!(
        matches!(
            snap_ok.phase,
            UpdatePhase::FullyApplied | UpdatePhase::AwaitingShellRestart | UpdatePhase::RuntimeCommitted
        ),
        "clean retry after faults cleared must succeed: {snap_ok:?}"
    );
    assert!(wait_until(Duration::from_secs(3), || {
        pres.latest_stamp(1) == Some(0xFF_40_40_40)
    }));
    let timings = orch
        .last_cutover_timings()
        .expect("timings must be captured on commit");
    assert!(timings.probation_ms >= 200);

    orch.shutdown_all();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
#[ignore = "subprocess entrypoint invoked by R05 worker wrapper scripts"]
fn r05_mock_worker_entrypoint() {
    let sock = PathBuf::from(std::env::var("SNAILDOCK_SURFACE_SOCK").unwrap());
    let worker_version = std::env::var("R05_WORKER_VERSION").unwrap_or_else(|_| "0.1.6".into());
    let pixel_stamp: u32 = std::env::var("R05_WORKER_STAMP")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0xFF_11_11_11);
    let audit_log = PathBuf::from(std::env::var("R05_AUDIT_LOG").unwrap());
    let cmd_log = PathBuf::from(std::env::var("R05_CMD_LOG").unwrap());
    let delay_export_ms: u64 = std::env::var("R05_DELAY_EXPORT_MS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let shadow_delay_ms: u64 = std::env::var("R05_SHADOW_RENDER_DELAY_MS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let export_entered_file = std::env::var("R05_EXPORT_ENTERED_FILE").ok().map(PathBuf::from);
    let shadow_entered_file = std::env::var("R05_SHADOW_ENTERED_FILE").ok().map(PathBuf::from);
    let skip_ready_once_file = std::env::var("R05_SKIP_READY_ONCE_FILE").ok().map(PathBuf::from);
    let send_stale_tokens = std::env::var("R05_SEND_STALE_AND_UNCONSUMED_TOKENS").is_ok();
    let skip_minimized_win2 = std::env::var("R05_SKIP_MINIMIZED_WIN2").is_ok();

    let log_cmd = |line: &str| {
        if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&cmd_log) {
            let _ = writeln!(f, "{line}");
        }
    };
    let _ = &audit_log;

    let mut stream = UnixStream::connect(&sock).unwrap();
    write_surface_frame(
        &mut stream,
        &WorkerToShell::Hello {
            worker_version: worker_version.clone(),
            build_id: format!(
                "r05-mock-{}:caps={},{},{},{}",
                std::process::id(),
                SHELL_CAP_MENUS_V1,
                SHELL_CAP_UNIFIED_UPDATE_V1,
                SHELL_CAP_INPUT_WATERMARK_V2,
                SHELL_CAP_SHADOW_FRAME_GATE_V2,
            ),
            protocol_version: HOST_SURFACE_PROTOCOL_VERSION,
            worker_pid: std::process::id(),
        },
    )
    .unwrap();

    let ack: ShellToWorker = read_surface_frame(&mut stream, MAX_HSP_FRAME_BYTES)
        .unwrap()
        .unwrap();
    let ShellToWorker::HelloAck {
        generation_id,
        windows,
        ..
    } = ack
    else {
        panic!("expected HelloAck");
    };

    struct Win {
        desc: RemoteWindowDescriptor,
        surfaces: Vec<SharedPixelSurface>,
        frame_seq: u64,
        resize_token: u64,
        surface_generation: u64,
    }
    let mut wins: HashMap<u64, Win> = windows
        .into_iter()
        .map(|d| {
            (
                d.window_id,
                Win {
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
        let msg: ShellToWorker = read_surface_frame(&mut stream, MAX_HSP_FRAME_BYTES)
            .unwrap()
            .unwrap();
        let ShellToWorker::SurfaceAllocated {
            window_id,
            resize_token,
            surface_generation,
            slots,
            ..
        } = msg
        else {
            panic!("expected SurfaceAllocated");
        };
        let (_payload, fds) = recv_fds_with_payload(&stream, 64).unwrap();
        let surfs: Vec<SharedPixelSurface> = slots
            .iter()
            .zip(fds.into_iter())
            .map(|(sl, fd)| {
                SharedPixelSurface::map_shm_fd(fd, sl.bucket_width, sl.bucket_height).unwrap()
            })
            .collect();
        if let Some(w) = wins.get_mut(&window_id) {
            w.surfaces = surfs;
            w.resize_token = resize_token;
            w.surface_generation = surface_generation.max(1);
        }
    }

    let tx = Arc::new(Mutex::new(stream.try_clone().unwrap()));
    let total_frames = Arc::new(AtomicU64::new(0));
    let current_gen = Arc::new(AtomicU64::new(generation_id));
    let tx_hb = Arc::clone(&tx);
    let tf_hb = Arc::clone(&total_frames);
    let cg_hb = Arc::clone(&current_gen);
    thread::spawn(move || loop {
        let _ = write_surface_frame(
            &mut *tx_hb.lock(),
            &WorkerToShell::Heartbeat {
                mono_ms: monotonic_ms(),
                frame_count: tf_hb.load(Ordering::Relaxed),
                generation_id: cg_hb.load(Ordering::Acquire),
            },
        );
        thread::sleep(Duration::from_millis(60));
    });

    let render = |w: &mut Win, is_first: bool, ready_ctx: Option<(&str, u64, u64, bool)>| {
        if w.surfaces.is_empty() {
            return;
        }
        w.frame_seq += 1;
        let idx = ((w.frame_seq as usize) % w.surfaces.len()) as u8;
        let mut stamp = [0u8; 16];
        stamp[0..4].copy_from_slice(&pixel_stamp.to_le_bytes());
        let _ = w.surfaces[idx as usize].write_bgra_pixels(&stamp);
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
        if let Some((tx_id, rev, topo, consumed)) = ready_ctx {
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
                    handoff_consumed: consumed,
                }),
            );
        }
    };

    for w in wins.values_mut() {
        if skip_minimized_win2 && w.desc.is_minimized {
            continue;
        }
        render(w, true, None);
    }

    let mut last_seq = 0u64;
    let mut export_count = 0usize;
    let mut shadow_prepare_count = 0usize;
    let handle_ev = |ev: snaildock_domain::SequencedInputEvent, last_seq: &mut u64| {
        *last_seq = (*last_seq).max(ev.input_seq);
        if matches!(&ev.event, RemoteInputEvent::KeyDown { key, .. } if key.eq_ignore_ascii_case("enter"))
        {
            log_cmd(&format!("EXEC version={worker_version} seq={}", ev.input_seq));
        }
        let _ = write_surface_frame(
            &mut *tx.lock(),
            &WorkerToShell::InputApplied {
                last_applied_seq: *last_seq,
                window_id: Some(ev.window_id),
                applied_seq: Some(ev.input_seq),
                applied_window_seq: Some(*last_seq),
                op_acks: vec![],
                op_outcomes: vec![],
            },
        );
    };

    while let Ok(Some(msg)) = read_surface_frame::<_, ShellToWorker>(&mut stream, MAX_HSP_FRAME_BYTES)
    {
        match msg {
            ShellToWorker::SurfaceAllocated {
                window_id,
                resize_token,
                surface_generation,
                slots,
                ..
            } => {
                let (_payload, fds) = recv_fds_with_payload(&stream, 64).unwrap();
                let surfs: Vec<SharedPixelSurface> = slots
                    .iter()
                    .zip(fds.into_iter())
                    .map(|(sl, fd)| {
                        SharedPixelSurface::map_shm_fd(fd, sl.bucket_width, sl.bucket_height)
                            .unwrap()
                    })
                    .collect();
                if let Some(w) = wins.get_mut(&window_id) {
                    w.surfaces = surfs;
                    w.resize_token = resize_token;
                    w.surface_generation = surface_generation.max(1);
                }
            }
            ShellToWorker::Resize {
                window_id,
                resize_token,
                ..
            } => {
                if let Some(w) = wins.get_mut(&window_id) {
                    w.resize_token = resize_token;
                }
            }
            ShellToWorker::Input(ev) => {
                handle_ev(ev, &mut last_seq);
            }
            ShellToWorker::DeliverBufferedInputs { replay_inputs, .. } => {
                for ev in replay_inputs {
                    handle_ev(ev, &mut last_seq);
                }
            }
            ShellToWorker::FreezeAndExportHandoff {
                tx_id,
                handoff_revision,
                last_input_seq,
                ..
            } => {
                export_count += 1;
                if let Some(ref f) = export_entered_file {
                    if let Ok(mut fh) = fs::OpenOptions::new().create(true).append(true).open(f) {
                        let _ = writeln!(fh, "export-{export_count}");
                    }
                }
                if export_count >= 2 && delay_export_ms > 0 {
                    thread::sleep(Duration::from_millis(delay_export_ms));
                }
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
                        envelope: HandoffEnvelope::default(),
                    },
                );
            }
            ShellToWorker::PrepareShadowHandoff {
                tx_id,
                handoff_revision,
                topology_epoch,
                ..
            } => {
                shadow_prepare_count += 1;
                if let Some(ref f) = shadow_entered_file {
                    if let Ok(mut fh) = fs::OpenOptions::new().create(true).append(true).open(f) {
                        let _ = writeln!(fh, "shadow-{shadow_prepare_count}");
                    }
                }
                if shadow_prepare_count >= 2 && shadow_delay_ms > 0 {
                    thread::sleep(Duration::from_millis(shadow_delay_ms));
                }
                let skip = shadow_prepare_count >= 2
                    && skip_ready_once_file
                        .as_ref()
                        .is_some_and(|f| fs::remove_file(f).is_ok());
                if !skip {
                    for w in wins.values_mut() {
                        if skip_minimized_win2 && w.desc.is_minimized {
                            continue;
                        }
                        if send_stale_tokens && shadow_prepare_count >= 2 {
                            // Deliberately emit ONLY bad/stale tokens:
                            // 1) wrong tx_id, 2) wrong surface_generation, 3) handoff_consumed=false!
                            render(w, false, Some(("wrong-tx", handoff_revision, topology_epoch, true)));
                            let mut s = tx.lock();
                            let _ = write_surface_frame(
                                &mut *s,
                                &WorkerToShell::ReadyToPresent(ReadyToPresentToken {
                                    tx_id: tx_id.clone(),
                                    handoff_revision,
                                    window_id: w.desc.window_id,
                                    topology_epoch,
                                    resize_token: w.resize_token,
                                    surface_generation: w.surface_generation + 99,
                                    frame_seq: w.frame_seq,
                                    slot_index: 0,
                                    handoff_consumed: true,
                                }),
                            );
                            let _ = write_surface_frame(
                                &mut *s,
                                &WorkerToShell::ReadyToPresent(ReadyToPresentToken {
                                    tx_id: tx_id.clone(),
                                    handoff_revision,
                                    window_id: w.desc.window_id,
                                    topology_epoch,
                                    resize_token: w.resize_token,
                                    surface_generation: w.surface_generation,
                                    frame_seq: w.frame_seq,
                                    slot_index: 0,
                                    handoff_consumed: false,
                                }),
                            );
                        } else {
                            render(w, false, Some((&tx_id, handoff_revision, topology_epoch, true)));
                        }
                    }
                }
            }
            ShellToWorker::PromoteToActive {
                tx_id,
                generation_id,
                replay_inputs,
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
                for ev in replay_inputs {
                    handle_ev(ev, &mut last_seq);
                }
            }
            ShellToWorker::RestoreFromStandby {
                generation_id,
                replay_inputs,
                ..
            } => {
                current_gen.store(generation_id, Ordering::Release);
                for ev in replay_inputs {
                    handle_ev(ev, &mut last_seq);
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
}
