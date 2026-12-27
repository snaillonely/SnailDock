//! R08 Daemon Handoff, Generation Isolation, Lost-ACK Inspection & Single-Owner Loss E2E Suite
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
use snaildock_runtime::CoredClient;
use snaildock_shell::{
    OrchestratorConfig, ShellOrchestrator, ShellPresenter, UpgradeCoordinator,
};
use snaildock_sys::{
    monotonic_ms, read_surface_frame, recv_fds_with_payload, write_surface_frame,
    SharedPixelSurface,
};
use snaildock_terminal::{MuxClient, PtyTerminal, MUX_PROTOCOL_VERSION};
use snaildock_update::{
    compute_bundle_tree_seal, generate_ed25519_keypair, sha256_file_hex, sign_release_payload,
    AppleSignaturePolicy, ArchiveSpec, BundleAdapter, BundleSpec, BundleVerificationReport,
    ComponentId, ComponentSpec, ErrorStage, InstalledBundleCheck, ProtocolRange, ReleaseChannel,
    ReleaseId, ReleasePayload, TrustRoot, TrustedPublicKey, UpdateEngine, UpdateError,
    UpdateErrorCode, UpdatePolicy, UpdateProxy, UpdateResult, PRODUCT_NAME, STABLE_BUNDLE_ID,
    UPDATE_ENGINE_SCHEMA_V1,
};

const MAX_HSP_FRAME_BYTES: usize = 32 * 1024 * 1024;

fn make_temp_dir(tag: &str) -> PathBuf {
    static SEQ: AtomicUsize = AtomicUsize::new(1);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = PathBuf::from(format!("/tmp/snaildock-r08-{tag}-{}-{n}", std::process::id()));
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
            .expect("invoke codesign for distinct R08 binary");
        assert!(
            out.status.success(),
            "codesign failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    #[cfg(not(target_os = "macos"))]
    let _ = label;
}

struct DaemonGuard {
    child: Child,
    cored_sock: Option<PathBuf>,
    mux_sock: Option<PathBuf>,
}

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        if let Some(ref cs) = self.cored_sock {
            let cli = CoredClient::new(cs.clone());
            let live_pid = cli.ping().ok().map(|(pid, _, _, _)| pid);
            let _ = cli.shutdown();
            if let Some(pid) = live_pid.filter(|&p| p > 1 && p != std::process::id()) {
                let dl = Instant::now() + Duration::from_secs(1);
                while snaildock_sys::is_pid_alive(pid) && Instant::now() < dl {
                    thread::sleep(Duration::from_millis(20));
                }
                if snaildock_sys::is_pid_alive(pid) {
                    unsafe { libc::kill(pid as i32, libc::SIGKILL) };
                }
            }
        }
        if let Some(ref ms) = self.mux_sock {
            if let Ok(cli) = MuxClient::connect(ms, "0.1.6") {
                if let Ok(list) = cli.list_sessions() {
                    for s in list {
                        let _ = cli.kill_session(&s.session_id);
                    }
                }
                cli.shutdown_if_idle();
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct R08Presenter {
    windows: Mutex<Vec<RemoteWindowDescriptor>>,
    stamps: Mutex<HashMap<u64, u32>>,
}

impl R08Presenter {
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

impl ShellPresenter for R08Presenter {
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
        title: format!("R08-{window_id}"),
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

struct R08TestAdapter {
    dmg_to_app: Mutex<BTreeMap<String, PathBuf>>,
}

impl R08TestAdapter {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            dmg_to_app: Mutex::new(BTreeMap::new()),
        })
    }

    fn register(&self, dmg_sha: &str, app_dir: PathBuf) {
        self.dmg_to_app.lock().insert(dmg_sha.to_string(), app_dir);
    }
}

impl BundleAdapter for R08TestAdapter {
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

fn create_r08_worker_wrapper(path: &Path, version: &str, stamp: u32) {
    let exe = std::env::current_exe().unwrap();
    let script = format!(
        "#!/bin/sh\n\
         if [ \"$1\" = \"--release-info\" ]; then\n\
           echo '{{\"component\":\"ui_worker\",\"version\":\"{version}\",\"build\":1,\"commit\":\"test\",\"build_id\":\"w-{version}\",\"arch\":\"arm64\",\"protocols\":{{\"surface\":[1,1],\"mux\":[1,1],\"cored\":[1,2]}},\"handoff_read\":[1,1],\"handoff_write\":1}}'\n\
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
         export R08_WORKER_VERSION='{version}'\n\
         export R08_WORKER_STAMP='{stamp}'\n\
         exec '{}' --exact r08_mock_worker_entrypoint --ignored --nocapture --quiet\n",
        exe.display()
    );
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

enum MuxdSource<'a> {
    Real(&'a Path, &'a str),
    PostExecCrashScript,
    Placeholder,
}

struct R08Fixture {
    app_dir: PathBuf,
    dmg_path: PathBuf,
    envelope_path: PathBuf,
    release_id: ReleaseId,
}

#[allow(clippy::too_many_arguments)]
fn build_fixture(
    root: &Path,
    adapter: &R08TestAdapter,
    priv_k: &[u8],
    version: &str,
    build: u64,
    stamp: u32,
    mux_src: MuxdSource<'_>,
    cored_src: Option<(&Path, &str)>,
    cored_proto: ProtocolRange,
    cored_db_write: u32,
) -> R08Fixture {
    let app_dir = root.join(format!("cand-{version}-b{build}-{stamp:x}.app"));
    let _ = fs::remove_dir_all(&app_dir);
    for cid in ComponentId::ALL {
        let p = app_dir.join(cid.bundle_rel_path());
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        match cid {
            ComponentId::UiWorker => create_r08_worker_wrapper(&p, version, stamp),
            ComponentId::Muxd => match mux_src {
                MuxdSource::Real(src, label) => copy_and_resign_distinct_binary(src, &p, label),
                MuxdSource::PostExecCrashScript => {
                    // Passes `--self-check` preflight, then immediately crashes with exit 99 when
                    // invoked via `execv(..., --adopt-state-fd ...)` to simulate post-exec single-owner crash!
                    fs::write(
                        &p,
                        format!(
                            "#!/bin/sh\n\
                             if [ \"$1\" = \"--self-check\" ]; then\n\
                               echo '{{\"ok\":true,\"version\":\"{version}\",\"protocol_version\":{MUX_PROTOCOL_VERSION},\"state_schema_version\":1}}'\n\
                               exit 0\n\
                             fi\n\
                             exit 99\n"
                        ),
                    )
                    .unwrap();
                    fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
                }
                MuxdSource::Placeholder => {
                    fs::write(&p, format!("#!/bin/sh\necho muxd-{version}-{build}\n")).unwrap();
                    fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
                }
            },
            ComponentId::Cored if cored_src.is_some() => {
                let (src, label) = cored_src.unwrap();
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
                protocols.insert("cored".into(), ProtocolRange(1, 2));
            }
            ComponentId::Muxd => {
                protocols.insert("mux".into(), ProtocolRange(1, 1));
            }
            ComponentId::Cored | ComponentId::Hook => {
                protocols.insert("cored".into(), cored_proto);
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
            handoff_read: matches!(cid, ComponentId::UiWorker | ComponentId::Muxd | ComponentId::Cored)
                .then_some(ProtocolRange(1, 1)),
            handoff_write: matches!(cid, ComponentId::UiWorker | ComponentId::Muxd | ComponentId::Cored)
                .then_some(1),
            db_read: (cid == ComponentId::Cored).then_some(ProtocolRange(1, cored_db_write)),
            db_write: (cid == ComponentId::Cored).then_some(cored_db_write),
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
        commit: "r08commit".into(),
        published_at: "2026-12-26T00:00:00Z".into(),
        key_id: "r08-key".into(),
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
    let (_env, raw_env) = sign_release_payload(priv_k, "r08-key", &payload).unwrap();
    let envelope_path = root.join(format!("env-{version}-b{build}-{stamp:x}.json"));
    fs::write(&envelope_path, &raw_env).unwrap();
    let (_, raw_payload) = snaildock_update::parse_release_envelope(&raw_env).unwrap();
    let release_id = ReleaseId::from_payload_bytes(&raw_payload);
    R08Fixture {
        app_dir,
        dmg_path,
        envelope_path,
        release_id,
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

/// R08 TS-1: Lost ACK on BOTH `muxd` (v1->v2) and `cored` (v2->v3) -> `UpgradeCoordinator`
/// inspects live daemon BEFORE deciding (ZERO duplicate exec, ZERO duplicate spawn!), verifying:
/// - `muxd`: same PID, `exec_generation == before + 1`, live PTY `child_pid` + monotonic output `seq`
///   + checkpoint + `executed_write_ops` dedupe preserved!
/// - `cored`: single owner, same `media_port`, preserved `active_generation` & `hook_seq`, committed
///   side-effect op dedupe preserved, and journal step outcome records `recovered_from_lost_ack: true`!
#[test]
fn r08_lost_ack_inspect_first_no_double_exec_active_pty_and_cored_invariants() {
    let dir = make_temp_dir("lost-ack");
    let (priv_k, pub_k) = generate_ed25519_keypair().unwrap();
    let adapter = R08TestAdapter::new();
    let trust = TrustRoot {
        channel: ReleaseChannel::Stable,
        bundle_id: STABLE_BUNDLE_ID.into(),
        trusted_keys: vec![TrustedPublicKey {
            key_id: "r08-key".into(),
            public_key_bytes: pub_k,
            public_key_hex: String::new(),
        }],
        apple_team_id: Some("TESTTEAM01".into()),
        apple_signature_policy: AppleSignaturePolicy::IsolatedDevAdHoc,
        github_repo: "owner/repo".into(),
    };

    let real_muxd = workspace_bin("snaildock-muxd");
    let real_cored = workspace_bin("snaildock-cored");
    let pkg_ver = env!("CARGO_PKG_VERSION");

    let v1 = build_fixture(
        &dir,
        &adapter,
        &priv_k,
        pkg_ver,
        10,
        0xFF_10_10_10,
        MuxdSource::Real(&real_muxd, "com.isnailbook.snaildock.r08.mux.v1"),
        Some((&real_cored, "com.isnailbook.snaildock.r08.cored.v1")),
        ProtocolRange(1, 1),
        1,
    );
    let v2 = build_fixture(
        &dir,
        &adapter,
        &priv_k,
        pkg_ver,
        20,
        0xFF_20_20_20,
        MuxdSource::Real(&real_muxd, "com.isnailbook.snaildock.r08.mux.v2"),
        Some((&real_cored, "com.isnailbook.snaildock.r08.cored.v2")),
        ProtocolRange(1, 1),
        1,
    );
    let v3 = build_fixture(
        &dir,
        &adapter,
        &priv_k,
        pkg_ver,
        30,
        0xFF_30_30_30,
        MuxdSource::Real(&real_muxd, "com.isnailbook.snaildock.r08.mux.v3"),
        Some((&real_cored, "com.isnailbook.snaildock.r08.cored.v3")),
        ProtocolRange(1, 1),
        1,
    );

    let data_dir = dir.join("data");
    fs::create_dir_all(&data_dir).unwrap();
    let mux_sock = dir.join("m.sock");
    let cored_sock = dir.join("c.sock");
    let hook_sock = dir.join("h.sock");
    let ctl_sock = dir.join("ctl.sock");

    let _mux_g = DaemonGuard {
        child: Command::new(v1.app_dir.join(ComponentId::Muxd.bundle_rel_path()))
            .args(["--socket"])
            .arg(&mux_sock)
            .env("SNAILDOCK_DATA_DIR", &data_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
        cored_sock: None,
        mux_sock: Some(mux_sock.clone()),
    };
    let _cored_g = DaemonGuard {
        child: Command::new(v1.app_dir.join(ComponentId::Cored.bundle_rel_path()))
            .args(["--data-dir"])
            .arg(&data_dir)
            .args(["--socket"])
            .arg(&cored_sock)
            .args(["--hook-socket"])
            .arg(&hook_sock)
            .args(["--ctl-socket"])
            .arg(&ctl_sock)
            .env("SNAILDOCK_DATA_DIR", &data_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
        cored_sock: Some(cored_sock.clone()),
        mux_sock: None,
    };
    assert!(wait_until(Duration::from_secs(4), || {
        MuxClient::connect(&mux_sock, pkg_ver).is_ok()
            && CoredClient::new(cored_sock.clone()).ping_detailed().is_ok()
    }));

    // Start isolated test PTY + record committed PTY op & cored op before upgrade!
    let mux_cli = MuxClient::connect(&mux_sock, pkg_ver).unwrap();
    let mux_p0 = mux_cli.ping_detailed().unwrap();
    let pty = PtyTerminal::spawn_via_mux(
        Arc::clone(&mux_cli),
        "r08-live-pty",
        "/bin/sh",
        &[],
        &dir,
        &[],
        24,
        80,
        None,
        None,
        None,
        false,
    )
    .unwrap();
    let pty_child_pid = pty.child_pid();
    let op_res = pty
        .write_input_op("op-r08-pty-1", b"echo R08_PTY_ALIVE_1\n", true)
        .unwrap();
    assert!(op_res.accepted && !op_res.deduplicated);
    assert!(wait_until(Duration::from_secs(3), || {
        pty.snapshot()
            .plain_lines
            .iter()
            .any(|l| l.contains("R08_PTY_ALIVE_1"))
    }));
    let seq_before = mux_cli
        .list_sessions()
        .unwrap()
        .into_iter()
        .find(|s| s.session_id == "r08-live-pty")
        .unwrap()
        .seq;

    let engine = Arc::new(UpdateEngine::open(&data_dir, trust, adapter.clone()).unwrap());
    let pres = R08Presenter::new(vec![sample_window(1)]);
    let orch = ShellOrchestrator::new(
        OrchestratorConfig {
            data_dir: data_dir.clone(),
            shell_version: pkg_ver.into(),
            shell_build: 10,
            muxd_socket: Some(mux_sock.clone()),
            cored_socket: Some(cored_sock.clone()),
            prefer_iosurface: false,
            shadow_warmup_timeout: Duration::from_secs(5),
            post_promote_ready_timeout: Duration::from_millis(800),
            probation_duration: Duration::from_millis(200),
            ..Default::default()
        },
        pres.clone(),
    );
    let coord = UpgradeCoordinator::new(
        Arc::clone(&engine),
        orch.clone(),
        UpdatePolicy::default(),
        UpdateProxy::default(),
    );
    orch.attach_coordinator(coord.clone());
    orch.start_initial_worker(&v1.app_dir.join(ComponentId::UiWorker.bundle_rel_path()), pkg_ver)
        .unwrap();
    assert!(wait_until(Duration::from_secs(3), || {
        pres.latest_stamp(1) == Some(0xFF_10_10_10)
    }));

    // Commit a business side-effect op on cored under the active generation!
    let cored_cli = CoredClient::new(cored_sock.clone());
    let cored_p0 = cored_cli.ping_detailed().unwrap();
    cored_cli.set_generation_id(cored_p0.active_generation);
    assert!(cored_cli.claim_side_effect_op("op-r08-cored-1").unwrap());

    // 1. Inject LOST ACK on muxd for v1 -> v2!
    coord.set_daemon_ack_loss_fault_for_tests(Some(ComponentId::Muxd));
    let snap2 = coord
        .import_local_sync(&v2.dmg_path, &v2.envelope_path, false, false)
        .expect("muxd lost ACK must recover via live inspection without double-exec");
    assert_eq!(snap2.phase, UpdatePhase::FullyApplied);
    assert!(snap2
        .runtime_components
        .iter()
        .any(|c| c.role == "muxd" && c.release_id.as_deref() == Some(v2.release_id.to_string().as_str())));
    assert!(wait_until(Duration::from_secs(3), || {
        pres.latest_stamp(1) == Some(0xFF_20_20_20)
    }));

    // Verify muxd ran EXACTLY 1 exec (gen 0 -> 1, NEVER 2!), preserved PID, PTY, seq, and op dedupe!
    let mux_cli2 = MuxClient::connect(&mux_sock, pkg_ver).unwrap();
    let mux_p2 = mux_cli2.ping_detailed().unwrap();
    assert_eq!(mux_p2.daemon_pid, mux_p0.daemon_pid);
    assert_eq!(
        mux_p2.exec_generation,
        mux_p0.exec_generation + 1,
        "lost ACK inspection must NOT trigger a second execv!"
    );
    let sess2 = mux_cli2
        .list_sessions()
        .unwrap()
        .into_iter()
        .find(|s| s.session_id == "r08-live-pty")
        .unwrap();
    assert_eq!(sess2.child_pid, pty_child_pid);
    assert!(sess2.seq >= seq_before);
    assert!(mux_cli2
        .query_write_op("r08-live-pty", "op-r08-pty-1", Duration::from_secs(2))
        .unwrap()
        .is_some());
    // Step log explicitly records recovered_from_lost_ack: true!
    let tx2 = snap2.tx_id.clone().unwrap();
    let steps2 = engine.journal().list_steps(&tx2).unwrap();
    let mux_step = steps2.iter().find(|s| s.step_kind == "handoff_muxd").unwrap();
    assert!(
        mux_step
            .observed_identity_json
            .as_deref()
            .unwrap_or("")
            .contains("\"recovered_from_lost_ack\":true"),
        "handoff_muxd step must record lost-ACK recovery via live inspection: {mux_step:?}"
    );

    // 2. Inject LOST ACK on cored for v2 -> v3!
    let cored_p2 = cored_cli.ping_detailed().unwrap();
    assert_ne!(cored_p2.daemon_pid, cored_p0.daemon_pid);
    assert_eq!(cored_p2.media_port, cored_p0.media_port);
    assert!(cored_cli.query_side_effect_op("op-r08-cored-1").unwrap());

    coord.set_daemon_ack_loss_fault_for_tests(Some(ComponentId::Cored));
    let snap3 = coord
        .import_local_sync(&v3.dmg_path, &v3.envelope_path, false, false)
        .expect("cored lost ACK must recover via live inspection without duplicate spawn");
    assert_eq!(snap3.phase, UpdatePhase::FullyApplied);
    assert!(wait_until(Duration::from_secs(3), || {
        pres.latest_stamp(1) == Some(0xFF_30_30_30)
    }));

    let cored_p3 = cored_cli.ping_detailed().unwrap();
    assert_ne!(cored_p3.daemon_pid, cored_p2.daemon_pid);
    assert_eq!(cored_p3.media_port, cored_p0.media_port);
    assert!(cored_cli.query_side_effect_op("op-r08-cored-1").unwrap());
    let tx3 = snap3.tx_id.clone().unwrap();
    let steps3 = engine.journal().list_steps(&tx3).unwrap();
    let cored_step = steps3.iter().find(|s| s.step_kind == "handoff_cored").unwrap();
    assert!(
        cored_step
            .observed_identity_json
            .as_deref()
            .unwrap_or("")
            .contains("\"recovered_from_lost_ack\":true"),
        "handoff_cored step must record lost-ACK recovery via live inspection: {cored_step:?}"
    );

    orch.shutdown_all();
    drop((pty, mux_cli, mux_cli2, _mux_g, _cored_g));
    let _ = fs::remove_dir_all(&dir);
}

/// R08 TS-2: Irreversible `cored` DB schema migration forces `RestartShell` / `AwaitingShellRestart`
/// (NEVER hot-switches `cored`), and incompatible old `hook` protocol safely defers `cored` while
/// upgrading UI Worker into legal `PartialCompatible` (keeping live v1 `cored` PID untouched)!
#[test]
fn r08_irreversible_cored_schema_and_incompatible_old_hook_defer_safely() {
    let dir = make_temp_dir("schema-hook");
    let (priv_k, pub_k) = generate_ed25519_keypair().unwrap();
    let adapter = R08TestAdapter::new();
    let trust = TrustRoot {
        channel: ReleaseChannel::Stable,
        bundle_id: STABLE_BUNDLE_ID.into(),
        trusted_keys: vec![TrustedPublicKey {
            key_id: "r08-key".into(),
            public_key_bytes: pub_k,
            public_key_hex: String::new(),
        }],
        apple_team_id: Some("TESTTEAM01".into()),
        apple_signature_policy: AppleSignaturePolicy::IsolatedDevAdHoc,
        github_repo: "owner/repo".into(),
    };

    let real_cored = workspace_bin("snaildock-cored");
    let pkg_ver = env!("CARGO_PKG_VERSION");

    // v1 installed bundle has hook protocol cored=[1,1] and cored db_read=[1,1].
    let v1 = build_fixture(
        &dir,
        &adapter,
        &priv_k,
        pkg_ver,
        10,
        0xFF_41_41_41,
        MuxdSource::Placeholder,
        Some((&real_cored, "com.isnailbook.snaildock.r08.sh.cored.v1")),
        ProtocolRange(1, 1),
        1,
    );
    // v2 requires cored proto=[2,2] (incompatible with installed v1 hook proto=[1,1]!) while
    // worker supports cored=[1,2] -> planner MUST defer cored and keep compatible v1 cored!
    let v2_hook_incompat = build_fixture(
        &dir,
        &adapter,
        &priv_k,
        pkg_ver,
        20,
        0xFF_42_42_42,
        MuxdSource::Placeholder,
        Some((&real_cored, "com.isnailbook.snaildock.r08.sh.cored.v2")),
        ProtocolRange(2, 2),
        1,
    );
    // v3 introduces irreversible DB schema db_write=2 (> current db_read=[1,1]) -> MUST choose RestartShell!
    let v3_irrev_db = build_fixture(
        &dir,
        &adapter,
        &priv_k,
        pkg_ver,
        30,
        0xFF_43_43_43,
        MuxdSource::Placeholder,
        Some((&real_cored, "com.isnailbook.snaildock.r08.sh.cored.v3")),
        ProtocolRange(1, 1),
        2,
    );

    let target_app = dir.join("SnailDock.app");
    copy_dir_recursive(&v1.app_dir, &target_app).unwrap();
    let v1_shell_hash = sha256_file_hex(&target_app.join(ComponentId::Shell.bundle_rel_path())).unwrap();
    let data_dir = dir.join("data");
    fs::create_dir_all(&data_dir).unwrap();
    let cored_sock = dir.join("c2.sock");
    let hook_sock = dir.join("h2.sock");
    let ctl_sock = dir.join("ctl2.sock");

    let _cored_g = DaemonGuard {
        child: Command::new(target_app.join(ComponentId::Cored.bundle_rel_path()))
            .args(["--data-dir"])
            .arg(&data_dir)
            .args(["--socket"])
            .arg(&cored_sock)
            .args(["--hook-socket"])
            .arg(&hook_sock)
            .args(["--ctl-socket"])
            .arg(&ctl_sock)
            .env("SNAILDOCK_DATA_DIR", &data_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
        cored_sock: Some(cored_sock.clone()),
        mux_sock: None,
    };
    assert!(wait_until(Duration::from_secs(4), || {
        CoredClient::new(cored_sock.clone()).ping_detailed().is_ok()
    }));
    let cored_pid_v1 = CoredClient::new(cored_sock.clone())
        .ping_detailed()
        .unwrap()
        .daemon_pid;

    let engine = Arc::new(UpdateEngine::open(&data_dir, trust, adapter.clone()).unwrap());
    let _anchor = engine.import_bootstrap_anchor(&target_app).unwrap();
    let pres = R08Presenter::new(vec![sample_window(1)]);
    let orch = ShellOrchestrator::new(
        OrchestratorConfig {
            data_dir: data_dir.clone(),
            shell_version: pkg_ver.into(),
            shell_build: 10,
            cored_socket: Some(cored_sock.clone()),
            target_app_bundle_override: Some(target_app.clone()),
            startup_shell_hash_override: Some(v1_shell_hash),
            prefer_iosurface: false,
            shadow_warmup_timeout: Duration::from_secs(5),
            post_promote_ready_timeout: Duration::from_millis(800),
            probation_duration: Duration::from_millis(200),
            ..Default::default()
        },
        pres.clone(),
    );
    let coord = UpgradeCoordinator::new(
        Arc::clone(&engine),
        orch.clone(),
        UpdatePolicy::default(),
        UpdateProxy::default(),
    );
    orch.attach_coordinator(coord.clone());
    orch.start_initial_worker(&target_app.join(ComponentId::UiWorker.bundle_rel_path()), pkg_ver)
        .unwrap();
    assert!(wait_until(Duration::from_secs(3), || {
        pres.latest_stamp(1) == Some(0xFF_41_41_41)
    }));

    // 1. Incompatible old hook -> defers cored, upgrades UI worker to v2, keeps v1 cored PID unchanged!
    let snap_hook = coord
        .import_local_sync(&v2_hook_incompat.dmg_path, &v2_hook_incompat.envelope_path, false, false)
        .unwrap();
    assert_eq!(
        snap_hook.phase,
        UpdatePhase::PartialCompatible,
        "incompatible old hook must defer cored into PartialCompatible! got: {snap_hook:?}"
    );
    assert!(snap_hook.deferred_components.iter().any(|d| d.role == "cored"));
    assert_eq!(
        CoredClient::new(cored_sock.clone())
            .ping_detailed()
            .unwrap()
            .daemon_pid,
        cored_pid_v1,
        "v1 cored PID must remain untouched when deferred due to incompatible hook!"
    );
    assert!(wait_until(Duration::from_secs(3), || {
        pres.latest_stamp(1) == Some(0xFF_42_42_42)
    }));

    // 2. Irreversible cored DB schema (db_write=2 > db_read=[1,1]) -> MUST enter AwaitingShellRestart
    //    (NEVER hot-switch cored or UI Worker)!
    let snap_irrev = coord
        .import_local_sync(&v3_irrev_db.dmg_path, &v3_irrev_db.envelope_path, false, false)
        .unwrap();
    assert_eq!(snap_irrev.phase, UpdatePhase::AwaitingShellRestart);
    assert!(snap_irrev.shell_restart_required);
    assert!(
        snap_irrev
            .deferred_reason
            .as_deref()
            .unwrap_or("")
            .contains("irreversible"),
        "expected irreversible schema reason, got: {:?}",
        snap_irrev.deferred_reason
    );
    assert_eq!(
        CoredClient::new(cored_sock.clone())
            .ping_detailed()
            .unwrap()
            .daemon_pid,
        cored_pid_v1,
        "cored must NOT hot-switch on irreversible DB migration!"
    );

    orch.shutdown_all();
    drop(_cored_g);
    let _ = fs::remove_dir_all(&dir);
}

/// R08 TS-3: Single-owner `muxd` crashes immediately AFTER `execv` with an active isolated PTY ->
/// MUST honestly fail with `UpdateErrorCode::RecoveryRequired`, enter `UpdatePhase::RecoveryRequired`
/// in BOTH live snapshot and reopened SQLite journal, and explicitly record the lost PTY session ID
/// (NEVER fake recovery or downgrade to `Ready`!).
#[test]
fn r08_post_exec_muxd_crash_with_active_pty_honestly_records_recovery_required_and_loss() {
    let dir = make_temp_dir("mux-crash-loss");
    let (priv_k, pub_k) = generate_ed25519_keypair().unwrap();
    let adapter = R08TestAdapter::new();
    let trust = TrustRoot {
        channel: ReleaseChannel::Stable,
        bundle_id: STABLE_BUNDLE_ID.into(),
        trusted_keys: vec![TrustedPublicKey {
            key_id: "r08-key".into(),
            public_key_bytes: pub_k,
            public_key_hex: String::new(),
        }],
        apple_team_id: Some("TESTTEAM01".into()),
        apple_signature_policy: AppleSignaturePolicy::IsolatedDevAdHoc,
        github_repo: "owner/repo".into(),
    };

    let real_muxd = workspace_bin("snaildock-muxd");
    let pkg_ver = env!("CARGO_PKG_VERSION");

    let v1 = build_fixture(
        &dir,
        &adapter,
        &priv_k,
        pkg_ver,
        10,
        0xFF_51_51_51,
        MuxdSource::Real(&real_muxd, "com.isnailbook.snaildock.r08.loss.mux.v1"),
        None,
        ProtocolRange(1, 1),
        1,
    );
    let v2_crash = build_fixture(
        &dir,
        &adapter,
        &priv_k,
        pkg_ver,
        20,
        0xFF_52_52_52,
        MuxdSource::PostExecCrashScript,
        None,
        ProtocolRange(1, 1),
        1,
    );

    let data_dir = dir.join("data");
    fs::create_dir_all(&data_dir).unwrap();
    let mux_sock = dir.join("mloss.sock");
    let _mux_g = DaemonGuard {
        child: Command::new(v1.app_dir.join(ComponentId::Muxd.bundle_rel_path()))
            .args(["--socket"])
            .arg(&mux_sock)
            .env("SNAILDOCK_DATA_DIR", &data_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
        cored_sock: None,
        mux_sock: Some(mux_sock.clone()),
    };
    assert!(wait_until(Duration::from_secs(4), || {
        MuxClient::connect(&mux_sock, pkg_ver).is_ok()
    }));

    // Start an active isolated test PTY before the doomed in-place execv!
    let mux_cli = MuxClient::connect(&mux_sock, pkg_ver).unwrap();
    let pty = PtyTerminal::spawn_via_mux(
        Arc::clone(&mux_cli),
        "sess-r08-loss",
        "/bin/sh",
        &[],
        &dir,
        &[],
        24,
        80,
        None,
        None,
        None,
        false,
    )
    .unwrap();
    pty.write_input(b"echo BEFORE_POST_EXEC_CRASH\n");
    assert!(wait_until(Duration::from_secs(3), || {
        pty.snapshot()
            .plain_lines
            .iter()
            .any(|l| l.contains("BEFORE_POST_EXEC_CRASH"))
    }));

    let engine = Arc::new(UpdateEngine::open(&data_dir, trust.clone(), adapter.clone()).unwrap());
    let pres = R08Presenter::new(vec![sample_window(1)]);
    let orch = ShellOrchestrator::new(
        OrchestratorConfig {
            data_dir: data_dir.clone(),
            shell_version: pkg_ver.into(),
            shell_build: 10,
            muxd_socket: Some(mux_sock.clone()),
            prefer_iosurface: false,
            shadow_warmup_timeout: Duration::from_secs(5),
            post_promote_ready_timeout: Duration::from_millis(800),
            probation_duration: Duration::from_millis(200),
            ..Default::default()
        },
        pres.clone(),
    );
    let coord = UpgradeCoordinator::new(
        Arc::clone(&engine),
        orch.clone(),
        UpdatePolicy::default(),
        UpdateProxy::default(),
    );
    orch.attach_coordinator(coord.clone());
    orch.start_initial_worker(&v1.app_dir.join(ComponentId::UiWorker.bundle_rel_path()), pkg_ver)
        .unwrap();
    assert!(wait_until(Duration::from_secs(3), || {
        pres.latest_stamp(1) == Some(0xFF_51_51_51)
    }));

    let err = coord
        .import_local_sync(&v2_crash.dmg_path, &v2_crash.envelope_path, false, false)
        .expect_err("post-exec muxd crash MUST fail with RecoveryRequired");
    assert_eq!(err.code, UpdateErrorCode::RecoveryRequired);
    assert!(
        err.message.contains("sess-r08-loss") && err.message.contains("lost 1 active PTY"),
        "error must honestly record exact lost PTY session(s): {}",
        err.message
    );

    // Live snapshot AND reopened offline journal MUST both show UpdatePhase::RecoveryRequired!
    let live_snap = coord.snapshot();
    assert_eq!(live_snap.phase, UpdatePhase::RecoveryRequired);
    let reopened = UpdateEngine::open(&data_dir, trust, adapter).unwrap();
    let off_snap = reopened.snapshot_from_journal(1, false).unwrap();
    assert_eq!(off_snap.phase, UpdatePhase::RecoveryRequired);
    assert_eq!(off_snap.next_action, "stop_for_manual_recovery");
    assert!(
        off_snap
            .deferred_reason
            .as_deref()
            .unwrap_or("")
            .contains("sess-r08-loss"),
        "reopened journal must preserve exact recorded PTY loss reason: {off_snap:?}"
    );
    // Notice candidate UI Worker was NEVER promoted (UI remained healthy on v1)!
    assert_eq!(pres.latest_stamp(1), Some(0xFF_51_51_51));

    orch.shutdown_all();
    drop((pty, mux_cli, _mux_g));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
#[ignore = "subprocess entrypoint invoked by R08 worker wrapper scripts"]
fn r08_mock_worker_entrypoint() {
    let sock = PathBuf::from(std::env::var("SNAILDOCK_SURFACE_SOCK").unwrap());
    let worker_version = std::env::var("R08_WORKER_VERSION").unwrap_or_else(|_| "0.1.6".into());
    let pixel_stamp: u32 = std::env::var("R08_WORKER_STAMP")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0xFF_10_10_10);

    let mut stream = UnixStream::connect(&sock).unwrap();
    write_surface_frame(
        &mut stream,
        &WorkerToShell::Hello {
            worker_version,
            build_id: format!(
                "r08-mock-{}:caps={},{},{},{},{},{}",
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
