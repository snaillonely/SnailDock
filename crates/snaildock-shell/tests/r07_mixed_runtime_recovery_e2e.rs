//! R07 Measured Component Status, Deferred Components & Mixed-Generation Recovery E2E Suite
//! (`docs/updates.md`).

use std::collections::{BTreeMap, HashMap};
use std::fs;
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
    RemoteCursorStyle, RemoteDisplayInfo, RemoteWindowAction, RemoteWindowDescriptor,
    ShellToWorker, UpdatePhase, WorkerToShell, HOST_SURFACE_PROTOCOL_VERSION, SHELL_ABI_VERSION,
    SHELL_ACTIVATION_EPOCH, SHELL_CAP_ACTIVITY_REPORT_V1, SHELL_CAP_INPUT_WATERMARK_V2,
    SHELL_CAP_MENUS_V1, SHELL_CAP_SHADOW_FRAME_GATE_V2, SHELL_CAP_UNIFIED_UPDATE_V1,
    SHELL_CAP_UPDATE_SNAPSHOT_V2,
};
use snaildock_shell::{
    resolve_startup_runtime_binaries, OrchestratorConfig, ShellOrchestrator, ShellPresenter,
    StartupBundledBinaries, StartupLiveDaemons, UpgradeCoordinator,
};
use snaildock_sys::{
    monotonic_ms, read_surface_frame, recv_fds_with_payload, write_surface_frame,
    SharedPixelSurface,
};
use snaildock_terminal::MuxClient;
use snaildock_update::{
    compute_bundle_tree_seal, generate_ed25519_keypair, sha256_file_hex, sign_release_payload,
    AppleSignaturePolicy, ArchiveSpec, BundleAdapter, BundleSpec, BundleVerificationReport,
    ComponentId, ComponentSpec, ErrorStage, InstalledBundleCheck, LiveComponentInventory,
    ProtocolRange, ReleaseChannel, ReleaseId, ReleasePayload, RuntimeSetRecord, TrustRoot,
    TrustedPublicKey, UpdateEngine, UpdateError, UpdateErrorCode, UpdatePolicy, UpdateProxy,
    UpdateResult, PRODUCT_NAME, STABLE_BUNDLE_ID, UPDATE_ENGINE_SCHEMA_V1,
};

const MAX_HSP_FRAME_BYTES: usize = 32 * 1024 * 1024;

fn make_temp_dir(tag: &str) -> PathBuf {
    static SEQ: AtomicUsize = AtomicUsize::new(1);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = PathBuf::from(format!("/tmp/snaildock-r07-{tag}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn workspace_bin(name: &str) -> PathBuf {
    snaildock_sys::locate_workspace_binary(name)
}

fn copy_and_resign_distinct_binary(src: &Path, dst: &Path, label: &str) {
    fs::create_dir_all(dst.parent().unwrap()).unwrap();
    fs::copy(src, dst).unwrap();
    fs::set_permissions(dst, fs::Permissions::from_mode(0o755)).unwrap();
    #[cfg(target_os = "macos")]
    {
        let out = Command::new("/usr/bin/codesign")
            .args(["--force", "--sign", "-", "--identifier", label])
            .arg(dst)
            .stdin(Stdio::null())
            .output()
            .expect("invoke codesign for isolated distinct test binary");
        assert!(
            out.status.success(),
            "codesign failed for {}: {}",
            dst.display(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    #[cfg(not(target_os = "macos"))]
    let _ = label;
}

struct ChildGuard(Child);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct R07Presenter {
    windows: Mutex<Vec<RemoteWindowDescriptor>>,
    stamps: Mutex<HashMap<u64, u32>>,
}

impl R07Presenter {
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

impl ShellPresenter for R07Presenter {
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
        is_active: true,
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

struct R07TestAdapter {
    dmg_to_app: Mutex<BTreeMap<String, PathBuf>>,
}

impl R07TestAdapter {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            dmg_to_app: Mutex::new(BTreeMap::new()),
        })
    }

    fn register(&self, dmg_sha: &str, app_dir: PathBuf) {
        self.dmg_to_app.lock().insert(dmg_sha.to_string(), app_dir);
    }
}

impl BundleAdapter for R07TestAdapter {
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
        let plist = snaildock_update::read_bundle_plist_meta(app_bundle).ok();
        Ok(InstalledBundleCheck {
            bundle_id: trust.bundle_id.clone(),
            version: plist
                .as_ref()
                .map(|p| p.short_version.clone())
                .unwrap_or_else(|| env!("CARGO_PKG_VERSION").into()),
            build: plist.map(|p| p.build_number).unwrap_or(1),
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

fn create_r07_worker_wrapper(path: &Path, version: &str, stamp: u32, crash_on_promote: bool) {
    let exe = std::env::current_exe().unwrap();
    let crash_flag = if crash_on_promote { "1" } else { "0" };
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
             --surface-socket) export SNAILDOCK_SURFACE_SOCK=\"$2\"; shift 2 ;;\n\
             *) shift ;;\n\
           esac\n\
         done\n\
         export R07_WORKER_VERSION='{version}'\n\
         export R07_WORKER_STAMP='{stamp}'\n\
         export R07_CRASH_ON_PROMOTE='{crash_flag}'\n\
         exec '{}' --exact r07_mock_worker_entrypoint --ignored --nocapture --quiet\n",
        exe.display()
    );
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

struct R07Fixture {
    app_dir: PathBuf,
    dmg_path: PathBuf,
    envelope_path: PathBuf,
    release_id: ReleaseId,
    payload: ReleasePayload,
}

#[allow(clippy::too_many_arguments)]
fn build_signed_fixture_with_bins(
    root: &Path,
    adapter: &R07TestAdapter,
    pkcs8_priv: &[u8],
    version: &str,
    build: u64,
    stamp: u32,
    crash_worker_on_promote: bool,
    real_muxd_src: Option<(&Path, &str)>,
    real_cored_src: Option<(&Path, &str)>,
) -> R07Fixture {
    build_signed_fixture_full(
        root,
        adapter,
        pkcs8_priv,
        version,
        build,
        stamp,
        crash_worker_on_promote,
        real_muxd_src,
        real_cored_src,
        ProtocolRange(1, 1),
    )
}

#[allow(clippy::too_many_arguments)]
fn build_signed_fixture_full(
    root: &Path,
    adapter: &R07TestAdapter,
    pkcs8_priv: &[u8],
    version: &str,
    build: u64,
    stamp: u32,
    crash_worker_on_promote: bool,
    real_muxd_src: Option<(&Path, &str)>,
    real_cored_src: Option<(&Path, &str)>,
    muxd_handoff_read: ProtocolRange,
) -> R07Fixture {
    let app_dir = root.join(format!("cand-{version}-b{build}-{stamp:x}.app"));
    let _ = fs::remove_dir_all(&app_dir);
    for cid in ComponentId::ALL {
        let p = app_dir.join(cid.bundle_rel_path());
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        match cid {
            ComponentId::UiWorker => {
                create_r07_worker_wrapper(&p, version, stamp, crash_worker_on_promote);
            }
            ComponentId::Muxd if real_muxd_src.is_some() => {
                let (src, label) = real_muxd_src.unwrap();
                copy_and_resign_distinct_binary(src, &p, label);
            }
            ComponentId::Cored if real_cored_src.is_some() => {
                let (src, label) = real_cored_src.unwrap();
                copy_and_resign_distinct_binary(src, &p, label);
            }
            _ => {
                fs::write(&p, format!("#!/bin/sh\necho {}-{version}-{build}-{stamp:x}\n", cid.as_str()))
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
            handoff_read: match cid {
                ComponentId::Muxd => Some(muxd_handoff_read),
                ComponentId::UiWorker | ComponentId::Cored => Some(ProtocolRange(1, 1)),
                _ => None,
            },
            handoff_write: matches!(cid, ComponentId::UiWorker | ComponentId::Muxd | ComponentId::Cored)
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
        commit: "r07commit".into(),
        published_at: "2026-12-26T00:00:00Z".into(),
        key_id: "r07-key".into(),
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
    let (_env, raw_env) = sign_release_payload(pkcs8_priv, "r07-key", &payload).unwrap();
    let envelope_path = root.join(format!("env-{version}-b{build}-{stamp:x}.json"));
    fs::write(&envelope_path, &raw_env).unwrap();
    let (_, raw_payload) = snaildock_update::parse_release_envelope(&raw_env).unwrap();
    let release_id = ReleaseId::from_payload_bytes(&raw_payload);
    R07Fixture {
        app_dir,
        dmg_path,
        envelope_path,
        release_id,
        payload,
    }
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

/// R07 TS-1: Unwritable disk -> RuntimeCommitted + bundle_sync_pending + shell_restart_required
/// (NEVER FullyApplied), accurate measured component builds/provenance/hook disk health,
/// disk-only retry skips UI worker cutover (same worker PID!), immutable running Shell hash across
/// disk swap -> AwaitingShellRestart (NEVER FullyApplied!), plus journal reopen & doctor parity!
#[test]
fn r07_unwritable_disk_must_report_runtime_committed_bundle_sync_pending_not_fully_applied() {
    let dir = make_temp_dir("unwritable-disk");
    let (priv_k, pub_k) = generate_ed25519_keypair().unwrap();
    let adapter = R07TestAdapter::new();
    let trust = TrustRoot {
        channel: ReleaseChannel::Stable,
        bundle_id: STABLE_BUNDLE_ID.into(),
        trusted_keys: vec![TrustedPublicKey {
            key_id: "r07-key".into(),
            public_key_bytes: pub_k,
            public_key_hex: String::new(),
        }],
        apple_team_id: Some("TESTTEAM01".into()),
        apple_signature_policy: AppleSignaturePolicy::IsolatedDevAdHoc,
        github_repo: "owner/repo".into(),
    };

    // Install v1 `.app` into ro_parent so we have a real BootstrapAnchor + immutable v1 Shell hash!
    let v1 = build_signed_fixture_with_bins(
        &dir,
        &adapter,
        &priv_k,
        "0.1.6",
        10,
        0xFF_11_11_11,
        false,
        None,
        None,
    );
    let ro_parent = dir.join("readonly-apps");
    let target_app = ro_parent.join("SnailDock.app");
    copy_dir_recursive(&v1.app_dir, &target_app).unwrap();
    let v1_shell_hash = sha256_file_hex(&target_app.join(ComponentId::Shell.bundle_rel_path())).unwrap();

    let data_dir = dir.join("data");
    let engine = Arc::new(UpdateEngine::open(&data_dir, trust.clone(), adapter.clone()).unwrap());
    let anchor = engine.import_bootstrap_anchor(&target_app).unwrap();

    // Make parent directory read-only so disk bundle CANNOT be synced!
    fs::set_permissions(&ro_parent, fs::Permissions::from_mode(0o555)).unwrap();

    let pres = R07Presenter::new(vec![sample_window(1)]);
    let cfg = OrchestratorConfig {
        data_dir: data_dir.clone(),
        shell_version: "0.1.6".into(),
        shell_build: 10,
        target_app_bundle_override: Some(target_app.clone()),
        startup_shell_hash_override: Some(v1_shell_hash.clone()),
        prefer_iosurface: false,
        shadow_warmup_timeout: Duration::from_secs(5),
        post_promote_ready_timeout: Duration::from_millis(800),
        probation_duration: Duration::from_millis(200),
        ..Default::default()
    };
    let orch = ShellOrchestrator::new(cfg, pres.clone());
    let coord = UpgradeCoordinator::new(
        Arc::clone(&engine),
        orch.clone(),
        UpdatePolicy::default(),
        UpdateProxy::default(),
    );
    orch.attach_coordinator(coord.clone());

    let w1 = target_app.join(ComponentId::UiWorker.bundle_rel_path());
    orch.start_initial_worker(&w1, "0.1.6").unwrap();
    assert!(wait_until(Duration::from_secs(3), || {
        pres.latest_stamp(1) == Some(0xFF_11_11_11)
    }));

    let v2 = build_signed_fixture_with_bins(
        &dir,
        &adapter,
        &priv_k,
        "0.2.0",
        70,
        0xFF_22_22_22,
        false,
        None,
        None,
    );
    let snap = coord
        .import_local_sync(&v2.dmg_path, &v2.envelope_path, false, false)
        .unwrap();

    // Restore permissions BEFORE assertions so temp cleanup never fails on panic!
    let _ = fs::set_permissions(&ro_parent, fs::Permissions::from_mode(0o755));

    // 1. Unwritable disk MUST report RuntimeCommitted + bundle_sync_pending + shell_restart_required!
    assert_eq!(
        snap.phase,
        UpdatePhase::RuntimeCommitted,
        "unwritable disk must report RuntimeCommitted + bundle_sync_pending, NEVER FullyApplied! got: {snap:?}"
    );
    assert!(snap.bundle_sync_pending, "bundle_sync_pending must be true: {snap:?}");
    assert!(
        snap.shell_restart_required,
        "shell_restart_required must ALSO be preserved independently: {snap:?}"
    );
    assert_eq!(snap.next_action, "retry_bundle_sync");
    assert!(
        snap.deferred_reason
            .as_deref()
            .unwrap_or("")
            .contains("not writable"),
        "expected permission reason, got: {:?}",
        snap.deferred_reason
    );

    // 2. Measured component identities MUST be real (NO fake shell_build on Worker, NO fake "healthy" on Hook!).
    let shell_c = snap
        .runtime_components
        .iter()
        .find(|c| c.role == "shell")
        .unwrap();
    assert_eq!(shell_c.component_hash, v1_shell_hash);
    assert_eq!(shell_c.build, 10);
    assert_eq!(shell_c.bootstrap_id.as_deref(), Some(anchor.bootstrap_id.as_str()));

    let worker_c = snap
        .runtime_components
        .iter()
        .find(|c| c.role == "ui_worker")
        .unwrap();
    assert_eq!(worker_c.build, 70, "Worker build must be real verified build 70, not shell build 10!");
    assert_eq!(
        worker_c.release_id.as_deref(),
        Some(v2.release_id.to_hex().as_str())
    );
    assert!(worker_c.pid_start_identity.is_some());
    assert!(worker_c.writer_epoch > 0);

    let hook_c = snap
        .runtime_components
        .iter()
        .find(|c| c.role == "hook")
        .unwrap();
    assert_eq!(hook_c.pid, None, "Hook is a disk CLI entry, not a persistent PID");
    assert_eq!(
        hook_c.health, "disk_entry_verified",
        "Hook must distinguish verified disk entry from running daemon health"
    );

    // 3. Reopen journal offline: snapshot_from_journal & doctor_report MUST match online snapshot!
    let reopened1 = UpdateEngine::open(&data_dir, trust.clone(), adapter.clone()).unwrap();
    let offline1 = reopened1.snapshot_from_journal(1, false).unwrap();
    let doc1 = reopened1
        .doctor_report(Some(&target_app), &UpdateProxy::default(), false)
        .unwrap();
    assert_eq!(offline1.phase, UpdatePhase::RuntimeCommitted);
    assert!(offline1.bundle_sync_pending);
    assert!(offline1.shell_restart_required);
    assert_eq!(offline1.next_action, "retry_bundle_sync");
    assert!(offline1
        .runtime_components
        .iter()
        .all(|c| c.health == "live_not_probed"));
    assert_eq!(doc1["evaluated_status"]["phase"], "runtime_committed");
    assert_eq!(doc1["evaluated_status"]["bundle_sync_pending"], true);
    assert_eq!(doc1["evaluated_status"]["shell_restart_required"], true);

    // 4. Now directory is writable again: retry ONLY syncs disk — MUST NOT restart UI Worker!
    let worker_pid_before_retry = orch.active_worker_pid().unwrap();
    let tx_id = snap.tx_id.clone().unwrap();
    let snap_after_retry = coord.retry_sync(&tx_id).unwrap();
    let worker_pid_after_retry = orch.active_worker_pid().unwrap();

    assert_eq!(
        worker_pid_after_retry, worker_pid_before_retry,
        "disk-only retry MUST NOT restart or re-cutover already-updated UI Worker!"
    );
    assert_eq!(
        compute_bundle_tree_seal(&target_app).unwrap().tree_sha256,
        v2.payload.bundle.tree_sha256,
        "disk .app must now match v2 tree"
    );
    // Running old Shell MUST STILL report immutable v1_shell_hash (NOT replaced v2 disk hash!) -> AwaitingShellRestart!
    assert_eq!(
        snap_after_retry.phase,
        UpdatePhase::AwaitingShellRestart,
        "disk is now v2 while running Shell is STILL old v1 -> MUST report AwaitingShellRestart, NEVER FullyApplied! got: {snap_after_retry:?}"
    );
    assert!(!snap_after_retry.bundle_sync_pending);
    assert!(snap_after_retry.shell_restart_required);
    assert_eq!(snap_after_retry.next_action, "restart_shell");
    let shell_after = snap_after_retry
        .runtime_components
        .iter()
        .find(|c| c.role == "shell")
        .unwrap();
    assert_eq!(
        shell_after.component_hash, v1_shell_hash,
        "running old Shell hash must remain immutable even after disk .app was replaced!"
    );

    // 5. Re-running apply when disk is ALREADY v2 & worker is ALREADY v2 while old Shell is STILL
    //    alive MUST STILL report AwaitingShellRestart (NEVER FullyApplied!) and NEVER restart Worker!
    let snap_again = coord.apply_sync(None, false).unwrap();
    assert_eq!(orch.active_worker_pid().unwrap(), worker_pid_before_retry);
    assert_eq!(snap_again.phase, UpdatePhase::AwaitingShellRestart);
    assert!(snap_again.shell_restart_required);
    assert!(!snap_again.bundle_sync_pending);

    // 6. Reopen journal again -> offline snapshot & doctor BOTH agree on AwaitingShellRestart!
    let reopened2 = UpdateEngine::open(&data_dir, trust, adapter).unwrap();
    let offline2 = reopened2.snapshot_from_journal(2, false).unwrap();
    let doc2 = reopened2
        .doctor_report(Some(&target_app), &UpdateProxy::default(), false)
        .unwrap();
    assert_eq!(offline2.phase, UpdatePhase::AwaitingShellRestart);
    assert!(offline2.shell_restart_required);
    assert!(!offline2.bundle_sync_pending);
    assert_eq!(doc2["evaluated_status"]["phase"], "awaiting_shell_restart");
    assert_eq!(doc2["evaluated_status"]["shell_restart_required"], true);
    assert_eq!(doc2["evaluated_status"]["bundle_sync_pending"], false);

    orch.shutdown_all();
    let _ = fs::remove_dir_all(&dir);
}

/// R07 TS-2: Real `muxd` upgrades cleanly to v2 while candidate UI Worker fails probation and rolls
/// back to v1 Standby -> coordinator MUST persist the mixed runtime set (`muxd=v2, worker=v1`),
/// retain BOTH slots across GC, report `PartialCompatible` with `ui_worker` deferred reason, match
/// offline `snapshot_from_journal` + `doctor_report`, and cleanly downgrade for legacy HSP receivers!
#[test]
fn r07_partial_compatible_muxd_upgraded_ui_rolled_back_preserves_refs_and_journal_parity() {
    let dir = make_temp_dir("partial-mix");
    let (priv_k, pub_k) = generate_ed25519_keypair().unwrap();
    let adapter = R07TestAdapter::new();
    let trust = TrustRoot {
        channel: ReleaseChannel::Stable,
        bundle_id: STABLE_BUNDLE_ID.into(),
        trusted_keys: vec![TrustedPublicKey {
            key_id: "r07-key".into(),
            public_key_bytes: pub_k,
            public_key_hex: String::new(),
        }],
        apple_team_id: Some("TESTTEAM01".into()),
        apple_signature_policy: AppleSignaturePolicy::IsolatedDevAdHoc,
        github_repo: "owner/repo".into(),
    };

    let real_muxd = workspace_bin("snaildock-muxd");
    let v1 = build_signed_fixture_with_bins(
        &dir,
        &adapter,
        &priv_k,
        "0.1.6",
        10,
        0xFF_33_33_33,
        false,
        Some((&real_muxd, "com.isnailbook.snaildock.r07.muxd.v1")),
        None,
    );
    // v2 has real re-signed distinct muxd binary (different SHA-256 -> triggers real in-place execv!),
    // AND a candidate worker that crashes immediately after PromoteToActive so UI rolls back to v1!
    let v2 = build_signed_fixture_with_bins(
        &dir,
        &adapter,
        &priv_k,
        env!("CARGO_PKG_VERSION"),
        80,
        0xFF_44_44_44,
        true,
        Some((&real_muxd, "com.isnailbook.snaildock.r07.muxd.v2")),
        None,
    );

    let target_app = dir.join("SnailDock.app");
    copy_dir_recursive(&v1.app_dir, &target_app).unwrap();
    let v1_shell_hash = sha256_file_hex(&target_app.join(ComponentId::Shell.bundle_rel_path())).unwrap();
    let v1_muxd_bin = target_app.join(ComponentId::Muxd.bundle_rel_path());

    // Start isolated real v1 `snaildock-muxd` on a short Unix socket path (< 96 bytes).
    let mux_sock = dir.join("m.sock");
    let _mux_child = ChildGuard(
        Command::new(&v1_muxd_bin)
            .args(["--socket"])
            .arg(&mux_sock)
            .env("SNAILDOCK_DATA_DIR", dir.join("data"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn isolated v1 muxd"),
    );
    assert!(
        wait_until(Duration::from_secs(4), || {
            MuxClient::connect(&mux_sock, "0.1.6")
                .and_then(|c| c.ping_detailed())
                .is_ok()
        }),
        "v1 muxd failed to start"
    );
    let mux_before = MuxClient::connect(&mux_sock, "0.1.6")
        .unwrap()
        .ping_detailed()
        .unwrap();

    let data_dir = dir.join("data");
    let engine = Arc::new(UpdateEngine::open(&data_dir, trust.clone(), adapter.clone()).unwrap());
    let anchor = engine.import_bootstrap_anchor(&target_app).unwrap();

    let pres = R07Presenter::new(vec![sample_window(1)]);
    let cfg = OrchestratorConfig {
        data_dir: data_dir.clone(),
        shell_version: "0.1.6".into(),
        shell_build: 10,
        muxd_socket: Some(mux_sock.clone()),
        target_app_bundle_override: Some(target_app.clone()),
        startup_shell_hash_override: Some(v1_shell_hash),
        prefer_iosurface: false,
        shadow_warmup_timeout: Duration::from_secs(5),
        post_promote_ready_timeout: Duration::from_millis(800),
        probation_duration: Duration::from_millis(500),
        ..Default::default()
    };
    let orch = ShellOrchestrator::new(cfg, pres.clone());
    let coord = UpgradeCoordinator::new(
        Arc::clone(&engine),
        orch.clone(),
        UpdatePolicy::default(),
        UpdateProxy::default(),
    );
    orch.attach_coordinator(coord.clone());

    let w1 = target_app.join(ComponentId::UiWorker.bundle_rel_path());
    orch.start_initial_worker(&w1, "0.1.6").unwrap();
    assert!(wait_until(Duration::from_secs(3), || {
        pres.latest_stamp(1) == Some(0xFF_33_33_33)
    }));
    let w1_pid = orch.active_worker_pid().unwrap();

    // Run upgrade: muxd execv succeeds (gen 0 -> 1, same PID!), then candidate Worker crashes during
    // probation -> Shell rolls UI back to v1 Standby while keeping healthy upgraded v2 muxd!
    let snap = coord
        .import_local_sync(&v2.dmg_path, &v2.envelope_path, false, false)
        .unwrap();

    assert_eq!(
        snap.phase,
        UpdatePhase::PartialCompatible,
        "upgraded muxd + rolled-back UI Worker MUST report PartialCompatible! got: {snap:?}"
    );
    assert!(snap.partial_compatible);
    assert!(snap.bundle_sync_pending);
    assert!(snap.shell_restart_required);
    assert_eq!(snap.next_action, "apply_missing_steps");
    assert!(
        snap.deferred_components
            .iter()
            .any(|d| d.role == "ui_worker"),
        "deferred_components must list ui_worker: {:?}",
        snap.deferred_components
    );

    // Verify UI stayed on v1 Standby (same PID & stamp) while muxd ran real in-place execv!
    assert_eq!(orch.active_worker_pid().unwrap(), w1_pid);
    assert_eq!(pres.latest_stamp(1), Some(0xFF_33_33_33));
    let mux_after = MuxClient::connect(&mux_sock, "0.1.6")
        .unwrap()
        .ping_detailed()
        .unwrap();
    assert_eq!(mux_after.daemon_pid, mux_before.daemon_pid);
    assert!(
        mux_after.exec_generation > mux_before.exec_generation,
        "muxd must have upgraded in-place via execv"
    );

    // Verify measured component provenance: muxd == v2 (build 80), worker == v1 bootstrap (build 10)!
    let mux_dto = snap
        .runtime_components
        .iter()
        .find(|c| c.role == "muxd")
        .unwrap();
    assert_eq!(mux_dto.build, 80);
    assert_eq!(
        mux_dto.release_id.as_deref(),
        Some(v2.release_id.to_hex().as_str())
    );
    let worker_dto = snap
        .runtime_components
        .iter()
        .find(|c| c.role == "ui_worker")
        .unwrap();
    assert_eq!(worker_dto.build, 10);
    assert_eq!(
        worker_dto.bootstrap_id.as_deref(),
        Some(anchor.bootstrap_id.as_str())
    );
    assert_eq!(
        worker_dto.release_id, None,
        "rolled-back v1 worker must NEVER be falsely stamped with v2 release_id!"
    );

    // Verify SQLite current_runtime_set persisted mixed references & GC keeps v2 muxd slot!
    let dep = engine.journal().load_deployment().unwrap();
    let cur_set = dep.current_runtime_set.as_ref().unwrap();
    assert_eq!(
        cur_set.muxd_release.as_deref(),
        Some(v2.release_id.to_hex().as_str())
    );
    assert_eq!(
        cur_set.worker_release.as_deref(),
        Some(anchor.bootstrap_id.as_str())
    );
    let _ = engine.store().gc_unreferenced(engine.journal(), 0).unwrap();
    assert!(
        engine.open_verified(v2.release_id).is_ok(),
        "GC MUST retain v2 slot referenced by upgraded muxd in mixed current_runtime_set!"
    );

    // Reopen journal offline -> snapshot_from_journal & doctor_report MUST match PartialCompatible!
    let reopened = UpdateEngine::open(&data_dir, trust, adapter).unwrap();
    let offline = reopened.snapshot_from_journal(1, false).unwrap();
    let doc = reopened
        .doctor_report(Some(&target_app), &UpdateProxy::default(), false)
        .unwrap();
    assert_eq!(offline.phase, UpdatePhase::PartialCompatible);
    assert!(offline.partial_compatible);
    assert!(offline.bundle_sync_pending);
    assert!(offline.shell_restart_required);
    assert!(offline
        .deferred_components
        .iter()
        .any(|d| d.role == "ui_worker"));
    assert_eq!(doc["evaluated_status"]["phase"], "partial_compatible");
    assert_eq!(doc["evaluated_status"]["partial_compatible"], true);

    // Legacy HSP receiver downgrade check!
    let legacy = snap.downgrade_for_legacy_receiver();
    assert_eq!(legacy.phase, UpdatePhase::RuntimeCommitted);
    assert_eq!(legacy.result, "partial_compatible");
    assert!(legacy.partial_compatible);

    orch.shutdown_all();
    let _ = fs::remove_dir_all(&dir);
}

/// R07 TS-3: Per-role verified startup recovery (`resolve_startup_runtime_binaries`):
/// - legal mixed generation (`worker=v2, muxd=v1, cored=v2`) resolves each role independently!
/// - live compatible daemon is reused (`from_live_daemon == true`) rather than respawned!
/// - corrupted current slot falls back to verified LKG (`used_fallback_lkg == true`)!
/// - incompatible live daemon with no compatible LKG fails closed with `RecoveryRequired`!
/// - manual higher-build `.app` install re-verifies bundle & selects higher build!
#[test]
fn r07_per_role_startup_recovery_mixed_gen_higher_build_lkg_and_recovery_required() {
    let dir = make_temp_dir("startup-rec");
    let (priv_k, pub_k) = generate_ed25519_keypair().unwrap();
    let adapter = R07TestAdapter::new();
    let trust = TrustRoot {
        channel: ReleaseChannel::Stable,
        bundle_id: STABLE_BUNDLE_ID.into(),
        trusted_keys: vec![TrustedPublicKey {
            key_id: "r07-key".into(),
            public_key_bytes: pub_k,
            public_key_hex: String::new(),
        }],
        apple_team_id: Some("TESTTEAM01".into()),
        apple_signature_policy: AppleSignaturePolicy::IsolatedDevAdHoc,
        github_repo: "owner/repo".into(),
    };

    let v1 = build_signed_fixture_with_bins(&dir, &adapter, &priv_k, "0.1.6", 10, 0x11, false, None, None);
    let v2 = build_signed_fixture_with_bins(&dir, &adapter, &priv_k, "0.2.0", 20, 0x22, false, None, None);
    let v3_manual = build_signed_fixture_with_bins(&dir, &adapter, &priv_k, "0.9.0", 500, 0x99, false, None, None);

    let data_dir = dir.join("data");
    let engine = UpdateEngine::open(&data_dir, trust, adapter.clone()).unwrap();
    let cancel = snaildock_update::Cancellation::new();
    for fx in [&v1, &v2] {
        let src = snaildock_update::LocalFileSource::new(
            fx.dmg_path.clone(),
            fx.envelope_path.clone(),
        );
        let cand = engine.discover(&src, &cancel).unwrap().unwrap();
        engine.prepare(&src, &cand, "tx-seed", &cancel, |_| {}).unwrap();
    }

    // Set mixed current_runtime_set: worker=v2, muxd=v1, cored=v2; LKG = all v1!
    let mut dep = engine.journal().load_deployment().unwrap();
    dep.current_runtime_set = Some(RuntimeSetRecord {
        set_id: "rt-mixed".into(),
        shell_release: Some(v1.release_id.to_hex()),
        worker_release: Some(v2.release_id.to_hex()),
        muxd_release: Some(v1.release_id.to_hex()),
        cored_release: Some(v2.release_id.to_hex()),
        hook_release: Some(v1.release_id.to_hex()),
        verified_healthy_at: Some(chrono::Utc::now().timestamp()),
    });
    dep.last_known_good_set = Some(RuntimeSetRecord {
        set_id: "rt-lkg-v1".into(),
        shell_release: Some(v1.release_id.to_hex()),
        worker_release: Some(v1.release_id.to_hex()),
        muxd_release: Some(v1.release_id.to_hex()),
        cored_release: Some(v1.release_id.to_hex()),
        hook_release: Some(v1.release_id.to_hex()),
        verified_healthy_at: Some(chrono::Utc::now().timestamp()),
    });
    engine.journal().save_deployment(&dep).unwrap();

    let bundled_v1 = StartupBundledBinaries {
        app_bundle_path: Some(v1.app_dir.clone()),
        shell_version: "0.1.6".into(),
        shell_build: 10,
        shell_protocols: BTreeMap::from([
            ("surface".into(), ProtocolRange(1, 1)),
            ("control".into(), ProtocolRange(1, 1)),
        ]),
        worker_bin: Some(v1.app_dir.join(ComponentId::UiWorker.bundle_rel_path())),
        muxd_bin: Some(v1.app_dir.join(ComponentId::Muxd.bundle_rel_path())),
        cored_bin: Some(v1.app_dir.join(ComponentId::Cored.bundle_rel_path())),
    };

    // 1. Per-role mixed resolution: worker from v2, muxd from v1 (NOT v2!), cored from v2!
    let res_mix = resolve_startup_runtime_binaries(&engine, &bundled_v1, &StartupLiveDaemons::default())
        .expect("legal mixed generation must resolve cleanly");
    assert!(!res_mix.used_fallback_lkg);
    assert!(!res_mix.manual_higher_build_detected);
    assert_eq!(res_mix.worker.release_id, Some(v2.release_id));
    assert_eq!(res_mix.worker.build, 20);
    assert_eq!(res_mix.muxd.release_id, Some(v1.release_id), "muxd MUST stay on v1 slot, not worker's v2 slot!");
    assert_eq!(res_mix.muxd.build, 10);
    assert_eq!(res_mix.cored.release_id, Some(v2.release_id));
    assert_eq!(res_mix.cored.build, 20);

    // 2. Compatible live muxd -> marked from_live_daemon=true so startup reuses it!
    let live_compat = StartupLiveDaemons {
        muxd: Some(LiveComponentInventory {
            id: ComponentId::Muxd,
            release_id: Some(v1.release_id),
            bootstrap_id: None,
            version: "0.1.6".into(),
            build: 10,
            build_id: "muxd-live".into(),
            component_hash: v1.payload.component(ComponentId::Muxd).unwrap().sha256.clone(),
            shell_code_fingerprint: None,
            pid: Some(777),
            pid_start_identity: Some("1:2".into()),
            exec_generation: 0,
            writer_epoch: 0,
            protocols: BTreeMap::from([("mux".into(), ProtocolRange(1, 1))]),
            activation_epoch: None,
            handoff_read: Some(ProtocolRange(1, 1)),
            handoff_write: Some(1),
            db_read: None,
            db_write: None,
            reachable: true,
            health_detail: Some("healthy".into()),
        }),
        cored: None,
    };
    let res_live = resolve_startup_runtime_binaries(&engine, &bundled_v1, &live_compat).unwrap();
    assert!(res_live.muxd.from_live_daemon);
    assert!(!res_live.cored.from_live_daemon);

    // 3. Incompatible live muxd (protocol [99,99]) with NO compatible LKG -> fail-closed RecoveryRequired!
    let live_incompat = StartupLiveDaemons {
        muxd: Some(LiveComponentInventory {
            protocols: BTreeMap::from([("mux".into(), ProtocolRange(99, 99))]),
            ..live_compat.muxd.clone().unwrap()
        }),
        cored: None,
    };
    let err_incompat = resolve_startup_runtime_binaries(&engine, &bundled_v1, &live_incompat)
        .expect_err("incompatible live daemon MUST fail closed with RecoveryRequired");
    assert_eq!(err_incompat.code, UpdateErrorCode::RecoveryRequired);

    // 4. Corrupt v2 slot in ReleaseStore -> automatically falls back to verified v1 LKG!
    let v2_worker_in_store = engine
        .store()
        .release_dir(v2.release_id)
        .join("SnailDock.app")
        .join(ComponentId::UiWorker.bundle_rel_path());
    fs::write(&v2_worker_in_store, "CORRUPTED").unwrap();

    let res_lkg = resolve_startup_runtime_binaries(&engine, &bundled_v1, &StartupLiveDaemons::default())
        .expect("corrupted current set must fall back to verified LKG");
    assert!(res_lkg.used_fallback_lkg);
    assert_eq!(res_lkg.worker.release_id, Some(v1.release_id));
    assert_eq!(res_lkg.muxd.release_id, Some(v1.release_id));
    assert_eq!(res_lkg.cored.release_id, Some(v1.release_id));

    // 5. Manual higher-build install (build 500 > stored max build 20) -> re-verifies & uses build 500!
    let bundled_v3 = StartupBundledBinaries {
        app_bundle_path: Some(v3_manual.app_dir.clone()),
        shell_version: "0.9.0".into(),
        shell_build: 500,
        shell_protocols: BTreeMap::from([
            ("surface".into(), ProtocolRange(1, 1)),
            ("control".into(), ProtocolRange(1, 1)),
        ]),
        worker_bin: Some(v3_manual.app_dir.join(ComponentId::UiWorker.bundle_rel_path())),
        muxd_bin: Some(v3_manual.app_dir.join(ComponentId::Muxd.bundle_rel_path())),
        cored_bin: Some(v3_manual.app_dir.join(ComponentId::Cored.bundle_rel_path())),
    };
    let res_manual = resolve_startup_runtime_binaries(&engine, &bundled_v3, &StartupLiveDaemons::default())
        .expect("manual higher-build install must re-verify and select higher build");
    assert!(res_manual.manual_higher_build_detected);
    assert_eq!(res_manual.worker.build, 500);
    assert_eq!(res_manual.worker.version, "0.9.0");
    assert_eq!(
        engine
            .journal()
            .load_deployment()
            .unwrap()
            .bootstrap_anchor
            .unwrap()
            .build,
        500
    );

    let _ = fs::remove_dir_all(&dir);
}

/// R07 TS-4: Complete remaining rows of Doc 08 R07's 7-row truth table through REAL
/// `UpgradeCoordinator` + journal reopen + `resolve_startup_runtime_binaries`:
/// - Row 1 (`Ready` via stage_only)
/// - Row 2 (`WaitingSafe` via active drag safe-point)
/// - Row 3a (`PartialCompatible`: UI Worker v2 + compatible old v1 `muxd` deferred by planner,
///   preserving mixed `worker=v2, muxd=v1` refs through reopen & startup recovery!)
/// - Row 6 (`RecoveryRequired` via corrupted `pending_install_json` taking top priority)
/// - Row 7 (`FullyApplied` when all roles including running Shell + disk match target!)
#[test]
fn r07_coordinator_remaining_table_rows_ready_waiting_partial_deferred_daemon_recovery_and_fully_applied() {
    let dir = make_temp_dir("table-ts");
    let (priv_k, pub_k) = generate_ed25519_keypair().unwrap();
    let adapter = R07TestAdapter::new();
    let trust = TrustRoot {
        channel: ReleaseChannel::Stable,
        bundle_id: STABLE_BUNDLE_ID.into(),
        trusted_keys: vec![TrustedPublicKey {
            key_id: "r07-key".into(),
            public_key_bytes: pub_k,
            public_key_hex: String::new(),
        }],
        apple_team_id: Some("TESTTEAM01".into()),
        apple_signature_policy: AppleSignaturePolicy::IsolatedDevAdHoc,
        github_repo: "owner/repo".into(),
    };

    let real_muxd = workspace_bin("snaildock-muxd");
    let v1 = build_signed_fixture_full(
        &dir,
        &adapter,
        &priv_k,
        "0.1.6",
        10,
        0xFF_55_55_55,
        false,
        Some((&real_muxd, "com.isnailbook.snaildock.r07.ts4.muxd.v1")),
        None,
        ProtocolRange(1, 1),
    );
    // v2 declares muxd handoff_read=[2,2] while v1 muxd writes 1 -> planner safely defers compatible v1 muxd!
    let v2 = build_signed_fixture_full(
        &dir,
        &adapter,
        &priv_k,
        "0.2.0",
        30,
        0xFF_66_66_66,
        false,
        Some((&real_muxd, "com.isnailbook.snaildock.r07.ts4.muxd.v2")),
        None,
        ProtocolRange(2, 2),
    );

    let target_app = dir.join("SnailDock.app");
    copy_dir_recursive(&v1.app_dir, &target_app).unwrap();
    let v1_shell_hash = sha256_file_hex(&target_app.join(ComponentId::Shell.bundle_rel_path())).unwrap();
    let v1_muxd_bin = target_app.join(ComponentId::Muxd.bundle_rel_path());
    let mux_sock = dir.join("m4.sock");
    let _mux_child = ChildGuard(
        Command::new(&v1_muxd_bin)
            .args(["--socket"])
            .arg(&mux_sock)
            .env("SNAILDOCK_DATA_DIR", dir.join("data"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn isolated v1 muxd"),
    );
    assert!(wait_until(Duration::from_secs(4), || {
        MuxClient::connect(&mux_sock, "0.1.6")
            .and_then(|c| c.ping_detailed())
            .is_ok()
    }));

    let data_dir = dir.join("data");
    let engine = Arc::new(UpdateEngine::open(&data_dir, trust.clone(), adapter.clone()).unwrap());
    let anchor = engine.import_bootstrap_anchor(&target_app).unwrap();

    let pres = R07Presenter::new(vec![sample_window(1)]);
    let cfg = OrchestratorConfig {
        data_dir: data_dir.clone(),
        shell_version: "0.1.6".into(),
        shell_build: 10,
        muxd_socket: Some(mux_sock.clone()),
        target_app_bundle_override: Some(target_app.clone()),
        startup_shell_hash_override: Some(v1_shell_hash),
        prefer_iosurface: false,
        shadow_warmup_timeout: Duration::from_secs(5),
        post_promote_ready_timeout: Duration::from_millis(800),
        probation_duration: Duration::from_millis(200),
        ..Default::default()
    };
    let orch = ShellOrchestrator::new(cfg, pres.clone());
    let coord = UpgradeCoordinator::new(
        Arc::clone(&engine),
        orch.clone(),
        UpdatePolicy::default(),
        UpdateProxy::default(),
    );
    orch.attach_coordinator(coord.clone());
    let w1 = target_app.join(ComponentId::UiWorker.bundle_rel_path());
    orch.start_initial_worker(&w1, "0.1.6").unwrap();
    assert!(wait_until(Duration::from_secs(3), || {
        pres.latest_stamp(1) == Some(0xFF_55_55_55)
    }));

    // Row 1: stage_only -> Ready + journal reopen agrees!
    let snap_ready = coord
        .import_local_sync(&v2.dmg_path, &v2.envelope_path, true, false)
        .unwrap();
    assert_eq!(snap_ready.phase, UpdatePhase::Ready);
    let reopened = UpdateEngine::open(&data_dir, trust.clone(), adapter.clone()).unwrap();
    let off_ready = reopened.snapshot_from_journal(1, false).unwrap();
    assert_eq!(off_ready.phase, UpdatePhase::Ready);
    assert_eq!(off_ready.next_action, "wait_for_activation");

    // Row 2: Safe-point blocker (IME marked text) -> WaitingSafe + reason + journal reopen agrees!
    orch.set_ime_marked_active(true);
    let snap_wait = coord.apply_sync(None, false).unwrap();
    assert_eq!(snap_wait.phase, UpdatePhase::WaitingSafe);
    assert_eq!(snap_wait.next_action, "retry_after_safe_point");
    assert!(snap_wait.deferred_reason.as_deref().unwrap().contains("IME"));
    let off_wait = reopened.snapshot_from_journal(2, false).unwrap();
    assert_eq!(off_wait.phase, UpdatePhase::WaitingSafe);
    assert_eq!(off_wait.next_action, "retry_after_safe_point");
    orch.set_ime_marked_active(false);

    // Row 3a: Apply v2 -> UI Worker upgrades to v2 while planner defers compatible old v1 muxd ->
    // PartialCompatible with muxd in deferred_components, shell_restart_required=true, and reopen
    // + startup recovery preserves mixed (worker=v2, muxd=v1)!
    let snap_partial = coord.apply_sync(None, false).unwrap();
    assert_eq!(
        snap_partial.phase,
        UpdatePhase::PartialCompatible,
        "deferred compatible old muxd MUST report PartialCompatible, NEVER FullyApplied! got: {snap_partial:?}"
    );
    assert!(snap_partial.partial_compatible);
    assert!(snap_partial.shell_restart_required);
    assert!(!snap_partial.bundle_sync_pending, "disk synced cleanly to v2");
    assert_eq!(snap_partial.next_action, "apply_missing_steps");
    assert!(snap_partial.deferred_components.iter().any(|d| d.role == "muxd"));

    let off_partial = reopened.snapshot_from_journal(3, false).unwrap();
    assert_eq!(off_partial.phase, UpdatePhase::PartialCompatible);
    assert!(off_partial.partial_compatible);
    assert!(off_partial.shell_restart_required);
    assert!(off_partial.deferred_components.iter().any(|d| d.role == "muxd"));
    let dep = reopened.journal().load_deployment().unwrap();
    let cur_set = dep.current_runtime_set.as_ref().unwrap();
    assert_eq!(cur_set.worker_release.as_deref(), Some(v2.release_id.to_hex().as_str()));
    assert_eq!(cur_set.muxd_release.as_deref(), Some(anchor.bootstrap_id.as_str()));

    // Verify per-role startup recovery resolves mixed worker=v2 + muxd=v1 bootstrap cleanly!
    let bundled_v1 = StartupBundledBinaries {
        app_bundle_path: Some(v1.app_dir.clone()),
        shell_version: "0.1.6".into(),
        shell_build: 10,
        shell_protocols: BTreeMap::from([
            ("surface".into(), ProtocolRange(1, 1)),
            ("control".into(), ProtocolRange(1, 1)),
        ]),
        worker_bin: Some(v1.app_dir.join(ComponentId::UiWorker.bundle_rel_path())),
        muxd_bin: Some(v1.app_dir.join(ComponentId::Muxd.bundle_rel_path())),
        cored_bin: Some(v1.app_dir.join(ComponentId::Cored.bundle_rel_path())),
    };
    let rec_res = resolve_startup_runtime_binaries(&reopened, &bundled_v1, &StartupLiveDaemons::default())
        .expect("mixed worker=v2 + muxd=bootstrap_v1 must resolve legally on restart");
    assert_eq!(rec_res.worker.release_id, Some(v2.release_id));
    assert_eq!(rec_res.muxd.bootstrap_id.as_deref(), Some(anchor.bootstrap_id.as_str()));

    // Row 6: Corrupt pending_install_json -> RecoveryRequired takes TOP priority while preserving flags!
    let mut dep_bad = reopened.journal().load_deployment().unwrap();
    dep_bad.pending_install_json = Some("{corrupt".into());
    reopened.journal().save_deployment(&dep_bad).unwrap();
    let off_rec = reopened.snapshot_from_journal(4, false).unwrap();
    assert_eq!(off_rec.phase, UpdatePhase::RecoveryRequired);
    assert_eq!(off_rec.next_action, "stop_for_manual_recovery");
    assert!(off_rec.partial_compatible, "RecoveryRequired must preserve partial_compatible flag");
    assert!(off_rec.shell_restart_required, "RecoveryRequired must preserve shell_restart_required flag");

    orch.shutdown_all();

    // Row 7: Fresh Shell actually running v2 binary + all roles & disk match v2 -> FullyApplied!
    let dir_full = make_temp_dir("full-ok");
    let target_full = dir_full.join("SnailDock.app");
    copy_dir_recursive(&v2.app_dir, &target_full).unwrap();
    let v2_shell_hash = sha256_file_hex(&target_full.join(ComponentId::Shell.bundle_rel_path())).unwrap();
    let eng_full = Arc::new(UpdateEngine::open(dir_full.join("data"), trust.clone(), adapter.clone()).unwrap());
    let pres_full = R07Presenter::new(vec![sample_window(1)]);
    let orch_full = ShellOrchestrator::new(
        OrchestratorConfig {
            data_dir: dir_full.join("data"),
            shell_version: "0.2.0".into(),
            shell_build: 30,
            target_app_bundle_override: Some(target_full.clone()),
            startup_shell_hash_override: Some(v2_shell_hash),
            prefer_iosurface: false,
            shadow_warmup_timeout: Duration::from_secs(5),
            post_promote_ready_timeout: Duration::from_millis(800),
            probation_duration: Duration::from_millis(200),
            ..Default::default()
        },
        pres_full.clone(),
    );
    let coord_full = UpgradeCoordinator::new(
        Arc::clone(&eng_full),
        orch_full.clone(),
        UpdatePolicy::default(),
        UpdateProxy::default(),
    );
    orch_full.attach_coordinator(coord_full.clone());
    orch_full
        .start_initial_worker(&target_full.join(ComponentId::UiWorker.bundle_rel_path()), "0.2.0")
        .unwrap();
    assert!(wait_until(Duration::from_secs(3), || {
        pres_full.latest_stamp(1) == Some(0xFF_66_66_66)
    }));
    let snap_full = coord_full
        .import_local_sync(&v2.dmg_path, &v2.envelope_path, false, false)
        .unwrap();
    assert_eq!(snap_full.phase, UpdatePhase::FullyApplied);
    assert_eq!(snap_full.next_action, "none");
    assert!(!snap_full.partial_compatible);
    assert!(!snap_full.bundle_sync_pending);
    assert!(!snap_full.shell_restart_required);

    let reopened_full = UpdateEngine::open(dir_full.join("data"), trust, adapter).unwrap();
    let off_full = reopened_full.snapshot_from_journal(1, false).unwrap();
    assert_eq!(off_full.phase, UpdatePhase::FullyApplied);
    assert_eq!(off_full.next_action, "none");

    orch_full.shutdown_all();
    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&dir_full);
}

#[test]
#[ignore = "subprocess entrypoint invoked by R07 worker wrapper scripts"]
fn r07_mock_worker_entrypoint() {
    let sock = PathBuf::from(std::env::var("SNAILDOCK_SURFACE_SOCK").unwrap());
    let worker_version = std::env::var("R07_WORKER_VERSION").unwrap_or_else(|_| "0.1.6".into());
    let pixel_stamp: u32 = std::env::var("R07_WORKER_STAMP")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0xFF_11_11_11);
    let crash_on_promote = std::env::var("R07_CRASH_ON_PROMOTE").as_deref() == Ok("1");

    let mut stream = UnixStream::connect(&sock).unwrap();
    write_surface_frame(
        &mut stream,
        &WorkerToShell::Hello {
            worker_version,
            build_id: format!(
                "r07-mock-{}:caps={},{},{},{},{},{}",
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

    let render = |w: &mut Win, is_first: bool, ready_ctx: Option<(&str, u64, u64)>| {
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
        render(w, true, None);
    }

    while let Ok(Some(msg)) = read_surface_frame::<_, ShellToWorker>(&mut stream, MAX_HSP_FRAME_BYTES)
    {
        match msg {
            ShellToWorker::FreezeAndExportHandoff {
                tx_id,
                handoff_revision,
                last_input_seq,
                ..
            } => {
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
                for w in wins.values_mut() {
                    render(w, false, Some((&tx_id, handoff_revision, topology_epoch)));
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
                if crash_on_promote {
                    // Crash immediately after AuthorityAck during probation so Shell rolls back
                    // UI to Standby while keeping upgraded compatible muxd!
                    thread::sleep(Duration::from_millis(40));
                    std::process::exit(91);
                }
            }
            ShellToWorker::RestoreFromStandby { generation_id, .. } => {
                current_gen.store(generation_id, Ordering::Release);
                for w in wins.values_mut() {
                    render(w, false, None);
                }
            }
            ShellToWorker::QueryActivityState { request_id } => {
                let _ = write_surface_frame(
                    &mut *tx.lock(),
                    &WorkerToShell::ActivityState {
                        request_id: Some(request_id),
                        report: snaildock_domain::WorkerActivityReport::default(),
                    },
                );
            }
            ShellToWorker::ProbeMainThread { probe_id } => {
                let _ = write_surface_frame(
                    &mut *tx.lock(),
                    &WorkerToShell::MainThreadPong {
                        probe_id,
                        frame_count: total_frames.load(Ordering::Relaxed),
                        last_applied_input_seq: 0,
                        applied_seq_by_window: Default::default(),
                    },
                );
            }
            ShellToWorker::Shutdown => break,
            _ => {}
        }
    }
}
