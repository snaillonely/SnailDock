//! R04 Input Watermark, Overflow Preservation, Side-Effect Classification & Business Op Idempotency E2E Suite
//! (`docs/updates.md`).
//!
//! Verifies every R04 requirement end-to-end across Shell, Worker, and real `snaildock-cored`:
//! 1. Atomic barrier overflow abort on BOTH count (`N-1`, `N`, `N+1`) and byte (`> max_barrier_bytes`,
//!    large paste) budgets — ZERO dropped triggering or concurrent events, ZERO duplicates!
//! 2. Per-window & global contiguous applied watermarks (`input_watermark_v2`): received=12,
//!    applied=1..10, duplicate ACK 10, out-of-order ACK 12, delayed 11, hung main thread, hung save
//!    thread -> never jumps gaps, never masks unapplied inputs, defers cleanly (`WaitingSafe`)!
//! 3. 20Hz multi-window typing + probation crashes across all boundaries:
//!    - editable text applied in memory (not saved) -> preserved on Standby v1!
//!    - `ConfirmedNotExecuted` op -> safely resubmitted on Standby v1!
//!    - crash AFTER write + `cored` op claim, BEFORE ACK -> queried from `cored`, NOT replayed (exec=1)!
//!    - crash AFTER `Committed` ACK -> NOT replayed (exec=1)!
//!    - crash on un-ledgered external Enter / shortcut (`Cmd+S`) / `MouseDown` -> NEVER treated as
//!      plain text, NEVER blindly replayed (exec<=1), visibly exposed in `unknown_side_effects`!
//!    - probation replay buffer overflow + crash -> explicitly enters `UpdatePhase::RecoveryRequired`!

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
    build_component_release_info, ComponentReleaseInfo, ComposerDraftSnapshot,
    ContiguousInputTracker, HandoffEnvelope, OpAckRecord, OpCommitStatus, ReadyToPresentToken,
    RemoteCursorStyle, RemoteDisplayInfo, RemoteImeEvent, RemoteInputEvent, RemoteModifiers,
    RemoteMouseButton, RemoteWindowAction, RemoteWindowDescriptor, ShellToWorker, UpdatePhase,
    WorkerToShell, HOST_SURFACE_PROTOCOL_VERSION, SECTION_COMPOSER_DRAFTS, SHELL_ABI_VERSION,
    SHELL_ACTIVATION_EPOCH, SHELL_CAP_INPUT_WATERMARK_V2, SHELL_CAP_MENUS_V1,
    SHELL_CAP_UNIFIED_UPDATE_V1,
};
use snaildock_runtime::CoredClient;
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
    ReleasePayload, TrustRoot, TrustedPublicKey, UpdateEngine, UpdateError, UpdateErrorCode,
    UpdatePolicy, UpdateProxy, UpdateResult, PRODUCT_NAME, STABLE_BUNDLE_ID,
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

fn spawn_cored(dir: &Path) -> (PathBuf, ChildGuard) {
    let rpc = dir.join("cored.sock");
    let hook = dir.join("hook.sock");
    let ctl = dir.join("ctl.sock");
    let data = dir.join("cored-data");
    fs::create_dir_all(&data).unwrap();
    let child = Command::new(workspace_bin("snaildock-cored"))
        .args(["--data-dir"])
        .arg(&data)
        .args(["--socket"])
        .arg(&rpc)
        .args(["--hook-socket"])
        .arg(&hook)
        .args(["--ctl-socket"])
        .arg(&ctl)
        .env("SNAILDOCK_DATA_DIR", &data)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn snaildock-cored");
    assert!(
        wait_until(Duration::from_secs(5), || UnixStream::connect(&rpc).is_ok()),
        "cored failed to bind"
    );
    (rpc, ChildGuard(Some(child)))
}

fn make_temp_dir(tag: &str) -> PathBuf {
    static SEQ: AtomicUsize = AtomicUsize::new(1);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = PathBuf::from(format!("/tmp/snaildock-r04-{tag}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

struct R04Presenter {
    windows: Mutex<Vec<RemoteWindowDescriptor>>,
    stamps: Mutex<HashMap<u64, u32>>,
}

impl R04Presenter {
    fn new(windows: Vec<RemoteWindowDescriptor>) -> Arc<Self> {
        Arc::new(Self {
            windows: Mutex::new(windows),
            stamps: Mutex::new(HashMap::new()),
        })
    }

    fn latest_stamp(&self, wid: u64) -> Option<u32> {
        self.stamps.lock().get(&wid).copied()
    }
}

impl ShellPresenter for R04Presenter {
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
            scale_factor: 2.0,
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

fn sample_window(window_id: u64) -> RemoteWindowDescriptor {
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
        is_active: window_id == 1,
        is_minimized: false,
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

struct R04TestAdapter {
    dmg_to_app: Mutex<BTreeMap<String, PathBuf>>,
}

impl R04TestAdapter {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            dmg_to_app: Mutex::new(BTreeMap::new()),
        })
    }

    fn register(&self, dmg_sha: &str, app_dir: PathBuf) {
        self.dmg_to_app.lock().insert(dmg_sha.to_string(), app_dir);
    }
}

impl BundleAdapter for R04TestAdapter {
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

fn create_r04_worker_wrapper(
    path: &Path,
    version: &str,
    stamp: u32,
    audit_log: &Path,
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
         export R04_WORKER_VERSION='{version}'\n\
         export R04_WORKER_STAMP='{stamp}'\n\
         export R04_AUDIT_LOG='{}'\n",
        audit_log.display()
    );
    for (k, v) in extra_env {
        script.push_str(&format!("export {k}='{v}'\n"));
    }
    script.push_str(&format!(
        "exec '{}' --exact r04_mock_worker_entrypoint --ignored --nocapture --quiet\n",
        exe.display()
    ));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[allow(clippy::too_many_arguments)]
fn build_signed_fixture(
    root: &Path,
    adapter: &R04TestAdapter,
    pkcs8_priv: &[u8],
    version: &str,
    build: u64,
    stamp: u32,
    audit_log: &Path,
    extra_env: &[(&str, &str)],
) -> (PathBuf, PathBuf) {
    let app_dir = root.join(format!("cand-{version}-b{build}-{stamp:x}.app"));
    let _ = fs::remove_dir_all(&app_dir);
    for cid in ComponentId::ALL {
        let p = app_dir.join(cid.bundle_rel_path());
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        match cid {
            ComponentId::UiWorker => {
                create_r04_worker_wrapper(&p, version, stamp, audit_log, extra_env)
            }
            ComponentId::Cored => {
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
        commit: "r04commit".into(),
        published_at: "2026-12-26T00:00:00Z".into(),
        key_id: "r04-key".into(),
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
    let (_env, raw_env) = sign_release_payload(pkcs8_priv, "r04-key", &payload).unwrap();
    let envelope_path = root.join(format!("env-{version}-b{build}-{stamp:x}.json"));
    fs::write(&envelope_path, &raw_env).unwrap();
    (dmg_path, envelope_path)
}

fn setup_harness(
    dir: &Path,
    windows: Vec<RemoteWindowDescriptor>,
    cored_socket: Option<PathBuf>,
    configure: impl FnOnce(&mut OrchestratorConfig),
) -> (
    ShellOrchestrator,
    UpgradeCoordinator,
    Arc<R04Presenter>,
    Arc<R04TestAdapter>,
    Vec<u8>,
) {
    let (priv_k, pub_k) = generate_ed25519_keypair().unwrap();
    let adapter = R04TestAdapter::new();
    let trust = TrustRoot {
        channel: ReleaseChannel::Stable,
        bundle_id: STABLE_BUNDLE_ID.into(),
        trusted_keys: vec![TrustedPublicKey {
            key_id: "r04-key".into(),
            public_key_bytes: pub_k,
            public_key_hex: String::new(),
        }],
        apple_team_id: Some("TESTTEAM01".into()),
        apple_signature_policy: AppleSignaturePolicy::IsolatedDevAdHoc,
        github_repo: "owner/repo".into(),
    };
    let engine = Arc::new(UpdateEngine::open(dir.join("data"), trust, adapter.clone()).unwrap());
    let pres = R04Presenter::new(windows);
    let mut cfg = OrchestratorConfig {
        data_dir: dir.join("data"),
        shell_version: "0.1.6".into(),
        shell_build: 1,
        cored_socket,
        prefer_iosurface: false,
        shadow_warmup_timeout: Duration::from_secs(5),
        post_promote_ready_timeout: Duration::from_millis(1200),
        probation_duration: Duration::from_millis(350),
        heartbeat_stall_timeout: Duration::from_millis(800),
        quiescence_idle_window: Duration::from_millis(20),
        quiescence_max_wait: Duration::from_millis(400),
        ..Default::default()
    };
    configure(&mut cfg);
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

fn key_ch(ch: &str) -> RemoteInputEvent {
    RemoteInputEvent::KeyDown {
        key: ch.into(),
        key_char: Some(ch.into()),
        is_held: false,
        modifiers: RemoteModifiers::default(),
    }
}

#[test]
fn r04_barrier_overflow_must_preserve_triggering_and_concurrent_events() {
    let dir = make_temp_dir("barrier-ovf");
    let audit = dir.join("audit.log");
    let export_entered = dir.join("export-entered.flag");
    let (orch, coord, pres, adapter, priv_k) =
        setup_harness(&dir, vec![sample_window(1)], None, |_| {});

    let w1 = dir.join("w1");
    let entered_str = export_entered.to_string_lossy().into_owned();
    create_r04_worker_wrapper(
        &w1,
        "0.1.6",
        0xFF_11_11_11,
        &audit,
        &[
            ("R04_DELAY_EXPORT_MS", "350"),
            ("R04_EXPORT_ENTERED_FILE", entered_str.as_str()),
        ],
    );
    orch.start_initial_worker(&w1, "0.1.6").unwrap();
    assert!(wait_until(Duration::from_secs(3), || {
        pres.latest_stamp(1) == Some(0xFF_11_11_11)
    }));

    let (dmg2, env2) =
        build_signed_fixture(&dir, &adapter, &priv_k, "0.2.0", 20, 0xFF_22_22_22, &audit, &[]);
    let coord_bg = coord.clone();
    let dmg_bg = dmg2.clone();
    let env_bg = env2.clone();
    let upgrade_th =
        thread::spawn(move || coord_bg.import_local_sync(&dmg_bg, &env_bg, false, false));

    assert!(
        wait_until(Duration::from_secs(5), || {
            fs::read_to_string(&export_entered)
                .map(|s| s.lines().count() >= 2)
                .unwrap_or(false)
        }),
        "old worker never entered cutover barrier export"
    );

    let big_a = "A".repeat(2_500_000);
    let big_b = "B".repeat(2_500_000);
    let s1 = orch.dispatch_input(1, RemoteInputEvent::Ime(RemoteImeEvent::InsertText { text: big_a }));
    let s2 = orch.dispatch_input(1, RemoteInputEvent::Ime(RemoteImeEvent::InsertText { text: big_b }));
    let s3 = orch.dispatch_input(1, key_ch("z"));

    let snap = upgrade_th.join().unwrap().unwrap();
    assert_eq!(snap.phase, UpdatePhase::WaitingSafe);

    let ok = wait_until(Duration::from_secs(3), || {
        let log = fs::read_to_string(&audit).unwrap_or_default();
        log.contains(&format!("INPUT version=0.1.6 wid=1 seq={s1} len=2500000"))
            && log.contains(&format!("INPUT version=0.1.6 wid=1 seq={s2} len=2500000"))
            && log.contains(&format!("INPUT version=0.1.6 wid=1 seq={s3} key=z"))
    });
    let log = fs::read_to_string(&audit).unwrap_or_default();
    assert!(
        ok,
        "barrier overflow dropped triggering or concurrent event! s1={s1} s2={s2} s3={s3}\naudit:\n{log}"
    );

    orch.shutdown_all();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn r04_contiguous_watermark_gaps_delayed_dup_out_of_order_and_stalls() {
    let dir = make_temp_dir("watermarks");
    let audit = dir.join("audit.log");
    let hold_seq11_file = dir.join("hold-seq11.flag");
    let hang_save_file = dir.join("hang-save.flag");
    let hang_main_file = dir.join("hang-main.flag");
    let lie_export_file = dir.join("lie-export.flag");
    fs::write(&hold_seq11_file, "1").unwrap();

    let (orch, coord, pres, adapter, priv_k) =
        setup_harness(&dir, vec![sample_window(1), sample_window(2)], None, |_| {});

    let w1 = dir.join("w1");
    let hold_s = hold_seq11_file.to_string_lossy().into_owned();
    let save_s = hang_save_file.to_string_lossy().into_owned();
    let main_s = hang_main_file.to_string_lossy().into_owned();
    let lie_s = lie_export_file.to_string_lossy().into_owned();
    create_r04_worker_wrapper(
        &w1,
        "0.1.6",
        0xFF_10_10_10,
        &audit,
        &[
            ("R04_HOLD_SEQ11_FILE", hold_s.as_str()),
            ("R04_HANG_SAVE_FILE", save_s.as_str()),
            ("R04_HANG_MAIN_FILE", main_s.as_str()),
            ("R04_LIE_EXPORT_FILE", lie_s.as_str()),
            ("R04_INJECT_DUP_AND_OOO_ACK", "1"),
        ],
    );
    orch.start_initial_worker(&w1, "0.1.6").unwrap();
    assert!(wait_until(Duration::from_secs(3), || {
        pres.latest_stamp(1) == Some(0xFF_10_10_10) && pres.latest_stamp(2) == Some(0xFF_10_10_10)
    }));

    // Dispatch 12 inputs across 2 windows (odd -> win 1, even -> win 2).
    // Worker applies 1..=10, sends duplicate ACK for 10, holds 11 (win 1), and sends out-of-order ACK for 12 (win 2)!
    for i in 1..=12u64 {
        let wid = if i % 2 == 1 { 1 } else { 2 };
        let ch = ((b'a' + ((i - 1) as u8)) as char).to_string();
        assert_eq!(orch.dispatch_input(wid, key_ch(&ch)), i);
    }

    // Wait until seq 12 is received & out-of-order ACKed while 11 is still held!
    assert!(
        wait_until(Duration::from_secs(3), || {
            orch.active_worker_window_applied_seq(2) == 12
        }),
        "window 2 should advance to 12 while window 1 is blocked on seq 11"
    );
    // CRITICAL R04 ASSERTION: global contiguous watermark MUST stay at 10 (NOT jump to 12!),
    // and window 1 watermark MUST stay at 9!
    assert_eq!(orch.active_worker_contiguous_applied_seq(), 10);
    assert_eq!(orch.active_worker_window_applied_seq(1), 9);
    assert_eq!(orch.active_worker_window_applied_seq(2), 12);

    let (dmg2, env2) =
        build_signed_fixture(&dir, &adapter, &priv_k, "0.2.0", 21, 0xFF_20_20_20, &audit, &[]);

    // Case 1: Truthful export while seq 11 is held -> coherent=false -> WaitingSafe!
    let snap1 = coord.import_local_sync(&dmg2, &env2, false, false).unwrap();
    assert_eq!(snap1.phase, UpdatePhase::WaitingSafe);
    assert_eq!(pres.latest_stamp(1), Some(0xFF_10_10_10));

    // Case 2: Even if a buggy worker tries to LIE (coherent=true, last_input_seq=12), Shell's
    // independent ContiguousInputTracker catches the missing seq 11 and MUST STILL defer!
    fs::write(&lie_export_file, "1").unwrap();
    let snap2 = coord.apply_or_prepare_and_apply(false).unwrap();
    assert_eq!(snap2.phase, UpdatePhase::WaitingSafe);
    let _ = fs::remove_file(&lie_export_file);

    // Release delayed seq 11 -> global watermark advances cleanly 10 -> 12 and win 1 -> 11!
    let _ = fs::remove_file(&hold_seq11_file);
    assert!(
        wait_until(Duration::from_secs(3), || {
            orch.active_worker_contiguous_applied_seq() == 12
                && orch.active_worker_window_applied_seq(1) == 11
        }),
        "releasing seq 11 must advance global watermark 10->12 and win 1 9->11 (got global={}, w1={})",
        orch.active_worker_contiguous_applied_seq(),
        orch.active_worker_window_applied_seq(1)
    );

    // Case 3: Hung save thread (in-flight document save) -> WaitingSafe!
    fs::write(&hang_save_file, "1").unwrap();
    let snap3 = coord.apply_or_prepare_and_apply(false).unwrap();
    assert_eq!(snap3.phase, UpdatePhase::WaitingSafe);
    assert!(
        snap3
            .deferred_reason
            .as_deref()
            .unwrap_or_default()
            .contains("in_flight_document_save"),
        "expected in_flight_document_save deferral reason: {snap3:?}"
    );
    let _ = fs::remove_file(&hang_save_file);

    // Case 4: Hung main thread during barrier export (timeout > 600ms) -> WaitingSafe!
    fs::write(&hang_main_file, "1").unwrap();
    let snap4 = coord.apply_or_prepare_and_apply(false).unwrap();
    assert_eq!(snap4.phase, UpdatePhase::WaitingSafe);
    let _ = fs::remove_file(&hang_main_file);

    // Case 5: All stalls cleared -> retry succeeds cleanly with both windows' drafts preserved!
    let snap5 = coord.apply_or_prepare_and_apply(false).unwrap();
    assert!(
        matches!(
            snap5.phase,
            UpdatePhase::FullyApplied | UpdatePhase::AwaitingShellRestart | UpdatePhase::RuntimeCommitted
        ),
        "expected clean upgrade after stalls cleared: {snap5:?}"
    );
    assert!(wait_until(Duration::from_secs(3), || {
        pres.latest_stamp(1) == Some(0xFF_20_20_20) && pres.latest_stamp(2) == Some(0xFF_20_20_20)
    }));
    // Verify per-window draft text transferred verbatim: odd chars (a,c,e,g,i,k) on win 1, even (b,d,f,h,j,l) on win 2!
    let log = fs::read_to_string(&audit).unwrap_or_default();
    assert!(
        log.contains("PROMOTED version=0.2.0 w1=acegik w2=bdfhjl"),
        "missing exact per-window draft after catchup:\n{log}"
    );

    orch.shutdown_all();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn r04_barrier_count_and_byte_boundaries_n_minus_1_n_n_plus_1_and_large_paste() {
    let dir = make_temp_dir("barrier-bounds");
    let audit = dir.join("audit.log");
    let export_entered = dir.join("export-entered.flag");

    // Tight test budgets: N = 8 events, max_barrier_bytes = 2048 bytes.
    let (orch, coord, pres, adapter, priv_k) =
        setup_harness(&dir, vec![sample_window(1)], None, |cfg| {
            cfg.max_barrier_events = 8;
            cfg.max_barrier_bytes = 2048;
        });

    let entered_s = export_entered.to_string_lossy().into_owned();
    let delay_env = [
        ("R04_DELAY_EXPORT_MS", "280"),
        ("R04_EXPORT_ENTERED_FILE", entered_s.as_str()),
    ];
    let w1 = dir.join("w1");
    create_r04_worker_wrapper(&w1, "0.1.6", 0xFF_11_00_01, &audit, &delay_env);
    orch.start_initial_worker(&w1, "0.1.6").unwrap();
    assert!(wait_until(Duration::from_secs(3), || {
        pres.latest_stamp(1) == Some(0xFF_11_00_01)
    }));

    // Helper: run upgrade while injecting inputs once the barrier's FreezeAndExportHandoff starts.
    let wait_export_count = |target: usize| {
        assert!(
            wait_until(Duration::from_secs(5), || {
                fs::read_to_string(&export_entered)
                    .map(|s| s.lines().count() >= target)
                    .unwrap_or(false)
            }),
            "timed out waiting for export count {target}"
        );
    };

    // --- Subcase A: N - 1 = 7 events (fits cleanly -> cutover succeeds, all 7 delivered ONCE to v2) ---
    let _ = fs::remove_file(&export_entered);
    let (dmg2, env2) = build_signed_fixture(
        &dir,
        &adapter,
        &priv_k,
        "0.2.0",
        20,
        0xFF_22_00_02,
        &audit,
        &delay_env,
    );
    let (c_bg, d_bg, e_bg) = (coord.clone(), dmg2.clone(), env2.clone());
    let th = thread::spawn(move || c_bg.import_local_sync(&d_bg, &e_bg, false, false));
    wait_export_count(2);
    let mut seqs_a = Vec::new();
    for ch in ["a", "b", "c", "d", "e", "f", "g"] {
        seqs_a.push(orch.dispatch_input(1, key_ch(ch)));
    }
    let snap_a = th.join().unwrap().unwrap();
    assert!(
        matches!(
            snap_a.phase,
            UpdatePhase::FullyApplied | UpdatePhase::AwaitingShellRestart | UpdatePhase::RuntimeCommitted
        ),
        "N-1 (7) events must fit barrier cleanly: {snap_a:?}"
    );
    assert!(wait_until(Duration::from_secs(3), || {
        pres.latest_stamp(1) == Some(0xFF_22_00_02)
    }));
    assert!(wait_until(Duration::from_secs(2), || {
        fs::read_to_string(&audit)
            .unwrap_or_default()
            .contains("DRAFT version=0.2.0 wid=1 text=abcdefg")
    }));

    // --- Subcase B: N = 8 events (exact limit fits -> cutover succeeds, all 8 delivered ONCE to v3) ---
    let _ = fs::remove_file(&export_entered);
    let (dmg3, env3) = build_signed_fixture(
        &dir,
        &adapter,
        &priv_k,
        "0.2.1",
        21,
        0xFF_33_00_03,
        &audit,
        &delay_env,
    );
    let (c_bg, d_bg, e_bg) = (coord.clone(), dmg3.clone(), env3.clone());
    let th = thread::spawn(move || c_bg.import_local_sync(&d_bg, &e_bg, false, false));
    wait_export_count(2);
    for ch in ["1", "2", "3", "4", "5", "6", "7", "8"] {
        orch.dispatch_input(1, key_ch(ch));
    }
    let snap_b = th.join().unwrap().unwrap();
    assert!(
        matches!(
            snap_b.phase,
            UpdatePhase::FullyApplied | UpdatePhase::AwaitingShellRestart | UpdatePhase::RuntimeCommitted
        ),
        "N (8) events must fit barrier cleanly: {snap_b:?}"
    );
    assert!(wait_until(Duration::from_secs(3), || {
        pres.latest_stamp(1) == Some(0xFF_33_00_03)
    }));
    assert!(wait_until(Duration::from_secs(2), || {
        fs::read_to_string(&audit)
            .unwrap_or_default()
            .contains("DRAFT version=0.2.1 wid=1 text=abcdefg12345678")
    }));

    // --- Subcase C: N + 1 = 9 events -> atomic barrier abort -> WaitingSafe, ALL 9 delivered ONCE to v3! ---
    let _ = fs::remove_file(&export_entered);
    let (dmg4, env4) = build_signed_fixture(
        &dir,
        &adapter,
        &priv_k,
        "0.2.2",
        22,
        0xFF_44_00_04,
        &audit,
        &delay_env,
    );
    let (c_bg, d_bg, e_bg) = (coord.clone(), dmg4.clone(), env4.clone());
    let th = thread::spawn(move || c_bg.import_local_sync(&d_bg, &e_bg, false, false));
    wait_export_count(2);
    let mut seqs_c = Vec::new();
    for ch in ["p", "q", "r", "s", "t", "u", "v", "w", "x"] {
        seqs_c.push(orch.dispatch_input(1, key_ch(ch)));
    }
    let snap_c = th.join().unwrap().unwrap();
    assert_eq!(snap_c.phase, UpdatePhase::WaitingSafe);
    assert_eq!(pres.latest_stamp(1), Some(0xFF_33_00_03));
    assert!(
        wait_until(Duration::from_secs(2), || {
            fs::read_to_string(&audit)
                .unwrap_or_default()
                .contains("DRAFT version=0.2.1 wid=1 text=abcdefg12345678pqrstuvwx")
        }),
        "N+1 (9) barrier overflow dropped or duplicated events!\n{}",
        fs::read_to_string(&audit).unwrap_or_default()
    );
    // Verify each of the 9 seqs was delivered EXACTLY ONCE (zero duplicates)!
    let log_c = fs::read_to_string(&audit).unwrap_or_default();
    for s in seqs_c {
        let needle = format!("INPUT version=0.2.1 wid=1 seq={s} ");
        assert_eq!(
            log_c.matches(&needle).count(),
            1,
            "seq {s} should appear exactly once in v0.2.1 audit:\n{log_c}"
        );
    }

    // --- Subcase D: Single large paste (4096 bytes > max_barrier_bytes 2048) -> atomic abort, intact delivery! ---
    let _ = fs::remove_file(&export_entered);
    let c_bg = coord.clone();
    let th = thread::spawn(move || c_bg.apply_or_prepare_and_apply(false));
    wait_export_count(2);
    let big_paste = "P".repeat(4096);
    let seq_paste = orch.dispatch_input(
        1,
        RemoteInputEvent::Ime(RemoteImeEvent::InsertText { text: big_paste }),
    );
    let snap_d = th.join().unwrap().unwrap();
    assert_eq!(snap_d.phase, UpdatePhase::WaitingSafe);
    assert!(
        wait_until(Duration::from_secs(2), || {
            fs::read_to_string(&audit)
                .unwrap_or_default()
                .contains(&format!("INPUT version=0.2.1 wid=1 seq={seq_paste} len=4096"))
        }),
        "large paste (> max_barrier_bytes) dropped on atomic barrier abort!\n{}",
        fs::read_to_string(&audit).unwrap_or_default()
    );

    orch.shutdown_all();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn r04_20hz_typing_side_effects_and_probation_crash_boundaries() {
    let dir = make_temp_dir("crash-bounds");
    let audit = dir.join("audit.log");
    let cmd_log = dir.join("cmds.log");
    let doc_file = dir.join("doc.txt");
    fs::write(&doc_file, "rev0").unwrap();
    let (cored_sock, _cored_guard) = spawn_cored(&dir);

    let (orch, coord, pres, adapter, priv_k) = setup_harness(
        &dir,
        vec![sample_window(1), sample_window(2)],
        Some(cored_sock.clone()),
        |cfg| {
            cfg.probation_duration = Duration::from_millis(650);
        },
    );

    let cmd_s = cmd_log.to_string_lossy().into_owned();
    let doc_s = doc_file.to_string_lossy().into_owned();
    let cored_s = cored_sock.to_string_lossy().into_owned();
    let w1 = dir.join("w1");
    create_r04_worker_wrapper(
        &w1,
        "0.1.6",
        0xFF_11_11_11,
        &audit,
        &[
            ("R04_CMD_LOG", cmd_s.as_str()),
            ("R04_DOC_FILE", doc_s.as_str()),
            ("SNAILDOCK_CORED_SOCK", cored_s.as_str()),
        ],
    );
    orch.start_initial_worker(&w1, "0.1.6").unwrap();
    assert!(wait_until(Duration::from_secs(3), || {
        pres.latest_stamp(1) == Some(0xFF_11_11_11) && pres.latest_stamp(2) == Some(0xFF_11_11_11)
    }));

    // --- Subcase A: 20Hz continuous typing across 2 windows during normal hot upgrade ---
    let (dmg_ok, env_ok) = build_signed_fixture(
        &dir,
        &adapter,
        &priv_k,
        "0.2.0",
        20,
        0xFF_20_20_20,
        &audit,
        &[
            ("R04_CMD_LOG", cmd_s.as_str()),
            ("R04_DOC_FILE", doc_s.as_str()),
            ("SNAILDOCK_CORED_SOCK", cored_s.as_str()),
        ],
    );
    let orch_t = orch.clone();
    let typer = thread::spawn(move || {
        for i in 0..20u8 {
            let wid = if i % 2 == 0 { 1 } else { 2 };
            let ch = ((b'a' + i) as char).to_string();
            orch_t.dispatch_input(wid, key_ch(&ch));
            thread::sleep(Duration::from_millis(50)); // 20Hz spanning warmup, barrier, cutover & probation!
        }
    });
    let snap_ok = coord.import_local_sync(&dmg_ok, &env_ok, false, false).unwrap();
    typer.join().unwrap();
    assert!(matches!(
        snap_ok.phase,
        UpdatePhase::FullyApplied | UpdatePhase::AwaitingShellRestart | UpdatePhase::RuntimeCommitted
    ));
    assert!(wait_until(Duration::from_secs(3), || {
        pres.latest_stamp(1) == Some(0xFF_20_20_20)
    }));
    // Verify exact per-window drafts (win 1: acegikmoqs, win 2: bdfhjlnprt) with zero loss or dup!
    assert!(
        wait_until(Duration::from_secs(2), || {
            let log = fs::read_to_string(&audit).unwrap_or_default();
            (log.contains("DRAFT version=0.2.0 wid=1 text=acegikmoqs")
                || log.contains("PROMOTED version=0.2.0 w1=acegikmoqs w2=bdfhjlnprt"))
                && (log.contains("DRAFT version=0.2.0 wid=2 text=bdfhjlnprt")
                    || log.contains("PROMOTED version=0.2.0 w1=acegikmoqs w2=bdfhjlnprt"))
        }),
        "20Hz multi-window typing lost/corrupted characters:\n{}",
        fs::read_to_string(&audit).unwrap_or_default()
    );

    // --- Subcase B: Probation crash with (1) in-memory editable text applied, (2) ConfirmedNotExecuted op,
    // (3) Cmd+S shortcut, and (4) MouseDown click -> editable text & ConfirmedNotExecuted MUST recover on
    // Standby v0.2.0, while Cmd+S & MouseDown MUST NOT replay and MUST appear in unknown_side_effects! ---
    let (dmg_b, env_b) = build_signed_fixture(
        &dir,
        &adapter,
        &priv_k,
        "0.2.1",
        21,
        0xFF_21_21_21,
        &audit,
        &[
            ("R04_CMD_LOG", cmd_s.as_str()),
            ("R04_DOC_FILE", doc_s.as_str()),
            ("SNAILDOCK_CORED_SOCK", cored_s.as_str()),
            ("R04_REJECT_MENU_NOT_EXEC", "1"),
            ("R04_CRASH_ON_MOUSEDOWN", "1"),
        ],
    );
    let (orch_b, pres_b) = (orch.clone(), pres.clone());
    let feeder_b = thread::spawn(move || {
        assert!(wait_until(Duration::from_secs(12), || {
            pres_b.latest_stamp(1) == Some(0xFF_21_21_21)
        }));
        // Plain editable text typed into candidate v0.2.1 (applied in memory, NOT saved to disk!)
        orch_b.dispatch_input(1, key_ch("X"));
        orch_b.dispatch_input(1, key_ch("Y"));
        // ConfirmedNotExecuted op (candidate rejects before mutation & reports ConfirmedNotExecuted)
        orch_b.dispatch_input(1, RemoteInputEvent::MenuAction { action_id: "safe_retry_op".into() });
        // Shortcut Cmd+S (potential side effect — NEVER treated as plain text!)
        orch_b.dispatch_input(
            1,
            RemoteInputEvent::KeyDown {
                key: "s".into(),
                key_char: None,
                is_held: false,
                modifiers: RemoteModifiers {
                    platform: true,
                    ..Default::default()
                },
            },
        );
        thread::sleep(Duration::from_millis(60));
        // MouseDown triggers candidate crash!
        orch_b.dispatch_input(
            1,
            RemoteInputEvent::MouseDown {
                button: RemoteMouseButton::Left,
                x: 100.0,
                y: 100.0,
                click_count: 1,
                modifiers: RemoteModifiers::default(),
            },
        );
    });
    let snap_b = coord.import_local_sync(&dmg_b, &env_b, false, false).unwrap();
    feeder_b.join().unwrap();
    assert_eq!(snap_b.result, "rolled_back");
    assert!(wait_until(Duration::from_secs(3), || {
        pres.latest_stamp(1) == Some(0xFF_20_20_20)
    }));
    // Editable text "XY" MUST be preserved on restored Standby v0.2.0 (NOT lost just because v0.2.1 applied it in memory!)
    assert!(
        wait_until(Duration::from_secs(2), || {
            let log = fs::read_to_string(&audit).unwrap_or_default();
            log.contains("DRAFT version=0.2.0 wid=1 text=acegikmoqsXY")
                && log.contains("MENU_EXEC version=0.2.0 action=safe_retry_op")
        }),
        "Standby v0.2.0 failed to recover editable text XY or ConfirmedNotExecuted op:\n{}",
        fs::read_to_string(&audit).unwrap_or_default()
    );
    // Cmd+S and MouseDown MUST NOT be replayed onto Standby v0.2.0 and MUST be visible in unknown_side_effects!
    let log_b = fs::read_to_string(&audit).unwrap_or_default();
    assert!(
        !log_b.contains("SHORTCUT version=0.2.0 key=s") && !log_b.contains("CLICK version=0.2.0"),
        "shortcut or mouse click was blindly replayed to standby v0.2.0!\n{log_b}"
    );
    assert!(
        snap_b.unknown_side_effects.len() >= 2,
        "expected visible unknown_side_effects for Cmd+S and MouseDown: {:?}",
        snap_b.unknown_side_effects
    );
    // Release mouse button so Subcase C starts from an idle interaction safe point.
    orch.dispatch_input(
        1,
        RemoteInputEvent::MouseUp {
            button: RemoteMouseButton::Left,
            x: 100.0,
            y: 100.0,
            click_count: 1,
            modifiers: RemoteModifiers::default(),
        },
    );

    // --- Subcase C: Crash AFTER write + cored op claim, BEFORE sending InputApplied ACK! ---
    let _ = fs::remove_file(&cmd_log);
    let (dmg_c, env_c) = build_signed_fixture(
        &dir,
        &adapter,
        &priv_k,
        "0.2.2",
        22,
        0xFF_22_22_22,
        &audit,
        &[
            ("R04_CMD_LOG", cmd_s.as_str()),
            ("R04_DOC_FILE", doc_s.as_str()),
            ("SNAILDOCK_CORED_SOCK", cored_s.as_str()),
            ("R04_CLAIM_CORED_AND_CRASH_BEFORE_ACK_ON_ENTER", "1"),
        ],
    );
    let (orch_c, pres_c) = (orch.clone(), pres.clone());
    let feeder_c = thread::spawn(move || {
        assert!(wait_until(Duration::from_secs(12), || {
            pres_c.latest_stamp(1) == Some(0xFF_22_22_22)
        }));
        orch_c.dispatch_input(
            1,
            RemoteInputEvent::KeyDown {
                key: "enter".into(),
                key_char: Some("\n".into()),
                is_held: false,
                modifiers: RemoteModifiers::default(),
            },
        );
    });
    let snap_c = coord.import_local_sync(&dmg_c, &env_c, false, false).unwrap();
    feeder_c.join().unwrap();
    assert_eq!(snap_c.result, "rolled_back");
    assert!(wait_until(Duration::from_secs(3), || {
        pres.latest_stamp(1) == Some(0xFF_20_20_20)
    }));
    // Command executed EXACTLY ONCE (not replayed to v0.2.0!) AND cored ledger proved it was
    // committed so it is NOT falsely reported in unknown_side_effects!
    let cmds_c = fs::read_to_string(&cmd_log).unwrap_or_default();
    assert_eq!(
        cmds_c.lines().count(),
        1,
        "crash after cored write before ACK must execute exactly once:\n{cmds_c}"
    );
    assert!(
        snap_c.unknown_side_effects.is_empty(),
        "cored-confirmed committed op should not be marked unknown: {:?}",
        snap_c.unknown_side_effects
    );

    // --- Subcase D: Crash AFTER Committed ACK -> NOT replayed (exec=1), NOT unknown! ---
    let _ = fs::remove_file(&cmd_log);
    let (dmg_d, env_d) = build_signed_fixture(
        &dir,
        &adapter,
        &priv_k,
        "0.2.3",
        23,
        0xFF_23_23_23,
        &audit,
        &[
            ("R04_CMD_LOG", cmd_s.as_str()),
            ("R04_DOC_FILE", doc_s.as_str()),
            ("SNAILDOCK_CORED_SOCK", cored_s.as_str()),
            ("R04_COMMIT_ENTER_THEN_CRASH_AFTER_ACK", "1"),
        ],
    );
    let (orch_d, pres_d) = (orch.clone(), pres.clone());
    let feeder_d = thread::spawn(move || {
        assert!(wait_until(Duration::from_secs(12), || {
            pres_d.latest_stamp(1) == Some(0xFF_23_23_23)
        }));
        orch_d.dispatch_input(
            1,
            RemoteInputEvent::KeyDown {
                key: "enter".into(),
                key_char: Some("\n".into()),
                is_held: false,
                modifiers: RemoteModifiers::default(),
            },
        );
    });
    let snap_d = coord.import_local_sync(&dmg_d, &env_d, false, false).unwrap();
    feeder_d.join().unwrap();
    assert_eq!(snap_d.result, "rolled_back");
    let cmds_d = fs::read_to_string(&cmd_log).unwrap_or_default();
    assert_eq!(
        cmds_d.lines().count(),
        1,
        "crash after Committed ACK must execute exactly once:\n{cmds_d}"
    );
    assert!(snap_d.unknown_side_effects.is_empty());

    // --- Subcase E: Un-ledgered external Enter crash -> NOT replayed (exec=1), editable text preserved,
    // AND unknown_side_effects visibly reports the Enter event! ---
    let _ = fs::remove_file(&cmd_log);
    let (dmg_e, env_e) = build_signed_fixture(
        &dir,
        &adapter,
        &priv_k,
        "0.2.4",
        24,
        0xFF_24_24_24,
        &audit,
        &[
            ("R04_CMD_LOG", cmd_s.as_str()),
            ("R04_DOC_FILE", doc_s.as_str()),
            ("SNAILDOCK_CORED_SOCK", cored_s.as_str()),
            ("R04_UNLEDGERED_CRASH_ON_ENTER", "1"),
        ],
    );
    let (orch_e, pres_e) = (orch.clone(), pres.clone());
    let feeder_e = thread::spawn(move || {
        assert!(wait_until(Duration::from_secs(12), || {
            pres_e.latest_stamp(1) == Some(0xFF_24_24_24)
        }));
        orch_e.dispatch_input(2, key_ch("W"));
        orch_e.dispatch_input(
            1,
            RemoteInputEvent::KeyDown {
                key: "enter".into(),
                key_char: Some("\n".into()),
                is_held: false,
                modifiers: RemoteModifiers::default(),
            },
        );
    });
    let snap_e = coord.import_local_sync(&dmg_e, &env_e, false, false).unwrap();
    feeder_e.join().unwrap();
    assert_eq!(snap_e.result, "rolled_back");
    assert_eq!(fs::read_to_string(&cmd_log).unwrap_or_default().lines().count(), 1);
    assert!(
        wait_until(Duration::from_secs(2), || {
            fs::read_to_string(&audit)
                .unwrap_or_default()
                .contains("DRAFT version=0.2.0 wid=2 text=bdfhjlnprtW")
        }),
        "editable text on window 2 before un-ledgered Enter crash must be preserved"
    );
    assert_eq!(
        snap_e.unknown_side_effects.len(),
        1,
        "un-ledgered external Enter crash must visibly surface unknown_side_effects: {:?}",
        snap_e.unknown_side_effects
    );
    assert_eq!(snap_e.unknown_side_effects[0].window_id, 1);

    orch.shutdown_all();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn r04_probation_replay_overflow_enters_recovery_required_on_crash() {
    let dir = make_temp_dir("prob-ovf");
    let audit = dir.join("audit.log");
    let (orch, coord, pres, adapter, priv_k) =
        setup_harness(&dir, vec![sample_window(1)], None, |cfg| {
            cfg.max_probation_events = 3;
            cfg.probation_duration = Duration::from_millis(600);
        });

    let w1 = dir.join("w1");
    create_r04_worker_wrapper(&w1, "0.1.6", 0xFF_11_11_11, &audit, &[]);
    orch.start_initial_worker(&w1, "0.1.6").unwrap();
    assert!(wait_until(Duration::from_secs(3), || {
        pres.latest_stamp(1) == Some(0xFF_11_11_11)
    }));

    let (dmg2, env2) = build_signed_fixture(
        &dir,
        &adapter,
        &priv_k,
        "0.2.0",
        25,
        0xFF_25_25_25,
        &audit,
        &[("R04_CRASH_ON_MOUSEDOWN", "1")],
    );
    let (orch_bg, pres_bg) = (orch.clone(), pres.clone());
    let feeder = thread::spawn(move || {
        assert!(wait_until(Duration::from_secs(4), || {
            pres_bg.latest_stamp(1) == Some(0xFF_25_25_25)
        }));
        // Exceed max_probation_events (3) with 4 editable inputs + crash trigger!
        for ch in ["a", "b", "c", "d"] {
            orch_bg.dispatch_input(1, key_ch(ch));
        }
        thread::sleep(Duration::from_millis(40));
        orch_bg.dispatch_input(
            1,
            RemoteInputEvent::MouseDown {
                button: RemoteMouseButton::Left,
                x: 10.0,
                y: 10.0,
                click_count: 1,
                modifiers: RemoteModifiers::default(),
            },
        );
    });
    let snap = coord.import_local_sync(&dmg2, &env2, false, false).unwrap();
    feeder.join().unwrap();
    assert_eq!(
        snap.phase,
        UpdatePhase::RecoveryRequired,
        "probation replay overflow followed by crash MUST enter RecoveryRequired: {snap:?}"
    );

    orch.shutdown_all();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
#[ignore = "subprocess entrypoint invoked by R04 worker wrapper scripts"]
fn r04_mock_worker_entrypoint() {
    let sock = PathBuf::from(std::env::var("SNAILDOCK_SURFACE_SOCK").unwrap());
    let worker_version = std::env::var("R04_WORKER_VERSION").unwrap_or_else(|_| "0.1.6".into());
    let pixel_stamp: u32 = std::env::var("R04_WORKER_STAMP")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0xFF_11_11_11);
    let audit_log = PathBuf::from(std::env::var("R04_AUDIT_LOG").unwrap());
    let delay_export_ms: u64 = std::env::var("R04_DELAY_EXPORT_MS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let export_entered_file = std::env::var("R04_EXPORT_ENTERED_FILE").ok().map(PathBuf::from);
    let hold_seq11_file = std::env::var("R04_HOLD_SEQ11_FILE").ok().map(PathBuf::from);
    let hang_save_file = std::env::var("R04_HANG_SAVE_FILE").ok().map(PathBuf::from);
    let hang_main_file = std::env::var("R04_HANG_MAIN_FILE").ok().map(PathBuf::from);
    let lie_export_file = std::env::var("R04_LIE_EXPORT_FILE").ok().map(PathBuf::from);
    let inject_dup_ooo = std::env::var("R04_INJECT_DUP_AND_OOO_ACK").is_ok();
    let cmd_log = std::env::var("R04_CMD_LOG").ok().map(PathBuf::from);
    let cored_sock = std::env::var("SNAILDOCK_CORED_SOCK").ok().map(PathBuf::from);
    let reject_menu_not_exec = std::env::var("R04_REJECT_MENU_NOT_EXEC").is_ok();
    let crash_on_mousedown = std::env::var("R04_CRASH_ON_MOUSEDOWN").is_ok();
    let claim_cored_and_crash_before_ack =
        std::env::var("R04_CLAIM_CORED_AND_CRASH_BEFORE_ACK_ON_ENTER").is_ok();
    let commit_enter_then_crash =
        std::env::var("R04_COMMIT_ENTER_THEN_CRASH_AFTER_ACK").is_ok();
    let unledgered_crash_on_enter = std::env::var("R04_UNLEDGERED_CRASH_ON_ENTER").is_ok();

    let log_event = |line: &str| {
        if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&audit_log) {
            let _ = writeln!(f, "{line}");
        }
    };

    let mut stream = UnixStream::connect(&sock).unwrap();
    write_surface_frame(
        &mut stream,
        &WorkerToShell::Hello {
            worker_version: worker_version.clone(),
            build_id: format!(
                "r04-mock-{}:caps={},{},{}",
                std::process::id(),
                SHELL_CAP_MENUS_V1,
                SHELL_CAP_UNIFIED_UPDATE_V1,
                SHELL_CAP_INPUT_WATERMARK_V2,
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
        }
    }

    let tx = Arc::new(Mutex::new(stream.try_clone().unwrap()));
    let total_frames = Arc::new(AtomicU64::new(0));
    let current_gen = Arc::new(AtomicU64::new(generation_id));
    let tracker = Arc::new(Mutex::new(ContiguousInputTracker::default()));
    let drafts: Arc<Mutex<BTreeMap<u64, String>>> = Arc::new(Mutex::new(BTreeMap::new()));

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

    let render = |w: &mut Win, is_first: bool, ready_ctx: Option<(&str, u64, u64, u64)>| {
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
        if let Some((tx_id, rev, topo, sg)) = ready_ctx {
            let _ = write_surface_frame(
                &mut *s,
                &WorkerToShell::ReadyToPresent(ReadyToPresentToken {
                    tx_id: tx_id.to_string(),
                    handoff_revision: rev,
                    window_id: w.desc.window_id,
                    topology_epoch: topo,
                    resize_token: w.resize_token,
                    surface_generation: sg,
                    frame_seq: w.frame_seq,
                    slot_index: idx,
                    handoff_consumed: true,
                }),
            );
        }
    };

    for w in wins.values_mut() {
        render(w, true, None);
    }

    let apply_handoff_env = |env: HandoffEnvelope, drafts: &Arc<Mutex<BTreeMap<u64, String>>>| {
        if let Some(items) = env.get_section::<Vec<ComposerDraftSnapshot>>(SECTION_COMPOSER_DRAFTS)
        {
            let mut g = drafts.lock();
            for item in items {
                if let Some(wid_str) = item.session_id.strip_prefix("win-") {
                    if let Ok(wid) = wid_str.parse::<u64>() {
                        g.insert(wid, item.text);
                    }
                }
            }
        }
    };

    let process_input = |ev: snaildock_domain::SequencedInputEvent| {
        tracker.lock().record_dispatched(ev.window_id, ev.input_seq);
        let wid = ev.window_id;
        let seq = ev.input_seq;
        let event_id = ev.event_id.clone();

        // Delayed seq 11 test: hold completion on a background thread until sentinel file disappears!
        if seq == 11 && hold_seq11_file.as_ref().is_some_and(|p| p.exists()) {
            let hold_path = hold_seq11_file.clone().unwrap();
            let tr = Arc::clone(&tracker);
            let dr = Arc::clone(&drafts);
            let tx_c = Arc::clone(&tx);
            let wv = worker_version.clone();
            let al = audit_log.clone();
            thread::spawn(move || {
                while hold_path.exists() {
                    thread::sleep(Duration::from_millis(15));
                }
                if let RemoteInputEvent::KeyDown {
                    key_char: Some(ref ch),
                    ..
                } = ev.event
                {
                    let mut g = dr.lock();
                    let entry = g.entry(wid).or_default();
                    entry.push_str(ch);
                    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&al) {
                        let _ = writeln!(f, "DRAFT version={wv} wid={wid} text={entry}");
                    }
                }
                let (gc, wc) = {
                    let mut t = tr.lock();
                    t.record_applied(Some(wid), seq);
                    (t.global_contiguous_applied(), t.window_contiguous_applied(wid))
                };
                let _ = write_surface_frame(
                    &mut *tx_c.lock(),
                    &WorkerToShell::InputApplied {
                        last_applied_seq: gc,
                        window_id: Some(wid),
                        applied_seq: Some(seq),
                        applied_window_seq: Some(wc),
                        op_acks: vec![],
                        op_outcomes: vec![],
                    },
                );
            });
            return;
        }

        let mut op_acks = Vec::new();
        let mut op_outcomes = Vec::new();
        match &ev.event {
            RemoteInputEvent::Ime(RemoteImeEvent::InsertText { text }) => {
                log_event(&format!(
                    "INPUT version={worker_version} wid={wid} seq={seq} len={}",
                    text.len()
                ));
            }
            RemoteInputEvent::KeyDown {
                key,
                key_char,
                modifiers,
                ..
            } => {
                if modifiers.platform || modifiers.control || modifiers.alt {
                    log_event(&format!("SHORTCUT version={worker_version} key={key}"));
                } else if key.eq_ignore_ascii_case("enter") {
                    if let Some(ref cf) = cmd_log {
                        if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(cf)
                        {
                            let _ = writeln!(f, "EXEC version={worker_version} op={event_id}");
                        }
                    }
                    if claim_cored_and_crash_before_ack {
                        if let Some(ref cs) = cored_sock {
                            let cli = CoredClient::new(cs.clone());
                            cli.set_generation_id(current_gen.load(Ordering::Acquire));
                            let _ = cli.claim_side_effect_op(&event_id);
                        }
                        std::process::exit(99);
                    }
                    if unledgered_crash_on_enter {
                        std::process::exit(99);
                    }
                    if commit_enter_then_crash {
                        op_acks.push(event_id.clone());
                        op_outcomes.push(OpAckRecord {
                            op_id: event_id.clone(),
                            input_seq: seq,
                            window_id: wid,
                            status: OpCommitStatus::Committed,
                            detail: Some("committed_enter".into()),
                        });
                    }
                } else if let Some(ch) = key_char {
                    log_event(&format!(
                        "INPUT version={worker_version} wid={wid} seq={seq} key={key}"
                    ));
                    let mut g = drafts.lock();
                    let entry = g.entry(wid).or_default();
                    entry.push_str(ch);
                    log_event(&format!("DRAFT version={worker_version} wid={wid} text={entry}"));
                }
            }
            RemoteInputEvent::MenuAction { action_id } => {
                if reject_menu_not_exec {
                    op_outcomes.push(OpAckRecord {
                        op_id: event_id.clone(),
                        input_seq: seq,
                        window_id: wid,
                        status: OpCommitStatus::ConfirmedNotExecuted,
                        detail: Some("rejected_pre_mutation".into()),
                    });
                } else {
                    log_event(&format!(
                        "MENU_EXEC version={worker_version} action={action_id}"
                    ));
                    op_acks.push(event_id.clone());
                    op_outcomes.push(OpAckRecord {
                        op_id: event_id.clone(),
                        input_seq: seq,
                        window_id: wid,
                        status: OpCommitStatus::Committed,
                        detail: Some("menu_executed".into()),
                    });
                }
            }
            RemoteInputEvent::MouseDown { .. } => {
                log_event(&format!("CLICK version={worker_version} wid={wid}"));
                if crash_on_mousedown {
                    std::process::exit(99);
                }
            }
            _ => {}
        }

        let (gc, wc) = {
            let mut t = tracker.lock();
            t.record_applied(Some(wid), seq);
            (t.global_contiguous_applied(), t.window_contiguous_applied(wid))
        };
        let frame = WorkerToShell::InputApplied {
            last_applied_seq: gc,
            window_id: Some(wid),
            applied_seq: Some(seq),
            applied_window_seq: Some(wc),
            op_acks,
            op_outcomes,
        };
        let _ = write_surface_frame(&mut *tx.lock(), &frame);
        if inject_dup_ooo && (seq == 10 || seq == 12) {
            // Deliberately emit duplicate ACK to verify idempotency!
            let _ = write_surface_frame(&mut *tx.lock(), &frame);
        }
        if commit_enter_then_crash
            && matches!(&ev.event, RemoteInputEvent::KeyDown { key, .. } if key.eq_ignore_ascii_case("enter"))
        {
            // Give Shell 50ms to read the Committed InputApplied ACK, then crash!
            thread::sleep(Duration::from_millis(50));
            std::process::exit(99);
        }
    };

    let mut export_count = 0usize;
    while let Ok(Some(msg)) = read_surface_frame::<_, ShellToWorker>(&mut stream, MAX_HSP_FRAME_BYTES)
    {
        match msg {
            ShellToWorker::Input(ev) => {
                process_input(ev);
            }
            ShellToWorker::FreezeAndExportHandoff {
                tx_id,
                handoff_revision,
                last_input_seq,
                expected_window_seqs,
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
                if hang_main_file.as_ref().is_some_and(|p| p.exists()) {
                    // Simulate hung GPUI main thread past Shell's 600ms barrier export timeout.
                    thread::sleep(Duration::from_millis(750));
                }
                let mut env = HandoffEnvelope {
                    captured_at_mono_ms: monotonic_ms(),
                    ..Default::default()
                };
                let items: Vec<ComposerDraftSnapshot> = drafts
                    .lock()
                    .iter()
                    .map(|(&wid, text)| ComposerDraftSnapshot {
                        session_id: format!("win-{wid}"),
                        text: text.clone(),
                        cursor_byte: text.len(),
                        selection_start: None,
                        history_index: None,
                    })
                    .collect();
                let _ = env.put_section(SECTION_COMPOSER_DRAFTS, &items);

                let save_hung = hang_save_file.as_ref().is_some_and(|p| p.exists());
                let lie_export = lie_export_file.as_ref().is_some_and(|p| p.exists());
                let (actual_applied, by_win, received_max, caught_up) = {
                    let tr = tracker.lock();
                    (
                        tr.global_contiguous_applied(),
                        tr.window_contiguous_applied_map(),
                        tr.global_received_max(),
                        tr.is_caught_up(last_input_seq, &expected_window_seqs),
                    )
                };
                let (rep_seq, rep_recv, rep_by_win, coherent, reason) = if lie_export {
                    // Simulate a buggy worker attempting to mask unapplied inputs with `.max()`!
                    let fake_map = expected_window_seqs.clone();
                    (last_input_seq, last_input_seq, fake_map, true, None)
                } else if save_hung {
                    (
                        actual_applied,
                        received_max,
                        by_win,
                        false,
                        Some("in_flight_document_save".into()),
                    )
                } else {
                    (
                        actual_applied,
                        received_max,
                        by_win,
                        caught_up,
                        (!caught_up).then(|| {
                            format!(
                                "unapplied_inputs(applied={actual_applied},expected={last_input_seq},received={received_max})"
                            )
                        }),
                    )
                };
                let _ = write_surface_frame(
                    &mut *tx.lock(),
                    &WorkerToShell::HandoffExported {
                        tx_id,
                        handoff_revision,
                        last_input_seq: rep_seq,
                        applied_seq_by_window: rep_by_win,
                        last_received_input_seq: rep_recv,
                        coherent,
                        incoherence_reason: reason,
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
                apply_handoff_env(handoff, &drafts);
                let sg = current_gen.load(Ordering::Acquire);
                for w in wins.values_mut() {
                    render(w, false, Some((&tx_id, handoff_revision, topology_epoch, sg)));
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
                current_gen.store(generation_id, Ordering::Release);
                tracker
                    .lock()
                    .seed_baseline(baseline_input_seq, &baseline_window_seqs);
                if let Some(env) = handoff {
                    apply_handoff_env(env, &drafts);
                }
                {
                    let g = drafts.lock();
                    let w1_txt = g.get(&1).cloned().unwrap_or_default();
                    let w2_txt = g.get(&2).cloned().unwrap_or_default();
                    log_event(&format!(
                        "PROMOTED version={worker_version} w1={w1_txt} w2={w2_txt}"
                    ));
                }
                for ev in replay_inputs {
                    process_input(ev);
                }
                for w in wins.values_mut() {
                    render(
                        w,
                        false,
                        Some((&tx_id, handoff_revision, topology_epoch, generation_id)),
                    );
                }
            }
            ShellToWorker::RestoreFromStandby {
                generation_id,
                replay_inputs,
                settled_skipped_seqs,
            } => {
                current_gen.store(generation_id, Ordering::Release);
                {
                    let mut tr = tracker.lock();
                    for (wid, seq) in settled_skipped_seqs {
                        tr.record_settled_skipped(wid, seq);
                    }
                }
                for ev in replay_inputs {
                    process_input(ev);
                }
                for w in wins.values_mut() {
                    render(w, false, None);
                }
            }
            ShellToWorker::ProbeMainThread { probe_id } => {
                let (applied, by_win) = {
                    let t = tracker.lock();
                    (t.global_contiguous_applied(), t.window_contiguous_applied_map())
                };
                let _ = write_surface_frame(
                    &mut *tx.lock(),
                    &WorkerToShell::MainThreadPong {
                        probe_id,
                        frame_count: total_frames.load(Ordering::Relaxed),
                        last_applied_input_seq: applied,
                        applied_seq_by_window: by_win,
                    },
                );
            }
            ShellToWorker::Shutdown => break,
            _ => {}
        }
    }
}
