//! Stage 03 Verification Suite: 3-Component Contract (`app / muxd / hook`), 5-Outcome Planner,
//! Separate `App` & `muxd` Functional Fingerprints, and Unified Installer (`A2`, `A3`, `B3`, `B5`).

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use base64::Engine as _;
use parking_lot::Mutex;
use snaildock_domain::{build_component_release_info, ComponentReleaseInfo};
use snaildock_update::{
    attempt_bounded_rollback_to_backup, compute_bundle_tree_seal, current_pid_start_identity,
    execute_install_request, extract_app_code_fingerprint,
    extract_muxd_code_fingerprint, generate_ed25519_keypair, inspect_target_install_artifacts,
    reconcile_interrupted_install, sha256_file_hex, sign_release_payload,
    verify_and_confirm_boot_ready, verify_bundle_structure_and_components, ActivationPlan,
    ActivityInventory, AppleSignaturePolicy, ArchiveSpec, BootReadyOutcome,
    BootVerificationEvidence, BundleAdapter, BundleSpec, BundleVerificationReport, Cancellation,
    ComponentId, ComponentSpec, DiskInventory, ErrorStage, InstallFaultPoint,
    InstallReconciliation, InstallRequest, InstalledBundleCheck, LiveComponentInventory,
    LocalFileSource, MuxdProbeState, PlanOptions, ProtocolRange, ReleaseChannel, ReleasePayload,
    RuntimeInventory, TrustRoot, TrustedPublicKey, UpdateEngine, UpdateError, UpdateErrorCode,
    UpdateResult, ENVELOPE_FORMAT_V2, PRODUCT_NAME, STABLE_BUNDLE_ID, UPDATE_ENGINE_SCHEMA_V2,
    UPDATE_LEDGER_SUBDIR,
};

fn tmp_dir(tag: &str) -> PathBuf {
    static SEQ: AtomicUsize = AtomicUsize::new(1);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "snaildock-stage03-{tag}-{}-{n}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn copy_tree(src: &Path, dst: &Path) -> UpdateResult<()> {
    fs::create_dir_all(dst).map_err(|e| {
        UpdateError::with_source(ErrorStage::Stage, UpdateErrorCode::DiskInstallFailed, "mkdir", e)
    })?;
    for ent in fs::read_dir(src).map_err(|e| {
        UpdateError::with_source(ErrorStage::Stage, UpdateErrorCode::DiskInstallFailed, "readdir", e)
    })? {
        let ent = ent.unwrap();
        let sp = ent.path();
        let dp = dst.join(ent.file_name());
        if sp.is_dir() {
            copy_tree(&sp, &dp)?;
        } else {
            fs::copy(&sp, &dp).unwrap();
            let _ = fs::set_permissions(&dp, fs::metadata(&sp).unwrap().permissions());
        }
    }
    Ok(())
}

struct Stage03Adapter {
    dmgs: Mutex<BTreeMap<String, PathBuf>>,
}

impl Stage03Adapter {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            dmgs: Mutex::new(BTreeMap::new()),
        })
    }

    fn register(&self, dmg_sha: &str, app_dir: PathBuf) {
        self.dmgs.lock().insert(dmg_sha.to_string(), app_dir);
    }
}

impl BundleAdapter for Stage03Adapter {
    fn extract_app_from_dmg(
        &self,
        verified_dmg: &Path,
        _expected_app_name: &str,
        dest_app_dir: &Path,
    ) -> UpdateResult<()> {
        let sha = sha256_file_hex(verified_dmg)?;
        let src = self.dmgs.lock().get(&sha).cloned().ok_or_else(|| {
            UpdateError::new(
                ErrorStage::Extract,
                UpdateErrorCode::ArchiveInvalid,
                format!("unknown fixture dmg {sha}"),
            )
        })?;
        copy_tree(&src, dest_app_dir)
    }

    fn verify_staged_bundle(
        &self,
        app_bundle: &Path,
        payload: &ReleasePayload,
        trust: &TrustRoot,
    ) -> UpdateResult<BundleVerificationReport> {
        verify_bundle_structure_and_components(app_bundle, payload)?;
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
            notarization_status: "stage03_verified".into(),
            tree_seal: seal,
        })
    }

    fn inspect_installed_bundle(
        &self,
        app_bundle: &Path,
        trust: &TrustRoot,
    ) -> UpdateResult<InstalledBundleCheck> {
        let plist = snaildock_update::read_bundle_plist_meta(app_bundle)?;
        for cid in ComponentId::ALL {
            if !app_bundle.join(cid.bundle_rel_path()).is_file() {
                return Err(UpdateError::new(
                    ErrorStage::Verify,
                    UpdateErrorCode::ComponentMissing,
                    format!("missing {}", cid.bundle_rel_path()),
                ));
            }
        }
        let seal = compute_bundle_tree_seal(app_bundle)?;
        Ok(InstalledBundleCheck {
            bundle_id: plist.bundle_id,
            version: plist.short_version,
            build: plist.build_number,
            team_id: trust.apple_team_id.clone(),
            tree_seal: seal,
        })
    }

    fn copy_verified_bundle(&self, src_app: &Path, dst_app: &Path) -> UpdateResult<()> {
        if dst_app.exists() {
            let _ = fs::remove_dir_all(dst_app);
        }
        copy_tree(src_app, dst_app)
    }

    fn probe_component_release_info(
        &self,
        _: &Path,
        _: &Path,
    ) -> UpdateResult<ComponentReleaseInfo> {
        Ok(build_component_release_info(
            "app",
            &[("control", (1, 1)), ("mux", (1, 1))],
            None,
            Some((1, 1)),
            Some(1),
            None,
            None,
        ))
    }
}

fn write_bundle_plist(
    bundle_dir: &Path,
    bundle_id: &str,
    exec_name: &str,
    ver: &str,
    build: u64,
    bg: bool,
) {
    let contents = bundle_dir.join("Contents");
    fs::create_dir_all(&contents).unwrap();
    let bg_xml = if bg {
        "  <key>LSBackgroundOnly</key>\n  <true/>\n"
    } else {
        ""
    };
    let xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <plist version=\"1.0\">\n<dict>\n\
           <key>CFBundleIdentifier</key>\n  <string>{bundle_id}</string>\n\
           <key>CFBundleExecutable</key>\n  <string>{exec_name}</string>\n\
           <key>CFBundleShortVersionString</key>\n  <string>{ver}</string>\n\
           <key>CFBundleVersion</key>\n  <string>{build}</string>\n\
           <key>LSMinimumSystemVersion</key>\n  <string>13.0</string>\n\
         {bg_xml}</dict>\n</plist>\n"
    );
    fs::write(contents.join("Info.plist"), xml).unwrap();
}

#[allow(clippy::too_many_arguments)]
fn build_3comp_fixture(
    root: &Path,
    adapter: &Stage03Adapter,
    build: u64,
    app_code_fp: Option<&str>,
    muxd_code_fp: Option<&str>,
    mux_proto: ProtocolRange,
    key_id: &str,
    pkcs8: &[u8],
) -> (PathBuf, PathBuf, PathBuf, ReleasePayload) {
    let sub = root.join(format!("b{build}"));
    let app = sub.join("SnailDock.app");
    fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
    fs::create_dir_all(app.join("Contents/Helpers/SnailDockMuxd.app/Contents/MacOS")).unwrap();
    write_bundle_plist(&app, STABLE_BUNDLE_ID, "snaildock", "0.2.0", build, false);
    write_bundle_plist(
        &app.join("Contents/Helpers/SnailDockMuxd.app"),
        &format!("{STABLE_BUNDLE_ID}.muxd"),
        "snaildock-muxd",
        "0.2.0",
        build,
        true,
    );

    let app_body = match app_code_fp {
        Some(fp) => format!("app-bin-b{build} @@SNAILDOCK_APP_CODE_FP_V2:{fp}@@"),
        None => format!("app-bin-no-fp-b{build}"),
    };
    let mux_body = match muxd_code_fp {
        Some(fp) => format!("muxd-bin-b{build} @@SNAILDOCK_MUXD_CODE_FP_V2:{fp}@@"),
        None => format!("muxd-bin-no-fp-b{build}"),
    };
    let hook_body = format!("hook-bin-b{build}");

    for (cid, bytes) in [
        (ComponentId::App, app_body.as_bytes()),
        (ComponentId::Muxd, mux_body.as_bytes()),
        (ComponentId::Hook, hook_body.as_bytes()),
    ] {
        let p = app.join(cid.bundle_rel_path());
        fs::write(&p, bytes).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    }

    let seal = compute_bundle_tree_seal(&app).unwrap();
    let dmg_path = sub.join(format!("SnailDock-0.2.0-{build}-macos-arm64.dmg"));
    fs::write(&dmg_path, format!("stage03-dmg-b{build}-{}", seal.tree_sha256)).unwrap();
    let dmg_sha = sha256_file_hex(&dmg_path).unwrap();
    let dmg_size = fs::metadata(&dmg_path).unwrap().len();
    adapter.register(&dmg_sha, app.clone());

    let mut components = Vec::new();
    for cid in ComponentId::ALL {
        let p = app.join(cid.bundle_rel_path());
        let mut protocols = BTreeMap::new();
        match cid {
            ComponentId::App => {
                protocols.insert("control".into(), ProtocolRange(1, 1));
                protocols.insert("mux".into(), mux_proto);
            }
            ComponentId::Muxd => {
                protocols.insert("mux".into(), mux_proto);
            }
            ComponentId::Hook => {
                protocols.insert("hook".into(), ProtocolRange(1, 1));
            }
        }
        components.push(ComponentSpec {
            id: cid,
            path: cid.bundle_rel_path().into(),
            sha256: sha256_file_hex(&p).unwrap(),
            size: fs::metadata(&p).unwrap().len(),
            code_id: cid.expected_code_id(STABLE_BUNDLE_ID),
            build_id: format!("b{build}"),
            protocols,
            handoff_read: (cid == ComponentId::App).then_some(ProtocolRange(1, 1)),
            handoff_write: (cid == ComponentId::App).then_some(1),
        });
    }

    let payload = ReleasePayload {
        schema: UPDATE_ENGINE_SCHEMA_V2,
        product: PRODUCT_NAME.into(),
        bundle_id: STABLE_BUNDLE_ID.into(),
        channel: ReleaseChannel::Stable,
        platform: "macos".into(),
        arch: "arm64".into(),
        version: "0.2.0".into(),
        build,
        release_tag: format!("v0.2.0-b{build}"),
        commit: format!("commit{build}"),
        published_at: "2026-12-29T00:00:00Z".into(),
        key_id: key_id.into(),
        min_macos: "13.0".into(),
        min_update_engine_schema: UPDATE_ENGINE_SCHEMA_V2,
        apple_team_id: "TEAMSTAGE3".into(),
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
    let (env, raw_env) = sign_release_payload(pkcs8, key_id, &payload).unwrap();
    assert_eq!(env.format, ENVELOPE_FORMAT_V2);
    let env_path = sub.join("snaildock-release.json");
    fs::write(&env_path, raw_env).unwrap();
    (app, dmg_path, env_path, payload)
}

#[test]
fn stage03_contract_rejects_legacy_5comp_and_v1_before_staging_with_zero_disk_mutation() {
    let dir = tmp_dir("a2-reject");
    let data_dir = dir.join("data");
    let target_app = dir.join("Applications/SnailDock.app");
    fs::create_dir_all(target_app.parent().unwrap()).unwrap();

    let (pkcs8, pub_bytes) = generate_ed25519_keypair().unwrap();
    let key_id = "release-2026";
    let trust = TrustRoot::custom_for_channel(
        ReleaseChannel::Stable,
        STABLE_BUNDLE_ID,
        vec![TrustedPublicKey::from_bytes(key_id, pub_bytes)],
        Some("TEAMSTAGE3".into()),
        AppleSignaturePolicy::DeveloperIdLocal,
        "owner/repo",
    )
    .unwrap();
    let adapter = Stage03Adapter::new();
    let fp_a = "11".repeat(32);
    let fp_m = "22".repeat(32);

    let (b10_app, _b10_dmg, _b10_env, b10_payload) = build_3comp_fixture(
        &dir,
        &adapter,
        10,
        Some(&fp_a),
        Some(&fp_m),
        ProtocolRange(1, 1),
        key_id,
        &pkcs8,
    );
    copy_tree(&b10_app, &target_app).unwrap();
    let baseline_tree = compute_bundle_tree_seal(&target_app).unwrap().tree_sha256;

    let engine = UpdateEngine::open(&data_dir, trust.clone(), adapter.clone()).unwrap();
    // Independent v2 ledger directory (`update-v2`), never touching legacy `update/`.
    assert!(data_dir.join(UPDATE_LEDGER_SUBDIR).is_dir());
    assert!(!data_dir.join("update").exists());

    // 1. Legacy v1 envelope format is rejected BEFORE staging!
    let v1_env = serde_json::json!({
        "format": "snaildock-release-envelope-v1",
        "payload_b64": base64::engine::general_purpose::STANDARD.encode(b"{}"),
        "signature": {
            "key_id": key_id,
            "algorithm": "ed25519",
            "value_b64": base64::engine::general_purpose::STANDARD.encode([0u8; 64]),
        }
    });
    let v1_env_path = dir.join("legacy-v1.json");
    let dummy_dmg = dir.join("legacy.dmg");
    fs::write(&v1_env_path, serde_json::to_vec(&v1_env).unwrap()).unwrap();
    fs::write(&dummy_dmg, b"legacy-dmg").unwrap();
    let err_v1 = engine
        .discover(
            &LocalFileSource::new(&dummy_dmg, &v1_env_path),
            &Cancellation::new(),
        )
        .unwrap_err();
    assert_eq!(err_v1.code, UpdateErrorCode::SchemaUnsupported);

    // 2. Signed v2 envelope carrying a 5-component (`shell/ui_worker/muxd/cored/hook`) JSON payload
    //    is rejected BEFORE staging and leaves `target_app` and `releases/` completely untouched!
    let mut five_comp_json = serde_json::to_value(&b10_payload).unwrap();
    five_comp_json["build"] = serde_json::json!(11);
    five_comp_json["bundle"]["components"] = serde_json::json!([
        {"id": "shell", "path": "Contents/MacOS/snaildock", "sha256": "aa".repeat(32), "size": 10, "code_id": STABLE_BUNDLE_ID, "build_id": "b11", "protocols": {"control": [1, 1]}},
        {"id": "ui_worker", "path": "Contents/Helpers/snaildock-ui-worker", "sha256": "bb".repeat(32), "size": 10, "code_id": format!("{STABLE_BUNDLE_ID}.worker"), "build_id": "b11", "protocols": {"surface": [1, 1]}},
        {"id": "muxd", "path": "Contents/Helpers/SnailDockMuxd.app/Contents/MacOS/snaildock-muxd", "sha256": "cc".repeat(32), "size": 10, "code_id": format!("{STABLE_BUNDLE_ID}.muxd"), "build_id": "b11", "protocols": {"mux": [1, 1]}},
        {"id": "cored", "path": "Contents/Helpers/SnailDockCored.app/Contents/MacOS/snaildock-cored", "sha256": "dd".repeat(32), "size": 10, "code_id": format!("{STABLE_BUNDLE_ID}.cored"), "build_id": "b11", "protocols": {"cored": [1, 1]}},
        {"id": "hook", "path": "Contents/MacOS/snaildock-hook", "sha256": "ee".repeat(32), "size": 10, "code_id": format!("{STABLE_BUNDLE_ID}.hook"), "build_id": "b11", "protocols": {"hook": [1, 1]}}
    ]);
    let raw_5comp = serde_json::to_vec(&five_comp_json).unwrap();
    let kp = ring::signature::Ed25519KeyPair::from_pkcs8(&pkcs8).unwrap();
    let sig = kp.sign(&snaildock_update::build_signing_input(&raw_5comp));
    let signed_5comp_env = serde_json::json!({
        "format": ENVELOPE_FORMAT_V2,
        "payload_b64": base64::engine::general_purpose::STANDARD.encode(&raw_5comp),
        "signature": {
            "key_id": key_id,
            "algorithm": "ed25519",
            "value_b64": base64::engine::general_purpose::STANDARD.encode(sig.as_ref()),
        }
    });
    let five_env_path = dir.join("five-comp.json");
    fs::write(&five_env_path, serde_json::to_vec(&signed_5comp_env).unwrap()).unwrap();
    let err_5comp = engine
        .discover(
            &LocalFileSource::new(&dummy_dmg, &five_env_path),
            &Cancellation::new(),
        )
        .unwrap_err();
    assert_eq!(err_5comp.code, UpdateErrorCode::InvalidEnvelope);
    assert_eq!(
        fs::read_dir(engine.store().releases_dir()).unwrap().count(),
        0,
        "rejected 5-component package must never enter ReleaseStore"
    );
    assert_eq!(
        compute_bundle_tree_seal(&target_app).unwrap().tree_sha256,
        baseline_tree,
        "target_app on disk must remain 100% unchanged"
    );

    // 3. Bundle directory containing forbidden legacy `snaildock-ui-worker` or `SnailDockCored.app`
    //    is rejected by `verify_bundle_structure_and_components`.
    let polluted_app = dir.join("Polluted.app");
    copy_tree(&b10_app, &polluted_app).unwrap();
    fs::write(
        polluted_app.join("Contents/Helpers/snaildock-ui-worker"),
        b"legacy-worker",
    )
    .unwrap();
    let err_polluted =
        verify_bundle_structure_and_components(&polluted_app, &b10_payload).unwrap_err();
    assert_eq!(err_polluted.code, UpdateErrorCode::BundleLayoutInvalid);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn stage03_planner_five_outcomes_muxd_probe_failed_and_dual_fingerprints() {
    let dir = tmp_dir("a3-b5-plan");
    let data_dir = dir.join("data");
    let (pkcs8, pub_bytes) = generate_ed25519_keypair().unwrap();
    let key_id = "release-2026";
    let trust = TrustRoot::custom_for_channel(
        ReleaseChannel::Stable,
        STABLE_BUNDLE_ID,
        vec![TrustedPublicKey::from_bytes(key_id, pub_bytes)],
        Some("TEAMSTAGE3".into()),
        AppleSignaturePolicy::DeveloperIdLocal,
        "owner/repo",
    )
    .unwrap();
    let adapter = Stage03Adapter::new();

    let app_fp_v1 = "a1".repeat(32);
    let app_fp_v2 = "a2".repeat(32);
    let mux_fp_v1 = "c1".repeat(32);
    let mux_fp_v2 = "c2".repeat(32);

    // Build 20: baseline (`app_fp_v1`, `mux_fp_v1`)
    let (b20_app, b20_dmg, b20_env, _) = build_3comp_fixture(
        &dir,
        &adapter,
        20,
        Some(&app_fp_v1),
        Some(&mux_fp_v1),
        ProtocolRange(1, 1),
        key_id,
        &pkcs8,
    );
    // Build 21: build-only bump (same `app_fp_v1`, same `mux_fp_v1`) -> `InstallOnly`!
    let (_b21_app, b21_dmg, b21_env, _) = build_3comp_fixture(
        &dir,
        &adapter,
        21,
        Some(&app_fp_v1),
        Some(&mux_fp_v1),
        ProtocolRange(1, 1),
        key_id,
        &pkcs8,
    );
    // Build 22: muxd-only code change (same `app_fp_v1`, new `mux_fp_v2`) -> `InstallOnly` + `deferred_muxd`!
    let (_b22_app, b22_dmg, b22_env, _) = build_3comp_fixture(
        &dir,
        &adapter,
        22,
        Some(&app_fp_v1),
        Some(&mux_fp_v2),
        ProtocolRange(1, 1),
        key_id,
        &pkcs8,
    );
    // Build 23: App code changed (`app_fp_v2`, `mux_fp_v2`) -> `Relay`!
    let (_b23_app, b23_dmg, b23_env, _) = build_3comp_fixture(
        &dir,
        &adapter,
        23,
        Some(&app_fp_v2),
        Some(&mux_fp_v2),
        ProtocolRange(1, 1),
        key_id,
        &pkcs8,
    );
    // Build 24: Missing App fingerprint (`None`) -> conservatively plans `Relay` (`B5`)!
    let (_b24_app, b24_dmg, b24_env, _) = build_3comp_fixture(
        &dir,
        &adapter,
        24,
        None,
        Some(&mux_fp_v2),
        ProtocolRange(1, 1),
        key_id,
        &pkcs8,
    );
    // Build 25: Incompatible mux protocol `[2, 2]` while live muxd speaks `[1, 1]` -> `Deferred`!
    let (_b25_app, b25_dmg, b25_env, _) = build_3comp_fixture(
        &dir,
        &adapter,
        25,
        Some(&app_fp_v2),
        Some(&mux_fp_v2),
        ProtocolRange(2, 2),
        key_id,
        &pkcs8,
    );

    assert_eq!(
        extract_app_code_fingerprint(&b20_app.join(ComponentId::App.bundle_rel_path())).as_deref(),
        Some(app_fp_v1.as_str())
    );
    assert_eq!(
        extract_muxd_code_fingerprint(&b20_app.join(ComponentId::Muxd.bundle_rel_path())).as_deref(),
        Some(mux_fp_v1.as_str())
    );

    let engine = UpdateEngine::open(&data_dir, trust, adapter).unwrap();
    let stage = |dmg: &Path, env: &Path, tx: &str| {
        let src = LocalFileSource::new(dmg, env);
        let cand = engine.discover(&src, &Cancellation::new()).unwrap().unwrap();
        engine
            .prepare(&src, &cand, tx, &Cancellation::new(), |_| {})
            .unwrap()
    };
    let v20 = stage(&b20_dmg, &b20_env, "tx-20");
    let v21 = stage(&b21_dmg, &b21_env, "tx-21");
    let v22 = stage(&b22_dmg, &b22_env, "tx-22");
    let v23 = stage(&b23_dmg, &b23_env, "tx-23");
    let v24 = stage(&b24_dmg, &b24_env, "tx-24");
    let v25 = stage(&b25_dmg, &b25_env, "tx-25");

    let live_mux_v1 = LiveComponentInventory {
        id: ComponentId::Muxd,
        release_id: Some(v20.id()),
        bootstrap_id: None,
        version: "0.2.0".into(),
        build: 20,
        build_id: "b20".into(),
        component_hash: v20.payload().component(ComponentId::Muxd).unwrap().sha256.clone(),
        code_fingerprint: Some(mux_fp_v1.clone()),
        pid: Some(4242),
        pid_start_identity: Some("4242:100.0".into()),
        exec_generation: 0,
        writer_epoch: 0,
        protocols: BTreeMap::from([("mux".into(), ProtocolRange(1, 1))]),
        handoff_read: None,
        handoff_write: None,
        reachable: true,
        health_detail: Some("healthy".into()),
    };

    let base_inv = RuntimeInventory {
        host_os_version: "14.5".into(),
        host_arch: "arm64".into(),
        engine_schema: UPDATE_ENGINE_SCHEMA_V2,
        app: LiveComponentInventory {
            id: ComponentId::App,
            release_id: Some(v20.id()),
            bootstrap_id: None,
            version: "0.2.0".into(),
            build: 20,
            build_id: "b20".into(),
            component_hash: v20.payload().component(ComponentId::App).unwrap().sha256.clone(),
            code_fingerprint: Some(app_fp_v1.clone()),
            pid: Some(1111),
            pid_start_identity: Some("1111:99.0".into()),
            exec_generation: 0,
            writer_epoch: 0,
            protocols: BTreeMap::from([
                ("control".into(), ProtocolRange(1, 1)),
                ("mux".into(), ProtocolRange(1, 1)),
            ]),
            handoff_read: Some(ProtocolRange(1, 1)),
            handoff_write: Some(1),
            reachable: true,
            health_detail: Some("healthy".into()),
        },
        muxd: MuxdProbeState::Healthy {
            live: live_mux_v1.clone(),
            live_pty_count: 3,
        },
        disk: DiskInventory {
            target_bundle_path: Some("/tmp/SnailDock.app".into()),
            installed_tree_sha256: Some(v20.payload().bundle.tree_sha256.clone()),
            installed_version: Some("0.2.0".into()),
            installed_build: Some(20),
            writable: true,
            app_translocated: false,
            read_only_volume: false,
            free_bytes: Some(10 * 1024 * 1024 * 1024),
        },
        activity: ActivityInventory {
            live_pty_count: 3,
            app_active: true,
            ..Default::default()
        },
        pending_install_unconfirmed: false,
    };

    // A3: Capability & `muxd` ProbeFailed check MUST run BEFORE `Noop`!
    // Even when App and disk match `v20`, `MuxdProbeState::ProbeFailed` MUST return `Deferred` (NEVER `Noop`!).
    let mut probe_failed_inv = base_inv.clone();
    probe_failed_inv.muxd = MuxdProbeState::ProbeFailed {
        reason: "RPC list timed out after 400ms".into(),
    };
    match engine.plan(&v20, &probe_failed_inv, PlanOptions::default()) {
        ActivationPlan::Deferred { reason, .. } => {
            assert!(reason.contains("muxd status unknown"), "got: {reason}");
        }
        other => panic!("A3: ProbeFailed must return Deferred even before Noop, got {other:?}"),
    }

    // Healthy v20 against v20 -> `Noop`, unless `pending_install_unconfirmed` is true -> `Relay`!
    assert!(matches!(
        engine.plan(&v20, &base_inv, PlanOptions::default()),
        ActivationPlan::Noop { .. }
    ));
    let mut unconfirmed_inv = base_inv.clone();
    unconfirmed_inv.pending_install_unconfirmed = true;
    assert!(matches!(
        engine.plan(&v20, &unconfirmed_inv, PlanOptions::default()),
        ActivationPlan::Relay { .. }
    ));

    // Build 21 (only build number changed, same `app_fp_v1` & `mux_fp_v1`) -> `InstallOnly`, no deferred muxd!
    match engine.plan(&v21, &base_inv, PlanOptions::default()) {
        ActivationPlan::InstallOnly { deferred_muxd, .. } => assert!(deferred_muxd.is_none()),
        other => panic!("expected InstallOnly for build-only bump, got {other:?}"),
    }

    // Build 22 (`muxd` code changed while 3 PTYs are active, `App` code unchanged) -> `InstallOnly` with `deferred_muxd`!
    match engine.plan(&v22, &base_inv, PlanOptions::default()) {
        ActivationPlan::InstallOnly { deferred_muxd, .. } => {
            let note = deferred_muxd.expect("must record deferred_muxd while PTYs active");
            assert!(note.contains("3"), "got: {note}");
        }
        other => panic!("expected InstallOnly with deferred_muxd, got {other:?}"),
    }

    // Build 23 (`App` code changed) -> `Relay` (and only relays ONCE: once running `v23`, planning `v23` is `Noop` or `InstallOnly`)!
    match engine.plan(&v23, &base_inv, PlanOptions::default()) {
        ActivationPlan::Relay { deferred_muxd, .. } => assert!(deferred_muxd.is_some()),
        other => panic!("expected Relay when App code changed, got {other:?}"),
    }

    // Build 24 (missing App fingerprint) -> conservatively `Relay` (`B5`)!
    assert!(matches!(
        engine.plan(&v24, &base_inv, PlanOptions::default()),
        ActivationPlan::Relay { .. }
    ));

    // `--relaunch-app` skips fingerprint optimization on Build 21 -> `Relay`,
    // BUT still respects interaction safe-point deferral (e.g. IME composition)!
    assert!(matches!(
        engine.plan(
            &v21,
            &base_inv,
            PlanOptions {
                explicit_relaunch_app: true,
                automatic: false,
            }
        ),
        ActivationPlan::Relay { .. }
    ));
    let mut ime_inv = base_inv.clone();
    ime_inv.activity.ime_marked_text = true;
    assert!(matches!(
        engine.plan(
            &v21,
            &ime_inv,
            PlanOptions {
                explicit_relaunch_app: true,
                automatic: false,
            }
        ),
        ActivationPlan::Deferred { .. }
    ));

    // Build 25 (incompatible `mux` protocol `[2, 2]` vs live `[1, 1]`) -> `Deferred` (blocks swap & relay)!
    assert!(matches!(
        engine.plan(&v25, &base_inv, PlanOptions::default()),
        ActivationPlan::Deferred { .. }
    ));

    // A bundled muxd supporting v1 and v2 cannot make a v2 App speak to a live v1 daemon.
    let mut mixed = v25.payload().clone();
    let bundled_mux = mixed.bundle.components.iter_mut()
        .find(|c| c.id == ComponentId::Muxd)
        .unwrap();
    bundled_mux.protocols.insert("mux".into(), ProtocolRange(1, 2));
    mixed.validate().unwrap();
    assert!(matches!(
        snaildock_update::plan_activation(&mixed, v25.id(), &base_inv, PlanOptions::default()),
        ActivationPlan::Deferred { .. }
    ));

    // Even offline, a release must work with its own daemon after a cold start.
    mixed.bundle.components.iter_mut()
        .find(|c| c.id == ComponentId::Muxd)
        .unwrap()
        .protocols.insert("mux".into(), ProtocolRange(1, 1));
    assert_eq!(mixed.validate().unwrap_err().code, UpdateErrorCode::InvalidEnvelope);

    // Host arch mismatch -> `Reject`!
    let mut x86_inv = base_inv;
    x86_inv.host_arch = "x86_64".into();
    assert!(matches!(
        engine.plan(&v23, &x86_inv, PlanOptions::default()),
        ActivationPlan::Reject { .. }
    ));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn stage03_unified_installer_install_only_auto_cleanup_consecutive_abc_and_crash_recovery() {
    let dir = tmp_dir("b3-install");
    let data_dir = dir.join("data");
    let target_app = dir.join("Applications/SnailDock.app");
    fs::create_dir_all(target_app.parent().unwrap()).unwrap();

    let (pkcs8, pub_bytes) = generate_ed25519_keypair().unwrap();
    let key_id = "release-2026";
    let trust = TrustRoot::custom_for_channel(
        ReleaseChannel::Stable,
        STABLE_BUNDLE_ID,
        vec![TrustedPublicKey::from_bytes(key_id, pub_bytes)],
        Some("TEAMSTAGE3".into()),
        AppleSignaturePolicy::DeveloperIdLocal,
        "owner/repo",
    )
    .unwrap();
    let adapter = Stage03Adapter::new();
    let fp_a = "aa".repeat(32);
    let fp_b = "bb".repeat(32);
    let fp_c = "cc".repeat(32);
    let fp_m = "dd".repeat(32);

    let (b30_app, b30_dmg, b30_env, _) = build_3comp_fixture(
        &dir,
        &adapter,
        30,
        Some(&fp_a),
        Some(&fp_m),
        ProtocolRange(1, 1),
        key_id,
        &pkcs8,
    );
    let (_b31_app, b31_dmg, b31_env, _) = build_3comp_fixture(
        &dir,
        &adapter,
        31,
        Some(&fp_a),
        Some(&fp_m),
        ProtocolRange(1, 1),
        key_id,
        &pkcs8,
    );
    let (_b32_app, b32_dmg, b32_env, _) = build_3comp_fixture(
        &dir,
        &adapter,
        32,
        Some(&fp_b),
        Some(&fp_m),
        ProtocolRange(1, 1),
        key_id,
        &pkcs8,
    );
    let (_b33_app, b33_dmg, b33_env, _) = build_3comp_fixture(
        &dir,
        &adapter,
        33,
        Some(&fp_c),
        Some(&fp_m),
        ProtocolRange(1, 1),
        key_id,
        &pkcs8,
    );

    copy_tree(&b30_app, &target_app).unwrap();
    let engine = UpdateEngine::open(&data_dir, trust.clone(), adapter.clone()).unwrap();
    engine.import_bootstrap_anchor(&target_app).unwrap();

    let stage = |dmg: &Path, env: &Path, tx: &str| {
        let src = LocalFileSource::new(dmg, env);
        let cand = engine.discover(&src, &Cancellation::new()).unwrap().unwrap();
        engine
            .prepare(&src, &cand, tx, &Cancellation::new(), |_| {})
            .unwrap()
    };
    let _v30 = stage(&b30_dmg, &b30_env, "s30");
    let v31 = stage(&b31_dmg, &b31_env, "s31");
    let v32 = stage(&b32_dmg, &b32_env, "s32");
    let v33 = stage(&b33_dmg, &b33_env, "s33");

    // 1. B3 `InstallOnly` (`await_boot_receipt = false`): swaps B30 -> B31 and cleans up backup automatically!
    let now = chrono::Utc::now().timestamp();
    let out_31 = execute_install_request(
        &InstallRequest {
            tx_id: "tx-install-only-31".into(),
            nonce: "nonce-31".into(),
            verified_release_id: v31.id(),
            expected_target_tree_sha256: None,
            expected_new_tree_sha256: Some(v31.payload().bundle.tree_sha256.clone()),
            recorded_target_path: target_app.clone(),
            channel: ReleaseChannel::Stable,
            await_boot_receipt: false,
            silent_relaunch: false,
            created_at_epoch: now,
            expires_at_epoch: None,
        },
        &v31,
        engine.trust(),
        engine.adapter().as_ref(),
        engine.journal(),
        None,
    )
    .unwrap();
    assert!(
        out_31.backup_path.is_none(),
        "InstallOnly must clean up its own backup immediately"
    );
    assert!(
        engine
            .journal()
            .load_deployment()
            .unwrap()
            .pending_install_json
            .is_none(),
        "InstallOnly must clear pending_install_json after backup cleanup"
    );
    let diag_31 = inspect_target_install_artifacts(&target_app, engine.journal()).unwrap();
    assert_eq!(diag_31.tracked_count, 0);
    assert_eq!(diag_31.orphan_count, 0);
    let b31_tree = v31.payload().bundle.tree_sha256.clone();

    // 2. Consecutive `Relay` swaps `B31 (confirmed healthy baseline A) -> B32 (unconfirmed B) -> B33 (unconfirmed C)`
    //    followed by mid-rename crash injection & recovery, then `C` failure rolling back all the way to `B31`!
    let out_32 = execute_install_request(
        &InstallRequest {
            tx_id: "tx-relay-32".into(),
            nonce: "nonce-32".into(),
            verified_release_id: v32.id(),
            expected_target_tree_sha256: Some(b31_tree.clone()),
            expected_new_tree_sha256: Some(v32.payload().bundle.tree_sha256.clone()),
            recorded_target_path: target_app.clone(),
            channel: ReleaseChannel::Stable,
            await_boot_receipt: true,
            silent_relaunch: false,
            created_at_epoch: now,
            expires_at_epoch: None,
        },
        &v32,
        engine.trust(),
        engine.adapter().as_ref(),
        engine.journal(),
        None,
    )
    .unwrap();
    assert!(out_32.backup_path.as_ref().unwrap().is_dir());

    // Inject crash between non-swap renames while superseding unconfirmed B32 with B33!
    let crash_err = execute_install_request(
        &InstallRequest {
            tx_id: "tx-relay-33-crash".into(),
            nonce: "nonce-33c".into(),
            verified_release_id: v33.id(),
            expected_target_tree_sha256: None,
            expected_new_tree_sha256: Some(v33.payload().bundle.tree_sha256.clone()),
            recorded_target_path: target_app.clone(),
            channel: ReleaseChannel::Stable,
            await_boot_receipt: true,
            silent_relaunch: false,
            created_at_epoch: now,
            expires_at_epoch: None,
        },
        &v33,
        engine.trust(),
        engine.adapter().as_ref(),
        engine.journal(),
        Some(InstallFaultPoint::BetweenNonSwapRenames),
    )
    .unwrap_err();
    assert_eq!(crash_err.code, UpdateErrorCode::DiskInstallFailed);
    assert!(
        !target_app.exists(),
        "target_app missing mid-rename before recovery"
    );

    // Startup reconciliation restores the confirmed healthy baseline `B31`!
    let rec = reconcile_interrupted_install(
        engine.store(),
        engine.trust(),
        engine.adapter().as_ref(),
        engine.journal(),
    )
    .unwrap();
    assert!(matches!(rec, InstallReconciliation::RestoredOldBackup { .. }));
    assert_eq!(
        compute_bundle_tree_seal(&target_app).unwrap().tree_sha256,
        b31_tree,
        "interrupted consecutive swap must restore confirmed baseline B31"
    );

    // Now execute clean consecutive swaps `B31 -> B32 (unconfirmed) -> B33 (unconfirmed)` and confirm `BootReady` on B33!
    execute_install_request(
        &InstallRequest {
            tx_id: "tx-relay-32b".into(),
            nonce: "nonce-32b".into(),
            verified_release_id: v32.id(),
            expected_target_tree_sha256: Some(b31_tree.clone()),
            expected_new_tree_sha256: Some(v32.payload().bundle.tree_sha256.clone()),
            recorded_target_path: target_app.clone(),
            channel: ReleaseChannel::Stable,
            await_boot_receipt: true,
            silent_relaunch: false,
            created_at_epoch: now,
            expires_at_epoch: None,
        },
        &v32,
        engine.trust(),
        engine.adapter().as_ref(),
        engine.journal(),
        None,
    )
    .unwrap();
    execute_install_request(
        &InstallRequest {
            tx_id: "tx-relay-33b".into(),
            nonce: "nonce-33b".into(),
            verified_release_id: v33.id(),
            expected_target_tree_sha256: None,
            expected_new_tree_sha256: Some(v33.payload().bundle.tree_sha256.clone()),
            recorded_target_path: target_app.clone(),
            channel: ReleaseChannel::Stable,
            await_boot_receipt: true,
            silent_relaunch: false,
            created_at_epoch: now,
            expires_at_epoch: None,
        },
        &v33,
        engine.trust(),
        engine.adapter().as_ref(),
        engine.journal(),
        None,
    )
    .unwrap();
    assert_eq!(
        compute_bundle_tree_seal(&target_app).unwrap().tree_sha256,
        v33.payload().bundle.tree_sha256
    );

    let boot_out = verify_and_confirm_boot_ready(
        engine.store(),
        engine.trust(),
        engine.adapter().as_ref(),
        engine.journal(),
        &BootVerificationEvidence {
            running_bundle_path: target_app.clone(),
            running_version: "0.2.0".into(),
            running_build: 33,
            running_app_pid: std::process::id(),
            running_app_pid_start_identity: current_pid_start_identity(),
            relaunch_tx_id: Some("tx-relay-33b".into()),
            relaunch_nonce: Some("nonce-33b".into()),
            app_first_frame_ok: true,
            app_main_thread_ok: true,
            window_and_drafts_restored: true,
            muxd_healthy: true,
        },
        None,
    )
    .unwrap();
    assert!(matches!(
        boot_out,
        BootReadyOutcome::Confirmed {
            cleanup_pending: false,
            ..
        }
    ));
    let diag_after = inspect_target_install_artifacts(&target_app, engine.journal()).unwrap();
    assert_eq!(diag_after.tracked_count, 0);
    assert_eq!(diag_after.orphan_count, 0);

    // Finally verify bounded LKG rollback (`attempt_bounded_rollback_to_backup`):
    // Install B32->B33 style candidate (say re-swap B31 -> B32 unconfirmed on a fresh target) and roll back once!
    let target2 = dir.join("Applications2/SnailDock.app");
    fs::create_dir_all(target2.parent().unwrap()).unwrap();
    copy_tree(&b30_app, &target2).unwrap();
    let b30_tree = compute_bundle_tree_seal(&target2).unwrap().tree_sha256;
    execute_install_request(
        &InstallRequest {
            tx_id: "tx-rb-32".into(),
            nonce: "nonce-rb-32".into(),
            verified_release_id: v32.id(),
            expected_target_tree_sha256: Some(b30_tree.clone()),
            expected_new_tree_sha256: Some(v32.payload().bundle.tree_sha256.clone()),
            recorded_target_path: target2.clone(),
            channel: ReleaseChannel::Stable,
            await_boot_receipt: true,
            silent_relaunch: false,
            created_at_epoch: now,
            expires_at_epoch: None,
        },
        &v32,
        engine.trust(),
        engine.adapter().as_ref(),
        engine.journal(),
        None,
    )
    .unwrap();
    attempt_bounded_rollback_to_backup(
        engine.journal(),
        engine.adapter().as_ref(),
        engine.trust(),
        "tx-rb-32",
        "standby App B crashed before first frame",
    )
    .unwrap();
    assert_eq!(
        compute_bundle_tree_seal(&target2).unwrap().tree_sha256,
        b30_tree
    );
    // Second rollback on same tx MUST fail closed (`UpdatePhase::RecoveryRequired`)!
    let loop_err = attempt_bounded_rollback_to_backup(
        engine.journal(),
        engine.adapter().as_ref(),
        engine.trust(),
        "tx-rb-32",
        "duplicate rollback",
    )
    .unwrap_err();
    assert_eq!(loop_err.code, UpdateErrorCode::RecoveryRequired);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn stage03_rejected_import_error_clears_after_subsequent_clean_check_without_shadowing_waiting_safe()
{
    use snaildock_domain::{UpdateOperation, UpdatePhase};
    use snaildock_update::AttemptStatus;

    let dir = tmp_dir("rejected-error-clears-on-check");
    let (pkcs8, pub_bytes) = generate_ed25519_keypair().unwrap();
    let key_id = "test-k1";
    let adapter = Stage03Adapter::new();
    let trust = TrustRoot::custom_for_channel(
        ReleaseChannel::Stable,
        STABLE_BUNDLE_ID,
        vec![TrustedPublicKey::from_bytes(key_id, pub_bytes)],
        Some("TEAMSTAGE3".into()),
        AppleSignaturePolicy::DeveloperIdLocal,
        "owner/repo",
    )
    .unwrap();
    let engine = UpdateEngine::open(&dir.join("data"), trust, adapter.clone()).unwrap();
    let cancel = Cancellation::new();

    let fp_40 = "40".repeat(32);
    let fp_m40 = "41".repeat(32);
    let (b40_app, b40_dmg, b40_env, b40_payload) = build_3comp_fixture(
        &dir,
        &adapter,
        40,
        Some(&fp_40),
        Some(&fp_m40),
        ProtocolRange(1, 1),
        key_id,
        &pkcs8,
    );
    let src = LocalFileSource::new(&b40_dmg, &b40_env);
    let cand = engine.discover(&src, &cancel).unwrap().unwrap();
    let v40 = engine
        .prepare(&src, &cand, "tx-prep-40", &cancel, |_| {})
        .unwrap();

    let target_app = dir.join("Applications/SnailDock.app");
    fs::create_dir_all(target_app.parent().unwrap()).unwrap();
    copy_tree(&b40_app, &target_app).unwrap();
    let seal = compute_bundle_tree_seal(&target_app).unwrap();
    let now = chrono::Utc::now().timestamp();

    let mut dep = engine.journal().load_deployment().unwrap();
    dep.desired_release_id = Some(v40.id());
    dep.status_meta.app_code_matched_release_id = Some(v40.id());
    dep.status_meta.has_managed_disk_bundle = true;
    dep.installed_bundle_identity = Some(snaildock_update::InstalledBundleIdentity {
        path: target_app.to_string_lossy().into_owned(),
        bundle_id: STABLE_BUNDLE_ID.into(),
        version: b40_payload.version.clone(),
        build: 40,
        tree_sha256: seal.tree_sha256,
        release_id: Some(v40.id()),
        bootstrap_id: None,
        verified_at: now,
    });
    engine.journal().save_deployment(&dep).unwrap();
    for (role, pid) in [(ComponentId::App, 4001u32), (ComponentId::Muxd, 4002u32)] {
        let comp = b40_payload
            .bundle
            .components
            .iter()
            .find(|c| c.id == role)
            .unwrap();
        engine
            .journal()
            .upsert_component_instance(&snaildock_update::ComponentInstanceRow {
                role,
                release_id: Some(v40.id()),
                bootstrap_id: None,
                component_hash: comp.sha256.clone(),
                build_id: comp.build_id.clone(),
                pid,
                pid_start_identity: format!("{pid}:100"),
                exec_generation: 0,
                protocol_json: serde_json::to_string(&comp.protocols).unwrap(),
                writer_epoch: 1,
                health: "healthy".into(),
                tx_id: None,
                updated_at: now,
            })
            .unwrap();
    }
    engine
        .journal()
        .save_attempt(&snaildock_update::AttemptRow {
            tx_id: "tx-apply-40".into(),
            target_release_id: Some(v40.id()),
            source_runtime_set_id: None,
            operation: UpdateOperation::Apply,
            phase: UpdatePhase::FullyApplied,
            status: AttemptStatus::Completed,
            retry_after: None,
            created_at: now,
            updated_at: now,
            error_code: None,
            error_context: None,
            cleanup_pending: false,
        })
        .unwrap();

    // 1. Record a rejected `ImportLocal` attempt while deployment is `FullyApplied`:
    //    immediate snapshot surfaces the non-retryable error (`retryable == false`).
    engine
        .journal()
        .save_attempt(&snaildock_update::AttemptRow {
            tx_id: "local-rejected-1".into(),
            target_release_id: None,
            source_runtime_set_id: None,
            operation: UpdateOperation::ImportLocal,
            phase: UpdatePhase::Idle,
            status: AttemptStatus::Rejected,
            retry_after: None,
            created_at: now + 1,
            updated_at: now + 1,
            error_code: Some("schema_unsupported".into()),
            error_context: Some("unsupported envelope format".into()),
            cleanup_pending: false,
        })
        .unwrap();
    let snap_err = engine
        .snapshot_from_journal_with_target(1, true, Some(&target_app))
        .unwrap();
    assert_eq!(snap_err.phase, UpdatePhase::FullyApplied);
    let dto_err = snap_err.error.expect("immediate rejected attempt error");
    assert_eq!(dto_err.code, "schema_unsupported");
    assert!(!dto_err.retryable);

    // 2. Subsequent clean `Check` attempt MUST clear the stale rejected error while keeping `FullyApplied`!
    engine
        .journal()
        .save_attempt(&snaildock_update::AttemptRow {
            tx_id: "chk-clean-2".into(),
            target_release_id: None,
            source_runtime_set_id: None,
            operation: UpdateOperation::Check,
            phase: UpdatePhase::Idle,
            status: AttemptStatus::Completed,
            retry_after: None,
            created_at: now + 2,
            updated_at: now + 2,
            error_code: None,
            error_context: None,
            cleanup_pending: false,
        })
        .unwrap();
    let snap_clean = engine
        .snapshot_from_journal_with_target(2, true, Some(&target_app))
        .unwrap();
    assert_eq!(snap_clean.phase, UpdatePhase::FullyApplied);
    assert!(
        snap_clean.error.is_none(),
        "clean check must clear stale closed error, got {:?}",
        snap_clean.error
    );

    // 3. Conversely, an open `WaitingSafe` deployment attempt MUST NOT be shadowed by a periodic `Check` (`P01`).
    let mut dep_wait = engine.journal().load_deployment().unwrap();
    dep_wait.status_meta.waiting_safe_reason = Some("active IME composition".into());
    engine.journal().save_deployment(&dep_wait).unwrap();
    engine
        .journal()
        .save_attempt(&snaildock_update::AttemptRow {
            tx_id: "tx-wait-41".into(),
            target_release_id: Some(v40.id()),
            source_runtime_set_id: None,
            operation: UpdateOperation::Apply,
            phase: UpdatePhase::WaitingSafe,
            status: AttemptStatus::Waiting,
            retry_after: None,
            created_at: now + 3,
            updated_at: now + 3,
            error_code: None,
            error_context: Some("active IME composition".into()),
            cleanup_pending: false,
        })
        .unwrap();
    engine
        .journal()
        .save_attempt(&snaildock_update::AttemptRow {
            tx_id: "chk-periodic-4".into(),
            target_release_id: None,
            source_runtime_set_id: None,
            operation: UpdateOperation::Check,
            phase: UpdatePhase::Idle,
            status: AttemptStatus::Completed,
            retry_after: None,
            created_at: now + 4,
            updated_at: now + 4,
            error_code: None,
            error_context: None,
            cleanup_pending: false,
        })
        .unwrap();
    let snap_waiting = engine
        .snapshot_from_journal_with_target(3, true, Some(&target_app))
        .unwrap();
    assert_eq!(snap_waiting.phase, UpdatePhase::WaitingSafe);
    assert_eq!(snap_waiting.tx_id.as_deref(), Some("tx-wait-41"));

    let _ = fs::remove_dir_all(&dir);
}
