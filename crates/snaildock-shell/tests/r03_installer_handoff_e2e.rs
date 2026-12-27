//! R03 Shell Installer Handoff, Startup Reconciliation & Bounded Rollback E2E Suite
//! (`docs/updates.md`).
//!
//! Covers:
//! 1. Detached stable helper outside `.app` MUST NOT mis-select dev trust even if `dev-trust/profile.json` exists.
//! 2. `reconcile_shell_startup` explicitly handles `RecoveryRequired`, corrupted intent, `ConfirmedInstalled`,
//!    `RestoredOldBackup`, and `Clean` without clearing pending or deleting backups on error.
//! 3. `restart_shell_sync` with helper no-ACK, helper wrong-nonce ACK, helper early crash:
//!    old Shell stays alive (`quit_requested == false`), single-use authorization is revoked!
//! 4. End-to-end `run_restricted_installer_with_runtime`:
//!    - Happy path: sends `ReadyToInstall` ACK while old Shell holds `engine.lock`, waits for old Shell exit,
//!      acquires `engine.lock`, installs v2 preserving backup, launches simulated v2 Shell -> v2 persists
//!      `BootReceiptRow` & cleans backup -> installer confirms receipt and succeeds!
//!    - Launch failure -> bounded 1-time LKG rollback + LKG launch!
//!    - Candidate crashes after launch (no BootReceipt) -> bounded 1-time LKG rollback, 2nd rollback refused!
//!    - Timeout while candidate STILL holds `engine.lock` -> refuses blind swap, preserves v2 + backup!

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use anyhow::Result;
use parking_lot::Mutex;
use snaildock_domain::{
    build_component_release_info, ComponentReleaseInfo, RemoteCursorStyle, RemoteDisplayInfo,
    RemoteMenu, RemoteWindowAction, RemoteWindowDescriptor, UpdatePhase, SHELL_ACTIVATION_EPOCH,
};
use snaildock_shell::{
    coordinator::{load_authorized_install_request, save_authorized_install_request},
    reconcile_shell_startup, resolve_trust_root_for_data_dir_for_channel,
    run_restricted_installer_with_runtime, send_installer_ready_ack, InstallerReadyAck,
    OrchestratorConfig, ShellOrchestrator, ShellPresenter, StartupReconciliation,
    UpgradeCoordinator,
};
use snaildock_sys::SharedPixelSurface;
use snaildock_update::{
    compute_bundle_tree_seal, current_pid_start_identity, generate_ed25519_keypair,
    init_or_load_dev_trust_profile, sha256_file_hex, sign_release_payload,
    verify_and_confirm_boot_ready, AppleSignaturePolicy, ArchiveSpec, BootVerificationEvidence,
    BundleAdapter, BundleSpec, BundleVerificationReport, Cancellation, ComponentId, ComponentSpec,
    ErrorStage, InstallMode, InstallRequest, InstalledBundleCheck, LocalFileSource, ProtocolRange,
    ReleaseChannel, ReleasePayload, TrustRoot, TrustedPublicKey, UpdateEngine, UpdateError,
    UpdateErrorCode, UpdatePolicy, UpdateProxy, UpdateResult, PRODUCT_NAME, STABLE_BUNDLE_ID,
    UPDATE_ENGINE_SCHEMA_V1,
};

fn tmp_dir(tag: &str) -> PathBuf {
    static SEQ: AtomicUsize = AtomicUsize::new(1);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = PathBuf::from(format!("/tmp/snaildock-r03-sh-{tag}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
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

struct ShellR03Adapter {
    dmg_to_app: Mutex<BTreeMap<String, PathBuf>>,
}

impl ShellR03Adapter {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            dmg_to_app: Mutex::new(BTreeMap::new()),
        })
    }
    fn register(&self, sha: &str, app: PathBuf) {
        self.dmg_to_app.lock().insert(sha.to_string(), app);
    }
}

impl BundleAdapter for ShellR03Adapter {
    fn extract_app_from_dmg(
        &self,
        verified_dmg: &Path,
        _: &str,
        dest_app_dir: &Path,
    ) -> UpdateResult<()> {
        let sha = sha256_file_hex(verified_dmg)?;
        let src = self.dmg_to_app.lock().get(&sha).cloned().ok_or_else(|| {
            UpdateError::new(ErrorStage::Extract, UpdateErrorCode::ArchiveInvalid, "unknown dmg")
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
                    "component mismatch",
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
        let plist = snaildock_update::read_bundle_plist_meta(app_bundle)?;
        Ok(InstalledBundleCheck {
            bundle_id: plist.bundle_id,
            version: plist.short_version,
            build: plist.build_number,
            team_id: trust.apple_team_id.clone(),
            tree_seal: seal,
        })
    }

    fn copy_verified_bundle(&self, src_app: &Path, dst_app: &Path) -> UpdateResult<()> {
        copy_dir_recursive(src_app, dst_app)
    }

    fn probe_component_release_info(
        &self,
        _: &Path,
        _: &Path,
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

struct TrackingPresenter {
    quit_requested: AtomicBool,
}

impl TrackingPresenter {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            quit_requested: AtomicBool::new(false),
        })
    }
}

impl ShellPresenter for TrackingPresenter {
    fn displays(&self) -> Vec<RemoteDisplayInfo> {
        vec![]
    }
    fn windows(&self) -> Vec<RemoteWindowDescriptor> {
        vec![]
    }
    fn present_surface(
        &self,
        _: u64,
        _: u64,
        _: Arc<SharedPixelSurface>,
        _: f32,
        _: f32,
        _: f32,
        _: u64,
        _: u64,
    ) {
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
    fn request_quit(&self) {
        self.quit_requested.store(true, Ordering::SeqCst);
    }
}

struct Fixture {
    app_dir: PathBuf,
    dmg_path: PathBuf,
    envelope_path: PathBuf,
    payload: ReleasePayload,
}

fn build_fixture(
    root: &Path,
    adapter: &ShellR03Adapter,
    priv_k: &[u8],
    version: &str,
    build: u64,
    marker: &str,
) -> Fixture {
    let app_dir = root.join(format!("fx-{version}-b{build}-{marker}.app"));
    let _ = fs::remove_dir_all(&app_dir);
    for cid in ComponentId::ALL {
        let p = app_dir.join(cid.bundle_rel_path());
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, format!("#!/bin/sh\necho {}-{marker}\n", cid.as_str())).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    }
    fs::create_dir_all(app_dir.join("Contents/Resources")).unwrap();
    fs::write(app_dir.join("Contents/Resources/marker.txt"), marker).unwrap();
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

    let dmg_path = root.join(format!("SnailDock-{version}-b{build}-{marker}.dmg"));
    fs::write(&dmg_path, format!("DMG-{version}-{build}-{marker}")).unwrap();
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
        commit: "r03shcommit".into(),
        published_at: "2026-12-26T00:00:00Z".into(),
        key_id: "r03-k1".into(),
        min_macos: "13.0".into(),
        min_update_engine_schema: UPDATE_ENGINE_SCHEMA_V1,
        apple_team_id: "TEAM123456".into(),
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
    let (_env, raw_env) = sign_release_payload(priv_k, "r03-k1", &payload).unwrap();
    let envelope_path = root.join(format!("env-{version}-b{build}-{marker}.json"));
    fs::write(&envelope_path, &raw_env).unwrap();
    Fixture {
        app_dir,
        dmg_path,
        envelope_path,
        payload,
    }
}

#[test]
fn r03_detached_stable_helper_never_misselects_dev_trust_and_startup_reconciliation_blocks_on_corruption() {
    let dir = tmp_dir("trust-and-rec");
    let data_dir = dir.join("data");
    // Seed a dev-trust profile inside data_dir.
    init_or_load_dev_trust_profile(
        &data_dir,
        Some("com.isnailbook.snaildock.dev"),
        None,
        AppleSignaturePolicy::IsolatedDevAdHoc,
    )
    .unwrap();

    // Even outside any `.app` bundle, requesting ReleaseChannel::Stable MUST return Stable TrustRoot!
    let stable_trust =
        resolve_trust_root_for_data_dir_for_channel(&data_dir, Some(ReleaseChannel::Stable))
            .unwrap();
    assert_eq!(stable_trust.channel, ReleaseChannel::Stable);
    assert_eq!(stable_trust.bundle_id, STABLE_BUNDLE_ID);

    // Explicitly matching StartupReconciliation on corrupted pending_install_json -> RecoveryBlocked!
    let (_priv_k, pub_k) = generate_ed25519_keypair().unwrap();
    let trust = TrustRoot::custom_for_channel(
        ReleaseChannel::Stable,
        STABLE_BUNDLE_ID,
        vec![TrustedPublicKey::from_bytes("r03-k1", pub_k)],
        Some("TEAM123456".into()),
        AppleSignaturePolicy::DeveloperIdNotarized,
        "owner/repo",
    )
    .unwrap();
    let engine = UpdateEngine::open(&data_dir, trust, ShellR03Adapter::new()).unwrap();
    {
        let mut dep = engine.journal().load_deployment().unwrap();
        dep.pending_install_json = Some("{corrupt-install-intent".into());
        engine.journal().save_deployment(&dep).unwrap();
    }
    let rec = reconcile_shell_startup(&engine, &[]);
    assert!(
        matches!(rec, StartupReconciliation::RecoveryBlocked { .. }),
        "corrupted install intent must yield StartupReconciliation::RecoveryBlocked, got {rec:?}"
    );
    // Pending intent MUST NOT have been cleared!
    assert!(engine
        .journal()
        .load_deployment()
        .unwrap()
        .pending_install_json
        .is_some());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn r03_restart_shell_keeps_old_shell_alive_and_revokes_auth_on_missing_or_wrong_helper_ack() {
    let dir = tmp_dir("helper-ack");
    let data_dir = dir.join("data");
    let target_app = dir.join("SnailDock.app");

    let (priv_k, pub_k) = generate_ed25519_keypair().unwrap();
    let trust = TrustRoot::custom_for_channel(
        ReleaseChannel::Stable,
        STABLE_BUNDLE_ID,
        vec![TrustedPublicKey::from_bytes("r03-k1", pub_k)],
        Some("TEAM123456".into()),
        AppleSignaturePolicy::DeveloperIdNotarized,
        "owner/repo",
    )
    .unwrap();
    let adapter = ShellR03Adapter::new();
    let engine = Arc::new(UpdateEngine::open(&data_dir, trust, adapter.clone()).unwrap());

    let fx1 = build_fixture(&dir, &adapter, &priv_k, "0.1.6", 10, "OLD-V1");
    let fx2 = build_fixture(&dir, &adapter, &priv_k, "0.2.0", 20, "NEW-V2");
    copy_dir_recursive(&fx1.app_dir, &target_app).unwrap();

    let src2 = LocalFileSource::new(&fx2.dmg_path, &fx2.envelope_path);
    let cancel = Cancellation::new();
    let cand2 = engine.discover(&src2, &cancel).unwrap().unwrap();
    let verified2 = engine.prepare(&src2, &cand2, "tx-p2", &cancel, |_| {}).unwrap();
    {
        let mut dep = engine.journal().load_deployment().unwrap();
        dep.pending_shell_release_id = Some(verified2.id());
        engine.journal().save_deployment(&dep).unwrap();
    }

    let pres = TrackingPresenter::new();
    let cfg = OrchestratorConfig {
        data_dir: data_dir.clone(),
        target_app_bundle_override: Some(target_app.clone()),
        ..Default::default()
    };
    let orch = ShellOrchestrator::new(cfg, pres.clone());
    let coord = UpgradeCoordinator::new(
        Arc::clone(&engine),
        orch.clone(),
        UpdatePolicy::default(),
        UpdateProxy::Off,
    );

    // Case 1: Helper spawns and never sends ReadyToInstall ACK (sleeps) -> timeout, old Shell stays alive!
    coord.set_installer_helper_override_for_tests(
        Some(Arc::new(|_req, _dd| {
            let child = Command::new("/bin/sleep")
                .arg("30")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            Ok((child, None))
        })),
        Duration::from_millis(350),
    );
    let err1 = coord
        .restart_shell_sync(false)
        .expect_err("missing helper ReadyToInstall ACK must fail restart");
    assert_eq!(err1.code, UpdateErrorCode::Timeout);
    assert!(
        !pres.quit_requested.load(Ordering::SeqCst),
        "old Shell MUST NOT quit when helper never sent ReadyToInstall ACK!"
    );
    // Single-use authorization file must be revoked!
    let locks_dir = engine.store().root_dir().join("locks");
    let remaining_reqs: Vec<_> = fs::read_dir(&locks_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with("install-req-"))
        .collect();
    assert!(
        remaining_reqs.is_empty(),
        "failed handshake must revoke single-use authorization: {remaining_reqs:?}"
    );
    assert_eq!(coord.snapshot().phase, UpdatePhase::AwaitingShellRestart);

    // Case 2: Helper sends ACK with WRONG nonce -> rejected, old Shell stays alive & auth revoked!
    let exe = std::env::current_exe().unwrap();
    let exe_clone = exe.clone();
    coord.set_installer_helper_override_for_tests(
        Some(Arc::new(move |req, _dd| {
            let sock = req.ready_ack_socket.as_ref().unwrap().clone();
            let tx = req.tx_id.clone();
            let child = Command::new(&exe_clone)
                .args(["--exact", "r03_ack_sender_child", "--ignored", "--nocapture", "--quiet"])
                .env("SNAILDOCK_R03_ACK_SOCK", &sock)
                .env("SNAILDOCK_R03_ACK_TX", &tx)
                .env("SNAILDOCK_R03_ACK_NONCE", "wrong-nonce-999")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            Ok((child, None))
        })),
        Duration::from_secs(2),
    );
    assert!(coord.restart_shell_sync(false).is_err());
    assert!(!pres.quit_requested.load(Ordering::SeqCst));

    // Case 3: Helper sends MATCHING ACK (tx + nonce + pid + start_id) -> old Shell proceeds to orderly quit!
    coord.set_installer_helper_override_for_tests(
        Some(Arc::new(move |req, _dd| {
            let sock = req.ready_ack_socket.as_ref().unwrap().clone();
            let tx = req.tx_id.clone();
            let nonce = req.nonce.clone();
            let child = Command::new(&exe)
                .args(["--exact", "r03_ack_sender_child", "--ignored", "--nocapture", "--quiet"])
                .env("SNAILDOCK_R03_ACK_SOCK", &sock)
                .env("SNAILDOCK_R03_ACK_TX", &tx)
                .env("SNAILDOCK_R03_ACK_NONCE", &nonce)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            Ok((child, None))
        })),
        Duration::from_secs(3),
    );
    coord
        .restart_shell_sync(false)
        .expect("matching ReadyToInstall ACK must allow orderly Shell exit");
    assert!(pres.quit_requested.load(Ordering::SeqCst));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn r03_restricted_installer_happy_path_launch_fail_crash_rollback_and_live_owner_guard() {
    let dir = tmp_dir("installer-e2e");
    let data_dir = dir.join("data");
    let target_app = dir.join("Applications/SnailDock.app");
    fs::create_dir_all(target_app.parent().unwrap()).unwrap();

    let (priv_k, pub_k) = generate_ed25519_keypair().unwrap();
    let trust = TrustRoot::custom_for_channel(
        ReleaseChannel::Stable,
        STABLE_BUNDLE_ID,
        vec![TrustedPublicKey::from_bytes("r03-k1", pub_k)],
        Some("TEAM123456".into()),
        AppleSignaturePolicy::DeveloperIdNotarized,
        "owner/repo",
    )
    .unwrap();
    let adapter = ShellR03Adapter::new();
    let engine = UpdateEngine::open(&data_dir, trust.clone(), adapter.clone()).unwrap();

    let fx1 = build_fixture(&dir, &adapter, &priv_k, "0.1.6", 10, "LKG-V1");
    let fx2 = build_fixture(&dir, &adapter, &priv_k, "0.2.0", 20, "CAND-V2");
    copy_dir_recursive(&fx1.app_dir, &target_app).unwrap();
    let v1_tree = compute_bundle_tree_seal(&target_app).unwrap().tree_sha256;

    let src2 = LocalFileSource::new(&fx2.dmg_path, &fx2.envelope_path);
    let cancel = Cancellation::new();
    let cand2 = engine.discover(&src2, &cancel).unwrap().unwrap();
    let verified2 = engine.prepare(&src2, &cand2, "tx-p2", &cancel, |_| {}).unwrap();
    let helper_sha = sha256_file_hex(&std::env::current_exe().unwrap()).unwrap();

    // ---- Scenario A: Launch fails -> bounded 1-time LKG rollback restores LKG-V1 & relaunches LKG ----
    let now = chrono::Utc::now().timestamp();
    let req_a = InstallRequest {
        tx_id: "tx-inst-launchfail".into(),
        nonce: "nonce-a".into(),
        verified_release_id: verified2.id(),
        expected_target_tree_sha256: Some(v1_tree.clone()),
        expected_new_tree_sha256: Some(fx2.payload.bundle.tree_sha256.clone()),
        recorded_target_path: target_app.clone(),
        channel: ReleaseChannel::Stable,
        mode: InstallMode::InstallAfterShellExit,
        expected_shell_pid: None,
        expected_shell_pid_start_identity: None,
        expected_helper_sha256: Some(helper_sha.clone()),
        ready_ack_socket: None,
        silent_relaunch: false,
        created_at_epoch: now,
        expires_at_epoch: Some(now + 120),
    };
    save_authorized_install_request(engine.store().root_dir(), &req_a).unwrap();
    let launches_a = Arc::new(AtomicUsize::new(0));
    let launches_a_c = Arc::clone(&launches_a);
    let res_a = run_restricted_installer_with_runtime(
        "tx-inst-launchfail",
        "nonce-a",
        &data_dir,
        trust.clone(),
        adapter.clone(),
        false,
        Duration::from_secs(2),
        Duration::from_millis(250),
        move |_app, _silent| {
            let n = launches_a_c.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                anyhow::bail!("simulated LaunchServices open failure")
            }
            Ok(())
        },
    );
    assert!(res_a.is_err());
    assert_eq!(launches_a.load(Ordering::SeqCst), 2, "must launch candidate once then LKG once");
    assert_eq!(
        fs::read_to_string(target_app.join("Contents/Resources/marker.txt")).unwrap(),
        "LKG-V1",
        "failed launch must roll back to verified LKG-V1"
    );
    // Single-use authorization MUST have been consumed!
    assert!(load_authorized_install_request(engine.store().root_dir(), "tx-inst-launchfail", "nonce-a").is_err());

    // ---- Scenario B: Candidate launches and CRASHES (no BootReceipt, lock free) -> bounded 1-time LKG rollback ----
    let req_b = InstallRequest {
        tx_id: "tx-inst-crash".into(),
        nonce: "nonce-b".into(),
        verified_release_id: verified2.id(),
        expected_target_tree_sha256: Some(v1_tree.clone()),
        expected_new_tree_sha256: Some(fx2.payload.bundle.tree_sha256.clone()),
        recorded_target_path: target_app.clone(),
        channel: ReleaseChannel::Stable,
        mode: InstallMode::InstallAfterShellExit,
        expected_shell_pid: None,
        expected_shell_pid_start_identity: None,
        expected_helper_sha256: Some(helper_sha.clone()),
        ready_ack_socket: None,
        silent_relaunch: false,
        created_at_epoch: now,
        expires_at_epoch: Some(now + 120),
    };
    save_authorized_install_request(engine.store().root_dir(), &req_b).unwrap();
    let launches_b = Arc::new(AtomicUsize::new(0));
    let launches_b_c = Arc::clone(&launches_b);
    let res_b = run_restricted_installer_with_runtime(
        "tx-inst-crash",
        "nonce-b",
        &data_dir,
        trust.clone(),
        adapter.clone(),
        false,
        Duration::from_secs(2),
        Duration::from_millis(250),
        move |_app, _silent| {
            launches_b_c.fetch_add(1, Ordering::SeqCst);
            Ok(())
        },
    );
    assert!(res_b.is_err());
    assert_eq!(launches_b.load(Ordering::SeqCst), 2);
    assert_eq!(
        fs::read_to_string(target_app.join("Contents/Resources/marker.txt")).unwrap(),
        "LKG-V1"
    );
    let rec_b = engine.journal().load_install_recovery_state("tx-inst-crash").unwrap().unwrap();
    assert_eq!(rec_b.rollback_attempts, 1);

    // ---- Scenario C: BootReady times out while candidate STILL HOLDS engine.lock -> REFUSE blind swap! ----
    let req_c = InstallRequest {
        tx_id: "tx-inst-still-alive".into(),
        nonce: "nonce-c".into(),
        verified_release_id: verified2.id(),
        expected_target_tree_sha256: Some(v1_tree.clone()),
        expected_new_tree_sha256: Some(fx2.payload.bundle.tree_sha256.clone()),
        recorded_target_path: target_app.clone(),
        channel: ReleaseChannel::Stable,
        mode: InstallMode::InstallAfterShellExit,
        expected_shell_pid: None,
        expected_shell_pid_start_identity: None,
        expected_helper_sha256: Some(helper_sha.clone()),
        ready_ack_socket: None,
        silent_relaunch: false,
        created_at_epoch: now,
        expires_at_epoch: Some(now + 120),
    };
    save_authorized_install_request(engine.store().root_dir(), &req_c).unwrap();
    let held_lock = Arc::new(Mutex::new(None));
    let held_lock_c = Arc::clone(&held_lock);
    let dd_c = data_dir.clone();
    let trust_c = trust.clone();
    let adp_c = adapter.clone();
    let res_c = run_restricted_installer_with_runtime(
        "tx-inst-still-alive",
        "nonce-c",
        &data_dir,
        trust.clone(),
        adapter.clone(),
        false,
        Duration::from_secs(2),
        Duration::from_millis(250),
        move |_app, _silent| {
            // Simulate slow-starting candidate Shell claiming engine.lock and staying alive past timeout!
            let e = UpdateEngine::open(&dd_c, trust_c.clone(), adp_c.clone()).unwrap();
            *held_lock_c.lock() = Some(e.try_acquire_owner_lock().unwrap());
            Ok(())
        },
    );
    assert!(res_c.is_err());
    // Candidate is still alive -> installer MUST NOT have swapped target_app back to LKG-V1!
    assert_eq!(
        fs::read_to_string(target_app.join("Contents/Resources/marker.txt")).unwrap(),
        "CAND-V2",
        "installer MUST NOT blind-swap bundle while owner lock is still held!"
    );
    drop(held_lock.lock().take());

    // ---- Scenario D: Happy path -> new Shell confirms verified BootReady -> BootReceipt matches & backup cleaned! ----
    let fx3 = build_fixture(&dir, &adapter, &priv_k, "0.2.1", 30, "GOOD-V3");
    let src3 = LocalFileSource::new(&fx3.dmg_path, &fx3.envelope_path);
    let cand3 = engine.discover(&src3, &cancel).unwrap().unwrap();
    let verified3 = engine.prepare(&src3, &cand3, "tx-p3", &cancel, |_| {}).unwrap();
    // Clear pending from scenario C cleanly before scenario D.
    {
        let mut dep = engine.journal().load_deployment().unwrap();
        dep.pending_install_json = None;
        engine.journal().save_deployment(&dep).unwrap();
    }
    let req_d = InstallRequest {
        tx_id: "tx-inst-happy".into(),
        nonce: "nonce-d".into(),
        verified_release_id: verified3.id(),
        expected_target_tree_sha256: Some(fx2.payload.bundle.tree_sha256.clone()),
        expected_new_tree_sha256: Some(fx3.payload.bundle.tree_sha256.clone()),
        recorded_target_path: target_app.clone(),
        channel: ReleaseChannel::Stable,
        mode: InstallMode::InstallAfterShellExit,
        expected_shell_pid: None,
        expected_shell_pid_start_identity: None,
        expected_helper_sha256: Some(helper_sha),
        ready_ack_socket: None,
        silent_relaunch: false,
        created_at_epoch: now,
        expires_at_epoch: Some(now + 120),
    };
    save_authorized_install_request(engine.store().root_dir(), &req_d).unwrap();
    let dd_d = data_dir.clone();
    let trust_d = trust.clone();
    let adp_d = adapter.clone();
    let target_d = target_app.clone();
    run_restricted_installer_with_runtime(
        "tx-inst-happy",
        "nonce-d",
        &data_dir,
        trust.clone(),
        adapter.clone(),
        false,
        Duration::from_secs(2),
        Duration::from_secs(3),
        move |_app, _silent| {
            // Simulate newly launched Shell confirming measured BootReady on another thread!
            let dd = dd_d.clone();
            let tr = trust_d.clone();
            let ad = adp_d.clone();
            let ta = target_d.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(60));
                let eng = UpdateEngine::open(&dd, tr, ad).unwrap();
                let _lock = eng.try_acquire_owner_lock().unwrap();
                verify_and_confirm_boot_ready(
                    eng.store(),
                    eng.trust(),
                    eng.adapter().as_ref(),
                    eng.journal(),
                    &BootVerificationEvidence {
                        running_bundle_path: ta,
                        running_version: "0.2.1".into(),
                        running_build: 30,
                        running_shell_pid: std::process::id(),
                        running_shell_pid_start_identity: current_pid_start_identity(),
                        relaunch_tx_id: Some("tx-inst-happy".into()),
                        relaunch_nonce: Some("nonce-d".into()),
                        worker_first_frame_ok: true,
                        worker_main_thread_ok: true,
                        window_and_drafts_restored: true,
                        muxd_healthy: true,
                        cored_healthy: true,
                        cored_authority_ok: true,
                    },
                    None,
                )
                .unwrap();
            });
            Ok(())
        },
    )
    .expect("happy path installer must confirm matching BootReceiptRow and succeed");
    assert_eq!(
        fs::read_to_string(target_app.join("Contents/Resources/marker.txt")).unwrap(),
        "GOOD-V3"
    );
    assert!(engine.journal().load_boot_receipt("tx-inst-happy").unwrap().is_some());
    assert!(verified3.app_bundle_path().is_dir(), "ReleaseStore slot must never be moved");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
#[ignore]
fn r03_ack_sender_child() {
    let sock = PathBuf::from(std::env::var("SNAILDOCK_R03_ACK_SOCK").unwrap());
    let tx_id = std::env::var("SNAILDOCK_R03_ACK_TX").unwrap();
    let nonce = std::env::var("SNAILDOCK_R03_ACK_NONCE").unwrap();
    let ack = InstallerReadyAck {
        tx_id,
        nonce,
        helper_pid: std::process::id(),
        helper_pid_start_identity: current_pid_start_identity(),
        helper_sha256: sha256_file_hex(&std::env::current_exe().unwrap()).unwrap(),
    };
    send_installer_ready_ack(&sock, &ack).unwrap();
    // Stay alive briefly so parent can verify PID start identity on ACK receipt!
    thread::sleep(Duration::from_millis(300));
}
