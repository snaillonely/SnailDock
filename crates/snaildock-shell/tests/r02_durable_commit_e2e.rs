//! R02 Cross-Process Durable Commit Before Standby Exit & Crash Recovery E2E Suite
//! (`docs/updates.md`).
//!
//! Covers every controllable fault boundary in R02 with real `snaildock-muxd`, `snaildock-cored`,
//! and headless HSPv1 workers:
//! - BeforeStepIntent (write failure -> external daemon action MUST NOT execute)
//! - AfterStepIntentBeforeAction (intent recorded, action not run -> recover marks NotExecuted)
//! - BeforeStepOutcome after daemon ACK (stops immediately, preserves evidence; recover backfills without re-exec)
//! - End of probation / DuringComponentRowWrite / BeforeRuntimeCommit (disk full / write error ->
//!   standby MUST STILL BE ALIVE during commit; SQLite rolls back atomically with ZERO half-set rows;
//!   old standby worker restored on fresh cored generation with verified ACK and stays usable!)
//! - Commit failure + lost standby restore ACK -> RecoveryRequired with existing valid set preserved
//! - Post-commit standby cleanup failure -> NEVER rolls back committed set; retries cleanup only
//! - Hard crash (isolated subprocess `exit(99)`) AFTER SQLite COMMIT BEFORE standby exit & BEFORE disk sync ->
//!   restart sees complete runtime set + LKG, zero half-set rows, two `recover()` runs stable!

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;
use parking_lot::Mutex;
use snaildock_domain::{
    build_component_release_info, ComponentReleaseInfo, RemoteCursorStyle, RemoteDisplayInfo,
    RemoteInputEvent, RemoteMenu, RemoteModifiers, RemoteWindowAction, RemoteWindowDescriptor,
    UpdatePhase, HOST_SURFACE_PROTOCOL_VERSION, SHELL_ABI_VERSION, SHELL_ACTIVATION_EPOCH,
};
use snaildock_runtime::CoredClient;
use snaildock_shell::{
    OrchestratorConfig, ShellOrchestrator, ShellPresenter, UpgradeCoordinator,
};
use snaildock_sys::SharedPixelSurface;
use snaildock_terminal::MuxClient;
use snaildock_update::{
    compute_bundle_tree_seal, generate_ed25519_keypair, sha256_file_hex, sign_release_payload,
    AppleSignaturePolicy, ArchiveSpec, AttemptRecoveryOutcome, AttemptStatus, BundleAdapter,
    BundleSpec, BundleVerificationReport, ComponentId, ComponentSpec, ErrorStage,
    InstalledBundleCheck, JournalFaultPoint, ProtocolRange, ReleaseChannel, ReleaseId,
    ReleasePayload, StepRecoveryDisposition, TrustRoot, TrustedPublicKey, UpdateEngine,
    UpdateError, UpdateErrorCode, UpdatePolicy, UpdateProxy, UpdateResult, PRODUCT_NAME,
    STABLE_BUNDLE_ID, UPDATE_ENGINE_SCHEMA_V1,
};

fn workspace_bin(name: &str) -> PathBuf {
    snaildock_sys::locate_workspace_binary(name)
}

fn seamless_worker_exe() -> PathBuf {
    // Reuse the headless mock worker entrypoint compiled into `seamless_slo_e2e` OR self!
    // Wait: we provide our own tiny `r02_mock_worker_entrypoint` right in this test binary!
    std::env::current_exe().expect("current_exe")
}

fn make_temp_dir(tag: &str) -> PathBuf {
    static SEQ: AtomicUsize = AtomicUsize::new(1);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = PathBuf::from(format!("/tmp/snaildock-r02-sh-{tag}-{}-{n}", std::process::id()));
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

struct R02TestAdapter {
    dmg_to_app: Mutex<BTreeMap<String, PathBuf>>,
}

impl R02TestAdapter {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            dmg_to_app: Mutex::new(BTreeMap::new()),
        })
    }

    fn register(&self, dmg_sha256: &str, app_dir: PathBuf) {
        self.dmg_to_app.lock().insert(dmg_sha256.to_string(), app_dir);
    }
}

impl BundleAdapter for R02TestAdapter {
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

struct TestPresenter {
    windows: Mutex<Vec<RemoteWindowDescriptor>>,
    latest_stamp_by_window: Mutex<HashMap<u64, u32>>,
}

impl TestPresenter {
    fn new(windows: Vec<RemoteWindowDescriptor>) -> Arc<Self> {
        Arc::new(Self {
            windows: Mutex::new(windows),
            latest_stamp_by_window: Mutex::new(HashMap::new()),
        })
    }

    fn latest_stamp(&self, window_id: u64) -> Option<u32> {
        self.latest_stamp_by_window.lock().get(&window_id).copied()
    }
}

impl ShellPresenter for TestPresenter {
    fn displays(&self) -> Vec<RemoteDisplayInfo> {
        vec![RemoteDisplayInfo {
            display_id: 1,
            uuid: "00000000-0000-0000-0000-000000000001".into(),
            x: 0.0,
            y: 0.0,
            width: 1920.0,
            height: 1080.0,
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
        _: u64,
        surface: Arc<SharedPixelSurface>,
        _: f32,
        _: f32,
        _: f32,
        _: u64,
        _: u64,
    ) {
        let prefix = surface.read_bgra_prefix(16).unwrap_or_default();
        if prefix.len() >= 4 {
            let stamp = u32::from_le_bytes(prefix[0..4].try_into().unwrap());
            self.latest_stamp_by_window.lock().insert(window_id, stamp);
        }
    }
    fn update_ime_anchor(&self, _: u64, _: bool, _: f32, _: f32, _: f32, _: f32, _: bool) {}
    fn set_cursor(&self, _: RemoteCursorStyle) {}
    fn set_window_title(&self, _: u64, _: &str) {}
    fn open_window(
        &self,
        _: &str,
        _: &str,
        _: f32,
        _: f32,
        _: bool,
        _: bool,
    ) -> Result<RemoteWindowDescriptor> {
        anyhow::bail!("unused")
    }
    fn close_window(&self, _: u64) {}
    fn window_action(&self, _: u64, _: RemoteWindowAction) {}
    fn sync_webview(&self, _: u64, _: bool, _: f32, _: f32, _: f32, _: f32, _: Option<&str>, _: bool) {}
    fn clipboard_write(&self, _: &str) {}
    fn haptic_feedback(&self) {}
    fn open_external_url(&self, _: &str) {}
    fn reveal_in_finder(&self, _: &str) {}
    fn set_menus(&self, _: &[RemoteMenu]) {}
    fn request_quit(&self) {}
}

fn sample_window(id: u64) -> RemoteWindowDescriptor {
    RemoteWindowDescriptor {
        window_id: id,
        kind: "main".into(),
        title: format!("Win {id}"),
        x: 50.0,
        y: 50.0,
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

fn wait_for_stamp(pres: &TestPresenter, window_id: u64, expected: u32, timeout: Duration) -> bool {
    let dl = Instant::now() + timeout;
    while Instant::now() < dl {
        if pres.latest_stamp(window_id) == Some(expected) {
            return true;
        }
        thread::sleep(Duration::from_millis(15));
    }
    false
}

fn wait_audit_contains(audit_log: &Path, needle: &str, timeout: Duration) -> bool {
    let dl = Instant::now() + timeout;
    while Instant::now() < dl {
        if let Ok(text) = fs::read_to_string(audit_log) {
            if text.contains(needle) {
                return true;
            }
        }
        thread::sleep(Duration::from_millis(15));
    }
    false
}

fn create_worker_wrapper(dest_path: &Path, version: &str, pixel_stamp: u32, audit_log: &Path) {
    let exe = seamless_worker_exe();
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
         export SNAILDOCK_WORKER_VERSION_OVERRIDE=\"{version}\"\n\
         export SNAILDOCK_WORKER_PIXEL_STAMP={pixel_stamp}\n\
         export SNAILDOCK_WORKER_AUDIT_LOG=\"{}\"\n\
         exec \"{}\" --exact r02_mock_worker_entrypoint --ignored --nocapture --quiet\n",
        audit_log.display(),
        exe.display()
    );
    fs::create_dir_all(dest_path.parent().unwrap()).unwrap();
    fs::write(dest_path, script).unwrap();
    fs::set_permissions(dest_path, fs::Permissions::from_mode(0o755)).unwrap();
}

struct SignedFixture {
    dmg_path: PathBuf,
    envelope_path: PathBuf,
    app_dir: PathBuf,
    _release_id: ReleaseId,
}

#[allow(clippy::too_many_arguments)]
fn build_signed_fixture(
    root: &Path,
    adapter: &R02TestAdapter,
    pkcs8_priv: &[u8],
    version: &str,
    build: u64,
    pixel_stamp: u32,
    audit_log: &Path,
    real_daemons: Option<(&Path, &Path, &Path)>,
    shell_marker: &str,
) -> SignedFixture {
    let app_dir = root.join(format!("cand-{version}-b{build}-{pixel_stamp:x}.app"));
    let _ = fs::remove_dir_all(&app_dir);
    for cid in ComponentId::ALL {
        let p = app_dir.join(cid.bundle_rel_path());
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        match cid {
            ComponentId::UiWorker => create_worker_wrapper(&p, version, pixel_stamp, audit_log),
            ComponentId::Muxd => {
                if let Some((m, _, _)) = real_daemons {
                    fs::copy(m, &p).unwrap();
                } else {
                    fs::write(&p, format!("#!/bin/sh\necho muxd-{version}-{build}\n")).unwrap();
                }
                fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
            }
            ComponentId::Cored => {
                if let Some((_, c, _)) = real_daemons {
                    fs::copy(c, &p).unwrap();
                } else {
                    fs::write(&p, format!("#!/bin/sh\necho cored-{version}-{build}\n")).unwrap();
                }
                fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
            }
            ComponentId::Hook => {
                if let Some((_, _, h)) = real_daemons {
                    fs::copy(h, &p).unwrap();
                } else {
                    fs::write(&p, format!("#!/bin/sh\necho hook-{version}-{build}\n")).unwrap();
                }
                fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
            }
            ComponentId::Shell => {
                fs::write(&p, format!("#!/bin/sh\necho shell-{shell_marker}\n")).unwrap();
                fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
    }
    fs::create_dir_all(app_dir.join("Contents/Resources")).unwrap();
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
    fs::write(app_dir.join("Contents/Resources/shell_marker.txt"), shell_marker).unwrap();

    let dmg_path = root.join(format!("SnailDock-{version}-b{build}-{pixel_stamp:x}.dmg"));
    fs::write(&dmg_path, format!("DMG-{version}-{build}-{pixel_stamp:x}-{shell_marker}")).unwrap();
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
        commit: "r02commit".into(),
        published_at: "2026-12-26T00:00:00Z".into(),
        key_id: "r02-key".into(),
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
    let (_env, raw_env) = sign_release_payload(pkcs8_priv, "r02-key", &payload).unwrap();
    let envelope_path = root.join(format!("env-{version}-b{build}-{pixel_stamp:x}.json"));
    fs::write(&envelope_path, &raw_env).unwrap();
    let (_, raw_payload) = snaildock_update::parse_release_envelope(&raw_env).unwrap();
    let release_id = ReleaseId::from_payload_bytes(&raw_payload);
    SignedFixture {
        dmg_path,
        envelope_path,
        app_dir,
        _release_id: release_id,
    }
}

fn clone_binary_with_distinct_hash(src: &Path, dst: &Path, tag: &str) -> PathBuf {
    fs::copy(src, dst).expect("copy daemon binary");
    fs::set_permissions(dst, fs::Permissions::from_mode(0o755)).unwrap();
    let status = Command::new("/usr/bin/codesign")
        .args(["--force", "--sign", "-", "--identifier", tag])
        .arg(dst)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("run codesign to create distinct ad-hoc test binary");
    assert!(status.success(), "codesign distinct binary failed");
    assert_ne!(
        sha256_file_hex(src).unwrap(),
        sha256_file_hex(dst).unwrap(),
        "cloned test daemon binary must have distinct sha256"
    );
    dst.to_path_buf()
}

fn spawn_daemons(dir: &Path) -> (PathBuf, PathBuf, ChildGuard, ChildGuard) {
    let mux_sock = dir.join("mux.sock");
    let cored_sock = dir.join("cored.sock");
    let hook_sock = dir.join("hook.sock");
    let ctl_sock = dir.join("ctl.sock");
    let cored_data = dir.join("cored-data");
    fs::create_dir_all(&cored_data).unwrap();

    let mux_child = Command::new(workspace_bin("snaildock-muxd"))
        .args(["--socket"])
        .arg(&mux_sock)
        .env("SNAILDOCK_DATA_DIR", &cored_data)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn muxd");

    let cored_child = Command::new(workspace_bin("snaildock-cored"))
        .args(["--data-dir"])
        .arg(&cored_data)
        .args(["--socket"])
        .arg(&cored_sock)
        .args(["--hook-socket"])
        .arg(&hook_sock)
        .args(["--ctl-socket"])
        .arg(&ctl_sock)
        .env("SNAILDOCK_DATA_DIR", &cored_data)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn cored");

    let dl = Instant::now() + Duration::from_secs(5);
    while Instant::now() < dl {
        if UnixStream::connect(&mux_sock).is_ok() && UnixStream::connect(&cored_sock).is_ok() {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(UnixStream::connect(&mux_sock).is_ok());
    assert!(UnixStream::connect(&cored_sock).is_ok());
    (mux_sock, cored_sock, ChildGuard(Some(mux_child)), ChildGuard(Some(cored_child)))
}

fn setup_shell(
    dir: &Path,
    presenter: Arc<TestPresenter>,
    app_bundle: Option<PathBuf>,
    mux_sock: Option<PathBuf>,
    cored_sock: Option<PathBuf>,
) -> (
    ShellOrchestrator,
    UpgradeCoordinator,
    Arc<R02TestAdapter>,
    TrustRoot,
    Vec<u8>,
) {
    let (priv_k, pub_k) = generate_ed25519_keypair().unwrap();
    let trust = TrustRoot::custom_for_channel(
        ReleaseChannel::Stable,
        STABLE_BUNDLE_ID,
        vec![TrustedPublicKey::from_bytes("r02-key", pub_k)],
        Some("TESTTEAM01".into()),
        AppleSignaturePolicy::DeveloperIdNotarized,
        "owner/repo",
    )
    .unwrap();
    let adapter = R02TestAdapter::new();
    let data_dir = dir.join("data");
    let engine = Arc::new(UpdateEngine::open(&data_dir, trust.clone(), adapter.clone()).unwrap());
    let cfg = OrchestratorConfig {
        data_dir,
        shell_version: env!("CARGO_PKG_VERSION").into(),
        shell_build: 1,
        cored_socket: cored_sock,
        muxd_socket: mux_sock,
        prefer_iosurface: false,
        probation_duration: Duration::from_millis(200),
        shadow_warmup_timeout: Duration::from_secs(4),
        post_promote_ready_timeout: Duration::from_millis(1200),
        quiescence_idle_window: Duration::from_millis(30),
        target_app_bundle_override: app_bundle,
        shell_control_socket: Some(dir.join("shell-ctl.sock")),
        ..Default::default()
    };
    let orch = ShellOrchestrator::new(cfg, presenter);
    let coord = UpgradeCoordinator::new(
        engine,
        orch.clone(),
        UpdatePolicy {
            auto_check: false,
            auto_install: false,
            allow_background_shell_restart: false,
            check_interval_secs: 3600,
            keep_recent_healthy_releases: 2,
        },
        UpdateProxy::Off,
    );
    orch.attach_coordinator(coord.clone());
    (orch, coord, adapter, trust, priv_k)
}

#[test]
fn r02_intent_ack_probation_commit_and_standby_fault_boundaries() {
    let dir = make_temp_dir("boundaries");
    let audit = dir.join("audit.log");
    let target_app = dir.join("SnailDock.app");
    let (mux_sock, cored_sock, _mg, _cg) = spawn_daemons(&dir);
    let pres = TestPresenter::new(vec![sample_window(1)]);
    let (orch, coord, adapter, _trust, priv_k) = setup_shell(
        &dir,
        Arc::clone(&pres),
        Some(target_app.clone()),
        Some(mux_sock.clone()),
        Some(cored_sock.clone()),
    );

    let mux_bin = workspace_bin("snaildock-muxd");
    let cored_bin = workspace_bin("snaildock-cored");
    let hook_bin = workspace_bin("snaildock-hook");

    let pkg_ver = env!("CARGO_PKG_VERSION");

    // Seed v1 baseline and establish committed v1 runtime set.
    let v1 = build_signed_fixture(
        &dir,
        &adapter,
        &priv_k,
        pkg_ver,
        10,
        0xFF_11_11_11,
        &audit,
        Some((&mux_bin, &cored_bin, &hook_bin)),
        "shell-v1",
    );
    copy_dir_recursive(&v1.app_dir, &target_app).unwrap();
    let w0 = dir.join("w0");
    create_worker_wrapper(&w0, pkg_ver, 0xFF_00_00_01, &audit);
    orch.start_initial_worker(&w0, pkg_ver).unwrap();
    assert!(wait_for_stamp(&pres, 1, 0xFF_00_00_01, Duration::from_secs(3)));

    let s1 = coord
        .import_local_sync(&v1.dmg_path, &v1.envelope_path, false, false)
        .unwrap();
    assert!(matches!(
        s1.phase,
        UpdatePhase::FullyApplied | UpdatePhase::AwaitingShellRestart
    ));
    assert!(wait_for_stamp(&pres, 1, 0xFF_11_11_11, Duration::from_secs(3)));
    let v1_worker_pid = orch.active_worker_pid().unwrap();
    let v1_set_id = coord
        .engine()
        .journal()
        .load_deployment()
        .unwrap()
        .current_runtime_set
        .unwrap()
        .set_id;
    let mux_gen_before = MuxClient::connect(&mux_sock, pkg_ver)
        .unwrap()
        .ping_detailed()
        .unwrap()
        .exec_generation;

    // Build v2 candidate with genuinely distinct muxd & cored binary hashes so planner schedules
    // real HandoffMuxd & HandoffCored steps (same semver, higher build = 20)!
    let mux_bin_v2 = clone_binary_with_distinct_hash(&mux_bin, &dir.join("muxd-v2"), "com.test.r02.muxd.v2");
    let cored_bin_v2 = clone_binary_with_distinct_hash(&cored_bin, &dir.join("cored-v2"), "com.test.r02.cored.v2");
    let v2 = build_signed_fixture(
        &dir,
        &adapter,
        &priv_k,
        pkg_ver,
        20,
        0xFF_22_22_22,
        &audit,
        Some((&mux_bin_v2, &cored_bin_v2, &hook_bin)),
        "shell-v2",
    );

    // Stage v2 once cleanly so all fault tests exercise activation/commit paths!
    let staged = coord
        .import_local_sync(&v2.dmg_path, &v2.envelope_path, true, false)
        .unwrap();
    assert_eq!(staged.phase, UpdatePhase::Ready);

    // ---- FAULT 1: BeforeStepIntent(handoff_muxd) write failure -> MUST NOT execute muxd execv! ----
    coord.engine().journal().set_fault_hook_for_tests(Some(Arc::new(|pt| {
        if matches!(pt, JournalFaultPoint::BeforeStepIntent { step_kind } if step_kind == "handoff_muxd") {
            return Err(UpdateError::new(
                ErrorStage::Journal,
                UpdateErrorCode::DiskInsufficient,
                "injected ENOSPC before handoff_muxd intent",
            ));
        }
        Ok(())
    })));
    let err_f1 = coord
        .apply_sync(Some("tx-f1-before-intent".into()), false)
        .expect_err("BeforeStepIntent must abort before executing handoff_muxd");
    assert_eq!(err_f1.code, UpdateErrorCode::DiskInsufficient);
    assert_eq!(
        MuxClient::connect(&mux_sock, pkg_ver).unwrap().ping_detailed().unwrap().exec_generation,
        mux_gen_before,
        "muxd MUST NOT exec when step intent failed to commit!"
    );
    assert_eq!(orch.active_worker_pid(), Some(v1_worker_pid));

    // ---- FAULT 2: AfterStepIntentBeforeAction(handoff_muxd) -> recover probes live muxd -> NotExecuted ----
    coord.engine().journal().set_fault_hook_for_tests(Some(Arc::new(|pt| {
        if matches!(pt, JournalFaultPoint::AfterStepIntentBeforeAction { step_kind } if step_kind == "handoff_muxd") {
            return Err(UpdateError::new(
                ErrorStage::Journal,
                UpdateErrorCode::Timeout,
                "injected crash after intent before muxd action",
            ));
        }
        Ok(())
    })));
    let _ = coord.apply_sync(Some("tx-f2-after-intent".into()), false).unwrap_err();
    coord.engine().journal().set_fault_hook_for_tests(None);
    assert_eq!(
        MuxClient::connect(&mux_sock, pkg_ver).unwrap().ping_detailed().unwrap().exec_generation,
        mux_gen_before
    );
    let rec_f2 = coord
        .engine()
        .recover_with_probes(&coord.collect_live_step_probes())
        .unwrap();
    assert!(!rec_f2.needs_manual_recovery);
    assert!(
        rec_f2.attempt_recoveries.iter().any(|r| {
            r.tx_id == "tx-f2-after-intent"
                && r.outcome == AttemptRecoveryOutcome::AbortedBeforeMutation
                && r.steps.iter().any(|s| {
                    s.step_kind == "handoff_muxd"
                        && matches!(s.disposition, StepRecoveryDisposition::NotExecuted { .. })
                })
        }),
        "unexpected rec_f2: {rec_f2:?}"
    );

    // ---- FAULT 3: BeforeStepOutcome(handoff_muxd) AFTER muxd ACKed -> STOP immediately, NO cored/UI change! ----
    let cored_pid_before_f3 = CoredClient::new(cored_sock.clone())
        .ping_detailed()
        .unwrap()
        .daemon_pid;
    coord.engine().journal().set_fault_hook_for_tests(Some(Arc::new(|pt| {
        if matches!(pt, JournalFaultPoint::BeforeStepOutcome { step_kind } if step_kind == "handoff_muxd") {
            return Err(UpdateError::new(
                ErrorStage::Journal,
                UpdateErrorCode::JournalCorrupted,
                "injected write error recording muxd outcome after ACK",
            ));
        }
        Ok(())
    })));
    let err_f3 = coord
        .apply_sync(Some("tx-f3-after-ack".into()), false)
        .expect_err("outcome write failure after muxd ACK must stop immediately");
    assert_eq!(err_f3.code, UpdateErrorCode::RecoveryRequired);
    assert_eq!(coord.snapshot().phase, UpdatePhase::RecoveryRequired);
    // muxd DID advance, cored & UI worker MUST NOT have moved!
    let mux_gen_after_f3 = MuxClient::connect(&mux_sock, pkg_ver)
        .unwrap()
        .ping_detailed()
        .unwrap()
        .exec_generation;
    assert_eq!(mux_gen_after_f3, mux_gen_before + 1);
    assert_eq!(
        CoredClient::new(cored_sock.clone()).ping_detailed().unwrap().daemon_pid,
        cored_pid_before_f3,
        "cored MUST NOT run after muxd outcome write failed"
    );
    assert_eq!(orch.active_worker_pid(), Some(v1_worker_pid));

    // Recover with live probes -> backfills muxd outcome cleanly, second recover is stable!
    coord.engine().journal().set_fault_hook_for_tests(None);
    let rec_f3 = coord
        .engine()
        .recover_with_probes(&coord.collect_live_step_probes())
        .unwrap();
    assert!(!rec_f3.needs_manual_recovery);
    assert!(rec_f3.attempt_recoveries.iter().any(|r| {
        r.tx_id == "tx-f3-after-ack"
            && r.steps.iter().any(|s| {
                s.step_kind == "handoff_muxd"
                    && matches!(
                        s.disposition,
                        StepRecoveryDisposition::ExecutedUnrecordedBackfilled { .. }
                    )
            })
    }));
    let rec_f3_twice = coord
        .engine()
        .recover_with_probes(&coord.collect_live_step_probes())
        .unwrap();
    assert!(!rec_f3_twice.needs_manual_recovery);
    assert!(rec_f3_twice.open_attempts.is_empty());

    // ---- FAULT 4: DuringComponentRowWrite(after_rows=2) DiskFull -> standby STILL ALIVE during commit,
    //               SQLite rolls back atomically (ZERO half-set!), standby restored on fresh epoch & usable! ----
    let orch_check = orch.clone();
    let saw_standby_alive_during_commit = Arc::new(AtomicBool::new(false));
    let saw_flag = Arc::clone(&saw_standby_alive_during_commit);
    coord.engine().journal().set_fault_hook_for_tests(Some(Arc::new(move |pt| {
        if matches!(pt, JournalFaultPoint::DuringComponentRowWrite { after_rows: 2 }) {
            if orch_check.standby_worker_pid() == Some(v1_worker_pid)
                && orch_check.standby_worker_alive()
            {
                saw_flag.store(true, Ordering::SeqCst);
            }
            return Err(UpdateError::new(
                ErrorStage::Journal,
                UpdateErrorCode::DiskInsufficient,
                "injected ENOSPC mid component-row write",
            ));
        }
        Ok(())
    })));
    let gen_before_f4 = orch.active_worker_generation();
    let err_f4 = coord
        .apply_sync(Some("tx-f4-component-fail".into()), false)
        .expect_err("mid component write failure must abort & roll back to standby");
    assert_eq!(err_f4.code, UpdateErrorCode::DiskInsufficient);
    assert!(
        saw_standby_alive_during_commit.load(Ordering::SeqCst),
        "old standby worker MUST STILL BE ALIVE while SQLite runtime commit executes!"
    );
    // Old v1 worker is active again with FRESH generation, displaying v1 pixels, and accepts input!
    assert_eq!(orch.active_worker_pid(), Some(v1_worker_pid));
    assert!(
        orch.active_worker_generation() > gen_before_f4,
        "restored standby worker must receive a fresh generation epoch"
    );
    assert!(wait_for_stamp(&pres, 1, 0xFF_11_11_11, Duration::from_secs(2)));
    orch.dispatch_input(
        1,
        RemoteInputEvent::KeyDown {
            key: "z".into(),
            key_char: Some("z".into()),
            modifiers: RemoteModifiers::default(),
            is_held: false,
        },
    );
    assert!(
        wait_audit_contains(&audit, &format!("INPUT version={pkg_ver}"), Duration::from_secs(2)),
        "restored v1 worker must remain responsive to inputs after commit failure"
    );
    // SQLite deployment & commit_runtime_transaction rows MUST have rolled back atomically:
    // Shell (#1) and UiWorker (#2) were written right before DuringComponentRowWrite(2) fired,
    // so both MUST still reflect v1 (ZERO half-written rows from commit_runtime_transaction!),
    // while Cored truthfully retains its already-completed HandoffCored ground truth!
    let dep_f4 = coord.engine().journal().load_deployment().unwrap();
    assert_eq!(dep_f4.current_runtime_set.unwrap().set_id, v1_set_id);
    let comps_f4 = coord.engine().journal().list_component_instances().unwrap();
    for role in [ComponentId::Shell, ComponentId::UiWorker, ComponentId::Hook] {
        let row = comps_f4.iter().find(|c| c.role == role).unwrap();
        assert_ne!(
            row.tx_id.as_deref(),
            Some("tx-f4-component-fail"),
            "rolled-back commit_runtime_transaction must leave ZERO half-written {role:?} row: {row:?}"
        );
    }
    let worker_row_f4 = comps_f4.iter().find(|c| c.role == ComponentId::UiWorker).unwrap();
    assert_eq!(worker_row_f4.pid, v1_worker_pid);
    let cored_row_f4 = comps_f4.iter().find(|c| c.role == ComponentId::Cored).unwrap();
    assert_eq!(cored_row_f4.tx_id.as_deref(), Some("tx-f4-component-fail"));
    assert_ne!(cored_row_f4.pid, cored_pid_before_f3);
    // muxd was ALREADY on v2 from f3 -> must NOT have been re-exec'd during f4!
    assert_eq!(
        MuxClient::connect(&mux_sock, pkg_ver).unwrap().ping_detailed().unwrap().exec_generation,
        mux_gen_after_f3,
        "already-upgraded muxd must NOT be redundantly re-exec'd!"
    );

    // ---- FAULT 5: BeforeRuntimeCommit fault + lost standby restore ACK -> RecoveryRequired! ----
    orch.set_restore_ack_fault_for_tests(true);
    coord.engine().journal().set_fault_hook_for_tests(Some(Arc::new(|pt| {
        if matches!(pt, JournalFaultPoint::BeforeRuntimeCommit) {
            return Err(UpdateError::new(
                ErrorStage::Journal,
                UpdateErrorCode::DiskInsufficient,
                "injected ENOSPC right before SQLite COMMIT",
            ));
        }
        Ok(())
    })));
    let err_f5 = coord
        .apply_sync(Some("tx-f5-restore-ack-lost".into()), false)
        .expect_err("commit fail + restore ACK lost must enter RecoveryRequired");
    assert_eq!(err_f5.code, UpdateErrorCode::RecoveryRequired);
    assert_eq!(coord.snapshot().phase, UpdatePhase::RecoveryRequired);
    assert_eq!(
        coord
            .engine()
            .journal()
            .load_deployment()
            .unwrap()
            .current_runtime_set
            .unwrap()
            .set_id,
        v1_set_id,
        "existing valid set must remain intact on RecoveryRequired"
    );

    // ---- FAULT 6: Post-commit standby cleanup failure -> NEVER roll back committed v2; retry cleanup only! ----
    coord.engine().journal().set_fault_hook_for_tests(None);
    orch.set_standby_cleanup_fault_for_tests(true);
    let snap_f6 = coord
        .apply_sync(Some("tx-f6-cleanup-fail".into()), false)
        .expect("committed v2 must NOT roll back when post-commit standby cleanup fails");
    assert!(matches!(
        snap_f6.phase,
        UpdatePhase::RuntimeCommitted | UpdatePhase::AwaitingShellRestart
    ));
    // v2 IS committed & active; standby still lingers until cleanup retry!
    assert!(wait_for_stamp(&pres, 1, 0xFF_22_22_22, Duration::from_secs(2)));
    assert!(orch.standby_worker_alive());
    let dep_f6 = coord.engine().journal().load_deployment().unwrap();
    assert_eq!(dep_f6.current_runtime_set.unwrap().set_id, "rt-tx-f6-cleanup-fail");
    assert_eq!(dep_f6.last_known_good_set.unwrap().set_id, v1_set_id);

    // Retry cleanup only -> standby exits cleanly, committed v2 remains active, recover is idempotent!
    assert!(orch.retry_standby_cleanup());
    assert!(!orch.standby_worker_alive());
    let rec_f6_1 = coord
        .engine()
        .recover_with_probes(&coord.collect_live_step_probes())
        .unwrap();
    let rec_f6_2 = coord
        .engine()
        .recover_with_probes(&coord.collect_live_step_probes())
        .unwrap();
    assert!(!rec_f6_1.needs_manual_recovery);
    assert!(!rec_f6_2.needs_manual_recovery);
    assert_eq!(
        coord
            .engine()
            .journal()
            .load_deployment()
            .unwrap()
            .current_runtime_set
            .unwrap()
            .set_id,
        "rt-tx-f6-cleanup-fail"
    );

    orch.shutdown_all();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn r02_isolated_subprocess_crash_after_commit_before_standby_exit_and_disk_sync() {
    let dir = make_temp_dir("subproc-crash");
    let exe = std::env::current_exe().expect("current_exe");
    let output = Command::new(&exe)
        .args([
            "--exact",
            "r02_crash_after_commit_child_driver",
            "--ignored",
            "--nocapture",
            "--quiet",
        ])
        .env("SNAILDOCK_R02_CRASH_DIR", &dir)
        .stdin(Stdio::null())
        .output()
        .expect("spawn crash child");

    assert_eq!(
        output.status.code(),
        Some(99),
        "expected child to exit(99) right after SQLite COMMIT before standby exit\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    // Reopen UpdateEngine in parent after child crashed!
    let (_priv_k, pub_k) = generate_ed25519_keypair().unwrap();
    let trust = TrustRoot::custom_for_channel(
        ReleaseChannel::Stable,
        STABLE_BUNDLE_ID,
        vec![TrustedPublicKey::from_bytes("r02-key", pub_k)],
        Some("TESTTEAM01".into()),
        AppleSignaturePolicy::DeveloperIdNotarized,
        "owner/repo",
    )
    .unwrap();
    let engine = UpdateEngine::open(dir.join("data"), trust, R02TestAdapter::new()).unwrap();

    // Verify complete v2 runtime set + v1 LKG + ALL component rows belong to tx-crash-v2!
    let dep = engine.journal().load_deployment().unwrap();
    let cur = dep.current_runtime_set.expect("committed v2 runtime set");
    let lkg = dep.last_known_good_set.expect("preserved v1 LKG set");
    assert_eq!(cur.set_id, "rt-tx-crash-v2");
    assert_eq!(lkg.set_id, "rt-tx-seed-v1");
    let comps = engine.journal().list_component_instances().unwrap();
    assert!(!comps.is_empty());
    assert!(
        comps.iter().all(|c| c.tx_id.as_deref() == Some("tx-crash-v2")),
        "expected complete atomic component set for tx-crash-v2, got: {comps:?}"
    );
    let att_before = engine.journal().load_attempt("tx-crash-v2").unwrap().unwrap();
    assert_eq!(att_before.status, AttemptStatus::Committed);
    assert!(att_before.cleanup_pending);
    assert_eq!(att_before.phase, UpdatePhase::RuntimeCommitted);

    // Disk `.app` was NOT synced before crash!
    assert_eq!(
        fs::read_to_string(dir.join("SnailDock.app/Contents/Resources/shell_marker.txt")).unwrap(),
        "shell-v1"
    );

    // Run recover() TWICE -> both stable, cleanup cleared, runtime set NEVER rolled back, disk still pending!
    let r1 = engine.recover().unwrap();
    assert!(!r1.needs_manual_recovery);
    assert!(r1.attempt_recoveries.iter().any(|r| {
        r.tx_id == "tx-crash-v2"
            && r.outcome == AttemptRecoveryOutcome::CommittedCleanupCompleted { disk_sync_pending: true }
    }));
    assert!(!engine.journal().load_attempt("tx-crash-v2").unwrap().unwrap().cleanup_pending);

    let r2 = engine.recover().unwrap();
    assert!(!r2.needs_manual_recovery);
    assert!(r2.attempt_recoveries.iter().any(|r| {
        r.tx_id == "tx-crash-v2"
            && r.outcome == AttemptRecoveryOutcome::CommittedCleanupCompleted { disk_sync_pending: true }
    }));
    assert_eq!(
        engine
            .journal()
            .load_deployment()
            .unwrap()
            .current_runtime_set
            .unwrap()
            .set_id,
        "rt-tx-crash-v2"
    );

    // Clean up any leftover mock worker processes spawned by the crashed child.
    let _ = fs::remove_dir_all(&dir);
}

#[test]
#[ignore]
fn r02_crash_after_commit_child_driver() {
    let dir = PathBuf::from(std::env::var("SNAILDOCK_R02_CRASH_DIR").unwrap());
    let audit = dir.join("audit.log");
    let target_app = dir.join("SnailDock.app");
    let pres = TestPresenter::new(vec![sample_window(1)]);
    let (orch, coord, adapter, _trust, priv_k) = setup_shell(
        &dir,
        Arc::clone(&pres),
        Some(target_app.clone()),
        None,
        None,
    );

    let v1 = build_signed_fixture(
        &dir,
        &adapter,
        &priv_k,
        "0.1.7",
        10,
        0xFF_11_11_11,
        &audit,
        None,
        "shell-v1",
    );
    copy_dir_recursive(&v1.app_dir, &target_app).unwrap();
    let w0 = dir.join("w0");
    create_worker_wrapper(&w0, "0.1.6", 0xFF_00_00_01, &audit);
    orch.start_initial_worker(&w0, "0.1.6").unwrap();
    assert!(wait_for_stamp(&pres, 1, 0xFF_00_00_01, Duration::from_secs(3)));

    coord
        .import_local_sync(&v1.dmg_path, &v1.envelope_path, true, false)
        .unwrap();
    coord
        .apply_sync(Some("tx-seed-v1".into()), false)
        .unwrap();
    assert!(wait_for_stamp(&pres, 1, 0xFF_11_11_11, Duration::from_secs(3)));
    let v1_pid = orch.active_worker_pid().unwrap();

    let v2 = build_signed_fixture(
        &dir,
        &adapter,
        &priv_k,
        "0.2.0",
        20,
        0xFF_22_22_22,
        &audit,
        None,
        "shell-v2",
    );
    coord
        .import_local_sync(&v2.dmg_path, &v2.envelope_path, true, false)
        .unwrap();

    let orch_hook = orch.clone();
    coord
        .engine()
        .journal()
        .set_fault_hook_for_tests(Some(Arc::new(move |pt| {
            if matches!(pt, JournalFaultPoint::AfterRuntimeCommit) {
                // Verify standby is STILL ALIVE right after SQLite COMMIT!
                assert_eq!(orch_hook.standby_worker_pid(), Some(v1_pid));
                assert!(orch_hook.standby_worker_alive());
                // Shut down mock child workers cleanly before simulating instant Shell exit(99)
                // so we don't leak background test processes!
                orch_hook.shutdown_all();
                std::process::exit(99);
            }
            Ok(())
        })));

    let _ = coord.apply_sync(Some("tx-crash-v2".into()), false);
    panic!("child should have exited(99) inside AfterRuntimeCommit hook");
}

#[test]
#[ignore]
fn r02_mock_worker_entrypoint() {
    use snaildock_domain::{
        HandoffEnvelope, ReadyToPresentToken, ShellToWorker, WorkerRole, WorkerToShell,
    };
    use snaildock_sys::{monotonic_ms, read_surface_frame, write_surface_frame};
    use std::fs::OpenOptions;
    use std::io::Write;
    use std::sync::atomic::AtomicU64;

    const MAX_HSP_FRAME_BYTES: usize = 32 * 1024 * 1024;

    let sock_path = std::env::var("SNAILDOCK_SURFACE_SOCK").expect("SNAILDOCK_SURFACE_SOCK");
    let worker_version =
        std::env::var("SNAILDOCK_WORKER_VERSION_OVERRIDE").unwrap_or_else(|_| "0.1.6".into());
    let pixel_stamp: u32 = std::env::var("SNAILDOCK_WORKER_PIXEL_STAMP")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0xFF_11_22_33);
    let audit_log = std::env::var("SNAILDOCK_WORKER_AUDIT_LOG").ok();
    let log_event = |line: &str| {
        if let Some(ref p) = audit_log {
            if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(p) {
                let _ = writeln!(f, "{line}");
            }
        }
    };

    let mut stream = UnixStream::connect(&sock_path).expect("connect surface sock");
    write_surface_frame(
        &mut stream,
        &WorkerToShell::Hello {
            worker_version: worker_version.clone(),
            build_id: format!("r02-{worker_version}"),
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
        surfaces: Vec<Arc<SharedPixelSurface>>,
        resize_token: u64,
        frame_seq: u64,
    }
    let mut wins: HashMap<u64, Win> = windows
        .iter()
        .map(|w| {
            (
                w.window_id,
                Win {
                    desc: w.clone(),
                    surfaces: Vec::new(),
                    resize_token: 0,
                    frame_seq: 0,
                },
            )
        })
        .collect();

    for _ in 0..windows.len() {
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
        let (_payload, fds) = snaildock_sys::recv_fds_with_payload(&stream, 64 * 1024).unwrap();
        assert_eq!(fds.len(), slots.len());
        let mut surfaces = Vec::new();
        for (slot, fd) in slots.iter().zip(fds.into_iter()) {
            surfaces.push(Arc::new(
                SharedPixelSurface::map_shm_fd(fd, slot.bucket_width, slot.bucket_height).unwrap(),
            ));
        }
        if let Some(w) = wins.get_mut(&window_id) {
            w.surfaces = surfaces;
            w.resize_token = resize_token;
        }
    }

    let tx = Arc::new(Mutex::new(stream.try_clone().unwrap()));
    let shutdown = Arc::new(AtomicBool::new(false));
    let total_frames = Arc::new(AtomicU64::new(0));
    let current_gen = Arc::new(AtomicU64::new(generation_id));

    let hb_tx = Arc::clone(&tx);
    let hb_stop = Arc::clone(&shutdown);
    let hb_frames = Arc::clone(&total_frames);
    let hb_gen = Arc::clone(&current_gen);
    thread::spawn(move || {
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
            thread::sleep(Duration::from_millis(60));
        }
    });

    let render = |w: &mut Win,
                  is_first: bool,
                  ready_ctx: Option<(&str, u64, u64, u64)>,
                  tx: &Arc<Mutex<UnixStream>>,
                  total_frames: &Arc<AtomicU64>| {
        if w.surfaces.is_empty() {
            return;
        }
        w.frame_seq += 1;
        let idx = ((w.frame_seq as usize) % w.surfaces.len()) as u8;
        let mut stamp = [0u8; 16];
        stamp[0..4].copy_from_slice(&pixel_stamp.to_le_bytes());
        stamp[4..8].copy_from_slice(&(w.frame_seq as u32).to_le_bytes());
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
        render(w, true, None, &tx, &total_frames);
    }

    let mut last_seq = 0u64;
    let mut _role = WorkerRole::Active;

    while let Ok(Some(msg)) = read_surface_frame::<_, ShellToWorker>(&mut stream, MAX_HSP_FRAME_BYTES)
    {
        match msg {
            ShellToWorker::Input(ev) => {
                last_seq = last_seq.max(ev.input_seq);
                log_event(&format!("INPUT version={worker_version} seq={}", ev.input_seq));
                if let Some(w) = wins.get_mut(&ev.window_id) {
                    render(w, false, None, &tx, &total_frames);
                }
                let _ = write_surface_frame(
                    &mut *tx.lock(),
                    &WorkerToShell::InputApplied {
                        last_applied_seq: last_seq,
                        window_id: Some(ev.window_id),
                        applied_seq: Some(ev.input_seq),
                        applied_window_seq: Some(last_seq),
                        op_acks: vec![],
                        op_outcomes: vec![],
                    },
                );
            }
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
                let sg = current_gen.load(Ordering::Acquire);
                for w in wins.values_mut() {
                    render(w, false, Some((&tx_id, handoff_revision, topology_epoch, sg)), &tx, &total_frames);
                }
            }
            ShellToWorker::PromoteToActive {
                tx_id,
                handoff_revision,
                topology_epoch,
                generation_id,
                replay_inputs,
                ..
            } => {
                _role = WorkerRole::Active;
                current_gen.store(generation_id, Ordering::Release);
                for ev in replay_inputs {
                    last_seq = last_seq.max(ev.input_seq);
                }
                for w in wins.values_mut() {
                    render(
                        w,
                        false,
                        Some((&tx_id, handoff_revision, topology_epoch, generation_id)),
                        &tx,
                        &total_frames,
                    );
                }
            }
            ShellToWorker::EnterStandby => {
                _role = WorkerRole::Standby;
            }
            ShellToWorker::RestoreFromStandby {
                generation_id,
                replay_inputs,
                ..
            } => {
                _role = WorkerRole::Active;
                current_gen.store(generation_id, Ordering::Release);
                for ev in replay_inputs {
                    last_seq = last_seq.max(ev.input_seq);
                }
                for w in wins.values_mut() {
                    render(w, false, None, &tx, &total_frames);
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
}

#[test]
fn p1_05_production_startup_recovery_probes_live_daemons_rejects_conflicts_and_blocks_side_effects() {
    let dir = make_temp_dir("p1-05-prod-startup");
    let audit = dir.join("audit.log");
    let target_app = dir.join("SnailDock.app");
    let (mux_sock, cored_sock, _mg, _cg) = spawn_daemons(&dir);
    let pres = TestPresenter::new(vec![sample_window(1)]);
    let (orch, coord, adapter, trust, priv_k) = setup_shell(
        &dir,
        Arc::clone(&pres),
        Some(target_app.clone()),
        Some(mux_sock.clone()),
        Some(cored_sock.clone()),
    );

    let mux_bin = workspace_bin("snaildock-muxd");
    let cored_bin = workspace_bin("snaildock-cored");
    let hook_bin = workspace_bin("snaildock-hook");
    let pkg_ver = env!("CARGO_PKG_VERSION");

    let v1 = build_signed_fixture(
        &dir,
        &adapter,
        &priv_k,
        pkg_ver,
        10,
        0xFF_11_11_11,
        &audit,
        Some((&mux_bin, &cored_bin, &hook_bin)),
        "shell-v1",
    );
    copy_dir_recursive(&v1.app_dir, &target_app).unwrap();
    let w0 = dir.join("w0");
    create_worker_wrapper(&w0, pkg_ver, 0xFF_00_00_01, &audit);
    orch.start_initial_worker(&w0, pkg_ver).unwrap();
    assert!(wait_for_stamp(&pres, 1, 0xFF_00_00_01, Duration::from_secs(3)));

    coord
        .import_local_sync(&v1.dmg_path, &v1.envelope_path, false, false)
        .unwrap();
    assert!(wait_for_stamp(&pres, 1, 0xFF_11_11_11, Duration::from_secs(3)));
    // Confirm baseline v1 BootReady so `pending_install_json` is cleared before v2 daemon handoff test!
    let _ = snaildock_shell::execute_startup_relaunch_restore_and_boot_ready(
        coord.engine(),
        &orch,
        &coord,
        Some(&target_app),
        pkg_ver,
        10,
        false,
        300,
        Duration::from_secs(2),
    );

    let mux_before = MuxClient::connect(&mux_sock, pkg_ver)
        .unwrap()
        .ping_detailed()
        .unwrap();
    let cored_before = CoredClient::new(cored_sock.clone()).ping_detailed().unwrap();

    let mux_bin_v2 = clone_binary_with_distinct_hash(&mux_bin, &dir.join("muxd-v2"), "com.test.p105.muxd.v2");
    let cored_bin_v2 = clone_binary_with_distinct_hash(&cored_bin, &dir.join("cored-v2"), "com.test.p105.cored.v2");
    let v2 = build_signed_fixture(
        &dir,
        &adapter,
        &priv_k,
        pkg_ver,
        20,
        0xFF_22_22_22,
        &audit,
        Some((&mux_bin_v2, &cored_bin_v2, &hook_bin)),
        "shell-v2",
    );
    coord
        .import_local_sync(&v2.dmg_path, &v2.envelope_path, true, false)
        .unwrap();

    // Simulate isolated Shell terminating right after `muxd` completes in-place `execv` BEFORE
    // SQLite `step_outcome` is recorded!
    coord.engine().journal().set_fault_hook_for_tests(Some(Arc::new(|pt| {
        if matches!(pt, JournalFaultPoint::BeforeStepOutcome { step_kind } if step_kind == "handoff_muxd") {
            return Err(UpdateError::new(
                ErrorStage::Journal,
                UpdateErrorCode::JournalCorrupted,
                "injected shell crash before recording handoff_muxd outcome",
            ));
        }
        Ok(())
    })));
    let _ = coord
        .apply_sync(Some("tx-p105-muxd-unrecorded".into()), false)
        .unwrap_err();
    coord.engine().journal().set_fault_hook_for_tests(None);
    if let Ok(mut dep) = coord.engine().journal().load_deployment() {
        dep.status_meta.recovery_required_reason = None;
        coord.engine().journal().save_deployment(&dep).unwrap();
    }

    let mux_mid = MuxClient::connect(&mux_sock, pkg_ver)
        .unwrap()
        .ping_detailed()
        .unwrap();
    assert_eq!(mux_mid.daemon_pid, mux_before.daemon_pid);
    assert_eq!(mux_mid.exec_generation, mux_before.exec_generation + 1);
    assert_eq!(
        CoredClient::new(cored_sock.clone()).ping_detailed().unwrap().active_generation,
        cored_before.active_generation
    );

    // Tear down isolated old Shell completely (no live Worker exists when new Shell starts!).
    orch.shutdown_all();
    drop(coord);
    drop(orch);

    // Reopen fresh UpdateEngine + acquire owner lock + run REAL production startup entrypoint TWICE!
    let engine2 = Arc::new(UpdateEngine::open(dir.join("data"), trust.clone(), adapter.clone()).unwrap());
    let _owner2 = engine2.try_acquire_owner_lock().unwrap();
    let rec1 = snaildock_shell::execute_production_startup_recovery(
        &engine2,
        Some(&mux_sock),
        Some(&cored_sock),
        pkg_ver,
    );
    assert_eq!(
        rec1,
        snaildock_shell::StartupReconciliation::Clean,
        "production startup recovery MUST probe live daemons before reconciling open steps! got {rec1:?}"
    );
    let rec2 = snaildock_shell::execute_production_startup_recovery(
        &engine2,
        Some(&mux_sock),
        Some(&cored_sock),
        pkg_ver,
    );
    assert_eq!(
        rec2,
        snaildock_shell::StartupReconciliation::Clean,
        "second consecutive production startup recovery must converge stably"
    );

    // Verify `muxd` was NOT re-exec'd during startup recovery AND resuming `apply_sync` on the new
    // Shell does NOT repeat `muxd` execv (`exec_generation` stays at `mux_before + 1`)!
    let pres2 = TestPresenter::new(vec![sample_window(1)]);
    let orch2 = ShellOrchestrator::new(
        OrchestratorConfig {
            data_dir: dir.join("data"),
            shell_version: pkg_ver.into(),
            shell_build: 10,
            cored_socket: Some(cored_sock.clone()),
            muxd_socket: Some(mux_sock.clone()),
            prefer_iosurface: false,
            probation_duration: Duration::from_millis(120),
            shadow_warmup_timeout: Duration::from_secs(4),
            post_promote_ready_timeout: Duration::from_millis(1000),
            quiescence_idle_window: Duration::from_millis(20),
            target_app_bundle_override: Some(target_app.clone()),
            ..Default::default()
        },
        pres2.clone() as Arc<dyn ShellPresenter>,
    );
    let coord2 = UpgradeCoordinator::new(
        Arc::clone(&engine2),
        orch2.clone(),
        UpdatePolicy::default(),
        UpdateProxy::Off,
    );
    orch2.attach_coordinator(coord2.clone());
    orch2.start_initial_worker(&w0, pkg_ver).unwrap();
    assert!(wait_for_stamp(&pres2, 1, 0xFF_00_00_01, Duration::from_secs(3)));
    let snap_resumed = coord2
        .apply_sync(Some("tx-p105-resume-remaining".into()), false)
        .unwrap();
    assert!(matches!(
        snap_resumed.phase,
        UpdatePhase::FullyApplied | UpdatePhase::AwaitingShellRestart
    ));
    let mux_after_resume = MuxClient::connect(&mux_sock, pkg_ver)
        .unwrap()
        .ping_detailed()
        .unwrap();
    assert_eq!(
        mux_after_resume.exec_generation,
        mux_before.exec_generation + 1,
        "already-handed-over muxd MUST NOT be re-exec'd after production startup recovery!"
    );
    orch2.shutdown_all();
    drop(coord2);
    drop(orch2);
    drop(_owner2);
    drop(engine2);

    // === PART 2: `recovery_blocked` side-effect lock-out verification ===
    // Inject an open daemon step with an identity conflict so production startup recovery enters
    // `RecoveryBlocked` -> verify ZERO cored write-authority mutation, read-only diagnostics work,
    // and scheduler + manual update mutations ALL fail closed!
    let engine3 = Arc::new(UpdateEngine::open(dir.join("data"), trust, adapter).unwrap());
    let _owner3 = engine3.try_acquire_owner_lock().unwrap();
    let now = chrono::Utc::now().timestamp();
    engine3
        .journal()
        .save_attempt(&snaildock_update::AttemptRow {
            tx_id: "tx-p105-conflict".into(),
            target_release_id: Some(v2._release_id),
            source_runtime_set_id: None,
            operation: snaildock_domain::UpdateOperation::Apply,
            phase: UpdatePhase::Activating,
            status: AttemptStatus::Running,
            retry_after: None,
            created_at: now,
            updated_at: now,
            error_code: None,
            error_context: None,
            cleanup_pending: false,
        })
        .unwrap();
    engine3
        .journal()
        .record_step_intent(
            "tx-p105-conflict",
            2,
            "handoff_muxd",
            &serde_json::json!({
                "tx_id": "tx-p105-conflict",
                "release_id": v2._release_id.to_hex(),
                "source_component_hash": "0000000000000000000000000000000000000000000000000000000000000001",
                "source_pid": 999999,
                "source_pid_start_identity": "999999:1.0",
                "target_component_hash": "0000000000000000000000000000000000000000000000000000000000000002",
                "expected_epoch": 999
            }),
        )
        .unwrap();

    let rec_blocked_1 = snaildock_shell::execute_production_startup_recovery(
        &engine3,
        Some(&mux_sock),
        Some(&cored_sock),
        pkg_ver,
    );
    let block_reason = match rec_blocked_1 {
        snaildock_shell::StartupReconciliation::RecoveryBlocked { reason } => reason,
        other => panic!("expected RecoveryBlocked on conflicting live daemon probe, got {other:?}"),
    };
    let rec_blocked_2 = snaildock_shell::execute_production_startup_recovery(
        &engine3,
        Some(&mux_sock),
        Some(&cored_sock),
        pkg_ver,
    );
    assert!(matches!(
        rec_blocked_2,
        snaildock_shell::StartupReconciliation::RecoveryBlocked { .. }
    ));

    let cored_gen_before_blocked_boot = CoredClient::new(cored_sock.clone())
        .ping_detailed()
        .unwrap();
    let mux_gen_before_blocked_boot = MuxClient::connect(&mux_sock, pkg_ver)
        .unwrap()
        .ping_detailed()
        .unwrap()
        .exec_generation;

    let pres3 = TestPresenter::new(vec![sample_window(1)]);
    let orch3 = ShellOrchestrator::new(
        OrchestratorConfig {
            data_dir: dir.join("data"),
            shell_version: pkg_ver.into(),
            shell_build: 10,
            cored_socket: Some(cored_sock.clone()),
            muxd_socket: Some(mux_sock.clone()),
            prefer_iosurface: false,
            target_app_bundle_override: Some(target_app.clone()),
            recovery_blocked: true,
            ..Default::default()
        },
        pres3.clone() as Arc<dyn ShellPresenter>,
    );
    let coord3 = UpgradeCoordinator::new(
        Arc::clone(&engine3),
        orch3.clone(),
        UpdatePolicy {
            auto_check: true,
            auto_install: true,
            allow_background_shell_restart: true,
            check_interval_secs: 60,
            keep_recent_healthy_releases: 2,
        },
        UpdateProxy::Off,
    );
    coord3.set_recovery_blocked(Some(block_reason));
    orch3.attach_coordinator(coord3.clone());
    orch3.start_initial_worker(&w0, pkg_ver).unwrap();
    assert!(wait_for_stamp(&pres3, 1, 0xFF_00_00_01, Duration::from_secs(3)));

    // 1. ZERO ungrounded `cored` write-authority change during `recovery_blocked` startup!
    let cored_gen_after_blocked_boot = CoredClient::new(cored_sock.clone())
        .ping_detailed()
        .unwrap();
    assert_eq!(
        cored_gen_after_blocked_boot.active_generation,
        cored_gen_before_blocked_boot.active_generation,
        "recovery_blocked startup MUST NOT grant or increment cored writer authority!"
    );
    assert_eq!(
        cored_gen_after_blocked_boot.active_worker_pid,
        cored_gen_before_blocked_boot.active_worker_pid,
        "recovery_blocked startup MUST NOT overwrite cored active_worker_pid!"
    );

    // 2. Read-only diagnostics (`Status`, `StatusForTx`, `UpdateDoctor`) remain available!
    match coord3.handle_control_request(snaildock_domain::ShellControlRequest::Status) {
        snaildock_domain::ShellControlResponse::Snapshot { snapshot } => {
            assert_eq!(snapshot.phase, UpdatePhase::RecoveryRequired);
        }
        other => panic!("expected read-only Snapshot during RecoveryRequired, got {other:?}"),
    }
    match coord3.handle_control_request(snaildock_domain::ShellControlRequest::UpdateDoctor) {
        snaildock_domain::ShellControlResponse::Doctor { report } => {
            assert!(report.is_object());
        }
        other => panic!("expected read-only Doctor report during RecoveryRequired, got {other:?}"),
    }

    // 3. Background scheduler & all manual mutating operations fail closed with ZERO side effects!
    coord3.start_background_scheduler();
    coord3.wake_scheduler();
    thread::sleep(Duration::from_millis(120));
    assert_eq!(coord3.check_sync().unwrap_err().code, UpdateErrorCode::RecoveryRequired);
    assert_eq!(coord3.prepare_sync().unwrap_err().code, UpdateErrorCode::RecoveryRequired);
    assert_eq!(
        coord3
            .import_local_sync(&v2.dmg_path, &v2.envelope_path, false, false)
            .unwrap_err()
            .code,
        UpdateErrorCode::RecoveryRequired
    );
    assert_eq!(
        coord3.apply_sync(None, false).unwrap_err().code,
        UpdateErrorCode::RecoveryRequired
    );
    assert_eq!(
        coord3.restart_shell_sync(false).unwrap_err().code,
        UpdateErrorCode::RecoveryRequired
    );
    assert_eq!(
        coord3.reload_ui_sync(None).unwrap_err().code,
        UpdateErrorCode::RecoveryRequired
    );
    assert_eq!(
        MuxClient::connect(&mux_sock, pkg_ver)
            .unwrap()
            .ping_detailed()
            .unwrap()
            .exec_generation,
        mux_gen_before_blocked_boot
    );
    assert_eq!(
        CoredClient::new(cored_sock.clone())
            .ping_detailed()
            .unwrap()
            .active_generation,
        cored_gen_before_blocked_boot.active_generation
    );

    coord3.shutdown();
    orch3.shutdown_all();
    let _ = fs::remove_dir_all(&dir);
}
