//! R07 Planner, Single Outcome Evaluator & Journal Parity E2E Tests
//! (`docs/updates.md`).

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use parking_lot::Mutex;
use snaildock_domain::{
    build_component_release_info, ComponentReleaseInfo, DeferredComponentDto, UpdateOperation,
    UpdatePhase, SHELL_ACTIVATION_EPOCH,
};
use snaildock_update::{
    compute_bundle_tree_seal, evaluate_deployment_outcome, generate_ed25519_keypair,
    plan_activation, sha256_file_hex, sign_release_payload, ActivationPlan, ActivationStep,
    ActivityInventory, AppleSignaturePolicy, ArchiveSpec, AttemptRow, AttemptStatus, BundleAdapter,
    BundleSpec, BundleVerificationReport, ComponentId, ComponentInstanceRow, ComponentSpec,
    DeploymentStatusInput, DeploymentStatusMeta, DiskInventory, ErrorStage, InstalledBundleCheck,
    InstalledBundleIdentity, LiveComponentInventory, LocalFileSource, PlanOptions, ProtocolRange,
    ReleaseChannel, ReleaseId, ReleasePayload, RuntimeCommitBatch, RuntimeInventory,
    RuntimeSetRecord, TrustRoot, TrustedPublicKey, UpdateEngine, UpdateError, UpdateErrorCode,
    UpdateProxy, UpdateResult, Cancellation, PRODUCT_NAME, STABLE_BUNDLE_ID,
    UPDATE_ENGINE_SCHEMA_V1,
};

fn make_temp_dir(tag: &str) -> PathBuf {
    static SEQ: AtomicUsize = AtomicUsize::new(1);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = PathBuf::from(format!("/tmp/snaildock-r07-te-{tag}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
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

struct TeAdapter {
    dmg_to_app: Mutex<BTreeMap<String, PathBuf>>,
}

impl TeAdapter {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            dmg_to_app: Mutex::new(BTreeMap::new()),
        })
    }

    fn register(&self, dmg_sha: &str, app_dir: PathBuf) {
        self.dmg_to_app.lock().insert(dmg_sha.to_string(), app_dir);
    }
}

impl BundleAdapter for TeAdapter {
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
            notarization_status: "te_verified".into(),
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
                .unwrap_or_else(|| "0.1.6".into()),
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

struct SignedFixture {
    app_dir: PathBuf,
    dmg_path: PathBuf,
    envelope_path: PathBuf,
    release_id: ReleaseId,
    payload: ReleasePayload,
}

fn build_fixture(
    root: &Path,
    adapter: &TeAdapter,
    priv_k: &[u8],
    version: &str,
    build: u64,
    tag: &str,
    muxd_handoff_read: ProtocolRange,
    cored_proto: ProtocolRange,
) -> SignedFixture {
    let app_dir = root.join(format!("app-{tag}-{version}-b{build}.app"));
    let _ = fs::remove_dir_all(&app_dir);
    for cid in ComponentId::ALL {
        let p = app_dir.join(cid.bundle_rel_path());
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, format!("#!/bin/sh\necho {tag}-{}-{version}-{build}\n", cid.as_str())).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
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
    let dmg_path = root.join(format!("SnailDock-{tag}-{version}-b{build}.dmg"));
    fs::write(&dmg_path, format!("DMG-{tag}-{version}-{build}")).unwrap();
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
        commit: "r07tecommit".into(),
        published_at: "2026-12-26T00:00:00Z".into(),
        key_id: "r07-te-key".into(),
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
    let (_env, raw_env) = sign_release_payload(priv_k, "r07-te-key", &payload).unwrap();
    let envelope_path = root.join(format!("env-{tag}-{version}-b{build}.json"));
    fs::write(&envelope_path, &raw_env).unwrap();
    let (_, raw_payload) = snaildock_update::parse_release_envelope(&raw_env).unwrap();
    let release_id = ReleaseId::from_payload_bytes(&raw_payload);
    SignedFixture {
        app_dir,
        dmg_path,
        envelope_path,
        release_id,
        payload,
    }
}

fn live_comp(id: ComponentId, hash: &str, proto_name: &str, proto: ProtocolRange) -> LiveComponentInventory {
    let mut protocols = BTreeMap::new();
    match id {
        ComponentId::Shell => {
            protocols.insert("surface".into(), ProtocolRange(1, 1));
            protocols.insert("control".into(), ProtocolRange(1, 1));
        }
        ComponentId::UiWorker => {
            protocols.insert("surface".into(), ProtocolRange(1, 1));
            protocols.insert("mux".into(), ProtocolRange(1, 1));
            protocols.insert("cored".into(), ProtocolRange(1, 2));
        }
        _ => {
            protocols.insert(proto_name.into(), proto);
        }
    }
    LiveComponentInventory {
        id,
        release_id: None,
        bootstrap_id: None,
        version: "0.1.6".into(),
        build: 1,
        build_id: format!("{}-0.1.6-b1", id.as_str()),
        component_hash: hash.into(),
        shell_code_fingerprint: None,
        pid: (id != ComponentId::Hook).then_some(100),
        pid_start_identity: (id != ComponentId::Hook).then_some("10:20".into()),
        exec_generation: 0,
        writer_epoch: 1,
        protocols,
        activation_epoch: (id == ComponentId::Shell).then_some(SHELL_ACTIVATION_EPOCH),
        handoff_read: Some(ProtocolRange(1, 1)),
        handoff_write: Some(1),
        db_read: (id == ComponentId::Cored).then_some(ProtocolRange(1, 1)),
        db_write: (id == ComponentId::Cored).then_some(1),
        reachable: true,
        health_detail: Some(if id == ComponentId::Hook {
            "disk_entry_verified".into()
        } else {
            "healthy".into()
        }),
    }
}

#[test]
fn r07_all_seven_table_outcomes_and_multi_flag_precedence_with_journal_reopen_parity() {
    let dir = make_temp_dir("table");
    let (priv_k, pub_k) = generate_ed25519_keypair().unwrap();
    let adapter = TeAdapter::new();
    let trust = TrustRoot {
        channel: ReleaseChannel::Stable,
        bundle_id: STABLE_BUNDLE_ID.into(),
        trusted_keys: vec![TrustedPublicKey {
            key_id: "r07-te-key".into(),
            public_key_bytes: pub_k,
            public_key_hex: String::new(),
        }],
        apple_team_id: Some("TESTTEAM01".into()),
        apple_signature_policy: AppleSignaturePolicy::IsolatedDevAdHoc,
        github_repo: "owner/repo".into(),
    };

    // Build v1 bootstrap & v2 candidate (with muxd handoff_read=[2,2] so old muxd write=1 defers,
    // and cored proto=[2,2] so old hook proto=[1,1] defers cored!).
    let v1 = build_fixture(
        &dir,
        &adapter,
        &priv_k,
        "0.1.6",
        10,
        "v1",
        ProtocolRange(1, 1),
        ProtocolRange(1, 1),
    );
    let v2 = build_fixture(
        &dir,
        &adapter,
        &priv_k,
        "0.2.0",
        20,
        "v2",
        ProtocolRange(2, 2),
        ProtocolRange(2, 2),
    );

    // Verify planner deferred_components & deferred_reasons carry BOTH muxd & cored + Shell!
    let mut inv_v1 = RuntimeInventory {
        host_os_version: "14.5".into(),
        host_arch: "arm64".into(),
        engine_schema: UPDATE_ENGINE_SCHEMA_V1,
        shell: live_comp(ComponentId::Shell, &v1.payload.component(ComponentId::Shell).unwrap().sha256, "surface", ProtocolRange(1, 1)),
        worker: Some(live_comp(ComponentId::UiWorker, &v1.payload.component(ComponentId::UiWorker).unwrap().sha256, "surface", ProtocolRange(1, 1))),
        muxd: Some(live_comp(ComponentId::Muxd, &v1.payload.component(ComponentId::Muxd).unwrap().sha256, "mux", ProtocolRange(1, 1))),
        cored: Some(live_comp(ComponentId::Cored, &v1.payload.component(ComponentId::Cored).unwrap().sha256, "cored", ProtocolRange(1, 1))),
        hook: Some(live_comp(ComponentId::Hook, &v1.payload.component(ComponentId::Hook).unwrap().sha256, "cored", ProtocolRange(1, 1))),
        disk: DiskInventory {
            target_bundle_path: Some("/tmp/SnailDock.app".into()),
            installed_tree_sha256: Some(v1.payload.bundle.tree_sha256.clone()),
            installed_version: Some("0.1.6".into()),
            installed_build: Some(10),
            writable: true,
            app_translocated: false,
            read_only_volume: false,
            free_bytes: Some(10 * 1024 * 1024 * 1024),
        },
        activity: ActivityInventory {
            live_pty_count: 2,
            ..Default::default()
        },
    };
    match plan_activation(&v2.payload, v2.release_id, &inv_v1, PlanOptions::default()) {
        ActivationPlan::Hot {
            ordered_steps,
            deferred_components,
            deferred_reasons,
            shell_restart_after_sync,
            ..
        } => {
            assert!(ordered_steps.contains(&ActivationStep::CutoverWorker));
            assert!(!ordered_steps.contains(&ActivationStep::HandoffMuxd));
            assert!(!ordered_steps.contains(&ActivationStep::HandoffCored));
            assert!(deferred_components.contains(&ComponentId::Muxd));
            assert!(deferred_components.contains(&ComponentId::Cored));
            assert!(deferred_components.contains(&ComponentId::Shell));
            assert!(deferred_reasons.iter().any(|r| r.component == ComponentId::Muxd && r.reason.contains("PTY")));
            assert!(deferred_reasons.iter().any(|r| r.component == ComponentId::Cored && r.reason.contains("hook")));
            assert!(shell_restart_after_sync);
        }
        other => panic!("expected Hot with deferred muxd+cored, got {other:?}"),
    }

    // Verify disk-only retry plan skips CutoverWorker when runtime already matches target!
    inv_v1.worker.as_mut().unwrap().component_hash =
        v2.payload.component(ComponentId::UiWorker).unwrap().sha256.clone();
    inv_v1.muxd.as_mut().unwrap().component_hash =
        v2.payload.component(ComponentId::Muxd).unwrap().sha256.clone();
    inv_v1.cored.as_mut().unwrap().component_hash =
        v2.payload.component(ComponentId::Cored).unwrap().sha256.clone();
    match plan_activation(&v2.payload, v2.release_id, &inv_v1, PlanOptions::default()) {
        ActivationPlan::Hot { ordered_steps, .. } => {
            assert!(!ordered_steps.contains(&ActivationStep::WarmShadowWorker));
            assert!(!ordered_steps.contains(&ActivationStep::CutoverWorker));
            assert!(ordered_steps.contains(&ActivationStep::SyncDiskBundle));
        }
        other => panic!("expected disk-only Hot plan, got {other:?}"),
    }

    // --- Test EVERY row of Doc 08 R07's 7-row truth table + multi-flag precedence ---

    // Row 1: Only verified & staged -> Ready
    let r1 = evaluate_deployment_outcome(&DeploymentStatusInput {
        has_target_release: true,
        runtime_committed: false,
        shell_matches_target: false,
        worker_matches_target: Some(false),
        has_managed_disk_bundle: true,
        disk_matches_target: false,
        disk_writable: true,
        ..Default::default()
    });
    assert_eq!(r1.phase, UpdatePhase::Ready);
    assert_eq!(r1.next_action, "wait_for_activation");
    assert!(!r1.bundle_sync_pending && !r1.shell_restart_required && !r1.partial_compatible);

    // Row 2: Safe-point blocked -> WaitingSafe with reason (even when unchanged muxd already matches target!)
    let r2 = evaluate_deployment_outcome(&DeploymentStatusInput {
        has_target_release: true,
        runtime_committed: false,
        waiting_safe_reason: Some("interactive modal dialog is active".into()),
        worker_matches_target: Some(false),
        muxd_matches_target: Some(true),
        has_managed_disk_bundle: true,
        disk_writable: true,
        ..Default::default()
    });
    assert_eq!(r2.phase, UpdatePhase::WaitingSafe);
    assert!(!r2.partial_compatible, "unchanged daemon before activation must NOT trigger PartialCompatible");
    assert!(!r2.bundle_sync_pending, "pre-activation deferral must NOT mark bundle_sync_pending");
    assert_eq!(r2.next_action, "retry_after_safe_point");
    assert!(r2.deferred_reason.as_deref().unwrap().contains("modal"));

    // Row 3a: UI new + old compatible muxd -> PartialCompatible with role & reason
    let r3a = evaluate_deployment_outcome(&DeploymentStatusInput {
        has_target_release: true,
        runtime_committed: true,
        shell_matches_target: false,
        worker_matches_target: Some(true),
        muxd_matches_target: Some(false),
        cored_matches_target: Some(true),
        has_managed_disk_bundle: true,
        disk_matches_target: true,
        disk_writable: true,
        deferred_components: vec![DeferredComponentDto {
            role: "muxd".into(),
            reason: "active PTY sessions; keeping compatible muxd".into(),
        }],
        ..Default::default()
    });
    assert_eq!(r3a.phase, UpdatePhase::PartialCompatible);
    assert!(r3a.partial_compatible);
    assert!(r3a.shell_restart_required, "must NOT hide pending shell restart behind PartialCompatible!");
    assert_eq!(r3a.next_action, "apply_missing_steps");
    assert!(r3a.deferred_components.iter().any(|d| d.role == "muxd" && d.reason.contains("PTY")));

    // Row 3b: Daemon new + UI rolled back -> PartialCompatible with ui_worker deferred
    let r3b = evaluate_deployment_outcome(&DeploymentStatusInput {
        has_target_release: true,
        runtime_committed: true,
        shell_matches_target: false,
        worker_matches_target: Some(false),
        muxd_matches_target: Some(true),
        has_managed_disk_bundle: true,
        disk_matches_target: false,
        disk_writable: true,
        deferred_components: vec![DeferredComponentDto {
            role: "ui_worker".into(),
            reason: "candidate worker rolled back during probation".into(),
        }],
        ..Default::default()
    });
    assert_eq!(r3b.phase, UpdatePhase::PartialCompatible);
    assert!(r3b.partial_compatible);
    assert!(r3b.bundle_sync_pending, "must preserve bundle_sync_pending independently!");
    assert!(r3b.shell_restart_required, "must preserve shell_restart_required independently!");
    assert!(r3b.deferred_components.iter().any(|d| d.role == "ui_worker"));

    // Row 4: Runtime committed, disk old or unwritable -> RuntimeCommitted + bundle_sync_pending
    let r4 = evaluate_deployment_outcome(&DeploymentStatusInput {
        has_target_release: true,
        runtime_committed: true,
        shell_matches_target: false,
        worker_matches_target: Some(true),
        muxd_matches_target: Some(true),
        cored_matches_target: Some(true),
        has_managed_disk_bundle: true,
        disk_matches_target: false,
        disk_writable: false,
        ..Default::default()
    });
    assert_eq!(r4.phase, UpdatePhase::RuntimeCommitted);
    assert!(r4.bundle_sync_pending);
    assert!(r4.shell_restart_required, "must keep shell_restart_required true when Shell is also old!");
    assert_eq!(r4.next_action, "retry_bundle_sync");
    assert!(r4.deferred_reason.as_deref().unwrap().contains("not writable"));

    // Row 5: Disk new, running Shell old -> AwaitingShellRestart (NEVER FullyApplied!)
    let r5 = evaluate_deployment_outcome(&DeploymentStatusInput {
        has_target_release: true,
        runtime_committed: true,
        shell_matches_target: false,
        worker_matches_target: Some(true),
        muxd_matches_target: Some(true),
        cored_matches_target: Some(true),
        has_managed_disk_bundle: true,
        disk_matches_target: true,
        disk_writable: true,
        ..Default::default()
    });
    assert_eq!(r5.phase, UpdatePhase::AwaitingShellRestart);
    assert!(r5.shell_restart_required);
    assert!(!r5.bundle_sync_pending);
    assert_eq!(r5.next_action, "restart_shell");

    // Row 6: RecoveryRequired has HIGHEST priority while keeping ALL independent flags intact!
    let r6 = evaluate_deployment_outcome(&DeploymentStatusInput {
        recovery_required: true,
        recovery_reason: Some("standby worker restore ACK lost".into()),
        has_target_release: true,
        runtime_committed: true,
        shell_matches_target: false,
        worker_matches_target: Some(false),
        muxd_matches_target: Some(true),
        has_managed_disk_bundle: true,
        disk_matches_target: false,
        disk_writable: false,
        ..Default::default()
    });
    assert_eq!(r6.phase, UpdatePhase::RecoveryRequired);
    assert!(r6.recovery_required);
    assert!(r6.partial_compatible, "must preserve partial_compatible under RecoveryRequired");
    assert!(r6.bundle_sync_pending, "must preserve bundle_sync_pending under RecoveryRequired");
    assert!(r6.shell_restart_required, "must preserve shell_restart_required under RecoveryRequired");
    assert_eq!(r6.next_action, "stop_for_manual_recovery");

    // Row 7: All roles + disk match target & boot confirmed -> FullyApplied
    let r7 = evaluate_deployment_outcome(&DeploymentStatusInput {
        has_target_release: true,
        runtime_committed: true,
        shell_matches_target: true,
        worker_matches_target: Some(true),
        muxd_matches_target: Some(true),
        cored_matches_target: Some(true),
        has_managed_disk_bundle: true,
        disk_matches_target: true,
        disk_writable: true,
        ..Default::default()
    });
    assert_eq!(r7.phase, UpdatePhase::FullyApplied);
    assert_eq!(r7.next_action, "none");
    assert!(!r7.bundle_sync_pending && !r7.shell_restart_required && !r7.partial_compatible);

    // --- Journal Reopen Parity: snapshot_from_journal == doctor_report == evaluate_deployment_outcome ---
    let data_dir = dir.join("data");
    let engine = UpdateEngine::open(&data_dir, trust.clone(), adapter.clone()).unwrap();
    let anchor = engine.import_bootstrap_anchor(&v1.app_dir).unwrap();
    assert_eq!(anchor.component_hashes.len(), 5, "BootstrapAnchor must hash all 5 components");
    let prov_boot = engine
        .resolve_component_provenance_by_hash(
            ComponentId::UiWorker,
            &v1.payload.component(ComponentId::UiWorker).unwrap().sha256,
        )
        .unwrap();
    assert_eq!(prov_boot.bootstrap_id.as_deref(), Some(anchor.bootstrap_id.as_str()));
    assert_eq!(prov_boot.build, 10);

    // Stage v2 into ReleaseStore!
    let src2 = LocalFileSource::new(v2.dmg_path.clone(), v2.envelope_path.clone());
    let cancel = Cancellation::new();
    let cand2 = engine.discover(&src2, &cancel).unwrap().unwrap();
    let ver2 = engine.prepare(&src2, &cand2, "tx-te-prep", &cancel, |_| {}).unwrap();
    let prov_v2 = engine
        .resolve_component_provenance_by_hash(
            ComponentId::UiWorker,
            &v2.payload.component(ComponentId::UiWorker).unwrap().sha256,
        )
        .unwrap();
    assert_eq!(prov_v2.release_id, Some(ver2.id()));
    assert_eq!(prov_v2.build, 20);
    assert!(
        engine
            .resolve_component_provenance_by_hash(ComponentId::UiWorker, "0000deadbeef")
            .is_none(),
        "unknown hash must NEVER fabricate provenance"
    );

    // Persist a mixed PartialCompatible + bundle_sync_pending + shell_restart_required state!
    let now = chrono::Utc::now().timestamp();
    engine
        .journal()
        .save_attempt(&AttemptRow {
            tx_id: "tx-te-mix".into(),
            target_release_id: Some(ver2.id()),
            source_runtime_set_id: None,
            operation: UpdateOperation::Apply,
            phase: UpdatePhase::PartialCompatible,
            status: AttemptStatus::Committed,
            retry_after: None,
            created_at: now,
            updated_at: now,
            error_code: None,
            error_context: None,
            cleanup_pending: false,
        })
        .unwrap();
    engine
        .journal()
        .commit_runtime_transaction(&RuntimeCommitBatch {
            tx_id: "tx-te-mix".into(),
            step_no: None,
            step_outcome: None,
            step_observed_identity: None,
            component_instances: vec![
                ComponentInstanceRow {
                    role: ComponentId::Shell,
                    release_id: None,
                    bootstrap_id: Some(anchor.bootstrap_id.clone()),
                    component_hash: v1.payload.component(ComponentId::Shell).unwrap().sha256.clone(),
                    build_id: "shell-0.1.6-b10".into(),
                    pid: 1001,
                    pid_start_identity: "100:1".into(),
                    exec_generation: 0,
                    protocol_json: "{}".into(),
                    writer_epoch: 0,
                    health: "healthy".into(),
                    tx_id: Some("tx-te-mix".into()),
                    updated_at: now,
                },
                ComponentInstanceRow {
                    role: ComponentId::UiWorker,
                    release_id: Some(ver2.id()),
                    bootstrap_id: None,
                    component_hash: v2.payload.component(ComponentId::UiWorker).unwrap().sha256.clone(),
                    build_id: "ui_worker-0.2.0-b20".into(),
                    pid: 1002,
                    pid_start_identity: "100:2".into(),
                    exec_generation: 0,
                    protocol_json: "{}".into(),
                    writer_epoch: 2,
                    health: "healthy".into(),
                    tx_id: Some("tx-te-mix".into()),
                    updated_at: now,
                },
                ComponentInstanceRow {
                    role: ComponentId::Muxd,
                    release_id: None,
                    bootstrap_id: Some(anchor.bootstrap_id.clone()),
                    component_hash: v1.payload.component(ComponentId::Muxd).unwrap().sha256.clone(),
                    build_id: "muxd-0.1.6-b10".into(),
                    pid: 1003,
                    pid_start_identity: "100:3".into(),
                    exec_generation: 0,
                    protocol_json: "{}".into(),
                    writer_epoch: 0,
                    health: "healthy".into(),
                    tx_id: Some("tx-te-mix".into()),
                    updated_at: now,
                },
            ],
            new_runtime_set: RuntimeSetRecord {
                set_id: "rt-tx-te-mix".into(),
                shell_release: Some(anchor.bootstrap_id.clone()),
                worker_release: Some(ver2.id().to_hex()),
                muxd_release: Some(anchor.bootstrap_id.clone()),
                cored_release: None,
                hook_release: None,
                verified_healthy_at: Some(now),
            },
            new_phase: UpdatePhase::PartialCompatible,
            new_attempt_status: AttemptStatus::Committed,
            pending_shell_release_id: Some(ver2.id()),
            clear_inflight_tx: true,
            cleanup_pending: false,
            note: None,
            committed_at: now,
            status_meta: Some(DeploymentStatusMeta {
                deferred_components: vec![DeferredComponentDto {
                    role: "muxd".into(),
                    reason: "active PTYs".into(),
                }],
                bundle_sync_pending: true,
                bundle_sync_error: Some("disk not writable".into()),
                waiting_safe_reason: None,
                recovery_required_reason: None,
                has_managed_disk_bundle: true,
                shell_code_matched_release_id: None,
            }),
        })
        .unwrap();
    drop(engine);

    // Reopen fresh UpdateEngine and assert offline snapshot_from_journal == doctor_report!
    let reopened = UpdateEngine::open(&data_dir, trust, adapter).unwrap();
    let offline_snap = reopened.snapshot_from_journal(1, false).unwrap();
    let doc = reopened
        .doctor_report(Some(&v1.app_dir), &UpdateProxy::default(), false)
        .unwrap();

    assert_eq!(offline_snap.phase, UpdatePhase::PartialCompatible);
    assert!(offline_snap.partial_compatible);
    assert!(offline_snap.bundle_sync_pending);
    assert!(offline_snap.shell_restart_required);
    assert_eq!(offline_snap.next_action, "apply_missing_steps");
    assert!(offline_snap.deferred_components.iter().any(|d| d.role == "muxd"));
    assert!(offline_snap
        .runtime_components
        .iter()
        .all(|c| c.health == "live_not_probed"));
    let w_dto = offline_snap
        .runtime_components
        .iter()
        .find(|c| c.role == "ui_worker")
        .unwrap();
    assert_eq!(w_dto.build, 20);
    assert_eq!(w_dto.release_id.as_deref(), Some(ver2.id().to_hex().as_str()));
    assert_eq!(w_dto.writer_epoch, 2);
    let m_dto = offline_snap
        .runtime_components
        .iter()
        .find(|c| c.role == "muxd")
        .unwrap();
    assert_eq!(m_dto.build, 10);
    assert_eq!(m_dto.bootstrap_id.as_deref(), Some(anchor.bootstrap_id.as_str()));

    assert_eq!(doc["evaluated_status"]["phase"], "partial_compatible");
    assert_eq!(doc["evaluated_status"]["partial_compatible"], true);
    assert_eq!(doc["evaluated_status"]["bundle_sync_pending"], true);
    assert_eq!(doc["evaluated_status"]["shell_restart_required"], true);
    assert_eq!(doc["evaluated_status"]["next_action"], "apply_missing_steps");

    // Also update installed_bundle_identity to v2 tree + all components matching v2 EXCEPT shell -> AwaitingShellRestart!
    let mut dep = reopened.journal().load_deployment().unwrap();
    dep.installed_bundle_identity = Some(InstalledBundleIdentity {
        path: v1.app_dir.to_string_lossy().into_owned(),
        bundle_id: STABLE_BUNDLE_ID.into(),
        version: "0.2.0".into(),
        build: 20,
        tree_sha256: v2.payload.bundle.tree_sha256.clone(),
        release_id: Some(ver2.id()),
        bootstrap_id: None,
        verified_at: now,
    });
    dep.status_meta.deferred_components.clear();
    dep.status_meta.bundle_sync_pending = false;
    dep.status_meta.bundle_sync_error = None;
    reopened.journal().save_deployment(&dep).unwrap();
    reopened
        .journal()
        .upsert_component_instance(&ComponentInstanceRow {
            role: ComponentId::Muxd,
            release_id: Some(ver2.id()),
            bootstrap_id: None,
            component_hash: v2.payload.component(ComponentId::Muxd).unwrap().sha256.clone(),
            build_id: "muxd-0.2.0-b20".into(),
            pid: 1003,
            pid_start_identity: "100:3".into(),
            exec_generation: 1,
            protocol_json: "{}".into(),
            writer_epoch: 0,
            health: "healthy".into(),
            tx_id: Some("tx-te-mix".into()),
            updated_at: now,
        })
        .unwrap();
    let snap_restart = reopened.snapshot_from_journal(2, false).unwrap();
    assert_eq!(snap_restart.phase, UpdatePhase::AwaitingShellRestart);
    assert!(snap_restart.shell_restart_required);
    assert!(!snap_restart.bundle_sync_pending);
    assert_eq!(snap_restart.next_action, "restart_shell");

    let _ = fs::remove_dir_all(&dir);
}
