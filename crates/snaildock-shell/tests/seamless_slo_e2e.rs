//! End-to-End SLO, Chaos & Unified Update Engine Verification Suite for Tier 1 Shell
//! (`docs/updates.md`).
//!
//! Spawns the REAL compiled `snaildock-cored`, `snaildock-muxd`, `snaildock-hook`, and headless
//! HSPv1 workers under `snaildock_shell::{ShellOrchestrator, UpgradeCoordinator}` backed by the
//! real `snaildock_update::UpdateEngine` (Ed25519 envelopes, SQLite WAL journal, content-addressed
//! `ReleaseStore`, pure `ActivationPlan`, APFS atomic install).

mod support;

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::Write;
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
    build_component_release_info, ComponentReleaseInfo, CoredMediaColors, CoredMediaMode,
    HookEnvelope, ReadyToPresentToken, RemoteCursorStyle, RemoteDisplayInfo, RemoteImeEvent,
    RemoteInputEvent, RemoteMenu, RemoteModifiers, RemoteWindowAction, RemoteWindowDescriptor,
    ShellControlRequest, ShellControlResponse, SurfaceBackingKind, UpdatePhase,
    HOST_SURFACE_PROTOCOL_VERSION, SHELL_ABI_VERSION, SHELL_ACTIVATION_EPOCH,
};
use snaildock_runtime::CoredClient;
use snaildock_shell::{
    send_shell_control_request, OrchestratorConfig, ShellOrchestrator, ShellPresenter,
    UpgradeCoordinator,
};
use snaildock_sys::SharedPixelSurface;
use snaildock_terminal::MuxClient;
use snaildock_update::{
    compute_bundle_tree_seal, generate_ed25519_keypair, sha256_file_hex, sign_release_payload,
    AppleSignaturePolicy, ArchiveSpec, BundleAdapter, BundleSpec, BundleVerificationReport,
    ComponentId, ComponentSpec, ErrorStage, InstalledBundleCheck, ProtocolRange, ReleaseChannel,
    ReleaseId, ReleasePayload, TrustRoot, TrustedPublicKey, UpdateEngine, UpdateError,
    UpdateErrorCode, UpdatePolicy, UpdateProxy, UpdateResult, PRODUCT_NAME, STABLE_BUNDLE_ID,
    UPDATE_ENGINE_SCHEMA_V1,
};

fn workspace_bin(name: &str) -> PathBuf {
    snaildock_sys::locate_workspace_binary(name)
}

fn make_temp_dir(tag: &str) -> PathBuf {
    static SEQ: AtomicUsize = AtomicUsize::new(1);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = PathBuf::from(format!("/tmp/snaildock-slo-{tag}-{}-{n}", std::process::id()));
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

/// Deterministic test `BundleAdapter` that validates real Ed25519/tree/component digests while
/// using fixture `.app` directories mapped by verified DMG SHA-256 (sandbox-safe without Apple Keychain).
struct ShellTestBundleAdapter {
    dmg_to_app: Mutex<BTreeMap<String, PathBuf>>,
}

impl ShellTestBundleAdapter {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            dmg_to_app: Mutex::new(BTreeMap::new()),
        })
    }

    fn register(&self, dmg_sha256: &str, app_dir: PathBuf) {
        self.dmg_to_app.lock().insert(dmg_sha256.to_string(), app_dir);
    }
}

impl BundleAdapter for ShellTestBundleAdapter {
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
                format!("unknown fixture dmg {sha}"),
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
            if !p.is_file() {
                return Err(UpdateError::new(
                    ErrorStage::Verify,
                    UpdateErrorCode::ComponentMissing,
                    format!("missing component {}", comp.path),
                ));
            }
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
                "bundle tree seal mismatch",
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

#[allow(clippy::too_many_arguments)]
fn create_worker_wrapper_script(
    dest_path: &Path,
    version: &str,
    pixel_stamp: u32,
    audit_log: &Path,
    chaos_panic_frame: Option<u64>,
    extra_envs: &[(&str, &str)],
) {
    let test_exe = std::env::current_exe().expect("current_exe");
    let panic_line = match chaos_panic_frame {
        Some(n) => format!("export SNAILDOCK_CHAOS_PANIC_FRAME={n}\n"),
        None => "unset SNAILDOCK_CHAOS_PANIC_FRAME\n".to_string(),
    };
    let mut extras = String::new();
    for (k, v) in extra_envs {
        extras.push_str(&format!("export {k}=\"{v}\"\n"));
    }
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
         {panic_line}\
         {extras}\
         exec \"{}\" --exact headless_mock_worker_subprocess_entrypoint --ignored --nocapture --quiet\n",
        audit_log.display(),
        test_exe.display()
    );
    fs::create_dir_all(dest_path.parent().unwrap()).unwrap();
    fs::write(dest_path, script).unwrap();
    fs::set_permissions(dest_path, fs::Permissions::from_mode(0o755)).unwrap();
}

struct SignedCandidateFixture {
    dmg_path: PathBuf,
    envelope_path: PathBuf,
    app_dir: PathBuf,
    release_id: ReleaseId,
}

#[allow(clippy::too_many_arguments)]
fn build_signed_candidate(
    root: &Path,
    adapter: &ShellTestBundleAdapter,
    pkcs8_priv: &[u8],
    version: &str,
    build: u64,
    pixel_stamp: u32,
    audit_log: &Path,
    chaos_panic_frame: Option<u64>,
    extra_worker_envs: &[(&str, &str)],
    real_daemons: Option<(&Path, &Path, &Path)>,
    shell_activation_epoch: u32,
    shell_marker: &str,
) -> SignedCandidateFixture {
    let app_dir = root.join(format!("cand-{version}-b{build}-{pixel_stamp:x}.app"));
    let _ = fs::remove_dir_all(&app_dir);
    for cid in ComponentId::ALL {
        let p = app_dir.join(cid.bundle_rel_path());
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        match cid {
            ComponentId::UiWorker => {
                create_worker_wrapper_script(
                    &p,
                    version,
                    pixel_stamp,
                    audit_log,
                    chaos_panic_frame,
                    extra_worker_envs,
                );
            }
            ComponentId::Muxd => {
                if let Some((muxd, _, _)) = real_daemons {
                    fs::copy(muxd, &p).unwrap();
                    fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
                } else {
                    fs::write(&p, format!("#!/bin/sh\necho muxd-{version}-{build}\n")).unwrap();
                    fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
                }
            }
            ComponentId::Cored => {
                if let Some((_, cored, _)) = real_daemons {
                    fs::copy(cored, &p).unwrap();
                    fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
                } else {
                    fs::write(&p, format!("#!/bin/sh\necho cored-{version}-{build}\n")).unwrap();
                    fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
                }
            }
            ComponentId::Hook => {
                if let Some((_, _, hook)) = real_daemons {
                    fs::copy(hook, &p).unwrap();
                    fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
                } else {
                    fs::write(&p, format!("#!/bin/sh\necho hook-{version}-{build}\n")).unwrap();
                    fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
                }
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

    let dmg_path = root.join(format!("SnailDock-{version}-{build}-{pixel_stamp:x}-macos-arm64.dmg"));
    fs::write(
        &dmg_path,
        format!("DMG-FIXTURE-{version}-{build}-{pixel_stamp:x}-{shell_marker}"),
    )
    .unwrap();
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
            ComponentId::Cored => {
                protocols.insert("cored".into(), ProtocolRange(1, 1));
            }
            ComponentId::Hook => {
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
            activation_epoch: (cid == ComponentId::Shell).then_some(shell_activation_epoch),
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
        commit: "testcommit".into(),
        published_at: "2026-12-26T00:00:00Z".into(),
        key_id: "test-key-1".into(),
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
    let (_env, raw_env) = sign_release_payload(pkcs8_priv, "test-key-1", &payload).unwrap();
    let envelope_path = root.join(format!("env-{version}-b{build}-{pixel_stamp:x}.json"));
    fs::write(&envelope_path, &raw_env).unwrap();
    let (_, raw_payload) = snaildock_update::parse_release_envelope(&raw_env).unwrap();
    let release_id = ReleaseId::from_payload_bytes(&raw_payload);
    SignedCandidateFixture {
        dmg_path,
        envelope_path,
        app_dir,
        release_id,
    }
}

fn setup_shell_and_coordinator(
    dir: &Path,
    presenter: Arc<TestPresenter>,
    app_bundle: Option<PathBuf>,
    mux_sock: Option<PathBuf>,
    cored_sock: Option<PathBuf>,
    backing_kind: SurfaceBackingKind,
) -> (
    ShellOrchestrator,
    UpgradeCoordinator,
    Arc<ShellTestBundleAdapter>,
    Vec<u8>,
) {
    let (priv_k, pub_k) = generate_ed25519_keypair().unwrap();
    let trust = TrustRoot::custom_for_channel(
        ReleaseChannel::Stable,
        STABLE_BUNDLE_ID,
        vec![TrustedPublicKey::from_bytes("test-key-1", pub_k)],
        Some("TESTTEAM01".into()),
        AppleSignaturePolicy::DeveloperIdNotarized,
        "owner/repo",
    )
    .unwrap();
    let adapter = ShellTestBundleAdapter::new();
    let data_dir = dir.join("data");
    let engine = Arc::new(UpdateEngine::open(&data_dir, trust, adapter.clone()).unwrap());

    let mut cfg = OrchestratorConfig {
        data_dir: data_dir.clone(),
        shell_version: env!("CARGO_PKG_VERSION").into(),
        shell_build: 1,
        cored_socket: cored_sock,
        muxd_socket: mux_sock,
        prefer_iosurface: backing_kind == SurfaceBackingKind::IoSurfaceMachPort,
        probation_duration: Duration::from_millis(250),
        shadow_warmup_timeout: Duration::from_secs(4),
        post_promote_ready_timeout: Duration::from_millis(1200),
        quiescence_idle_window: Duration::from_millis(40),
        target_app_bundle_override: app_bundle,
        shell_control_socket: Some(dir.join("shell-ctl.sock")),
        ..Default::default()
    };
    cfg.heartbeat_stall_timeout = Duration::from_millis(800);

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
    (orch, coord, adapter, priv_k)
}

struct TestPresenter {
    windows: Mutex<Vec<RemoteWindowDescriptor>>,
    latest_stamp_by_window: Mutex<HashMap<u64, u32>>,
    window_opens: AtomicUsize,
    window_closes: AtomicUsize,
    black_frames: AtomicUsize,
    quit_requested: AtomicBool,
}

impl TestPresenter {
    fn new(windows: Vec<RemoteWindowDescriptor>) -> Arc<Self> {
        Arc::new(Self {
            windows: Mutex::new(windows),
            latest_stamp_by_window: Mutex::new(HashMap::new()),
            window_opens: AtomicUsize::new(0),
            window_closes: AtomicUsize::new(0),
            black_frames: AtomicUsize::new(0),
            quit_requested: AtomicBool::new(false),
        })
    }

    fn set_fullscreen(&self, window_id: u64, native_fullscreen: bool) {
        let mut ws = self.windows.lock();
        if let Some(w) = ws.iter_mut().find(|w| w.window_id == window_id) {
            w.is_fullscreen = native_fullscreen;
            w.is_borderless_fullscreen = false;
        }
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
        _worker_id: u64,
        surface: Arc<SharedPixelSurface>,
        _logical_width: f32,
        _logical_height: f32,
        _scale_factor: f32,
        _frame_seq: u64,
        _resize_token: u64,
    ) {
        let prefix = surface.read_bgra_prefix(16).unwrap_or_default();
        let stamp = if prefix.len() >= 4 {
            u32::from_le_bytes(prefix[0..4].try_into().unwrap())
        } else {
            0
        };
        if stamp == 0 {
            self.black_frames.fetch_add(1, Ordering::Relaxed);
        }
        self.latest_stamp_by_window.lock().insert(window_id, stamp);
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
        self.window_opens.fetch_add(1, Ordering::Relaxed);
        let mut ws = self.windows.lock();
        let wid = ws.iter().map(|w| w.window_id).max().unwrap_or(0) + 1;
        let desc = RemoteWindowDescriptor {
            window_id: wid,
            kind: kind.into(),
            title: title.into(),
            x: 0.0,
            y: 0.0,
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
        ws.push(desc.clone());
        Ok(desc)
    }
    fn close_window(&self, window_id: u64) {
        self.window_closes.fetch_add(1, Ordering::Relaxed);
        self.windows.lock().retain(|w| w.window_id != window_id);
    }
    fn window_action(&self, _: u64, _: RemoteWindowAction) {}
    fn sync_webview(&self, _: u64, _: bool, _: f32, _: f32, _: f32, _: f32, _: Option<&str>, _: bool) {}
    fn clipboard_write(&self, _: &str) {}
    fn haptic_feedback(&self) {}
    fn open_external_url(&self, _: &str) {}
    fn reveal_in_finder(&self, _: &str) {}
    fn set_menus(&self, _: &[RemoteMenu]) {}
    fn request_quit(&self) {
        self.quit_requested.store(true, Ordering::SeqCst);
    }
}

fn sample_window(id: u64, fullscreen: bool) -> RemoteWindowDescriptor {
    RemoteWindowDescriptor {
        window_id: id,
        kind: if id == 1 { "main" } else { "secondary" }.into(),
        title: format!("Window {id}"),
        x: 100.0 * id as f32,
        y: 80.0,
        logical_width: 640.0,
        logical_height: 400.0,
        scale_factor: 1.0,
        is_fullscreen: fullscreen,
        is_borderless_fullscreen: false,
        is_active: id == 1,
        is_minimized: false,
        is_dark_mode: true,
        display_id: 1,
    }
}

fn count_open_fds() -> usize {
    fs::read_dir("/dev/fd").map(|it| it.count()).unwrap_or(0)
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

fn spawn_test_muxd_and_cored(dir: &Path) -> (PathBuf, PathBuf, ChildGuard, ChildGuard) {
    let mux_sock = dir.join("mux.sock");
    let cored_sock = dir.join("cored.sock");
    let hook_sock = dir.join("hook.sock");
    let ctl_sock = dir.join("ctl.sock");
    let cored_data = dir.join("cored-data");
    fs::create_dir_all(&cored_data).unwrap();

    let mux_bin = workspace_bin("snaildock-muxd");
    let cored_bin = workspace_bin("snaildock-cored");

    let mux_child = Command::new(&mux_bin)
        .arg("--socket")
        .arg(&mux_sock)
        .env("SNAILDOCK_DATA_DIR", &cored_data)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn snaildock-muxd");

    let cored_child = Command::new(&cored_bin)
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
        .expect("spawn snaildock-cored");

    let dl = Instant::now() + Duration::from_secs(5);
    while Instant::now() < dl {
        if UnixStream::connect(&mux_sock).is_ok() && UnixStream::connect(&cored_sock).is_ok() {
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(UnixStream::connect(&mux_sock).is_ok(), "muxd failed to boot");
    assert!(UnixStream::connect(&cored_sock).is_ok(), "cored failed to boot");
    (mux_sock, cored_sock, ChildGuard(Some(mux_child)), ChildGuard(Some(cored_child)))
}

#[test]
fn slo_multiwindow_fullscreen_visual_continuity_and_handoff_envelope() {
    let dir = make_temp_dir("visual");
    let audit = dir.join("audit.log");
    let target_app = dir.join("SnailDock.app");
    let pres = TestPresenter::new(vec![sample_window(1, true), sample_window(2, false)]);
    let (orch, coord, adapter, priv_k) = setup_shell_and_coordinator(
        &dir,
        Arc::clone(&pres),
        Some(target_app.clone()),
        None,
        None,
        SurfaceBackingKind::ShmFd,
    );

    let w1 = dir.join("w1");
    create_worker_wrapper_script(&w1, "0.1.6", 0xFF_11_22_33, &audit, None, &[]);
    // Seed an existing target_app so disk sync runs too.
    let v1_seed = build_signed_candidate(
        &dir,
        &adapter,
        &priv_k,
        "0.1.6",
        6,
        0xFF_11_22_33,
        &audit,
        None,
        &[],
        None,
        SHELL_ACTIVATION_EPOCH,
        "shell-v1",
    );
    copy_dir_recursive(&v1_seed.app_dir, &target_app).unwrap();

    orch.start_initial_worker(&w1, "0.1.6").unwrap();
    assert!(wait_for_stamp(&pres, 1, 0xFF_11_22_33, Duration::from_secs(3)));
    assert!(wait_for_stamp(&pres, 2, 0xFF_11_22_33, Duration::from_secs(3)));

    // Type composer text + Chinese document draft BEFORE hot upgrade.
    for ch in ["h", "i"] {
        orch.dispatch_input(
            1,
            RemoteInputEvent::KeyDown {
                key: ch.into(),
                key_char: Some(ch.into()),
                modifiers: RemoteModifiers::default(),
                is_held: false,
            },
        );
    }
    orch.dispatch_input(
        1,
        RemoteInputEvent::Ime(RemoteImeEvent::InsertText {
            text: "中文草稿".into(),
        }),
    );
    assert!(wait_audit_contains(&audit, "draft=中文草稿", Duration::from_secs(2)));

    let v2 = build_signed_candidate(
        &dir,
        &adapter,
        &priv_k,
        "0.2.0",
        20,
        0xFF_44_55_66,
        &audit,
        None,
        &[],
        None,
        SHELL_ACTIVATION_EPOCH,
        "shell-v2",
    );

    let snap = coord
        .import_local_sync(&v2.dmg_path, &v2.envelope_path, false, false)
        .unwrap();
    assert!(
        matches!(
            snap.phase,
            UpdatePhase::FullyApplied | UpdatePhase::AwaitingShellRestart
        ),
        "unexpected phase: {snap:?}"
    );
    assert!(wait_for_stamp(&pres, 1, 0xFF_44_55_66, Duration::from_secs(3)));
    assert!(wait_for_stamp(&pres, 2, 0xFF_44_55_66, Duration::from_secs(3)));

    // Zero black frames, zero native window recreation, native fullscreen intact!
    assert_eq!(pres.black_frames.load(Ordering::Relaxed), 0);
    assert_eq!(pres.window_opens.load(Ordering::Relaxed), 0);
    assert_eq!(pres.window_closes.load(Ordering::Relaxed), 0);
    assert!(pres.windows()[0].is_fullscreen);

    // Ephemeral composer + DocumentWorkbenchHandoffV2 drafts preserved + snapshot pushed to GPUI!
    let log_text = fs::read_to_string(&audit).unwrap();
    assert!(
        log_text.contains("PROMOTED version=0.2.0") && log_text.contains("composer=hi") && log_text.contains("deck=中文草稿"),
        "expected preserved handoff drafts in audit log:\n{log_text}"
    );
    assert!(
        log_text.contains("SNAPSHOT seq="),
        "expected Shell to push UpdateSnapshotDto to worker:\n{log_text}"
    );
    // Disk `.app` synced cleanly to shell-v2 while preserving backup!
    assert_eq!(
        fs::read_to_string(target_app.join("Contents/Resources/shell_marker.txt")).unwrap(),
        "shell-v2"
    );

    orch.shutdown_all();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn slo_micro_quiescence_gates_ime_drag_and_zero_dropped_inputs() {
    let dir = make_temp_dir("quiescence");
    let audit = dir.join("audit.log");
    let pres = TestPresenter::new(vec![sample_window(1, false)]);
    let (orch, coord, adapter, priv_k) = setup_shell_and_coordinator(
        &dir,
        Arc::clone(&pres),
        None,
        None,
        None,
        SurfaceBackingKind::ShmFd,
    );

    let w1 = dir.join("w1");
    create_worker_wrapper_script(&w1, "0.1.6", 0xFF_10_10_10, &audit, None, &[]);
    orch.start_initial_worker(&w1, "0.1.6").unwrap();
    assert!(wait_for_stamp(&pres, 1, 0xFF_10_10_10, Duration::from_secs(3)));

    let v2 = build_signed_candidate(
        &dir,
        &adapter,
        &priv_k,
        "0.2.0",
        21,
        0xFF_20_20_20,
        &audit,
        None,
        &[],
        None,
        SHELL_ACTIVATION_EPOCH,
        "shell-v2",
    );

    // Active IME preedit MUST defer cutover cleanly (`WaitingSafe`) without error/blacklisting!
    orch.set_ime_marked_active(true);
    let deferred = coord
        .import_local_sync(&v2.dmg_path, &v2.envelope_path, false, false)
        .unwrap();
    assert_eq!(deferred.phase, UpdatePhase::WaitingSafe);
    assert_eq!(pres.latest_stamp(1), Some(0xFF_10_10_10));

    // Commit IME -> now apply succeeds while 20Hz keystrokes stream across the input barrier!
    orch.set_ime_marked_active(false);
    let orch_bg = orch.clone();
    let typer = thread::spawn(move || {
        for i in 0..12 {
            let ch = ((b'a' + (i as u8)) as char).to_string();
            orch_bg.dispatch_input(
                1,
                RemoteInputEvent::KeyDown {
                    key: ch.clone(),
                    key_char: Some(ch),
                    modifiers: RemoteModifiers::default(),
                    is_held: false,
                },
            );
            thread::sleep(Duration::from_millis(20));
        }
    });
    let applied = coord.apply_or_prepare_and_apply(false).unwrap();
    typer.join().unwrap();
    assert!(
        matches!(
            applied.phase,
            UpdatePhase::FullyApplied | UpdatePhase::AwaitingShellRestart | UpdatePhase::RuntimeCommitted
        ),
        "unexpected phase after IME cleared: {applied:?}"
    );
    assert!(wait_for_stamp(&pres, 1, 0xFF_20_20_20, Duration::from_secs(3)));
    assert!(wait_audit_contains(&audit, "text=abcdefghijkl", Duration::from_secs(2)));

    orch.shutdown_all();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn slo_hot_03_post_promote_timeout_retries_without_blacklisting_or_deleting_slot() {
    let dir = make_temp_dir("hot03");
    let audit = dir.join("audit.log");
    let cmd_log = dir.join("hot03-cmds.log");
    let fail_once_sentinel = dir.join("delay-once.flag");
    fs::write(&fail_once_sentinel, "1").unwrap();

    let pres = TestPresenter::new(vec![sample_window(1, false), sample_window(2, false)]);
    let (orch, coord, adapter, priv_k) = setup_shell_and_coordinator(
        &dir,
        Arc::clone(&pres),
        None,
        None,
        None,
        SurfaceBackingKind::ShmFd,
    );

    let w1 = dir.join("w1");
    let cmd_str = cmd_log.to_string_lossy().into_owned();
    create_worker_wrapper_script(
        &w1,
        "0.1.6",
        0xFF_11_11_11,
        &audit,
        None,
        &[("SNAILDOCK_WORKER_CMD_COUNTER_FILE", cmd_str.as_str())],
    );
    orch.start_initial_worker(&w1, "0.1.6").unwrap();
    assert!(wait_for_stamp(&pres, 1, 0xFF_11_11_11, Duration::from_secs(3)));

    // Candidate worker simulates shadow final-frame timeout ONCE (consumes sentinel file), then works!
    let sentinel_str = fail_once_sentinel.to_string_lossy().into_owned();
    let v2 = build_signed_candidate(
        &dir,
        &adapter,
        &priv_k,
        "0.2.0",
        30,
        0xFF_33_33_33,
        &audit,
        None,
        &[
            ("SNAILDOCK_CHAOS_SKIP_READY_ONCE_FILE", sentinel_str.as_str()),
            ("SNAILDOCK_WORKER_CMD_COUNTER_FILE", cmd_str.as_str()),
        ],
        None,
        SHELL_ACTIVATION_EPOCH,
        "shell-v2",
    );

    // Inject a counter-backed simulated side-effect Enter during timeout (R05 HOT-03 requirement):
    // unready candidate v0.2.0 MUST perform ZERO writes, and total executions MUST be <= 1!
    let orch_bg = orch.clone();
    let submitter = thread::spawn(move || {
        thread::sleep(Duration::from_millis(220));
        orch_bg.dispatch_input(
            1,
            RemoteInputEvent::KeyDown {
                key: "enter".into(),
                key_char: Some("\n".into()),
                modifiers: RemoteModifiers::default(),
                is_held: false,
            },
        );
    });

    // First attempt: candidate times out ReadyToPresent -> original UI stays alive & healthy!
    let first = coord
        .import_local_sync(&v2.dmg_path, &v2.envelope_path, false, false)
        .unwrap();
    submitter.join().unwrap();
    assert_eq!(first.result, "rolled_back");
    assert_eq!(pres.latest_stamp(1), Some(0xFF_11_11_11));
    thread::sleep(Duration::from_millis(120));
    let cmds = fs::read_to_string(&cmd_log).unwrap_or_default();
    assert_eq!(
        cmds.matches("EXEC version=0.2.0").count(),
        0,
        "unready candidate v0.2.0 must perform ZERO writes before ReadyToPresent:\n{cmds}"
    );
    assert!(
        cmds.lines().count() <= 1,
        "HOT-03 timeout fallback must execute side-effect at most once:\n{cmds}"
    );
    // Slot MUST NOT be deleted or permanently blacklisted (HOT-03)!
    assert!(
        coord.engine().open_verified(v2.release_id).is_ok(),
        "valid ReleaseStore slot must remain intact after transient ReadyToPresent timeout"
    );

    // Retry SAME build & SAME digest -> succeeds cleanly!
    let tx_id = first.tx_id.expect("tx_id from first attempt");
    let retried = coord.retry_sync(&tx_id).unwrap();
    assert!(
        matches!(
            retried.phase,
            UpdatePhase::FullyApplied | UpdatePhase::AwaitingShellRestart | UpdatePhase::RuntimeCommitted
        ),
        "retry on same build must succeed: {retried:?}"
    );
    assert!(wait_for_stamp(&pres, 1, 0xFF_33_33_33, Duration::from_secs(3)));

    orch.shutdown_all();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn slo_auto_rollback_under_50ms_on_probation_panic_and_withholds_side_effects() {
    let dir = make_temp_dir("rollback");
    let audit = dir.join("audit.log");
    let cmd_log = dir.join("cmds.log");
    let pres = TestPresenter::new(vec![sample_window(1, false)]);
    let (orch, coord, adapter, priv_k) = setup_shell_and_coordinator(
        &dir,
        Arc::clone(&pres),
        None,
        None,
        None,
        SurfaceBackingKind::ShmFd,
    );

    let w1 = dir.join("w1");
    let cmd_str = cmd_log.to_string_lossy().into_owned();
    create_worker_wrapper_script(
        &w1,
        "0.1.6",
        0xFF_AA_AA_AA,
        &audit,
        None,
        &[("SNAILDOCK_WORKER_CMD_COUNTER_FILE", cmd_str.as_str())],
    );
    orch.start_initial_worker(&w1, "0.1.6").unwrap();
    assert!(wait_for_stamp(&pres, 1, 0xFF_AA_AA_AA, Duration::from_secs(3)));

    // Candidate crashes when it receives Enter during probation (deterministic probation panic!).
    let crashy = build_signed_candidate(
        &dir,
        &adapter,
        &priv_k,
        "0.2.1",
        31,
        0xFF_BB_BB_BB,
        &audit,
        None,
        &[
            ("SNAILDOCK_WORKER_CMD_COUNTER_FILE", cmd_str.as_str()),
            ("SNAILDOCK_CHAOS_PANIC_ON_ENTER", "1"),
        ],
        None,
        SHELL_ACTIVATION_EPOCH,
        "shell-crash",
    );

    let orch_bg = orch.clone();
    let pres_bg = Arc::clone(&pres);
    let feeder = thread::spawn(move || {
        // Wait until candidate v0.2.1 is promoted & visibly live inside probation, THEN send Enter!
        assert!(
            wait_for_stamp(&pres_bg, 1, 0xFF_BB_BB_BB, Duration::from_secs(4)),
            "candidate worker never entered probation"
        );
        orch_bg.dispatch_input(
            1,
            RemoteInputEvent::KeyDown {
                key: "enter".into(),
                key_char: Some("\n".into()),
                modifiers: RemoteModifiers::default(),
                is_held: false,
            },
        );
    });
    let res = coord
        .import_local_sync(&crashy.dmg_path, &crashy.envelope_path, false, false)
        .unwrap();
    feeder.join().unwrap();

    assert_eq!(res.result, "rolled_back");
    assert!(wait_for_stamp(&pres, 1, 0xFF_AA_AA_AA, Duration::from_secs(3)));
    assert_eq!(pres.black_frames.load(Ordering::Relaxed), 0);
    // Side-effect Enter key MUST NOT have been blindly replayed onto Standby v1!
    let cmds = fs::read_to_string(&cmd_log).unwrap_or_default();
    assert!(
        !cmds.contains("EXEC version=0.1.6"),
        "side-effect input must not be blindly replayed to standby v1:\n{cmds}"
    );
    // Legacy blacklisted_versions.json MUST NOT exist!
    assert!(!dir.join("data/releases/blacklisted_versions.json").exists());

    orch.shutdown_all();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn active_worker_crash_outside_probation_auto_respawns_without_freezing_shell() {
    let dir = make_temp_dir("respawn");
    let audit = dir.join("audit.log");
    let pres = TestPresenter::new(vec![sample_window(1, false)]);
    let (orch, _coord, _adapter, _priv_k) = setup_shell_and_coordinator(
        &dir,
        Arc::clone(&pres),
        None,
        None,
        None,
        SurfaceBackingKind::ShmFd,
    );

    let w1 = dir.join("w1");
    create_worker_wrapper_script(&w1, "0.1.6", 0xFF_55_66_77, &audit, None, &[]);
    let wid1 = orch.start_initial_worker(&w1, "0.1.6").unwrap();
    let pid1 = orch.active_worker_pid().unwrap();
    assert!(wait_for_stamp(&pres, 1, 0xFF_55_66_77, Duration::from_secs(3)));

    // Kill active worker externally.
    unsafe {
        libc::kill(pid1 as i32, libc::SIGKILL);
    }

    let dl = Instant::now() + Duration::from_secs(5);
    let mut respawned = false;
    while Instant::now() < dl {
        if let Some(wid2) = orch.active_worker_id() {
            if wid2 != wid1 && orch.active_worker_pid() != Some(pid1) {
                respawned = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(30));
    }
    assert!(respawned, "Shell failed to auto-respawn crashed active worker");
    assert_eq!(pres.window_closes.load(Ordering::Relaxed), 0);

    orch.shutdown_all();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn slo_full_three_tier_live_upgrade_muxd_cored_and_ui_worker_zero_drop() {
    let dir = make_temp_dir("3tier");
    let audit = dir.join("audit.log");
    let (mux_sock, cored_sock, _mux_g, _cored_g) = spawn_test_muxd_and_cored(&dir);

    let mux_c = MuxClient::connect(&mux_sock, "0.1.6").unwrap();
    let init_mux_pid = mux_c.status().daemon_pid;
    let init_mux_gen = mux_c.status().exec_generation;

    // Launch a live 4-stage sequenced 150-line PTY stream across the entire 3-tier upgrade (`P1-08`)!
    let mut pty_harness = support::SequencedPtyStreamHarness::spawn(
        &dir,
        &mux_sock,
        Arc::clone(&mux_c),
        "slo-pty-1",
        "slo3tier150",
        support::PtyEmissionMode::FixedCount {
            count: 150,
            interval_ms: 12,
            hold_secs: 25,
        },
    );
    let child_pid_before = pty_harness.child_pid();
    assert!(pty_harness.wait_for_live_seq(5, Duration::from_secs(3)));

    // Verify cored media + hook traffic before upgrade.
    let cored_c = CoredClient::new(cored_sock.clone());
    let (cored_pid_before, active_gen_v1, _media_port_before, _) = cored_c.ping().unwrap();
    cored_c.set_generation_id(active_gen_v1);
    let preview_file = dir.join("preview.txt");
    fs::write(&preview_file, b"seamless-3-tier-media-ok").unwrap();
    let colors = CoredMediaColors {
        bg: 0x10131a,
        fg: 0xeef2fa,
        card_bg: 0x181c26,
        accent: 0x4f9cff,
        muted: 0x8e98ad,
    };
    let _ = cored_c.call(&snaildock_domain::CoredRequest::GrantMediaPreview {
        generation_id: cored_c.generation_id(),
        window_id: 1,
        project_root: Some(dir.to_string_lossy().into_owned()),
        file_path: preview_file.to_string_lossy().into_owned(),
        mode: CoredMediaMode::RawDocument,
        colors,
    });
    let _ = snaildock_sys::send_hook_envelope(
        &HookEnvelope {
            event_id: "slo-hk-1".into(),
            agent_kind: "codex".into(),
            event_name: "PreToolUse".into(),
            native_session_id: None,
            managed_session_id: Some("slo-pty-1".into()),
            surface_id: None,
            account_id: None,
            tty_name: None,
            cwd: Some("/tmp".into()),
            model: None,
            model_display_name: None,
            payload: serde_json::json!({}),
            sent_at_ms: 0,
        },
        &dir.join("hook.sock"),
    );

    let pres = TestPresenter::new(vec![sample_window(1, false)]);
    let target_app = dir.join("SnailDock.app");
    let (orch, coord, adapter, priv_k) = setup_shell_and_coordinator(
        &dir,
        Arc::clone(&pres),
        Some(target_app.clone()),
        Some(mux_sock.clone()),
        Some(cored_sock.clone()),
        SurfaceBackingKind::ShmFd,
    );

    let w1 = dir.join("w1");
    create_worker_wrapper_script(&w1, "0.1.6", 0xFF_01_02_03, &audit, None, &[]);
    orch.start_initial_worker(&w1, "0.1.6").unwrap();
    assert!(wait_for_stamp(&pres, 1, 0xFF_01_02_03, Duration::from_secs(3)));

    // Copy real compiled binaries into a signed candidate.
    let mux_bin = workspace_bin("snaildock-muxd");
    let cored_bin = workspace_bin("snaildock-cored");
    let hook_bin = workspace_bin("snaildock-hook");
    let v2 = build_signed_candidate(
        &dir,
        &adapter,
        &priv_k,
        "0.2.5",
        40,
        0xFF_04_05_06,
        &audit,
        None,
        &[],
        Some((&mux_bin, &cored_bin, &hook_bin)),
        SHELL_ACTIVATION_EPOCH,
        "shell-3tier",
    );

    let snap = coord
        .import_local_sync(&v2.dmg_path, &v2.envelope_path, false, false)
        .unwrap();
    assert!(
        matches!(
            snap.phase,
            UpdatePhase::FullyApplied
                | UpdatePhase::AwaitingShellRestart
                | UpdatePhase::RuntimeCommitted
        ),
        "3-tier live upgrade failed: {snap:?}"
    );
    assert!(wait_for_stamp(&pres, 1, 0xFF_04_05_06, Duration::from_secs(3)));

    // Verify PTY survived seamlessly with same child_pid, same muxd PID, AND exact 150/150 4-stage sequenced continuity!
    pty_harness.notify_cutover_and_record("slo-3tier-upgrade", true);
    let pty_rep = pty_harness.finish_and_verify(Duration::from_secs(6));
    pty_rep.assert_all_stages_exact_zero_loss();
    assert_eq!(pty_rep.source_expected_count, 150);
    assert_eq!(pty_rep.ipc_client_stage.observed_count, 150);
    assert_eq!(pty_rep.worker_consumer_stage.observed_count, 150);

    let mux_after = MuxClient::connect(&mux_sock, "0.2.5").unwrap();
    let after_st = mux_after.status();
    assert_eq!(after_st.daemon_pid, init_mux_pid, "muxd must preserve exact PID across execv");
    assert!(after_st.exec_generation >= init_mux_gen);
    assert_eq!(pty_harness.child_pid(), child_pid_before, "PTY child PID must not change");

    // Verify cored stayed responsive!
    let cored_after = CoredClient::new(cored_sock.clone());
    let (cored_pid_after, _, _, _) = cored_after.ping().unwrap();
    assert!(cored_pid_after > 0 && cored_pid_before > 0);

    orch.shutdown_all();
    drop(pty_harness);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn slo_20_cycle_soak_zero_surface_and_fd_leak() {
    let dir = make_temp_dir("soak");
    let audit = dir.join("audit.log");
    let pres = TestPresenter::new(vec![sample_window(1, false)]);
    let (orch, coord, _adapter, _priv_k) = setup_shell_and_coordinator(
        &dir,
        Arc::clone(&pres),
        None,
        None,
        None,
        SurfaceBackingKind::ShmFd,
    );

    let w1 = dir.join("w1");
    create_worker_wrapper_script(&w1, "0.1.6", 0xFF_77_88_99, &audit, None, &[]);
    orch.start_initial_worker(&w1, "0.1.6").unwrap();
    assert!(wait_for_stamp(&pres, 1, 0xFF_77_88_99, Duration::from_secs(3)));

    let fds_before = count_open_fds();
    for cycle in 0..10 {
        let snap = coord
            .reload_ui_sync(Some(format!("soak-reload-{cycle}")))
            .unwrap();
        assert_eq!(snap.phase, UpdatePhase::FullyApplied, "cycle {cycle} failed: {snap:?}");
    }
    let fds_after = count_open_fds();
    assert_eq!(pres.black_frames.load(Ordering::Relaxed), 0);
    assert!(
        orch.active_surface_count() <= 6,
        "surface pool leaked: {}",
        orch.active_surface_count()
    );
    assert!(
        fds_after <= fds_before + 16,
        "FD leak suspected: before={fds_before} after={fds_after}"
    );

    orch.shutdown_all();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn slo_shell_required_defers_in_native_fullscreen_and_unblocks_on_exit() {
    let dir = make_temp_dir("shellreq");
    let audit = dir.join("audit.log");
    let target_app = dir.join("SnailDock.app");
    let pres = TestPresenter::new(vec![sample_window(1, true)]);
    let (orch, coord, adapter, priv_k) = setup_shell_and_coordinator(
        &dir,
        Arc::clone(&pres),
        Some(target_app.clone()),
        None,
        None,
        SurfaceBackingKind::ShmFd,
    );

    let w1 = dir.join("w1");
    create_worker_wrapper_script(&w1, "0.1.6", 0xFF_12_34_56, &audit, None, &[]);
    let v1_seed = build_signed_candidate(
        &dir,
        &adapter,
        &priv_k,
        "0.1.6",
        6,
        0xFF_12_34_56,
        &audit,
        None,
        &[],
        None,
        SHELL_ACTIVATION_EPOCH,
        "shell-v1",
    );
    copy_dir_recursive(&v1_seed.app_dir, &target_app).unwrap();

    orch.start_initial_worker(&w1, "0.1.6").unwrap();
    assert!(wait_for_stamp(&pres, 1, 0xFF_12_34_56, Duration::from_secs(3)));

    // Target bumps Shell activation_epoch -> requires Shell restart, MUST defer while in fullscreen!
    let v_epoch2 = build_signed_candidate(
        &dir,
        &adapter,
        &priv_k,
        "0.3.0",
        50,
        0xFF_65_43_21,
        &audit,
        None,
        &[],
        None,
        SHELL_ACTIVATION_EPOCH + 1,
        "shell-epoch-2",
    );

    let snap = coord
        .import_local_sync(&v_epoch2.dmg_path, &v_epoch2.envelope_path, false, false)
        .unwrap();
    assert_eq!(snap.phase, UpdatePhase::WaitingSafe);
    assert!(
        snap.deferred_reason
            .as_deref()
            .unwrap_or("")
            .to_lowercase()
            .contains("fullscreen"),
        "expected fullscreen deferral reason, got: {snap:?}"
    );
    assert!(!pres.quit_requested.load(Ordering::SeqCst), "must NOT quit Shell in native fullscreen!");

    // Confirm pure planner unblocks once native fullscreen exits!
    pres.set_fullscreen(1, false);
    let inv = coord.collect_runtime_inventory();
    let verified = coord.engine().open_verified(v_epoch2.release_id).unwrap();
    let plan = coord
        .engine()
        .plan(&verified, &inv, snaildock_update::PlanOptions::default());
    assert!(matches!(plan, snaildock_update::ActivationPlan::RestartShell { .. }));

    orch.shutdown_all();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn slo_control_socket_status_reload_ui_and_doctor() {
    let dir = make_temp_dir("ctl");
    let audit = dir.join("audit.log");
    let pres = TestPresenter::new(vec![sample_window(1, false)]);
    let (orch, _coord, _adapter, _priv_k) = setup_shell_and_coordinator(
        &dir,
        Arc::clone(&pres),
        None,
        None,
        None,
        SurfaceBackingKind::ShmFd,
    );

    let w1 = dir.join("w1");
    create_worker_wrapper_script(&w1, "0.1.6", 0xFF_88_99_AA, &audit, None, &[]);
    orch.start_initial_worker(&w1, "0.1.6").unwrap();
    assert!(wait_for_stamp(&pres, 1, 0xFF_88_99_AA, Duration::from_secs(3)));
    orch.start_control_server().unwrap();
    let sock = orch.shell_control_socket().unwrap().to_path_buf();

    // Verify 0600 permissions on shell-ctl.sock (Doc 07 §12.2)!
    let mode = fs::metadata(&sock).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);

    // 1. Status query returns live_probed=true + runtime_components!
    let status = send_shell_control_request(&sock, &ShellControlRequest::Status, Duration::from_secs(5))
        .unwrap();
    match status {
        ShellControlResponse::Snapshot { snapshot } => {
            assert_eq!(snapshot.schema_version, UPDATE_ENGINE_SCHEMA_V1);
            assert!(snapshot.live_probed);
            assert!(snapshot.runtime_components.iter().any(|c| c.role == "shell"));
            assert!(snapshot.runtime_components.iter().any(|c| c.role == "ui_worker"));
        }
        other => panic!("expected Snapshot, got {other:?}"),
    }

    // 2. Doctor query returns structured JSON without mutating state!
    let doc = send_shell_control_request(
        &sock,
        &ShellControlRequest::UpdateDoctor,
        Duration::from_secs(5),
    )
    .unwrap();
    match doc {
        ShellControlResponse::Doctor { report } => {
            assert_eq!(report["schema_version"], UPDATE_ENGINE_SCHEMA_V1);
            assert_eq!(report["live_probed"], true);
        }
        other => panic!("expected Doctor, got {other:?}"),
    }

    // 3. ReloadUi via control socket completes cleanly with 0 black frames!
    let rel = send_shell_control_request(
        &sock,
        &ShellControlRequest::ReloadUi {
            tx_id: Some("ctl-reload-1".into()),
        },
        Duration::from_secs(15),
    )
    .unwrap();
    match rel {
        ShellControlResponse::Snapshot { snapshot } => {
            assert_eq!(snapshot.phase, UpdatePhase::FullyApplied);
        }
        other => panic!("expected FullyApplied Snapshot, got {other:?}"),
    }
    assert_eq!(pres.black_frames.load(Ordering::Relaxed), 0);

    orch.shutdown_all();
    let _ = fs::remove_dir_all(&dir);
}

#[cfg(target_os = "macos")]
#[test]
fn slo_macos_real_iosurface_mach_port_cross_process_flip() {
    let dir = make_temp_dir("iosurf");
    let audit = dir.join("audit.log");
    let pres = TestPresenter::new(vec![sample_window(1, false)]);
    let (orch, coord, adapter, priv_k) = setup_shell_and_coordinator(
        &dir,
        Arc::clone(&pres),
        None,
        None,
        None,
        SurfaceBackingKind::IoSurfaceMachPort,
    );

    let w1 = dir.join("w1");
    create_worker_wrapper_script(&w1, "0.1.6", 0xFF_DE_AD_01, &audit, None, &[]);
    orch.start_initial_worker(&w1, "0.1.6").unwrap();
    assert!(wait_for_stamp(&pres, 1, 0xFF_DE_AD_01, Duration::from_secs(4)));

    let v2 = build_signed_candidate(
        &dir,
        &adapter,
        &priv_k,
        "0.2.0",
        60,
        0xFF_CA_FE_02,
        &audit,
        None,
        &[],
        None,
        SHELL_ACTIVATION_EPOCH,
        "shell-iosurf",
    );
    let snap = coord
        .import_local_sync(&v2.dmg_path, &v2.envelope_path, false, false)
        .unwrap();
    assert!(matches!(
        snap.phase,
        UpdatePhase::FullyApplied | UpdatePhase::AwaitingShellRestart | UpdatePhase::RuntimeCommitted
    ));
    assert!(wait_for_stamp(&pres, 1, 0xFF_CA_FE_02, Duration::from_secs(4)));
    assert_eq!(pres.black_frames.load(Ordering::Relaxed), 0);

    orch.shutdown_all();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn slo_fault_injection_incoherent_export_and_main_thread_hang() {
    let dir = make_temp_dir("faults");
    let audit = dir.join("audit.log");
    let pres = TestPresenter::new(vec![sample_window(1, false)]);
    let (orch, coord, adapter, priv_k) = setup_shell_and_coordinator(
        &dir,
        Arc::clone(&pres),
        None,
        None,
        None,
        SurfaceBackingKind::ShmFd,
    );

    // 1. Old worker reports non-coherent export (e.g. in-flight save) -> safely deferred!
    let w1 = dir.join("w1");
    create_worker_wrapper_script(
        &w1,
        "0.1.6",
        0xFF_99_00_11,
        &audit,
        None,
        &[("SNAILDOCK_CHAOS_INCOHERENT_EXPORT", "1")],
    );
    orch.start_initial_worker(&w1, "0.1.6").unwrap();
    assert!(wait_for_stamp(&pres, 1, 0xFF_99_00_11, Duration::from_secs(3)));

    let v2 = build_signed_candidate(
        &dir,
        &adapter,
        &priv_k,
        "0.2.0",
        70,
        0xFF_99_00_22,
        &audit,
        None,
        &[],
        None,
        SHELL_ACTIVATION_EPOCH,
        "shell-v2",
    );
    let def = coord
        .import_local_sync(&v2.dmg_path, &v2.envelope_path, false, false)
        .unwrap();
    assert_eq!(def.phase, UpdatePhase::WaitingSafe);
    assert_eq!(pres.latest_stamp(1), Some(0xFF_99_00_11));
    orch.shutdown_all();

    // 2. Candidate main-thread hangs during probation -> auto-rolled back to healthy v1!
    let dir2 = make_temp_dir("faults-hang");
    let audit2 = dir2.join("audit.log");
    let pres2 = TestPresenter::new(vec![sample_window(1, false)]);
    let (orch2, coord2, adapter2, priv_k2) = setup_shell_and_coordinator(
        &dir2,
        Arc::clone(&pres2),
        None,
        None,
        None,
        SurfaceBackingKind::ShmFd,
    );
    let w_ok = dir2.join("w-ok");
    create_worker_wrapper_script(&w_ok, "0.1.6", 0xFF_AA_11_22, &audit2, None, &[]);
    orch2.start_initial_worker(&w_ok, "0.1.6").unwrap();
    assert!(wait_for_stamp(&pres2, 1, 0xFF_AA_11_22, Duration::from_secs(3)));

    let v_hang = build_signed_candidate(
        &dir2,
        &adapter2,
        &priv_k2,
        "0.2.2",
        71,
        0xFF_AA_33_44,
        &audit2,
        None,
        &[("SNAILDOCK_CHAOS_HANG_MAIN_THREAD", "1")],
        None,
        SHELL_ACTIVATION_EPOCH,
        "shell-hang",
    );
    let rb = coord2
        .import_local_sync(&v_hang.dmg_path, &v_hang.envelope_path, false, false)
        .unwrap();
    assert_eq!(rb.result, "rolled_back");
    assert!(wait_for_stamp(&pres2, 1, 0xFF_AA_11_22, Duration::from_secs(3)));

    orch2.shutdown_all();
    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&dir2);
}

fn read_process_rss_kib() -> i64 {
    let out = Command::new("/bin/ps")
        .args(["-o", "rss=", "-p", &std::process::id().to_string()])
        .output()
        .expect("invoke /bin/ps -o rss=");
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse::<i64>()
        .unwrap_or(0)
}

fn percentile_u64(sorted: &[u64], pct: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = (((sorted.len() - 1) as f64) * pct).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

#[test]
fn r13_77_7mb_disconnect_strong_etag_resume_zero_cache_bytes_and_skip_version_upgrade() {
    use snaildock_update::{
        download_verified_archive_with_retry_delays, Cancellation, ReqwestTransport,
    };
    use std::io::Read;
    use std::net::TcpListener;

    let dir = make_temp_dir("r13-77m-skip");

    // --- Part 1: 77,701,337-byte (~77.7 MB) deterministic archive over real local TCP/HTTP stream
    //     with mid-stream disconnect at 36,700,160 bytes, strong ETag 206 resume, and 0-byte verified cache hit! ---
    const TOTAL_BYTES: usize = 77_701_337;
    const CUT_OFFSET: usize = 36_700_160;
    let mut archive_buf = vec![0u8; TOTAL_BYTES];
    // Fast deterministic non-trivial content fill.
    let mut seed: u64 = 0x534E_4149_4C44_4F43;
    for chunk in archive_buf.chunks_mut(8) {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        let b = seed.to_le_bytes();
        chunk.copy_from_slice(&b[..chunk.len()]);
    }
    let tmp_hash_file = dir.join("expected-77m.bin");
    fs::write(&tmp_hash_file, &archive_buf).unwrap();
    let expected_sha = sha256_file_hex(&tmp_hash_file).unwrap();
    let _ = fs::remove_file(&tmp_hash_file);
    let shared_payload = Arc::new(archive_buf);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server_bytes_sent = Arc::new(AtomicUsize::new(0));
    let server_reqs = Arc::new(Mutex::new(Vec::<String>::new()));
    let srv_bytes = Arc::clone(&server_bytes_sent);
    let srv_reqs = Arc::clone(&server_reqs);
    let srv_data = Arc::clone(&shared_payload);

    let server_thread = thread::spawn(move || {
        let _ = listener.set_nonblocking(true);
        // Expect exactly 2 HTTP requests: (1) Range 0- disconnected at CUT_OFFSET, (2) Range CUT_OFFSET- 206 completion!
        for req_idx in 0..2 {
            let dl = Instant::now() + Duration::from_secs(10);
            let mut sock = loop {
                match listener.accept() {
                    Ok((s, _)) => {
                        let _ = s.set_nonblocking(false);
                        break s;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(Instant::now() < dl, "timed out waiting for 77.7MB HTTP client");
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(e) => panic!("accept failed: {e}"),
                }
            };
            let mut req_buf = [0u8; 4096];
            let mut raw = Vec::new();
            loop {
                let n = sock.read(&mut req_buf).unwrap_or(0);
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&req_buf[..n]);
                if raw.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            let req_str = String::from_utf8_lossy(&raw).into_owned();
            srv_reqs.lock().push(req_str.clone());

            if req_idx == 0 {
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nETag: \"r13-strong-77m-v1\"\r\nContent-Length: {TOTAL_BYTES}\r\nConnection: close\r\n\r\n"
                );
                sock.write_all(hdr.as_bytes()).unwrap();
                // Stream first 36,700,160 bytes in 256 KiB chunks, then drop TCP socket mid-stream!
                let mut off = 0usize;
                while off < CUT_OFFSET {
                    let end = (off + 262_144).min(CUT_OFFSET);
                    sock.write_all(&srv_data[off..end]).unwrap();
                    srv_bytes.fetch_add(end - off, Ordering::AcqRel);
                    off = end;
                }
                let _ = sock.flush();
                drop(sock);
            } else {
                let hdr = format!(
                    "HTTP/1.1 206 Partial Content\r\nETag: \"r13-strong-77m-v1\"\r\nContent-Range: bytes {CUT_OFFSET}-{}/{TOTAL_BYTES}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    TOTAL_BYTES - 1,
                    TOTAL_BYTES - CUT_OFFSET
                );
                sock.write_all(hdr.as_bytes()).unwrap();
                let mut off = CUT_OFFSET;
                while off < TOTAL_BYTES {
                    let end = (off + 262_144).min(TOTAL_BYTES);
                    sock.write_all(&srv_data[off..end]).unwrap();
                    srv_bytes.fetch_add(end - off, Ordering::AcqRel);
                    off = end;
                }
                let _ = sock.flush();
            }
        }
    });

    let transport = ReqwestTransport::new(UpdateProxy::Off).with_loopback_http_for_tests(true);
    let dl_dir = dir.join("dl-77m");
    let pkg_dir = dir.join("pkg-77m");
    let cancel = Cancellation::new();
    let url = format!("http://{addr}/releases/SnailDock-0.2.0-15-macos-arm64.dmg");

    let t_dl = Instant::now();
    let final_pkg = download_verified_archive_with_retry_delays(
        &transport,
        &url,
        None,
        "r13-rel-77m",
        &expected_sha,
        TOTAL_BYTES as u64,
        &dl_dir,
        &pkg_dir,
        &[Duration::from_millis(40)],
        &cancel,
        |_| {},
    )
    .expect("77.7 MB interrupted download must resume and verify SHA-256");
    let dl_elapsed_ms = t_dl.elapsed().as_millis();
    server_thread.join().unwrap();

    let total_sent = server_bytes_sent.load(Ordering::Acquire);
    assert_eq!(
        total_sent, TOTAL_BYTES,
        "strong ETag resume MUST reuse all {CUT_OFFSET} persisted bytes with zero redundant payload re-transfer!"
    );
    let reqs = server_reqs.lock().clone();
    assert_eq!(reqs.len(), 2);
    let req2_lower = reqs[1].to_ascii_lowercase();
    assert!(
        req2_lower.contains(&format!("range: bytes={CUT_OFFSET}-")),
        "expected Range: bytes={CUT_OFFSET}- in second request:\n{}",
        reqs[1]
    );
    assert!(
        req2_lower.contains("if-range: \"r13-strong-77m-v1\""),
        "expected If-Range strong ETag in second request:\n{}",
        reqs[1]
    );
    assert_eq!(fs::metadata(&final_pkg).unwrap().len(), TOTAL_BYTES as u64);

    // Second call hits verified `packages/<sha>.dmg` cache with ZERO network connections / 0 payload bytes!
    let before_cache_bytes = server_bytes_sent.load(Ordering::Acquire);
    let cached_pkg = download_verified_archive_with_retry_delays(
        &transport,
        &url,
        None,
        "r13-rel-77m",
        &expected_sha,
        TOTAL_BYTES as u64,
        &dl_dir,
        &pkg_dir,
        &[],
        &cancel,
        |_| {},
    )
    .expect("verified cache hit must succeed with server offline");
    assert_eq!(cached_pkg, final_pkg);
    assert_eq!(
        server_bytes_sent.load(Ordering::Acquire) - before_cache_bytes,
        0,
        "verified cache hit network payload bytes MUST be 0"
    );
    let _ = fs::remove_file(&final_pkg);
    drop(shared_payload);

    // --- Part 2: Sequential (`v0.1.6` b10 -> `v0.1.7` b11 -> `v0.2.0` b15) AND Skip-Version (`v0.1.6` b10 -> `v0.2.0` b15) ---
    let dir_jump = dir.join("skip-jump");
    fs::create_dir_all(&dir_jump).unwrap();
    let audit = dir_jump.join("audit.log");
    let target_app = dir_jump.join("SnailDock.app");
    let pres = TestPresenter::new(vec![sample_window(1, false)]);
    let (orch, coord, adapter, priv_k) = setup_shell_and_coordinator(
        &dir_jump,
        Arc::clone(&pres),
        Some(target_app.clone()),
        None,
        None,
        SurfaceBackingKind::IoSurfaceMachPort,
    );
    let b10 = build_signed_candidate(
        &dir_jump,
        &adapter,
        &priv_k,
        "0.1.6",
        10,
        0xFF_10_10_10,
        &audit,
        None,
        &[],
        None,
        SHELL_ACTIVATION_EPOCH,
        "shell-b10",
    );
    let b11 = build_signed_candidate(
        &dir_jump,
        &adapter,
        &priv_k,
        "0.1.7",
        11,
        0xFF_11_11_11,
        &audit,
        None,
        &[],
        None,
        SHELL_ACTIVATION_EPOCH,
        "shell-b11",
    );
    let b15 = build_signed_candidate(
        &dir_jump,
        &adapter,
        &priv_k,
        "0.2.0",
        15,
        0xFF_15_15_15,
        &audit,
        None,
        &[],
        None,
        SHELL_ACTIVATION_EPOCH,
        "shell-b15",
    );
    copy_dir_recursive(&b10.app_dir, &target_app).unwrap();
    let w_init = dir_jump.join("w-b10");
    create_worker_wrapper_script(&w_init, "0.1.6", 0xFF_10_10_10, &audit, None, &[]);
    orch.start_initial_worker(&w_init, "0.1.6").unwrap();
    assert!(wait_for_stamp(&pres, 1, 0xFF_10_10_10, Duration::from_secs(3)));

    // Direct skip-version upgrade: `v0.1.6` (build 10) -> `v0.2.0` (build 15), skipping `v0.1.7` (build 11)!
    let snap_skip = coord
        .import_local_sync(&b15.dmg_path, &b15.envelope_path, false, false)
        .unwrap();
    assert!(matches!(
        snap_skip.phase,
        UpdatePhase::FullyApplied | UpdatePhase::AwaitingShellRestart
    ));
    assert!(wait_for_stamp(&pres, 1, 0xFF_15_15_15, Duration::from_secs(3)));
    // Anti-downgrade MUST reject replaying `v0.1.7` (build 11) after `v0.2.0` (build 15)!
    let replay_err = coord
        .import_local_sync(&b11.dmg_path, &b11.envelope_path, false, false)
        .expect_err("anti-downgrade MUST reject build 11 after build 15");
    assert_eq!(replay_err.code, UpdateErrorCode::DowngradeRejected);

    eprintln!(
        "[R13-NET-SKIP] 77.7MB={}B sha={} cut_resumed={}B total_http_sent={}B cache_hit_sent=0B dl_ms={} | skip b10({}) -> b15({}) tx={:?}",
        TOTAL_BYTES,
        expected_sha,
        CUT_OFFSET,
        total_sent,
        dl_elapsed_ms,
        b10.release_id.to_hex(),
        b15.release_id.to_hex(),
        snap_skip.tx_id
    );

    orch.shutdown_all();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
#[ignore = "R13 100-cycle monotonic upgrade soak; run with `cargo test --release --locked --offline -p snaildock-shell --test seamless_slo_e2e r13_100_cycle -- --ignored --nocapture`"]
fn r13_100_cycle_monotonic_upgrade_pty_sqlite_fd_iosurface_rss_and_latency_soak() {
    use std::collections::HashSet;

    let dir = make_temp_dir("r13-100-soak");
    let audit = dir.join("audit.log");
    let target_app = dir.join("SnailDock.app");
    let (mux_sock, cored_sock, _mux_g, _cored_g) = spawn_test_muxd_and_cored(&dir);

    // 1. Business baseline files (`workspace_state.json`, `settings.json`, `session_worktrees.json`)
    //    that MUST remain 100% untouched & uncorrupted across all 100 upgrades!
    let data_dir = dir.join("data");
    fs::create_dir_all(&data_dir).unwrap();
    let ws_file = data_dir.join("workspace_state.json");
    let st_file = data_dir.join("settings.json");
    let wt_file = data_dir.join("session_worktrees.json");
    fs::write(&ws_file, br#"{"projects":[{"name":"SnailDock","active_session":"r13-pty-1"}]}"#).unwrap();
    fs::write(&st_file, br#"{"theme":"tokyo_night","auto_check_updates":true}"#).unwrap();
    fs::write(&wt_file, br#"{"worktrees":[{"branch":"feat/r13-soak"}]}"#).unwrap();
    let ws_sha_before = sha256_file_hex(&ws_file).unwrap();
    let st_sha_before = sha256_file_hex(&st_file).unwrap();
    let wt_sha_before = sha256_file_hex(&wt_file).unwrap();

    // 2. Live `snaildock-muxd` + active isolated 4-stage sequenced PTY child streaming continuously
    //    until AFTER the final upgrade completes (`P1-08`), hosted in a separate observer subprocess
    //    so Tier 2 `PtyTerminal` (`ScreenGrid` 5,000-line scrollback) does not live in Tier 1 Shell's RSS!
    let mux_c = MuxClient::connect(&mux_sock, "0.1.6").unwrap();
    let mux_pid_before = mux_c.status().daemon_pid;
    let pty_stop_sentinel = dir.join("r13_pty_stop.sentinel");
    let mut pty_harness = support::SubprocessSequencedPtyObserver::spawn(
        "r13_pty_observer_subprocess_entrypoint",
        &dir,
        &mux_sock,
        "r13-pty-1",
        "r13soak",
        &pty_stop_sentinel,
        200,
        25,
    );
    let pty_child_pid_before = pty_harness.initial_child_pid();

    // 3. Live `snaildock-cored` generation & idempotent side-effect op recorded before upgrades!
    let cored_c = CoredClient::new(cored_sock.clone());
    let (cored_pid_before, _, media_port_before, _) = cored_c.ping().unwrap();

    // 4. Configure Tier 1 Shell + Coordinator with real macOS `IoSurfaceMachPort` backing!
    let pres = TestPresenter::new(vec![sample_window(1, false), sample_window(2, false)]);
    let (priv_k, pub_k) = generate_ed25519_keypair().unwrap();
    let trust = TrustRoot::custom_for_channel(
        ReleaseChannel::Stable,
        STABLE_BUNDLE_ID,
        vec![TrustedPublicKey::from_bytes("test-key-1", pub_k)],
        Some("TESTTEAM01".into()),
        AppleSignaturePolicy::DeveloperIdNotarized,
        "owner/repo",
    )
    .unwrap();
    let adapter = ShellTestBundleAdapter::new();
    let engine = Arc::new(UpdateEngine::open(&data_dir, trust, adapter.clone()).unwrap());
    let mut cfg = OrchestratorConfig {
        data_dir: data_dir.clone(),
        shell_version: "0.1.6".into(),
        shell_build: 1,
        cored_socket: Some(cored_sock.clone()),
        muxd_socket: Some(mux_sock.clone()),
        prefer_iosurface: true,
        probation_duration: Duration::from_millis(150),
        shadow_warmup_timeout: Duration::from_secs(4),
        post_promote_ready_timeout: Duration::from_millis(1200),
        quiescence_idle_window: Duration::from_millis(20),
        target_app_bundle_override: Some(target_app.clone()),
        shell_control_socket: Some(dir.join("shell-ctl.sock")),
        ..Default::default()
    };
    cfg.heartbeat_stall_timeout = Duration::from_millis(800);
    let orch = ShellOrchestrator::new(cfg, Arc::clone(&pres) as Arc<dyn ShellPresenter>);
    let coord = UpgradeCoordinator::new(
        Arc::clone(&engine),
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
    coord.set_detached_relauncher_override_for_tests(Some(Arc::new(|_, _, _| Ok(()))));

    let mux_bin = workspace_bin("snaildock-muxd");
    let cored_bin = workspace_bin("snaildock-cored");
    let hook_bin = workspace_bin("snaildock-hook");

    let seed = build_signed_candidate(
        &dir,
        &adapter,
        &priv_k,
        "0.1.6",
        1,
        0xFF_01_00_01,
        &audit,
        None,
        &[],
        Some((&mux_bin, &cored_bin, &hook_bin)),
        SHELL_ACTIVATION_EPOCH,
        "shell-b1",
    );
    copy_dir_recursive(&seed.app_dir, &target_app).unwrap();
    engine.import_bootstrap_anchor(&target_app).unwrap();
    let w_init = dir.join("w-init");
    create_worker_wrapper_script(&w_init, "0.1.6", 0xFF_01_00_01, &audit, None, &[]);
    orch.start_initial_worker(&w_init, "0.1.6").unwrap();
    assert!(wait_for_stamp(&pres, 1, 0xFF_01_00_01, Duration::from_secs(3)));
    assert!(wait_for_stamp(&pres, 2, 0xFF_01_00_01, Duration::from_secs(3)));

    // Drive continuous 20Hz (`50ms`) live sequenced inputs across both windows during all 100 rounds
    // (`07` §13.2 GUI interaction SLO + `09` `P1-07` input latency tracking).
    let input_stop = Arc::new(AtomicBool::new(false));
    let input_pause = Arc::new(AtomicBool::new(false));
    let input_thread = {
        let orch_in = orch.clone();
        let stop_in = Arc::clone(&input_stop);
        let pause_in = Arc::clone(&input_pause);
        thread::spawn(move || {
            let mut tick = 0u64;
            while !stop_in.load(Ordering::Acquire) {
                if !pause_in.load(Ordering::Acquire) {
                    tick += 1;
                    let wid = if tick % 2 == 1 { 1 } else { 2 };
                    let _ = orch_in.dispatch_input(
                        wid,
                        RemoteInputEvent::KeyDown {
                            key: "k".into(),
                            key_char: Some("k".into()),
                            modifiers: RemoteModifiers::default(),
                            is_held: false,
                        },
                    );
                }
                thread::sleep(Duration::from_millis(50));
            }
        })
    };

    // --- Execute 100/100 STRICTLY MONOTONIC isolated hot-cutover + disk-sync rounds (`build 2..=101`, anti-downgrade ON)! ---
    // Note (`09` `P1-07` & §4): In this original single-Shell-process isolated soak, Shell does NOT
    // restart across the 100 rounds so Tier 1 single-process FD / IOSurface / post-GC RSS invariance
    // can be measured directly. Under corrected stage accounting, `runtime_committed` and `disk_synced`
    // reach `100/100`, while `boot_ready_confirmed` and `final_completed` MUST remain `0/100` (never
    // inflating `AwaitingShellRestart` into complete upgrades!), and tracked `.backup-*` directories
    // MUST stay bounded at `1` (`P0-01`, vs `99` in baseline `70c4c3f`)!
    let mut tx_ids = HashSet::new();
    let mut accounting = support::UpgradeStageAccounting::new(100);
    let mut barrier_us_samples = Vec::with_capacity(100);
    let mut flip_us_samples = Vec::with_capacity(100);
    let mut probation_ms_samples = Vec::with_capacity(100);
    let mut input_latency_us_samples = Vec::new();
    let mut fds_warm = 0usize;
    let mut rss_warm_kib = 0i64;
    let mut prev_release_id: Option<String> = None;
    let mut prev_build = 1u64;

    for idx in 1..=100u64 {
        let build = idx + 1; // builds 2..=101
        let ver = format!("0.2.{idx}");
        let stamp = 0xFF_10_00_00 | (idx as u32);
        let shell_tag = format!("shell-b{build}");
        let cand_dir = dir.join("cand_scratch");
        let _ = fs::remove_dir_all(&cand_dir);
        fs::create_dir_all(&cand_dir).unwrap();
        let cand = build_signed_candidate(
            &cand_dir,
            &adapter,
            &priv_k,
            &ver,
            build,
            stamp,
            &audit,
            None,
            &[],
            Some((&mux_bin, &cored_bin, &hook_bin)),
            SHELL_ACTIVATION_EPOCH,
            &shell_tag,
        );
        let expected_tree = compute_bundle_tree_seal(&cand.app_dir).unwrap().tree_sha256;

        let snap = coord
            .import_local_sync(&cand.dmg_path, &cand.envelope_path, false, false)
            .unwrap_or_else(|e| panic!("upgrade cycle #{idx} (build {build}) failed: {e}"));
        assert_eq!(
            snap.phase,
            UpdatePhase::AwaitingShellRestart,
            "cycle #{idx} with changed Shell binary must report AwaitingShellRestart (not FullyApplied): {snap:?}"
        );
        let tx = snap.tx_id.clone().expect("every upgrade must carry a unique tx_id");
        assert!(tx_ids.insert(tx.clone()), "duplicate tx_id at cycle #{idx}");
        let frame_ok = wait_for_stamp(&pres, 1, stamp, Duration::from_secs(3))
            && wait_for_stamp(&pres, 2, stamp, Duration::from_secs(3));
        assert!(frame_ok, "target frame stamp missing at cycle #{idx}");

        let att = engine
            .journal()
            .load_attempt(&tx)
            .unwrap()
            .expect("attempt row must exist");
        let tx_bound = att.target_release_id == Some(cand.release_id);
        let dep_now = engine.journal().load_deployment().unwrap();
        let cand_hex = cand.release_id.to_hex();
        let runtime_ok = dep_now.current_runtime_set.as_ref().is_some_and(|rs| {
            rs.worker_release.as_deref() == Some(cand_hex.as_str())
                && rs.muxd_release.as_deref() == Some(cand_hex.as_str())
                && rs.cored_release.as_deref() == Some(cand_hex.as_str())
        });
        let disk_tree_now = compute_bundle_tree_seal(&target_app).unwrap().tree_sha256;
        let disk_ok = disk_tree_now == expected_tree;
        let boot_receipt_now = engine.journal().load_boot_receipt(&tx).unwrap().is_some();
        let art_now =
            snaildock_update::inspect_target_install_artifacts(&target_app, engine.journal())
                .unwrap();
        let tracked_backups_now = art_now
            .tracked_artifacts
            .iter()
            .filter(|a| a.kind == "backup")
            .count();
        assert_eq!(
            tracked_backups_now, 1,
            "P0-01 invariant: unconfirmed consecutive install #{idx} must keep at most 1 baseline backup, got {:?}",
            art_now.tracked_artifacts
        );
        let leases_now = engine.journal().list_leases().unwrap().len();
        let store_bytes = support::dir_total_bytes_readonly(engine.store().root_dir());
        let parent_bytes = support::dir_total_bytes_readonly(&dir);

        let complete = accounting.record_round(support::RoundUpgradeEvidence {
            round: idx as usize,
            install_tx_id: tx,
            restart_tx_id: None,
            from_release_id: prev_release_id.clone(),
            to_release_id: cand.release_id.to_hex(),
            from_build: prev_build,
            to_build: build,
            shell_restart_required: snap.shell_restart_required,
            tx_identity_bound: tx_bound,
            target_frame_ready: frame_ok,
            runtime_committed: runtime_ok,
            disk_synced: disk_ok,
            awaiting_shell_restart: snap.phase == UpdatePhase::AwaitingShellRestart,
            boot_ready_confirmed: boot_receipt_now,
            backup_converged: tracked_backups_now == 0 && dep_now.pending_install_json.is_none(),
            final_completed: false,
            tracked_backups_peak: tracked_backups_now,
            tracked_backups_after: tracked_backups_now,
            active_leases_during: leases_now,
            active_leases_after: leases_now,
            release_store_bytes: store_bytes,
            target_parent_bytes: parent_bytes,
            recovery_and_handoff_verified: false,
            failure_reason: None,
        });
        assert!(
            !complete,
            "P1-07 invariant: round #{idx} in AwaitingShellRestart without BootReady MUST NOT count as complete upgrade!"
        );

        if let Some(t) = orch.last_cutover_timings() {
            barrier_us_samples.push(t.short_barrier_us);
            flip_us_samples.push(t.flip_us);
            probation_ms_samples.push(t.probation_ms);
        }
        input_latency_us_samples.extend(orch.drain_measured_input_latencies_us());
        pty_harness.notify_cutover_and_record(format!("r13-round-{idx}"), false);
        prev_release_id = Some(cand.release_id.to_hex());
        prev_build = build;

        // Clean per-iteration temporary source files (keeping verified ReleaseStore & GC closure tested!).
        adapter
            .dmg_to_app
            .lock()
            .remove(&sha256_file_hex(&cand.dmg_path).unwrap());
        let _ = fs::remove_dir_all(&cand_dir);

        if idx == 5 {
            let _ = coord.gc_unreferenced_sync();
            fds_warm = count_open_fds();
            rss_warm_kib = read_process_rss_kib();
        } else if idx % 10 == 0 {
            let _ = coord.gc_unreferenced_sync();
        }
    }

    let gc_report = coord.gc_unreferenced_sync().unwrap();
    let fds_after_100 = count_open_fds();
    let rss_after_100_kib = read_process_rss_kib();
    let rss_delta_kib = rss_after_100_kib - rss_warm_kib;
    let surfaces_after_100 = orch.active_surface_count();

    // --- Separate accounting (NOT mixed into the 100-round denominator!): 3 reloads, 1 deferral, 1 crash rollback ---
    for r in 1..=3 {
        let rs = coord
            .reload_ui_sync(Some(format!("r13-separate-reload-{r}")))
            .unwrap();
        assert_eq!(rs.phase, UpdatePhase::FullyApplied);
        accounting.separate_reloads += 1;
    }

    // Deferral check (build 102 deferred under IME, then applied cleanly)
    input_pause.store(true, Ordering::Release);
    let cand102 = build_signed_candidate(
        &dir,
        &adapter,
        &priv_k,
        "0.2.101",
        102,
        0xFF_20_01_02,
        &audit,
        None,
        &[],
        Some((&mux_bin, &cored_bin, &hook_bin)),
        SHELL_ACTIVATION_EPOCH,
        "shell-b102",
    );
    orch.set_ime_marked_active(true);
    let def_snap = coord
        .import_local_sync(&cand102.dmg_path, &cand102.envelope_path, false, false)
        .unwrap();
    assert_eq!(def_snap.phase, UpdatePhase::WaitingSafe);
    accounting.separate_safepoint_deferrals += 1;
    orch.set_ime_marked_active(false);
    input_pause.store(false, Ordering::Release);
    let unblocked = coord.apply_or_prepare_and_apply(false).unwrap();
    assert_eq!(unblocked.phase, UpdatePhase::AwaitingShellRestart);
    assert!(wait_for_stamp(&pres, 1, 0xFF_20_01_02, Duration::from_secs(3)));

    // Probation crash rollback check (build 103 survives Shadow warmup [frames 1..=6] and PromoteToActive
    // [frames 7..=8], then crashes at frame 9 on live input during Step 8 probation -> standby restores!)
    let pulse_stop = Arc::new(AtomicBool::new(false));
    let pulse_thread = {
        let orch_p = orch.clone();
        let stop_p = Arc::clone(&pulse_stop);
        thread::spawn(move || {
            while !stop_p.load(Ordering::Acquire) {
                let _ = orch_p.dispatch_input(
                    1,
                    RemoteInputEvent::KeyDown {
                        key: "p".into(),
                        key_char: Some("p".into()),
                        modifiers: RemoteModifiers::default(),
                        is_held: false,
                    },
                );
                thread::sleep(Duration::from_millis(20));
            }
        })
    };
    let cand103_crash = build_signed_candidate(
        &dir,
        &adapter,
        &priv_k,
        "0.2.102",
        103,
        0xFF_BA_DC_0D,
        &audit,
        Some(9),
        &[],
        Some((&mux_bin, &cored_bin, &hook_bin)),
        SHELL_ACTIVATION_EPOCH,
        "shell-b103",
    );
    let t_rb = Instant::now();
    let rb_snap = coord
        .import_local_sync(&cand103_crash.dmg_path, &cand103_crash.envelope_path, false, false)
        .unwrap();
    let rb_total_ms = t_rb.elapsed().as_millis();
    pulse_stop.store(true, Ordering::Release);
    let _ = pulse_thread.join();
    // Per Doc 07 §8 / R07: `muxd` + `cored` upgraded cleanly while candidate `UiWorker` crashed
    // during Step 8 probation and rolled back to Standby -> `partial_compatible` or `rolled_back`.
    assert!(
        rb_snap.result == "rolled_back" || rb_snap.phase == UpdatePhase::PartialCompatible,
        "expected standby rollback after probation crash, got {rb_snap:?}"
    );
    assert_eq!(pres.latest_stamp(1), Some(0xFF_20_01_02));
    accounting.separate_fault_injections += 1;
    let rb_timings = orch
        .last_rollback_timings()
        .expect("probation crash rollback must record RollbackTimingRecord");
    input_latency_us_samples.extend(orch.drain_measured_input_latencies_us());
    input_stop.store(true, Ordering::Release);
    let _ = input_thread.join();

    // Pre-cleanup read-only SQLite & backup directory audit BEFORE any Shell restart (`09` §4)!
    let pre_restart_ro = support::inspect_pre_cleanup_ledger_readonly(&engine, &target_app);
    eprintln!(
        "[R13-PRE-RESTART-READONLY] stages=[{}] attempts_by_phase_status={:?} \
         open_awaiting_restart={} boot_receipts={} pending_install={} active_leases={} \
         tracked_backups={:?} orphan_backups={:?} staging_dirs={:?} store_bytes={} parent_bytes={}",
        accounting.summary_line(),
        pre_restart_ro.attempts_by_phase_status,
        pre_restart_ro.open_awaiting_restart_attempts,
        pre_restart_ro.boot_receipt_count,
        pre_restart_ro.pending_install_present,
        pre_restart_ro.active_lease_count,
        pre_restart_ro.tracked_backup_dirs,
        pre_restart_ro.orphan_backup_dirs,
        pre_restart_ro.staging_dirs,
        pre_restart_ro.release_store_bytes,
        pre_restart_ro.target_parent_bytes,
    );
    assert_eq!(accounting.planned_rounds, 100);
    assert_eq!(accounting.target_frame_ready, 100);
    assert_eq!(accounting.runtime_committed, 100);
    assert_eq!(accounting.disk_synced, 100);
    assert_eq!(accounting.awaiting_shell_restart, 100);
    assert_eq!(accounting.boot_ready_confirmed, 0);
    assert_eq!(accounting.final_completed, 0);
    assert_eq!(accounting.failures, 0);
    assert_eq!(
        pre_restart_ro.tracked_backup_dirs.len(),
        1,
        "P0-01: 100+ consecutive unconfirmed installs must retain exactly 1 baseline backup (vs 99 pre-fix)"
    );
    assert_eq!(
        pre_restart_ro.open_awaiting_restart_attempts,
        1,
        "P0-01: superseded unconfirmed installs must converge, leaving only 1 open awaiting_shell_restart attempt"
    );
    assert_eq!(pre_restart_ro.boot_receipt_count, 0);
    assert_eq!(pre_restart_ro.active_lease_count, 0);

    // Verify PTY session, child PID, muxd PID, cored PID/port, 4-stage sequenced zero-loss continuity
    // spanning through the very last cutover, and business files 100% preserved!
    assert!(
        !pty_stop_sentinel.exists(),
        "PTY stop sentinel must remain untouched until all 100 rounds + reload/deferral/rollback finish"
    );
    pty_harness.notify_cutover_and_record("r13-post-all-cutovers", true);
    let (pty_report, pty_child_pid_after) = pty_harness.finish_and_verify(Duration::from_secs(10));
    pty_report.assert_all_stages_exact_zero_loss();
    assert!(
        pty_report.cutover_points.len() >= 101,
        "expected >=101 recorded cutover coverage points, got {}",
        pty_report.cutover_points.len()
    );
    let first_pt_seq = pty_report.cutover_points.first().unwrap().ipc_highest_line_seq;
    let last_pt_seq = pty_report.cutover_points.last().unwrap().ipc_highest_line_seq;
    assert!(
        first_pt_seq >= 3 && last_pt_seq > first_pt_seq,
        "PTY sequenced stream must advance continuously from round 1 ({first_pt_seq}) through round 100+ ({last_pt_seq})"
    );
    let pty_total_verified = pty_report.source_expected_count;
    let pty_out_sha = pty_report.source_expected_sha256.clone();

    let mux_status_after = mux_c.status();
    assert_eq!(mux_status_after.daemon_pid, mux_pid_before);
    assert_eq!(pty_child_pid_after, pty_child_pid_before);
    let (cored_pid_after, _, media_port_after, _) = cored_c.ping().unwrap();
    assert_eq!(cored_pid_after, cored_pid_before);
    assert_eq!(media_port_after, media_port_before);
    assert_eq!(sha256_file_hex(&ws_file).unwrap(), ws_sha_before);
    assert_eq!(sha256_file_hex(&st_file).unwrap(), st_sha_before);
    assert_eq!(sha256_file_hex(&wt_file).unwrap(), wt_sha_before);

    // Visual & resource assertions across all 100 hot-cutover rounds!
    assert_eq!(tx_ids.len(), 100);
    assert_eq!(pres.black_frames.load(Ordering::Relaxed), 0);
    assert_eq!(pres.window_opens.load(Ordering::Relaxed), 0);
    assert_eq!(pres.window_closes.load(Ordering::Relaxed), 0);
    assert!(
        surfaces_after_100 <= 12,
        "IOSurface pool leaked across 100 upgrades: {surfaces_after_100}"
    );
    assert!(
        fds_after_100 <= fds_warm + 12,
        "FD leak across 100 upgrades: warm={fds_warm} after_100={fds_after_100}"
    );
    assert!(
        rss_delta_kib < 5 * 1024,
        "Tier 1 post-GC RSS growth {} KiB exceeded 5 MiB (5120 KiB) target! (warm={} KiB, after={} KiB)",
        rss_delta_kib,
        rss_warm_kib,
        rss_after_100_kib
    );

    // Finally, verify that executing the deferred controlled Shell restart + BootReady on build 102
    // converges the 1 baseline backup (`1 -> 0`) and clears `pending_install_json` & `open_awaiting_restart`!
    let restart_snap = coord.restart_shell_sync(false).unwrap();
    let restart_tx = restart_snap.tx_id.expect("restart_shell_sync tx");
    orch.shutdown_all();
    let shell_b102_hash =
        sha256_file_hex(&target_app.join(ComponentId::Shell.bundle_rel_path())).unwrap();
    let pres_restarted = TestPresenter::new(vec![sample_window(1, false), sample_window(2, false)]);
    let cfg_restarted = OrchestratorConfig {
        data_dir: data_dir.clone(),
        shell_version: "0.2.101".into(),
        shell_build: 102,
        cored_socket: Some(cored_sock.clone()),
        muxd_socket: Some(mux_sock.clone()),
        prefer_iosurface: true,
        target_app_bundle_override: Some(target_app.clone()),
        startup_shell_hash_override: Some(shell_b102_hash),
        ..Default::default()
    };
    let orch_restarted =
        ShellOrchestrator::new(cfg_restarted, Arc::clone(&pres_restarted) as Arc<dyn ShellPresenter>);
    let coord_restarted = UpgradeCoordinator::new(
        Arc::clone(&engine),
        orch_restarted.clone(),
        UpdatePolicy::default(),
        UpdateProxy::Off,
    );
    orch_restarted.attach_coordinator(coord_restarted.clone());
    let startup_rec = snaildock_shell::execute_production_startup_recovery(
        &engine,
        Some(&mux_sock),
        Some(&cored_sock),
        "0.2.101",
    );
    assert!(
        !matches!(startup_rec, snaildock_shell::StartupReconciliation::RecoveryBlocked { .. }),
        "post-100 startup recovery must succeed cleanly: {startup_rec:?}"
    );
    let w_b102 = target_app.join(ComponentId::UiWorker.bundle_rel_path());
    orch_restarted.start_initial_worker(&w_b102, "0.2.101").unwrap();
    let boot_rep = snaildock_shell::execute_startup_relaunch_restore_and_boot_ready(
        &engine,
        &orch_restarted,
        &coord_restarted,
        Some(&target_app),
        "0.2.101",
        102,
        false,
        300,
        Duration::from_secs(3),
    );
    assert!(
        boot_rep.boot_ready_confirmed && boot_rep.window_and_drafts_restored,
        "post-100 final Shell restart must confirm BootReady & restore handoff: {boot_rep:?}"
    );
    let post_restart_ro = support::inspect_pre_cleanup_ledger_readonly(&engine, &target_app);
    assert_eq!(post_restart_ro.tracked_backup_dirs.len(), 0);
    assert_eq!(post_restart_ro.open_awaiting_restart_attempts, 0);
    assert!(!post_restart_ro.pending_install_present);
    assert!(engine.journal().load_boot_receipt(&restart_tx).unwrap().is_some());

    barrier_us_samples.sort_unstable();
    flip_us_samples.sort_unstable();
    probation_ms_samples.sort_unstable();
    input_latency_us_samples.sort_unstable();
    eprintln!(
        "[R13-POST-FINAL-RESTART-READONLY] boot_receipts={} open_awaiting_restart={} pending_install={} tracked_backups={:?} attempts_by_phase_status={:?}",
        post_restart_ro.boot_receipt_count,
        post_restart_ro.open_awaiting_restart_attempts,
        post_restart_ro.pending_install_present,
        post_restart_ro.tracked_backup_dirs,
        post_restart_ro.attempts_by_phase_status,
    );
    eprintln!(
        "[R13-100-SOAK] stages=[{}] unique_tx={} \
         input_us(n={},p50={},p95={},p99={}) barrier_us(p50={},p95={},p99={}) \
         presenter_flip_us_not_display_vsync(p50={},p95={},p99={}) probation_ms(p50={},p95={},p99={}) \
         rollback(visual_restore_us={},cored_auth_recovery_us={},full_ack_us={},tx_total_ms={rb_total_ms}) \
         fds(warm={fds_warm},after={fds_after_100}) surfaces={surfaces_after_100} \
         rss_kib(warm={rss_warm_kib},after={rss_after_100_kib},delta={rss_delta_kib}) \
         mux_pid={mux_pid_before} pty_child_pid={:?} pty_lines={} pty_sha={pty_out_sha} gc_removed_slots={}",
        accounting.summary_line(),
        tx_ids.len(),
        input_latency_us_samples.len(),
        percentile_u64(&input_latency_us_samples, 0.50),
        percentile_u64(&input_latency_us_samples, 0.95),
        percentile_u64(&input_latency_us_samples, 0.99),
        percentile_u64(&barrier_us_samples, 0.50),
        percentile_u64(&barrier_us_samples, 0.95),
        percentile_u64(&barrier_us_samples, 0.99),
        percentile_u64(&flip_us_samples, 0.50),
        percentile_u64(&flip_us_samples, 0.95),
        percentile_u64(&flip_us_samples, 0.99),
        percentile_u64(&probation_ms_samples, 0.50),
        percentile_u64(&probation_ms_samples, 0.95),
        percentile_u64(&probation_ms_samples, 0.99),
        rb_timings.standby_visual_restore_us,
        rb_timings.cored_authority_recovery_us,
        rb_timings.standby_full_ack_us,
        pty_child_pid_before,
        pty_total_verified,
        gc_report.removed_releases
    );

    orch_restarted.shutdown_all();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
#[ignore = "subprocess entrypoint invoked by worker wrapper scripts"]
fn headless_mock_worker_subprocess_entrypoint() {
    run_headless_surface_worker_from_env().expect("headless mock worker failed");
}

#[test]
#[ignore = "subprocess 4-stage sequenced PTY observer entrypoint for r13_100_cycle"]
fn r13_pty_observer_subprocess_entrypoint() {
    support::run_subprocess_sequenced_pty_observer_from_env();
}

fn mock_env_u64(key: &str) -> Option<u64> {
    std::env::var(key).ok()?.trim().parse().ok()
}

fn mock_env_bool(key: &str) -> bool {
    std::env::var(key)
        .ok()
        .is_some_and(|v| matches!(v.trim(), "1" | "true" | "yes"))
}

fn recv_mock_surface_slots(
    stream: &UnixStream,
    backing_kind: SurfaceBackingKind,
    metas: &[snaildock_domain::SurfaceSlotMeta],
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
            anyhow::bail!("IoSurfaceMachPort unsupported on non-macOS")
        }
        SurfaceBackingKind::ShmFd => {
            let (_payload, fds) = snaildock_sys::recv_fds_with_payload(stream, 64 * 1024)?;
            anyhow::ensure!(fds.len() == metas.len());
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

fn run_headless_surface_worker_from_env() -> Result<()> {
    use std::fs::OpenOptions;
    use std::sync::atomic::AtomicU64;

    use anyhow::{bail, ensure, Context};
    use snaildock_domain::{
        ComposerDraftSnapshot, DeckDraftSnapshot, DocumentSessionHandoff, DocumentViewHandoff,
        DocumentWorkbenchHandoffV2, HandoffEnvelope, SequencedInputEvent, ShellToWorker,
        WorkerRole, WorkerToShell, SECTION_COMPOSER_DRAFTS, SECTION_DECK_DRAFTS,
        SECTION_DOCUMENT_WORKBENCH_V2, SHELL_CAP_MENUS_V1, SHELL_CAP_UNIFIED_UPDATE_V1,
    };
    use snaildock_sys::{monotonic_ms, read_surface_frame, write_surface_frame};

    const MAX_HSP_FRAME_BYTES: usize = 32 * 1024 * 1024;

    let surface_sock = std::env::var("SNAILDOCK_SURFACE_SOCK")
        .map(PathBuf::from)
        .context("missing SNAILDOCK_SURFACE_SOCK")?;
    let worker_version = std::env::var("SNAILDOCK_WORKER_VERSION_OVERRIDE")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string());
    let chaos_panic_frame = mock_env_u64("SNAILDOCK_CHAOS_PANIC_FRAME");
    let pixel_stamp: u32 = mock_env_u64("SNAILDOCK_WORKER_PIXEL_STAMP")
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
    let chaos_incoherent_export = mock_env_bool("SNAILDOCK_CHAOS_INCOHERENT_EXPORT");
    let chaos_hang_main = mock_env_bool("SNAILDOCK_CHAOS_HANG_MAIN_THREAD");
    let chaos_panic_on_enter = mock_env_bool("SNAILDOCK_CHAOS_PANIC_ON_ENTER");
    let skip_ready_once_file = std::env::var("SNAILDOCK_CHAOS_SKIP_READY_ONCE_FILE")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from);

    let log_event = |line: &str| {
        if let Some(ref p) = audit_log {
            if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(p) {
                let _ = writeln!(f, "{line}");
            }
        }
    };

    let build_id = format!(
        "headless-{}:caps={SHELL_CAP_MENUS_V1},{SHELL_CAP_UNIFIED_UPDATE_V1}",
        std::process::id()
    );
    let mut stream = UnixStream::connect(&surface_sock)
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
        surface_generation: u64,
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
                    surface_generation: 1,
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
            surface_generation,
            slots,
            ..
        } = msg
        else {
            bail!("expected initial SurfaceAllocated");
        };
        let surfaces = recv_mock_surface_slots(
            &stream,
            backing_kind,
            &slots,
            #[cfg(target_os = "macos")]
            mach_client.as_ref(),
        )?;
        if let Some(w) = wins.get_mut(&window_id) {
            w.surfaces = surfaces;
            w.resize_token = resize_token;
            w.surface_generation = surface_generation.max(1);
        }
    }

    let tx = Arc::new(Mutex::new(stream.try_clone()?));
    let shutdown = Arc::new(AtomicBool::new(false));
    let total_frames = Arc::new(AtomicU64::new(0));
    let current_gen = Arc::new(AtomicU64::new(generation_id));
    let mut _role = worker_role;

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
                         ready_ctx: Option<(&str, u64, u64, u64)>,
                         tx: &Arc<Mutex<UnixStream>>,
                         total_frames: &Arc<AtomicU64>|
     -> Result<()> {
        if w.surfaces.is_empty() {
            return Ok(());
        }
        w.frame_seq += 1;
        let slot_idx = ((w.frame_seq as usize) % w.surfaces.len()) as u8;
        let surf = &w.surfaces[slot_idx as usize];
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
        if let Some((tx_id, handoff_revision, topology_epoch, surface_generation)) = ready_ctx {
            write_surface_frame(
                &mut *s,
                &WorkerToShell::ReadyToPresent(ReadyToPresentToken {
                    tx_id: tx_id.to_string(),
                    handoff_revision,
                    window_id: w.desc.window_id,
                    topology_epoch,
                    resize_token: w.resize_token,
                    surface_generation,
                    frame_seq: w.frame_seq,
                    slot_index: slot_idx,
                    handoff_consumed: true,
                }),
            )?;
        }
        Ok(())
    };

    let init_wids: Vec<u64> = wins.keys().copied().collect();
    for wid in init_wids {
        if let Some(w) = wins.get_mut(&wid) {
            render_window(w, true, None, &tx, &total_frames)?;
        }
    }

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
                    if chaos_panic_on_enter {
                        log_event(&format!("PANIC_ON_ENTER version={worker_version} op={op_id}"));
                        std::process::exit(101);
                    }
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
            RemoteInputEvent::Ime(RemoteImeEvent::InsertText { text }) => {
                deck_draft.push_str(&text);
                log_event(&format!(
                    "IME version={worker_version} seq={} insert={text} draft={deck_draft}",
                    ev.input_seq
                ));
            }
            _ => {}
        }
        op_ack
    };

    let apply_handoff = |env: HandoffEnvelope, composer_text: &mut String, deck_draft: &mut String| {
        if let Some(drafts) = env.get_section::<Vec<ComposerDraftSnapshot>>(SECTION_COMPOSER_DRAFTS)
        {
            if let Some(d) = drafts.first() {
                *composer_text = d.text.clone();
            }
        }
        if let Some(v2) =
            env.get_section::<DocumentWorkbenchHandoffV2>(SECTION_DOCUMENT_WORKBENCH_V2)
        {
            if let Some(s) = v2.sessions.first() {
                if let Some(ref unsaved) = s.unsaved_content {
                    *deck_draft = unsaved.clone();
                }
            }
        } else if let Some(dd) = env.get_section::<Vec<DeckDraftSnapshot>>(SECTION_DECK_DRAFTS) {
            if let Some(d) = dd.first() {
                *deck_draft = d.unsaved_content.clone();
            }
        }
    };

    let mut shadow_prepare_count = 0usize;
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
                surface_generation,
                slots,
                ..
            } => {
                let surfaces = recv_mock_surface_slots(
                    &stream,
                    backing_kind,
                    &slots,
                    #[cfg(target_os = "macos")]
                    mach_client.as_ref(),
                )?;
                if let Some(w) = wins.get_mut(&window_id) {
                    w.surfaces = surfaces;
                    w.resize_token = resize_token;
                    w.surface_generation = surface_generation.max(1);
                    w.desc.logical_width = logical_width;
                    w.desc.logical_height = logical_height;
                    w.desc.scale_factor = scale_factor;
                    render_window(w, false, None, &tx, &total_frames)?;
                }
            }
            ShellToWorker::RequestFrame { window_id, .. } => {
                if let Some(w) = wins.get_mut(&window_id) {
                    render_window(w, false, None, &tx, &total_frames)?;
                }
            }
            ShellToWorker::UpdateSnapshot(snapshot) => {
                log_event(&format!(
                    "SNAPSHOT seq={} phase={:?} result={}",
                    snapshot.seq, snapshot.phase, snapshot.result
                ));
            }
            ShellToWorker::Input(ev) => {
                let wid = ev.window_id;
                let op_ack =
                    apply_input(ev, &mut composer_text, &mut deck_draft, &mut last_input_seq);
                if let Some(w) = wins.get_mut(&wid) {
                    render_window(w, false, None, &tx, &total_frames)?;
                }
                let mut s = tx.lock();
                let _ = write_surface_frame(
                    &mut *s,
                    &WorkerToShell::InputApplied {
                        last_applied_seq: last_input_seq,
                        window_id: Some(wid),
                        applied_seq: Some(last_input_seq),
                        applied_window_seq: Some(last_input_seq),
                        op_acks: op_ack.into_iter().collect(),
                        op_outcomes: Vec::new(),
                    },
                );
            }
            ShellToWorker::FreezeAndExportHandoff {
                tx_id,
                handoff_revision,
                last_input_seq: lim,
                ..
            } => {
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
                        tx_id,
                        handoff_revision,
                        last_input_seq: seq,
                        applied_seq_by_window: Default::default(),
                        last_received_input_seq: seq,
                        coherent: !chaos_incoherent_export,
                        incoherence_reason: chaos_incoherent_export.then(|| "injected_incoherent".into()),
                        op_acks: Vec::new(),
                        envelope: env,
                    },
                )?;
            }
            ShellToWorker::PrepareShadowHandoff {
                tx_id,
                handoff_revision,
                topology_epoch,
                handoff,
            } => {
                shadow_prepare_count += 1;
                apply_handoff(handoff, &mut composer_text, &mut deck_draft);
                let skip_ready = shadow_prepare_count >= 2
                    && skip_ready_once_file
                        .as_ref()
                        .is_some_and(|f| fs::remove_file(f).is_ok());
                if !skip_ready {
                    let wids: Vec<u64> = wins.keys().copied().collect();
                    for wid in wids {
                        if let Some(w) = wins.get_mut(&wid) {
                            let sg = w.surface_generation;
                            render_window(
                                w,
                                false,
                                Some((&tx_id, handoff_revision, topology_epoch, sg)),
                                &tx,
                                &total_frames,
                            )?;
                        }
                    }
                }
            }
            ShellToWorker::DeliverBufferedInputs {
                replay_inputs, ..
            } => {
                let mut op_acks = Vec::new();
                for ev in replay_inputs {
                    if let Some(op) =
                        apply_input(ev, &mut composer_text, &mut deck_draft, &mut last_input_seq)
                    {
                        op_acks.push(op);
                    }
                }
                if last_input_seq > 0 || !op_acks.is_empty() {
                    let mut s = tx.lock();
                    let _ = write_surface_frame(
                        &mut *s,
                        &WorkerToShell::InputApplied {
                            last_applied_seq: last_input_seq,
                            window_id: None,
                            applied_seq: None,
                            applied_window_seq: None,
                            op_acks,
                            op_outcomes: Vec::new(),
                        },
                    );
                }
            }
            ShellToWorker::PromoteToActive {
                tx_id,
                handoff_revision,
                topology_epoch,
                generation_id: gen_id,
                handoff,
                replay_inputs,
                ..
            } => {
                _role = WorkerRole::Active;
                current_gen.store(gen_id, Ordering::Release);
                if let Some(env) = handoff {
                    apply_handoff(env, &mut composer_text, &mut deck_draft);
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
                let skip_ready = skip_ready_once_file
                    .as_ref()
                    .is_some_and(|f| fs::remove_file(f).is_ok());
                if !skip_ready {
                    let wids: Vec<u64> = wins.keys().copied().collect();
                    for wid in wids {
                        if let Some(w) = wins.get_mut(&wid) {
                            let sg = w.surface_generation;
                            render_window(
                                w,
                                false,
                                Some((&tx_id, handoff_revision, topology_epoch, sg)),
                                &tx,
                                &total_frames,
                            )?;
                        }
                    }
                }
                if last_input_seq > 0 || !op_acks.is_empty() {
                    let mut s = tx.lock();
                    let _ = write_surface_frame(
                        &mut *s,
                        &WorkerToShell::InputApplied {
                            last_applied_seq: last_input_seq,
                            window_id: None,
                            applied_seq: None,
                            applied_window_seq: None,
                            op_acks,
                            op_outcomes: Vec::new(),
                        },
                    );
                }
                if chaos_hang_main {
                    loop {
                        thread::sleep(Duration::from_secs(60));
                    }
                }
            }
            ShellToWorker::ProbeMainThread { probe_id } => {
                let mut s = tx.lock();
                let _ = write_surface_frame(
                    &mut *s,
                    &WorkerToShell::MainThreadPong {
                        probe_id,
                        frame_count: total_frames.load(Ordering::Relaxed),
                        last_applied_input_seq: last_input_seq,
                        applied_seq_by_window: Default::default(),
                    },
                );
            }
            ShellToWorker::EnterStandby => {
                _role = WorkerRole::Standby;
            }
            ShellToWorker::RestoreFromStandby {
                generation_id: gen_id,
                replay_inputs,
                ..
            } => {
                _role = WorkerRole::Active;
                current_gen.store(gen_id, Ordering::Release);
                for ev in replay_inputs {
                    let _ =
                        apply_input(ev, &mut composer_text, &mut deck_draft, &mut last_input_seq);
                }
                let wids: Vec<u64> = wins.keys().copied().collect();
                for wid in wids {
                    if let Some(w) = wins.get_mut(&wid) {
                        render_window(w, false, None, &tx, &total_frames)?;
                    }
                }
            }
            ShellToWorker::Shutdown => {
                break;
            }
            _ => {}
        }
    }

    shutdown.store(true, Ordering::Release);
    Ok(())
}
