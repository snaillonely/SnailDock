//! R03 Install Boundaries, Crash Subprocesses, Verified BootReady & Backup Lifecycle Suite
//! (`docs/updates.md`).

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use snaildock_domain::{build_component_release_info, ComponentReleaseInfo, SHELL_ACTIVATION_EPOCH};
use snaildock_update::{
    attempt_bounded_rollback_to_backup, compute_bundle_tree_seal, current_pid_start_identity,
    execute_install_request, generate_ed25519_keypair, has_verified_boot_receipt,
    reconcile_interrupted_install, sha256_file_hex, sign_release_payload,
    verify_and_confirm_boot_ready, wait_for_process_exit_by_identity, AppleSignaturePolicy,
    ArchiveSpec, BootReadyOutcome, BootVerificationEvidence, BundleAdapter, BundleSpec,
    BundleVerificationReport, Cancellation, ComponentId, ComponentSpec, DurableInstallIntent,
    ErrorStage, InstallFaultPoint, InstallMode, InstallReconciliation, InstallRequest,
    InstalledBundleCheck, LocalFileSource, ProtocolRange, ReleaseChannel, ReleasePayload,
    TrustRoot, TrustedPublicKey, UpdateEngine, UpdateError, UpdateErrorCode, UpdateResult,
    PRODUCT_NAME, STABLE_BUNDLE_ID, UPDATE_ENGINE_SCHEMA_V1,
};

fn tmp_dir(tag: &str) -> PathBuf {
    static SEQ: AtomicUsize = AtomicUsize::new(1);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = PathBuf::from(format!("/tmp/snaildock-r03-upd-{tag}-{}-{n}", std::process::id()));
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

struct R03Adapter {
    dmg_to_app: Mutex<BTreeMap<String, PathBuf>>,
}

impl R03Adapter {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            dmg_to_app: Mutex::new(BTreeMap::new()),
        })
    }
    fn register(&self, sha: &str, app: PathBuf) {
        self.dmg_to_app.lock().insert(sha.to_string(), app);
    }
}

impl BundleAdapter for R03Adapter {
    fn extract_app_from_dmg(
        &self,
        verified_dmg: &Path,
        _expected_app_name: &str,
        dest_app_dir: &Path,
    ) -> UpdateResult<()> {
        let sha = sha256_file_hex(verified_dmg)?;
        let src = self.dmg_to_app.lock().get(&sha).cloned().ok_or_else(|| {
            UpdateError::new(
                ErrorStage::Extract,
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

struct Fixture {
    app_dir: PathBuf,
    dmg_path: PathBuf,
    envelope_path: PathBuf,
    payload: ReleasePayload,
}

fn build_fixture(
    root: &Path,
    adapter: &R03Adapter,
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
        commit: "r03commit".into(),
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

fn valid_evidence(target_app: &Path, build: u64, tx: Option<&str>, nonce: Option<&str>) -> BootVerificationEvidence {
    BootVerificationEvidence {
        running_bundle_path: target_app.to_path_buf(),
        running_version: "0.2.0".into(),
        running_build: build,
        running_shell_pid: std::process::id(),
        running_shell_pid_start_identity: current_pid_start_identity(),
        relaunch_tx_id: tx.map(str::to_string),
        relaunch_nonce: nonce.map(str::to_string),
        worker_first_frame_ok: true,
        worker_main_thread_ok: true,
        window_and_drafts_restored: true,
        muxd_healthy: true,
        cored_healthy: true,
        cored_authority_ok: true,
    }
}

#[test]
fn r03_boot_ready_rejects_corrupted_wrong_nonce_tx_build_path_unhealthy_and_supports_natural_launch() {
    let dir = tmp_dir("boot-checks");
    let data_dir = dir.join("data");
    let apps_dir = dir.join("Applications");
    fs::create_dir_all(&apps_dir).unwrap();
    let target_app = apps_dir.join("SnailDock.app");
    let other_app = dir.join("OtherOldInstance.app");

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
    let adapter = R03Adapter::new();
    let engine = UpdateEngine::open(&data_dir, trust.clone(), adapter.clone()).unwrap();

    // Normal startup with NO pending install MUST be a no-op!
    assert_eq!(
        verify_and_confirm_boot_ready(
            engine.store(),
            engine.trust(),
            engine.adapter().as_ref(),
            engine.journal(),
            &valid_evidence(&dir, 1, None, None),
            None,
        )
        .unwrap(),
        BootReadyOutcome::NoPendingInstall
    );

    // Corrupted pending_install_json MUST error and NEVER be silently cleared!
    {
        let mut dep = engine.journal().load_deployment().unwrap();
        dep.pending_install_json = Some("{not-valid-json".into());
        engine.journal().save_deployment(&dep).unwrap();
    }
    let corrupt_err = verify_and_confirm_boot_ready(
        engine.store(),
        engine.trust(),
        engine.adapter().as_ref(),
        engine.journal(),
        &valid_evidence(&dir, 1, None, None),
        None,
    )
    .unwrap_err();
    assert_eq!(corrupt_err.code, UpdateErrorCode::JournalCorrupted);
    assert!(engine.journal().load_deployment().unwrap().pending_install_json.is_some());
    {
        let mut dep = engine.journal().load_deployment().unwrap();
        dep.pending_install_json = None;
        engine.journal().save_deployment(&dep).unwrap();
    }

    // Install v1 -> v2 in InstallAfterShellExit mode (requires exact tx & nonce!).
    let fx1 = build_fixture(&dir, &adapter, &priv_k, "0.1.6", 10, "V1");
    let fx2 = build_fixture(&dir, &adapter, &priv_k, "0.2.0", 20, "V2");
    copy_dir_recursive(&fx1.app_dir, &target_app).unwrap();
    copy_dir_recursive(&fx1.app_dir, &other_app).unwrap();
    let v1_tree = compute_bundle_tree_seal(&target_app).unwrap().tree_sha256;

    let src2 = LocalFileSource::new(&fx2.dmg_path, &fx2.envelope_path);
    let cancel = Cancellation::new();
    let cand2 = engine.discover(&src2, &cancel).unwrap().unwrap();
    let verified2 = engine.prepare(&src2, &cand2, "tx-prep-2", &cancel, |_| {}).unwrap();

    let req = InstallRequest {
        tx_id: "tx-restart-20".into(),
        nonce: "nonce-secret-20".into(),
        verified_release_id: verified2.id(),
        expected_target_tree_sha256: Some(v1_tree.clone()),
        expected_new_tree_sha256: Some(fx2.payload.bundle.tree_sha256.clone()),
        recorded_target_path: target_app.clone(),
        channel: ReleaseChannel::Stable,
        mode: InstallMode::InstallAfterShellExit,
        expected_shell_pid: None,
        expected_shell_pid_start_identity: None,
        expected_helper_sha256: None,
        ready_ack_socket: None,
        silent_relaunch: false,
        created_at_epoch: chrono::Utc::now().timestamp(),
        expires_at_epoch: Some(chrono::Utc::now().timestamp() + 300),
    };
    let outcome = execute_install_request(
        &req,
        &verified2,
        engine.trust(),
        engine.adapter().as_ref(),
        engine.journal(),
        None,
    )
    .unwrap();
    let backup = outcome.backup_path.clone().expect("backup preserved before BootReady");
    assert!(backup.is_dir());

    // Mark pending_shell_release_id = v2 to verify it is NOT cleared until BootReady passes!
    {
        let mut dep = engine.journal().load_deployment().unwrap();
        dep.pending_shell_release_id = Some(verified2.id());
        engine.journal().save_deployment(&dep).unwrap();
    }

    // 1. Missing tx/nonce for InstallAfterShellExit -> REJECTED, backup preserved!
    assert!(verify_and_confirm_boot_ready(
        engine.store(), engine.trust(), engine.adapter().as_ref(), engine.journal(),
        &valid_evidence(&target_app, 20, None, None), None,
    ).is_err());
    assert!(backup.is_dir());

    // 2. Wrong nonce -> REJECTED!
    assert!(verify_and_confirm_boot_ready(
        engine.store(), engine.trust(), engine.adapter().as_ref(), engine.journal(),
        &valid_evidence(&target_app, 20, Some("tx-restart-20"), Some("wrong-nonce")), None,
    ).is_err());

    // 3. Wrong tx -> REJECTED!
    assert!(verify_and_confirm_boot_ready(
        engine.store(), engine.trust(), engine.adapter().as_ref(), engine.journal(),
        &valid_evidence(&target_app, 20, Some("tx-other"), Some("nonce-secret-20")), None,
    ).is_err());

    // 4. Wrong build -> REJECTED!
    assert!(verify_and_confirm_boot_ready(
        engine.store(), engine.trust(), engine.adapter().as_ref(), engine.journal(),
        &valid_evidence(&target_app, 10, Some("tx-restart-20"), Some("nonce-secret-20")), None,
    ).is_err());

    // 5. Old instance launched from another path -> REJECTED!
    assert!(verify_and_confirm_boot_ready(
        engine.store(), engine.trust(), engine.adapter().as_ref(), engine.journal(),
        &valid_evidence(&other_app, 20, Some("tx-restart-20"), Some("nonce-secret-20")), None,
    ).is_err());

    // 6. Unreachable daemon / unhealthy worker -> REJECTED!
    let mut bad_health = valid_evidence(&target_app, 20, Some("tx-restart-20"), Some("nonce-secret-20"));
    bad_health.muxd_healthy = false;
    assert!(verify_and_confirm_boot_ready(
        engine.store(), engine.trust(), engine.adapter().as_ref(), engine.journal(),
        &bad_health, None,
    ).is_err());
    bad_health.muxd_healthy = true;
    bad_health.cored_authority_ok = false;
    assert!(verify_and_confirm_boot_ready(
        engine.store(), engine.trust(), engine.adapter().as_ref(), engine.journal(),
        &bad_health, None,
    ).is_err());

    // Backup AND pending_shell_release_id MUST still be untouched, and NO receipt yet!
    assert!(backup.is_dir());
    assert_eq!(engine.journal().load_deployment().unwrap().pending_shell_release_id, Some(verified2.id()));
    assert!(!has_verified_boot_receipt(
        engine.journal(), "tx-restart-20", "nonce-secret-20", verified2.id(),
        &fx2.payload.bundle.tree_sha256, &target_app
    ).unwrap());

    // 7. Fault during backup cleanup: receipt IS persisted, cleanup_pending=true, backup stays until retry!
    let partial = verify_and_confirm_boot_ready(
        engine.store(), engine.trust(), engine.adapter().as_ref(), engine.journal(),
        &valid_evidence(&target_app, 20, Some("tx-restart-20"), Some("nonce-secret-20")),
        Some(InstallFaultPoint::DuringBackupCleanup),
    ).unwrap();
    assert!(matches!(partial, BootReadyOutcome::Confirmed { cleanup_pending: true, .. }));
    assert!(backup.is_dir(), "backup stays on deletion error so retry can clean it");
    assert!(has_verified_boot_receipt(
        engine.journal(), "tx-restart-20", "nonce-secret-20", verified2.id(),
        &fx2.payload.bundle.tree_sha256, &target_app
    ).unwrap());
    assert!(engine.journal().load_deployment().unwrap().pending_shell_release_id.is_none());

    // 8. Retry via reconcile_interrupted_install cleans up backup cleanly & idempotently!
    let rec = reconcile_interrupted_install(
        engine.store(), engine.trust(), engine.adapter().as_ref(), engine.journal()
    ).unwrap();
    assert_eq!(rec, InstallReconciliation::NonePending);
    assert!(!backup.exists());

    // 9. Duplicate ACK after completion is idempotent no-op!
    assert_eq!(
        verify_and_confirm_boot_ready(
            engine.store(), engine.trust(), engine.adapter().as_ref(), engine.journal(),
            &valid_evidence(&target_app, 20, Some("tx-restart-20"), Some("nonce-secret-20")),
            None,
        ).unwrap(),
        BootReadyOutcome::NoPendingInstall
    );

    // 10. Natural launch after hot disk sync (SyncWhileShellAlive, NO relaunch tx/nonce file!)
    let fx3 = build_fixture(&dir, &adapter, &priv_k, "0.2.1", 30, "V3");
    let src3 = LocalFileSource::new(&fx3.dmg_path, &fx3.envelope_path);
    let cand3 = engine.discover(&src3, &cancel).unwrap().unwrap();
    let verified3 = engine.prepare(&src3, &cand3, "tx-prep-3", &cancel, |_| {}).unwrap();
    let req3 = InstallRequest {
        tx_id: "tx-hotsync-30".into(),
        nonce: "nonce-hotsync-30".into(),
        verified_release_id: verified3.id(),
        expected_target_tree_sha256: Some(fx2.payload.bundle.tree_sha256.clone()),
        expected_new_tree_sha256: Some(fx3.payload.bundle.tree_sha256.clone()),
        recorded_target_path: target_app.clone(),
        channel: ReleaseChannel::Stable,
        mode: InstallMode::SyncWhileShellAlive,
        expected_shell_pid: None,
        expected_shell_pid_start_identity: None,
        expected_helper_sha256: None,
        ready_ack_socket: None,
        silent_relaunch: false,
        created_at_epoch: chrono::Utc::now().timestamp(),
        expires_at_epoch: None,
    };
    let out3 = execute_install_request(
        &req3, &verified3, engine.trust(), engine.adapter().as_ref(), engine.journal(), None,
    ).unwrap();
    let backup3 = out3.backup_path.unwrap();
    assert!(backup3.is_dir());

    // Natural launch with relaunch_tx_id=None, relaunch_nonce=None succeeds by binding to durable intent + measured bundle!
    let mut ev3 = valid_evidence(&target_app, 30, None, None);
    ev3.running_version = "0.2.1".into();
    let res3 = verify_and_confirm_boot_ready(
        engine.store(), engine.trust(), engine.adapter().as_ref(), engine.journal(),
        &ev3, None,
    ).unwrap();
    assert!(matches!(res3, BootReadyOutcome::Confirmed { cleanup_pending: false, .. }));
    assert!(!backup3.exists());
    assert!(has_verified_boot_receipt(
        engine.journal(), "tx-hotsync-30", "nonce-hotsync-30", verified3.id(),
        &fx3.payload.bundle.tree_sha256, &target_app
    ).unwrap());

    // 11. Uncontrolled / escaped backup path rejected with PathEscape (never deletes unrelated dirs)!
    let innocent_dir = dir.join("InnocentUserFolder");
    fs::create_dir_all(&innocent_dir).unwrap();
    let evil_intent = DurableInstallIntent {
        tx_id: "tx-evil".into(),
        nonce: "n-evil".into(),
        release_id: verified3.id(),
        new_tree_sha256: fx3.payload.bundle.tree_sha256.clone(),
        old_tree_sha256: None,
        baseline_release_id: None,
        expected_build: Some(30),
        target_path: target_app.clone(),
        staged_install_path: innocent_dir.clone(),
        backup_path: innocent_dir.clone(),
        backup_owner_tx_id: None,
        superseded_temp_path: None,
        superseded_installs: Vec::new(),
        replaced_unconfirmed: None,
        linked_restart: None,
        mode: InstallMode::SyncWhileShellAlive,
        silent_relaunch: false,
        used_apfs_swap: true,
        state: snaildock_update::InstallIntentState::InstalledAwaitingBootReady,
        cleanup_pending: false,
        cleanup_error: None,
        updated_at_epoch: chrono::Utc::now().timestamp(),
    };
    snaildock_update::install::save_pending_install_intent(engine.journal(), &evil_intent).unwrap();
    let esc_err = verify_and_confirm_boot_ready(
        engine.store(), engine.trust(), engine.adapter().as_ref(), engine.journal(),
        &ev3, None,
    ).unwrap_err();
    assert_eq!(esc_err.code, UpdateErrorCode::PathEscape);
    assert!(innocent_dir.is_dir(), "unrelated directory MUST NEVER be deleted!");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn r03_bounded_rollback_budget_and_pid_reuse_detection() {
    let dir = tmp_dir("rollback-budget");
    let data_dir = dir.join("data");
    let apps_dir = dir.join("Applications");
    fs::create_dir_all(&apps_dir).unwrap();
    let target_app = apps_dir.join("SnailDock.app");

    // PID reuse check: our own PID is alive, but supplying a DIFFERENT start identity proves
    // the original process exited and the PID was reused -> returns Ok(()) immediately!
    let t0 = std::time::Instant::now();
    wait_for_process_exit_by_identity(
        std::process::id(),
        Some(&format!("{}:0.0-old-reused", std::process::id())),
        Duration::from_secs(5),
    )
    .expect("reused PID with different start identity must return immediately");
    assert!(t0.elapsed() < Duration::from_secs(1));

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
    let adapter = R03Adapter::new();
    let engine = UpdateEngine::open(&data_dir, trust, adapter.clone()).unwrap();

    let fx1 = build_fixture(&dir, &adapter, &priv_k, "0.1.6", 10, "LKG-V1");
    let fx2 = build_fixture(&dir, &adapter, &priv_k, "0.2.0", 20, "BAD-V2");
    copy_dir_recursive(&fx1.app_dir, &target_app).unwrap();
    let v1_tree = compute_bundle_tree_seal(&target_app).unwrap().tree_sha256;

    let src2 = LocalFileSource::new(&fx2.dmg_path, &fx2.envelope_path);
    let cancel = Cancellation::new();
    let cand2 = engine.discover(&src2, &cancel).unwrap().unwrap();
    let verified2 = engine.prepare(&src2, &cand2, "tx-rb", &cancel, |_| {}).unwrap();
    let req = InstallRequest {
        tx_id: "tx-rb-once".into(),
        nonce: "n-rb".into(),
        verified_release_id: verified2.id(),
        expected_target_tree_sha256: Some(v1_tree),
        expected_new_tree_sha256: Some(fx2.payload.bundle.tree_sha256.clone()),
        recorded_target_path: target_app.clone(),
        channel: ReleaseChannel::Stable,
        mode: InstallMode::InstallAfterShellExit,
        expected_shell_pid: None,
        expected_shell_pid_start_identity: None,
        expected_helper_sha256: None,
        ready_ack_socket: None,
        silent_relaunch: false,
        created_at_epoch: chrono::Utc::now().timestamp(),
        expires_at_epoch: None,
    };
    execute_install_request(&req, &verified2, engine.trust(), engine.adapter().as_ref(), engine.journal(), None).unwrap();
    assert_eq!(fs::read_to_string(target_app.join("Contents/Resources/marker.txt")).unwrap(), "BAD-V2");

    // 1st automatic rollback succeeds and restores LKG-V1!
    let restored = attempt_bounded_rollback_to_backup(
        engine.journal(), engine.adapter().as_ref(), engine.trust(), "tx-rb-once", "candidate crashed"
    ).unwrap();
    assert_eq!(restored, target_app);
    assert_eq!(fs::read_to_string(target_app.join("Contents/Resources/marker.txt")).unwrap(), "LKG-V1");

    // 2nd rollback attempt for same tx_id MUST be refused across restarts (no rollback loop)!
    let err2 = attempt_bounded_rollback_to_backup(
        engine.journal(), engine.adapter().as_ref(), engine.trust(), "tx-rb-once", "second attempt"
    ).unwrap_err();
    assert_eq!(err2.code, UpdateErrorCode::RecoveryRequired);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn r03_isolated_subprocess_kills_at_every_install_and_cleanup_boundary() {
    let exe = std::env::current_exe().expect("current_exe");
    for boundary in [
        "before_swap",
        "between_renames",
        "before_fsync",
        "before_sqlite_commit",
        "before_backup_cleanup",
    ] {
        let dir = tmp_dir(&format!("kill-{boundary}"));
        let output = Command::new(&exe)
            .args([
                "--exact",
                "r03_install_crash_child_driver",
                "--ignored",
                "--nocapture",
                "--quiet",
            ])
            .env("SNAILDOCK_R03_CRASH_DIR", &dir)
            .env("SNAILDOCK_R03_CRASH_BOUNDARY", boundary)
            .stdin(Stdio::null())
            .output()
            .expect("spawn r03 crash child");
        assert_eq!(
            output.status.code(),
            Some(99),
            "boundary '{boundary}' child should exit(99)\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );

        // Parent reloads TrustRoot public key saved by child and runs startup recovery TWICE!
        let pub_bytes = fs::read(dir.join("pub.key")).unwrap();
        let pub_arr: [u8; 32] = pub_bytes.try_into().unwrap();
        let trust = TrustRoot::custom_for_channel(
            ReleaseChannel::Stable,
            STABLE_BUNDLE_ID,
            vec![TrustedPublicKey::from_bytes("r03-k1", pub_arr)],
            Some("TEAM123456".into()),
            AppleSignaturePolicy::DeveloperIdNotarized,
            "owner/repo",
        )
        .unwrap();
        let adapter = R03Adapter::new();
        let engine = UpdateEngine::open(dir.join("data"), trust, adapter).unwrap();
        let target_app = dir.join("Applications/SnailDock.app");
        let slot_path = PathBuf::from(fs::read_to_string(dir.join("slot.path")).unwrap());

        // Slot MUST NEVER have been moved or deleted at ANY boundary!
        assert!(slot_path.is_dir(), "ReleaseStore slot must remain intact at boundary '{boundary}'");

        let plan1 = engine.recover().unwrap();
        assert!(!plan1.needs_manual_recovery, "boundary '{boundary}' plan1: {plan1:?}");
        let marker_after_1 = fs::read_to_string(target_app.join("Contents/Resources/marker.txt")).unwrap();

        match boundary {
            "before_swap" => {
                assert!(matches!(plan1.install_reconciliation, InstallReconciliation::CleanedUnusedStaging { .. }));
                assert_eq!(marker_after_1, "V1");
            }
            "between_renames" => {
                assert!(matches!(plan1.install_reconciliation, InstallReconciliation::RestoredOldBackup { .. }));
                assert_eq!(marker_after_1, "V1");
            }
            "before_fsync" | "before_sqlite_commit" => {
                assert!(matches!(plan1.install_reconciliation, InstallReconciliation::ConfirmedInstalled { .. }));
                assert_eq!(marker_after_1, "V2", "must confirm V2 without double-swapping back to V1!");
                // Backup MUST still exist BEFORE BootReady!
                let dep = engine.journal().load_deployment().unwrap();
                let intent: DurableInstallIntent =
                    serde_json::from_str(dep.pending_install_json.as_deref().unwrap()).unwrap();
                assert!(intent.backup_path.is_dir(), "backup must still exist before BootReady at '{boundary}'");
            }
            "before_backup_cleanup" => {
                // BootReceipt was ALREADY committed before kill -> recover finishes backup cleanup cleanly!
                assert_eq!(plan1.install_reconciliation, InstallReconciliation::NonePending);
                assert_eq!(marker_after_1, "V2");
                let backup_path = PathBuf::from(fs::read_to_string(dir.join("backup.path")).unwrap());
                assert!(!backup_path.exists(), "post-commit recovery must finish cleaning up backup");
            }
            _ => unreachable!(),
        }

        // Second recover() is stable and NEVER double-swaps!
        let plan2 = engine.recover().unwrap();
        assert!(!plan2.needs_manual_recovery);
        assert_eq!(
            fs::read_to_string(target_app.join("Contents/Resources/marker.txt")).unwrap(),
            marker_after_1,
            "second recover() must NEVER flip installed version at boundary '{boundary}'"
        );
        assert!(slot_path.is_dir());

        let _ = fs::remove_dir_all(&dir);
    }
}

#[test]
#[ignore]
fn r03_install_crash_child_driver() {
    let dir = PathBuf::from(std::env::var("SNAILDOCK_R03_CRASH_DIR").unwrap());
    let boundary = std::env::var("SNAILDOCK_R03_CRASH_BOUNDARY").unwrap();
    let apps_dir = dir.join("Applications");
    fs::create_dir_all(&apps_dir).unwrap();
    let target_app = apps_dir.join("SnailDock.app");

    let (priv_k, pub_k) = generate_ed25519_keypair().unwrap();
    fs::write(dir.join("pub.key"), pub_k).unwrap();
    let trust = TrustRoot::custom_for_channel(
        ReleaseChannel::Stable,
        STABLE_BUNDLE_ID,
        vec![TrustedPublicKey::from_bytes("r03-k1", pub_k)],
        Some("TEAM123456".into()),
        AppleSignaturePolicy::DeveloperIdNotarized,
        "owner/repo",
    )
    .unwrap();
    let adapter = R03Adapter::new();
    let engine = UpdateEngine::open(dir.join("data"), trust, adapter.clone()).unwrap();

    let fx1 = build_fixture(&dir, &adapter, &priv_k, "0.1.6", 10, "V1");
    let fx2 = build_fixture(&dir, &adapter, &priv_k, "0.2.0", 20, "V2");
    copy_dir_recursive(&fx1.app_dir, &target_app).unwrap();
    let v1_tree = compute_bundle_tree_seal(&target_app).unwrap().tree_sha256;

    let src2 = LocalFileSource::new(&fx2.dmg_path, &fx2.envelope_path);
    let cancel = Cancellation::new();
    let cand2 = engine.discover(&src2, &cancel).unwrap().unwrap();
    let verified2 = engine.prepare(&src2, &cand2, "tx-child", &cancel, |_| {}).unwrap();
    fs::write(
        dir.join("slot.path"),
        verified2.app_bundle_path().to_string_lossy().as_bytes(),
    )
    .unwrap();

    let req = InstallRequest {
        tx_id: format!("tx-{boundary}"),
        nonce: "nonce-child".into(),
        verified_release_id: verified2.id(),
        expected_target_tree_sha256: Some(v1_tree),
        expected_new_tree_sha256: Some(fx2.payload.bundle.tree_sha256.clone()),
        recorded_target_path: target_app.clone(),
        channel: ReleaseChannel::Stable,
        mode: InstallMode::SyncWhileShellAlive,
        expected_shell_pid: None,
        expected_shell_pid_start_identity: None,
        expected_helper_sha256: None,
        ready_ack_socket: None,
        silent_relaunch: false,
        created_at_epoch: chrono::Utc::now().timestamp(),
        expires_at_epoch: None,
    };

    match boundary.as_str() {
        "before_swap" => {
            let _ = execute_install_request(
                &req, &verified2, engine.trust(), engine.adapter().as_ref(), engine.journal(),
                Some(InstallFaultPoint::AfterIntentWriteBeforeSwap),
            );
            std::process::exit(99);
        }
        "between_renames" => {
            let _ = execute_install_request(
                &req, &verified2, engine.trust(), engine.adapter().as_ref(), engine.journal(),
                Some(InstallFaultPoint::BetweenNonSwapRenames),
            );
            std::process::exit(99);
        }
        "before_fsync" => {
            let _ = execute_install_request(
                &req, &verified2, engine.trust(), engine.adapter().as_ref(), engine.journal(),
                Some(InstallFaultPoint::AfterSwapBeforeFsync),
            );
            std::process::exit(99);
        }
        "before_sqlite_commit" => {
            let _ = execute_install_request(
                &req, &verified2, engine.trust(), engine.adapter().as_ref(), engine.journal(),
                Some(InstallFaultPoint::AfterSwapBeforeJournalCommit),
            );
            std::process::exit(99);
        }
        "before_backup_cleanup" => {
            let out = execute_install_request(
                &req, &verified2, engine.trust(), engine.adapter().as_ref(), engine.journal(), None,
            ).unwrap();
            let backup = out.backup_path.unwrap();
            fs::write(dir.join("backup.path"), backup.to_string_lossy().as_bytes()).unwrap();
            let _ = verify_and_confirm_boot_ready(
                engine.store(), engine.trust(), engine.adapter().as_ref(), engine.journal(),
                &valid_evidence(&target_app, 20, None, None),
                Some(InstallFaultPoint::AfterJournalCommitBeforeBackupCleanup),
            ).unwrap();
            assert!(backup.is_dir());
            std::process::exit(99);
        }
        other => panic!("unknown boundary {other}"),
    }
}

fn count_target_hidden_install_dirs(target_app: &Path) -> Vec<String> {
    let Some(parent) = target_app.parent() else {
        return Vec::new();
    };
    let app_name = target_app
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("SnailDock.app");
    let prefix = format!(".{app_name}.");
    let mut names: Vec<String> = fs::read_dir(parent)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(&prefix))
        .collect();
    names.sort();
    names
}

fn dir_total_bytes(root: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(root) else {
        return 0;
    };
    if meta.is_file() || meta.file_type().is_symlink() {
        return meta.len();
    }
    let mut sum = 0u64;
    if let Ok(rd) = fs::read_dir(root) {
        for ent in rd.flatten() {
            sum = sum.saturating_add(dir_total_bytes(&ent.path()));
        }
    }
    sum
}

#[test]
fn p0_01_consecutive_unconfirmed_installs_preserve_healthy_baseline_bound_backups_and_converge() {
    let dir = tmp_dir("p0-01-consecutive-backups");
    let apps_dir = dir.join("Applications");
    fs::create_dir_all(&apps_dir).unwrap();
    let target_app = apps_dir.join("SnailDock.app");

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
    let adapter = R03Adapter::new();
    let engine = UpdateEngine::open(dir.join("data"), trust, adapter.clone()).unwrap();
    let cancel = Cancellation::new();

    // Confirmed healthy baseline A (0.1.6 build 10) installed on disk.
    let fx_a = build_fixture(&dir, &adapter, &priv_k, "0.1.6", 10, "A_HEALTHY");
    copy_dir_recursive(&fx_a.app_dir, &target_app).unwrap();
    let tree_a = compute_bundle_tree_seal(&target_app).unwrap().tree_sha256;
    let baseline_apps_bytes = dir_total_bytes(&apps_dir);

    let fx_b = build_fixture(&dir, &adapter, &priv_k, "0.1.7", 20, "B_UNCONFIRMED");
    let fx_c = build_fixture(&dir, &adapter, &priv_k, "0.1.8", 30, "C_UNCONFIRMED");

    let src_b = LocalFileSource::new(&fx_b.dmg_path, &fx_b.envelope_path);
    let cand_b = engine.discover(&src_b, &cancel).unwrap().unwrap();
    let ver_b = engine
        .prepare(&src_b, &cand_b, "tx-prep-b", &cancel, |_| {})
        .unwrap();

    let src_c = LocalFileSource::new(&fx_c.dmg_path, &fx_c.envelope_path);
    let cand_c = engine.discover(&src_c, &cancel).unwrap().unwrap();
    let ver_c = engine
        .prepare(&src_c, &cand_c, "tx-prep-c", &cancel, |_| {})
        .unwrap();

    // 1. Install A -> B (SyncWhileShellAlive), WITHOUT starting a new Shell yet.
    let now = chrono::Utc::now().timestamp();
    let req_b = InstallRequest {
        tx_id: "tx-inst-b".into(),
        nonce: "nonce-b".into(),
        verified_release_id: ver_b.id(),
        expected_target_tree_sha256: Some(tree_a.clone()),
        expected_new_tree_sha256: Some(fx_b.payload.bundle.tree_sha256.clone()),
        recorded_target_path: target_app.clone(),
        channel: ReleaseChannel::Stable,
        mode: InstallMode::SyncWhileShellAlive,
        expected_shell_pid: None,
        expected_shell_pid_start_identity: None,
        expected_helper_sha256: None,
        ready_ack_socket: None,
        silent_relaunch: false,
        created_at_epoch: now,
        expires_at_epoch: Some(now + 300),
    };
    let out_b = execute_install_request(
        &req_b,
        &ver_b,
        engine.trust(),
        engine.adapter().as_ref(),
        engine.journal(),
        None,
    )
    .unwrap();
    assert_eq!(out_b.installed_build, 20);
    assert_eq!(
        fs::read_to_string(target_app.join("Contents/Resources/marker.txt")).unwrap(),
        "B_UNCONFIRMED"
    );
    assert_eq!(count_target_hidden_install_dirs(&target_app).len(), 1);

    // Same-tx re-entry MUST reconcile idempotently without deleting the referenced backup of A!
    let out_b_retry = execute_install_request(
        &req_b,
        &ver_b,
        engine.trust(),
        engine.adapter().as_ref(),
        engine.journal(),
        None,
    )
    .unwrap();
    assert_eq!(out_b_retry.installed_build, 20);
    assert_eq!(count_target_hidden_install_dirs(&target_app).len(), 1);

    // 2. Install B -> C BEFORE B ever boots!
    let req_c = InstallRequest {
        tx_id: "tx-inst-c".into(),
        nonce: "nonce-c".into(),
        verified_release_id: ver_c.id(),
        expected_target_tree_sha256: Some(fx_b.payload.bundle.tree_sha256.clone()),
        expected_new_tree_sha256: Some(fx_c.payload.bundle.tree_sha256.clone()),
        recorded_target_path: target_app.clone(),
        channel: ReleaseChannel::Stable,
        mode: InstallMode::SyncWhileShellAlive,
        expected_shell_pid: None,
        expected_shell_pid_start_identity: None,
        expected_helper_sha256: None,
        ready_ack_socket: None,
        silent_relaunch: false,
        created_at_epoch: now,
        expires_at_epoch: Some(now + 300),
    };
    let out_c = execute_install_request(
        &req_c,
        &ver_c,
        engine.trust(),
        engine.adapter().as_ref(),
        engine.journal(),
        None,
    )
    .unwrap();
    assert_eq!(out_c.installed_build, 30);
    assert_eq!(
        fs::read_to_string(target_app.join("Contents/Resources/marker.txt")).unwrap(),
        "C_UNCONFIRMED"
    );

    // Hidden backup directories MUST stay strictly bounded (<= 1, preserving confirmed healthy A)
    // and `pending_install_json.old_tree_sha256` MUST still point to `tree_a`, NEVER unconfirmed `tree_b`!
    let hidden_after_c = count_target_hidden_install_dirs(&target_app);
    assert_eq!(
        hidden_after_c.len(),
        1,
        "consecutive unconfirmed installs A->B->C must NOT accumulate multiple backup directories: {hidden_after_c:?}"
    );
    let dep_c = engine.journal().load_deployment().unwrap();
    let intent_c: DurableInstallIntent =
        serde_json::from_str(dep_c.pending_install_json.as_deref().unwrap()).unwrap();
    assert_eq!(
        intent_c.old_tree_sha256.as_deref(),
        Some(tree_a.as_str()),
        "pending_install_json.old_tree_sha256 must preserve confirmed healthy A, never unconfirmed B"
    );

    // GC before BootReady must keep target C and any referenced trees intact.
    let _gc = engine.store().gc_unreferenced(engine.journal(), 2).unwrap();
    assert!(engine.open_verified(ver_c.id()).is_ok());

    // If C fails BootReady and rolls back, rollback MUST restore confirmed healthy A (NEVER unconfirmed B)!
    attempt_bounded_rollback_to_backup(
        engine.journal(),
        engine.adapter().as_ref(),
        engine.trust(),
        "tx-inst-c",
        "simulated C startup crash",
    )
    .unwrap();
    assert_eq!(
        fs::read_to_string(target_app.join("Contents/Resources/marker.txt")).unwrap(),
        "A_HEALTHY",
        "LKG rollback after A->B->C must restore confirmed healthy A, never unconfirmed B"
    );
    assert_eq!(
        compute_bundle_tree_seal(&target_app).unwrap().tree_sha256,
        tree_a
    );
    assert!(
        count_target_hidden_install_dirs(&target_app).is_empty(),
        "rollback to A must leave zero leftover sibling backup dirs"
    );
    assert_eq!(dir_total_bytes(&apps_dir), baseline_apps_bytes);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn p0_01_fault_boundaries_double_recover_orphan_doctor_and_100_round_backup_convergence() {
    let dir = tmp_dir("p0-01-faults-and-100");
    let apps_dir = dir.join("Applications");
    fs::create_dir_all(&apps_dir).unwrap();
    let target_app = apps_dir.join("SnailDock.app");

    let (priv_k, pub_k) = generate_ed25519_keypair().unwrap();
    let make_trust = || {
        TrustRoot::custom_for_channel(
            ReleaseChannel::Stable,
            STABLE_BUNDLE_ID,
            vec![TrustedPublicKey::from_bytes("r03-k1", pub_k)],
            Some("TEAM123456".into()),
            AppleSignaturePolicy::DeveloperIdNotarized,
            "owner/repo",
        )
        .unwrap()
    };
    let adapter = R03Adapter::new();
    let cancel = Cancellation::new();

    let fx_a = build_fixture(&dir, &adapter, &priv_k, "0.1.6", 1, "BASELINE_A");
    copy_dir_recursive(&fx_a.app_dir, &target_app).unwrap();
    let tree_a = compute_bundle_tree_seal(&target_app).unwrap().tree_sha256;

    // Historical orphan sibling directory MUST NEVER be deleted automatically, and MUST appear in doctor!
    let historical_orphan = apps_dir.join(".SnailDock.app.backup-historical-orphan");
    fs::create_dir_all(&historical_orphan).unwrap();
    fs::write(historical_orphan.join("note.txt"), b"historical-user-orphan").unwrap();

    let data_dir = dir.join("data");
    let fx_b = build_fixture(&dir, &adapter, &priv_k, "0.1.7", 2, "CAND_B");
    let fx_c = build_fixture(&dir, &adapter, &priv_k, "0.1.8", 3, "CAND_C");
    let fx_d = build_fixture(&dir, &adapter, &priv_k, "0.1.9", 4, "CAND_D");

    let (id_b, id_c, id_d) = {
        let engine = UpdateEngine::open(&data_dir, make_trust(), adapter.clone()).unwrap();
        let sb = LocalFileSource::new(&fx_b.dmg_path, &fx_b.envelope_path);
        let cb = engine.discover(&sb, &cancel).unwrap().unwrap();
        let vb = engine.prepare(&sb, &cb, "tx-p-b", &cancel, |_| {}).unwrap();

        let sc = LocalFileSource::new(&fx_c.dmg_path, &fx_c.envelope_path);
        let cc = engine.discover(&sc, &cancel).unwrap().unwrap();
        let vc = engine.prepare(&sc, &cc, "tx-p-c", &cancel, |_| {}).unwrap();

        let sd = LocalFileSource::new(&fx_d.dmg_path, &fx_d.envelope_path);
        let cd = engine.discover(&sd, &cancel).unwrap().unwrap();
        let vd = engine.prepare(&sd, &cd, "tx-p-d", &cancel, |_| {}).unwrap();

        // Install A -> B with AfterSwapBeforeJournalCommit fault, then re-enter SAME tx_id!
        let now = chrono::Utc::now().timestamp();
        let req_b = InstallRequest {
            tx_id: "tx-b".into(),
            nonce: "SUPER_SECRET_NONCE_B".into(),
            verified_release_id: vb.id(),
            expected_target_tree_sha256: Some(tree_a.clone()),
            expected_new_tree_sha256: Some(fx_b.payload.bundle.tree_sha256.clone()),
            recorded_target_path: target_app.clone(),
            channel: ReleaseChannel::Stable,
            mode: InstallMode::SyncWhileShellAlive,
            expected_shell_pid: None,
            expected_shell_pid_start_identity: None,
            expected_helper_sha256: None,
            ready_ack_socket: None,
            silent_relaunch: false,
            created_at_epoch: now,
            expires_at_epoch: Some(now + 300),
        };
        assert!(execute_install_request(
            &req_b,
            &vb,
            engine.trust(),
            engine.adapter().as_ref(),
            engine.journal(),
            Some(InstallFaultPoint::AfterSwapBeforeJournalCommit),
        )
        .is_err());
        // Same-tx re-entry reconciles first without deleting A's backup!
        let out_b = execute_install_request(
            &req_b,
            &vb,
            engine.trust(),
            engine.adapter().as_ref(),
            engine.journal(),
            None,
        )
        .unwrap();
        assert_eq!(out_b.installed_build, 2);
        (vb.id(), vc.id(), vd.id())
    };

    // Boundary 1: B unconfirmed -> reopen ledger & recover() twice!
    {
        let engine = UpdateEngine::open(&data_dir, make_trust(), adapter.clone()).unwrap();
        let p1 = engine.recover().unwrap();
        let p2 = engine.recover().unwrap();
        assert!(!p1.needs_manual_recovery && !p2.needs_manual_recovery);
        assert_eq!(
            p1.install_reconciliation,
            InstallReconciliation::ConfirmedInstalled {
                tx_id: "tx-b".into(),
                release_id: id_b,
            }
        );
        assert_eq!(p2.install_reconciliation, p1.install_reconciliation);
        assert_eq!(
            fs::read_to_string(target_app.join("Contents/Resources/marker.txt")).unwrap(),
            "CAND_B"
        );
    }

    // Boundary 2a: B -> C crashes AfterIntentWriteBeforeSwap -> reopen & recover() twice!
    {
        let engine = UpdateEngine::open(&data_dir, make_trust(), adapter.clone()).unwrap();
        let vc = engine.open_verified(id_c).unwrap();
        let now = chrono::Utc::now().timestamp();
        let req_c = InstallRequest {
            tx_id: "tx-c-before-swap".into(),
            nonce: "SUPER_SECRET_NONCE_C1".into(),
            verified_release_id: vc.id(),
            expected_target_tree_sha256: Some(fx_b.payload.bundle.tree_sha256.clone()),
            expected_new_tree_sha256: Some(fx_c.payload.bundle.tree_sha256.clone()),
            recorded_target_path: target_app.clone(),
            channel: ReleaseChannel::Stable,
            mode: InstallMode::SyncWhileShellAlive,
            expected_shell_pid: None,
            expected_shell_pid_start_identity: None,
            expected_helper_sha256: None,
            ready_ack_socket: None,
            silent_relaunch: false,
            created_at_epoch: now,
            expires_at_epoch: Some(now + 300),
        };
        assert!(execute_install_request(
            &req_c,
            &vc,
            engine.trust(),
            engine.adapter().as_ref(),
            engine.journal(),
            Some(InstallFaultPoint::AfterIntentWriteBeforeSwap),
        )
        .is_err());
    }
    {
        let engine = UpdateEngine::open(&data_dir, make_trust(), adapter.clone()).unwrap();
        let p1 = engine.recover().unwrap();
        let p2 = engine.recover().unwrap();
        assert_eq!(
            p1.install_reconciliation,
            InstallReconciliation::CleanedUnusedStaging {
                tx_id: "tx-c-before-swap".into(),
            }
        );
        assert_eq!(
            p2.install_reconciliation,
            InstallReconciliation::ConfirmedInstalled {
                tx_id: "tx-b".into(),
                release_id: id_b,
            }
        );
        // Active backup count (excluding the untouched historical orphan) is STILL 1 (holding A)!
        let diag =
            snaildock_update::inspect_target_install_artifacts(&target_app, engine.journal())
                .unwrap();
        assert_eq!(diag.tracked_count, 1);
        assert_eq!(diag.orphan_count, 1);
        assert!(historical_orphan.is_dir());
    }

    // Boundary 2b: B -> C crashes BetweenNonSwapRenames (`target` missing) -> reopen & recover() twice
    // restores confirmed healthy baseline A directly without double-swapping!
    {
        let engine = UpdateEngine::open(&data_dir, make_trust(), adapter.clone()).unwrap();
        let vc = engine.open_verified(id_c).unwrap();
        let now = chrono::Utc::now().timestamp();
        let req_c = InstallRequest {
            tx_id: "tx-c-between-renames".into(),
            nonce: "SUPER_SECRET_NONCE_C2".into(),
            verified_release_id: vc.id(),
            expected_target_tree_sha256: Some(fx_b.payload.bundle.tree_sha256.clone()),
            expected_new_tree_sha256: Some(fx_c.payload.bundle.tree_sha256.clone()),
            recorded_target_path: target_app.clone(),
            channel: ReleaseChannel::Stable,
            mode: InstallMode::SyncWhileShellAlive,
            expected_shell_pid: None,
            expected_shell_pid_start_identity: None,
            expected_helper_sha256: None,
            ready_ack_socket: None,
            silent_relaunch: false,
            created_at_epoch: now,
            expires_at_epoch: Some(now + 300),
        };
        assert!(execute_install_request(
            &req_c,
            &vc,
            engine.trust(),
            engine.adapter().as_ref(),
            engine.journal(),
            Some(InstallFaultPoint::BetweenNonSwapRenames),
        )
        .is_err());
        assert!(!target_app.exists(), "target missing mid-non-swap rename");
    }
    {
        let engine = UpdateEngine::open(&data_dir, make_trust(), adapter.clone()).unwrap();
        let p1 = engine.recover().unwrap();
        let p2 = engine.recover().unwrap();
        assert!(matches!(
            p1.install_reconciliation,
            InstallReconciliation::RestoredOldBackup { .. }
        ));
        assert_eq!(p2.install_reconciliation, InstallReconciliation::NonePending);
        assert_eq!(
            fs::read_to_string(target_app.join("Contents/Resources/marker.txt")).unwrap(),
            "BASELINE_A"
        );
    }

    // Boundary 3 & 4: Consecutive A -> C -> D, doctor redaction + orphan check, BootReady confirm
    // with cleanup interrupted (`DuringBackupCleanup`), then reopen & recover() twice converges!
    {
        let engine = UpdateEngine::open(&data_dir, make_trust(), adapter.clone()).unwrap();
        let vc = engine.open_verified(id_c).unwrap();
        let vd = engine.open_verified(id_d).unwrap();
        let now = chrono::Utc::now().timestamp();
        execute_install_request(
            &InstallRequest {
                tx_id: "tx-c-ok".into(),
                nonce: "SUPER_SECRET_NONCE_C3".into(),
                verified_release_id: vc.id(),
                expected_target_tree_sha256: Some(tree_a.clone()),
                expected_new_tree_sha256: Some(fx_c.payload.bundle.tree_sha256.clone()),
                recorded_target_path: target_app.clone(),
                channel: ReleaseChannel::Stable,
                mode: InstallMode::SyncWhileShellAlive,
                expected_shell_pid: None,
                expected_shell_pid_start_identity: None,
                expected_helper_sha256: None,
                ready_ack_socket: None,
                silent_relaunch: false,
                created_at_epoch: now,
                expires_at_epoch: Some(now + 300),
            },
            &vc,
            engine.trust(),
            engine.adapter().as_ref(),
            engine.journal(),
            None,
        )
        .unwrap();
        execute_install_request(
            &InstallRequest {
                tx_id: "tx-d-ok".into(),
                nonce: "SUPER_SECRET_NONCE_D1".into(),
                verified_release_id: vd.id(),
                expected_target_tree_sha256: Some(fx_c.payload.bundle.tree_sha256.clone()),
                expected_new_tree_sha256: Some(fx_d.payload.bundle.tree_sha256.clone()),
                recorded_target_path: target_app.clone(),
                channel: ReleaseChannel::Stable,
                mode: InstallMode::SyncWhileShellAlive,
                expected_shell_pid: None,
                expected_shell_pid_start_identity: None,
                expected_helper_sha256: None,
                ready_ack_socket: None,
                silent_relaunch: false,
                created_at_epoch: now,
                expires_at_epoch: Some(now + 300),
            },
            &vd,
            engine.trust(),
            engine.adapter().as_ref(),
            engine.journal(),
            None,
        )
        .unwrap();

        // Check doctor_report: redacts ALL nonces (including replaced_unconfirmed.nonce) & diagnoses orphan!
        let doc = engine
            .doctor_report(Some(&target_app), &snaildock_update::UpdateProxy::System, false)
            .unwrap();
        let doc_raw = serde_json::to_string(&doc).unwrap();
        assert!(!doc_raw.contains("SUPER_SECRET_NONCE_C3"));
        assert!(!doc_raw.contains("SUPER_SECRET_NONCE_D1"));
        assert_eq!(doc["install_artifacts"]["tracked_count"].as_u64(), Some(1));
        assert_eq!(doc["install_artifacts"]["orphan_count"].as_u64(), Some(1));

        // Restart crash before BootReady (worker_first_frame_ok=false) -> rejected, backup retained!
        let mut bad_ev = valid_evidence(&target_app, 4, None, None);
        bad_ev.worker_first_frame_ok = false;
        assert!(verify_and_confirm_boot_ready(
            engine.store(),
            engine.trust(),
            engine.adapter().as_ref(),
            engine.journal(),
            &bad_ev,
            None,
        )
        .is_err());
        assert!(engine.journal().load_boot_receipt("tx-d-ok").unwrap().is_none());

        // Now confirm BootReady with DuringBackupCleanup fault!
        let ok_ev = valid_evidence(&target_app, 4, None, None);
        let br = verify_and_confirm_boot_ready(
            engine.store(),
            engine.trust(),
            engine.adapter().as_ref(),
            engine.journal(),
            &ok_ev,
            Some(InstallFaultPoint::DuringBackupCleanup),
        )
        .unwrap();
        assert!(matches!(
            br,
            BootReadyOutcome::Confirmed {
                cleanup_pending: true,
                ..
            }
        ));
    }
    // Reopen ledger & recover() twice: finishes backup cleanup, keeps D installed, preserves historical orphan!
    {
        let engine = UpdateEngine::open(&data_dir, make_trust(), adapter.clone()).unwrap();
        let p1 = engine.recover().unwrap();
        let p2 = engine.recover().unwrap();
        assert_eq!(p1.install_reconciliation, InstallReconciliation::NonePending);
        assert_eq!(p2.install_reconciliation, InstallReconciliation::NonePending);
        assert!(engine.journal().load_deployment().unwrap().pending_install_json.is_none());
        assert!(engine.journal().load_boot_receipt("tx-d-ok").unwrap().is_some());
        let diag =
            snaildock_update::inspect_target_install_artifacts(&target_app, engine.journal())
                .unwrap();
        assert_eq!(diag.tracked_count, 0);
        assert_eq!(diag.orphan_count, 1);
        assert!(historical_orphan.is_dir(), "historical orphan MUST NOT be deleted");
    }

    // Remove test orphan before running 100-round consecutive unconfirmed install convergence check!
    fs::remove_dir_all(&historical_orphan).unwrap();
    let bytes_before_100 = dir_total_bytes(&apps_dir);
    let mut max_hidden_during_100 = 0usize;
    let mut last_build = 0u64;
    let mut prev_tree = compute_bundle_tree_seal(&target_app).unwrap().tree_sha256;
    let baseline_d_tree = prev_tree.clone();
    {
        let engine = UpdateEngine::open(&data_dir, make_trust(), adapter.clone()).unwrap();
        for round in 1..=100u64 {
            let build = 10 + round;
            let fx = build_fixture(
                &dir,
                &adapter,
                &priv_k,
                "0.2.0",
                build,
                &format!("R100_{round:03}"),
            );
            let src = LocalFileSource::new(&fx.dmg_path, &fx.envelope_path);
            let cand = engine.discover(&src, &cancel).unwrap().unwrap();
            let ver = engine
                .prepare(&src, &cand, &format!("tx-prep-100-{round}"), &cancel, |_| {})
                .unwrap();
            let now = chrono::Utc::now().timestamp();
            let req = InstallRequest {
                tx_id: format!("tx-inst-100-{round}"),
                nonce: format!("nonce-100-{round}"),
                verified_release_id: ver.id(),
                expected_target_tree_sha256: Some(prev_tree.clone()),
                expected_new_tree_sha256: Some(fx.payload.bundle.tree_sha256.clone()),
                recorded_target_path: target_app.clone(),
                channel: ReleaseChannel::Stable,
                mode: InstallMode::SyncWhileShellAlive,
                expected_shell_pid: None,
                expected_shell_pid_start_identity: None,
                expected_helper_sha256: None,
                ready_ack_socket: None,
                silent_relaunch: false,
                created_at_epoch: now,
                expires_at_epoch: Some(now + 300),
            };
            execute_install_request(
                &req,
                &ver,
                engine.trust(),
                engine.adapter().as_ref(),
                engine.journal(),
                None,
            )
            .unwrap();
            prev_tree = fx.payload.bundle.tree_sha256.clone();
            last_build = build;

            let hidden = count_target_hidden_install_dirs(&target_app);
            max_hidden_during_100 = max_hidden_during_100.max(hidden.len());
            assert_eq!(
                hidden.len(),
                1,
                "round {round}: hidden backup dir count must stay at 1, got {hidden:?}"
            );
            let dep_r = engine.journal().load_deployment().unwrap();
            let intent_r: DurableInstallIntent =
                serde_json::from_str(dep_r.pending_install_json.as_deref().unwrap()).unwrap();
            assert_eq!(
                intent_r.old_tree_sha256.as_deref(),
                Some(baseline_d_tree.as_str()),
                "round {round}: baseline tree must remain D (build 4), never intermediate unconfirmed builds"
            );
            // Clean temporary fixture inputs (`fx.app_dir` / `fx.dmg_path`) so `/tmp` stays lean.
            let _ = fs::remove_dir_all(&fx.app_dir);
            let _ = fs::remove_file(&fx.dmg_path);
            let _ = fs::remove_file(&fx.envelope_path);
            let _ = engine.store().gc_unreferenced(engine.journal(), 2).unwrap();
        }

        let bytes_during_pending = dir_total_bytes(&apps_dir);
        // Confirm BootReady on round 100!
        let ev100 = valid_evidence(&target_app, last_build, None, None);
        let br100 = verify_and_confirm_boot_ready(
            engine.store(),
            engine.trust(),
            engine.adapter().as_ref(),
            engine.journal(),
            &ev100,
            None,
        )
        .unwrap();
        assert!(matches!(
            br100,
            BootReadyOutcome::Confirmed {
                cleanup_pending: false,
                ..
            }
        ));
        let _ = engine.store().gc_unreferenced(engine.journal(), 2).unwrap();
        let bytes_after_confirm = dir_total_bytes(&apps_dir);
        assert_eq!(max_hidden_during_100, 1);
        assert!(count_target_hidden_install_dirs(&target_app).is_empty());
        assert!(engine.journal().load_deployment().unwrap().pending_install_json.is_none());
        eprintln!(
            "[P0-01 100-round install convergence] max_backups={max_hidden_during_100}, apps_bytes_before={bytes_before_100}, apps_bytes_with_1_backup={bytes_during_pending}, apps_bytes_after_confirm={bytes_after_confirm}, delta_after_confirm={}B",
            bytes_after_confirm as i64 - bytes_before_100 as i64
        );
    }

    let _ = fs::remove_dir_all(&dir);
}
