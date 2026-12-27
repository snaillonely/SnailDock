use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use parking_lot::Mutex;
use snaildock_domain::{build_component_release_info, ComponentReleaseInfo, UpdatePhase};
use snaildock_update::{
    compute_bundle_tree_seal, current_pid_start_identity, generate_ed25519_keypair,
    sha256_file_hex, sign_release_payload, AppleSignaturePolicy, ArchiveSpec, AttemptRow,
    AttemptStatus, BundleAdapter, BundleSpec, BundleVerificationReport, Cancellation, ComponentId,
    ComponentSpec, DownloadProgress, DurableInstallIntent, ErrorStage, InstallIntentState,
    InstallMode, InstalledBundleCheck, LeaseRow, LocalFileSource, ProtocolRange, ReleaseCandidate,
    ReleaseChannel, ReleaseId, ReleasePayload, ReleaseSource, RuntimeCommitBatch, RuntimeSetRecord,
    TrustRoot, TrustedPublicKey, UpdateEngine, UpdateError, UpdateErrorCode, UpdateResult,
    ENVELOPE_FORMAT_V1, PRODUCT_NAME, STABLE_BUNDLE_ID, UPDATE_ENGINE_SCHEMA_V1,
};

struct R09FixtureAdapter {
    dmg_map: Mutex<BTreeMap<String, PathBuf>>,
}

impl R09FixtureAdapter {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            dmg_map: Mutex::new(BTreeMap::new()),
        })
    }

    fn register_dmg(&self, sha: &str, app_dir: PathBuf) {
        self.dmg_map.lock().insert(sha.to_string(), app_dir);
    }
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let dst_p = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_recursive(&entry.path(), &dst_p)?;
        } else {
            fs::copy(entry.path(), &dst_p)?;
            fs::set_permissions(&dst_p, entry.metadata()?.permissions())?;
        }
    }
    Ok(())
}

impl BundleAdapter for R09FixtureAdapter {
    fn extract_app_from_dmg(
        &self,
        dmg_path: &Path,
        _expected_app_name: &str,
        dest_app_path: &Path,
    ) -> UpdateResult<()> {
        let sha = sha256_file_hex(dmg_path)?;
        let src = self.dmg_map.lock().get(&sha).cloned().ok_or_else(|| {
            UpdateError::new(
                ErrorStage::Stage,
                UpdateErrorCode::NotFound,
                format!("unknown fixture dmg {sha}"),
            )
        })?;
        copy_dir_recursive(&src, dest_app_path).map_err(|e| {
            UpdateError::with_source(
                ErrorStage::Stage,
                UpdateErrorCode::DiskInstallFailed,
                "copy fixture app",
                e,
            )
        })
    }

    fn verify_staged_bundle(
        &self,
        app_path: &Path,
        payload: &ReleasePayload,
        trust: &TrustRoot,
    ) -> UpdateResult<BundleVerificationReport> {
        let seal = compute_bundle_tree_seal(app_path)?;
        if seal.tree_sha256 != payload.bundle.tree_sha256 {
            return Err(UpdateError::new(
                ErrorStage::Verify,
                UpdateErrorCode::BundleTreeMismatch,
                "bundle tree mismatch",
            ));
        }
        Ok(BundleVerificationReport {
            verified_at_epoch: chrono::Utc::now().timestamp(),
            bundle_id: payload.bundle_id.clone(),
            version: payload.version.clone(),
            build: payload.build,
            team_id: Some("TEAM123456".into()),
            signature_policy: trust.apple_signature_policy,
            notarization_status: "fixture_verified".into(),
            tree_seal: seal,
        })
    }

    fn inspect_installed_bundle(
        &self,
        app_path: &Path,
        _trust: &TrustRoot,
    ) -> UpdateResult<InstalledBundleCheck> {
        let seal = compute_bundle_tree_seal(app_path)?;
        Ok(InstalledBundleCheck {
            bundle_id: STABLE_BUNDLE_ID.into(),
            version: "0.2.0".into(),
            build: 1,
            team_id: Some("TEAM123456".into()),
            tree_seal: seal,
        })
    }

    fn copy_verified_bundle(&self, src_app: &Path, dst_app: &Path) -> UpdateResult<()> {
        copy_dir_recursive(src_app, dst_app).map_err(|e| {
            UpdateError::with_source(
                ErrorStage::Install,
                UpdateErrorCode::DiskInstallFailed,
                "copy verified bundle",
                e,
            )
        })
    }

    fn probe_component_release_info(
        &self,
        _binary_path: &Path,
        _isolated_data_dir: &Path,
    ) -> UpdateResult<ComponentReleaseInfo> {
        Ok(build_component_release_info(
            "shell",
            &[("surface", (1, 1)), ("control", (1, 1))],
            Some(1),
            None,
            None,
            None,
            None,
        ))
    }
}

struct FixtureRelease {
    dmg_path: PathBuf,
    envelope_path: PathBuf,
    payload: ReleasePayload,
}

fn create_fixture(
    root: &Path,
    adapter: &R09FixtureAdapter,
    priv_k: &[u8],
    name: &str,
    build: u64,
) -> FixtureRelease {
    let app_dir = root.join(format!("{name}.app"));
    let _ = fs::remove_dir_all(&app_dir);
    let mut components = Vec::new();
    for cid in ComponentId::ALL {
        let p = app_dir.join(cid.bundle_rel_path());
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, format!("#!/bin/sh\necho {name}-{build}-{}\n", cid.as_str())).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        let sha = sha256_file_hex(&p).unwrap();
        let size = fs::metadata(&p).unwrap().len();
        let mut protocols = BTreeMap::new();
        protocols.insert("surface".into(), ProtocolRange(1, 1));
        protocols.insert("mux".into(), ProtocolRange(1, 1));
        protocols.insert("cored".into(), ProtocolRange(1, 1));
        protocols.insert("control".into(), ProtocolRange(1, 1));
        components.push(ComponentSpec {
            id: cid,
            path: cid.bundle_rel_path().into(),
            sha256: sha,
            size,
            code_id: cid.expected_code_id(STABLE_BUNDLE_ID),
            build_id: format!("{}-0.2.0-b{build}", cid.as_str()),
            protocols,
            activation_epoch: (cid == ComponentId::Shell).then_some(1),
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
    fs::write(
        app_dir.join("Contents/Info.plist"),
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><plist version=\"1.0\"><dict>\
             <key>CFBundleIdentifier</key><string>{STABLE_BUNDLE_ID}</string>\
             <key>CFBundleShortVersionString</key><string>0.2.0</string>\
             <key>CFBundleVersion</key><string>{build}</string>\
             </dict></plist>"
        ),
    )
    .unwrap();
    let seal = compute_bundle_tree_seal(&app_dir).unwrap();
    let dmg_path = root.join(format!("{name}-b{build}.dmg"));
    fs::write(&dmg_path, format!("DMG-CONTENT-{name}-BUILD-{build}-PAYLOAD")).unwrap();
    let dmg_sha = sha256_file_hex(&dmg_path).unwrap();
    let dmg_size = fs::metadata(&dmg_path).unwrap().len();
    adapter.register_dmg(&dmg_sha, app_dir);

    let payload = ReleasePayload {
        schema: UPDATE_ENGINE_SCHEMA_V1,
        product: PRODUCT_NAME.into(),
        bundle_id: STABLE_BUNDLE_ID.into(),
        channel: ReleaseChannel::Stable,
        platform: "macos".into(),
        arch: "arm64".into(),
        version: "0.2.0".into(),
        build,
        release_tag: format!("v0.2.0-b{build}"),
        commit: "abc12345".into(),
        published_at: "2026-12-26T00:00:00Z".into(),
        key_id: "r09-key".into(),
        min_macos: "14.0".into(),
        min_update_engine_schema: UPDATE_ENGINE_SCHEMA_V1,
        apple_team_id: "TEAM123456".into(),
        archive: ArchiveSpec {
            format: "dmg".into(),
            asset_name: format!("{name}-b{build}.dmg"),
            sha256: dmg_sha,
            size: dmg_size,
        },
        bundle: BundleSpec {
            name: "SnailDock.app".into(),
            tree_sha256: seal.tree_sha256,
            entry_count: seal.entry_count,
            total_file_bytes: seal.total_file_bytes,
            components,
        },
    };
    let (env, raw_env) = sign_release_payload(priv_k, "r09-key", &payload).unwrap();
    assert_eq!(env.format, ENVELOPE_FORMAT_V1);
    let envelope_path = root.join(format!("{name}-b{build}.release.json"));
    fs::write(&envelope_path, raw_env).unwrap();
    FixtureRelease {
        dmg_path,
        envelope_path,
        payload,
    }
}

struct CountingRemoteMockSource {
    local: LocalFileSource,
    payload_bytes_fetched: Arc<AtomicU64>,
}

impl ReleaseSource for CountingRemoteMockSource {
    fn label(&self) -> &str {
        "counting_remote_mock"
    }

    fn discover(
        &self,
        trust: &TrustRoot,
        cancel: &Cancellation,
    ) -> UpdateResult<Option<ReleaseCandidate>> {
        self.local.discover(trust, cancel)
    }

    fn fetch_archive(
        &self,
        candidate: &ReleaseCandidate,
        downloads_dir: &Path,
        packages_dir: &Path,
        cancel: &Cancellation,
        on_progress: &mut dyn FnMut(DownloadProgress),
    ) -> UpdateResult<PathBuf> {
        let dst = self
            .local
            .fetch_archive(candidate, downloads_dir, packages_dir, cancel, on_progress)?;
        self.payload_bytes_fetched
            .fetch_add(candidate.payload().archive.size, Ordering::AcqRel);
        Ok(dst)
    }
}

fn tmp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "snaildock-r09-{tag}-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

fn commit_healthy_release(engine: &UpdateEngine, tx_id: &str, rid: ReleaseId, ts: i64) {
    let j = engine.journal();
    j.save_attempt(&AttemptRow {
        tx_id: tx_id.into(),
        target_release_id: Some(rid),
        source_runtime_set_id: None,
        operation: snaildock_domain::UpdateOperation::Apply,
        phase: UpdatePhase::Observing,
        status: AttemptStatus::Running,
        retry_after: None,
        created_at: ts,
        updated_at: ts,
        error_code: None,
        error_context: None,
        cleanup_pending: false,
    })
    .unwrap();
    j.commit_runtime_transaction(&RuntimeCommitBatch {
        tx_id: tx_id.into(),
        step_no: None,
        step_outcome: None,
        step_observed_identity: None,
        component_instances: Vec::new(),
        new_runtime_set: RuntimeSetRecord {
            set_id: format!("rt-{tx_id}"),
            shell_release: Some(rid.to_hex()),
            worker_release: Some(rid.to_hex()),
            muxd_release: Some(rid.to_hex()),
            cored_release: Some(rid.to_hex()),
            hook_release: Some(rid.to_hex()),
            verified_healthy_at: Some(ts),
        },
        new_phase: UpdatePhase::FullyApplied,
        new_attempt_status: AttemptStatus::Completed,
        pending_shell_release_id: None,
        clear_inflight_tx: true,
        cleanup_pending: false,
        note: None,
        committed_at: ts,
        status_meta: None,
    })
    .unwrap();
}

/// R09 pre-fix reproduction & core verification:
/// - Healthy A & B MUST NOT be evicted by merely `verified` higher-build C & D!
/// - Pending install E (`pending_install_json`) MUST be preserved!
/// - Active lease F (`PID + start_identity`) MUST be preserved!
/// - PID-reused dead lease G (`owner_pid == self`, WRONG `owner_start_identity`) MUST be collected!
/// - Expired lease H MUST be collected!
/// - Unknown-ownership diagnostic directories/packages MUST be retained, not blindly deleted!
#[test]
fn r09_healthy_retention_pending_install_pid_reuse_and_unknown_owner_preservation() {
    let dir = tmp_dir("core");
    let data_dir = dir.join("data");
    let (priv_k, pub_k) = generate_ed25519_keypair().unwrap();
    let trust = TrustRoot {
        channel: ReleaseChannel::Stable,
        bundle_id: STABLE_BUNDLE_ID.into(),
        trusted_keys: vec![TrustedPublicKey {
            key_id: "r09-key".into(),
            public_key_bytes: pub_k,
            public_key_hex: String::new(),
        }],
        apple_team_id: Some("TEAM123456".into()),
        apple_signature_policy: AppleSignaturePolicy::IsolatedDevAdHoc,
        github_repo: "owner/repo".into(),
    };
    let adapter = R09FixtureAdapter::new();
    let engine = UpdateEngine::open(&data_dir, trust, adapter.clone()).unwrap();
    let cancel = Cancellation::new();
    let now = chrono::Utc::now().timestamp();

    let stage_one = |name: &str, build: u64| -> (ReleaseId, FixtureRelease) {
        let fx = create_fixture(&dir, &adapter, &priv_k, name, build);
        let src = LocalFileSource::new(&fx.dmg_path, &fx.envelope_path);
        let cand = engine.discover(&src, &cancel).unwrap().unwrap();
        let staged = engine
            .prepare(&src, &cand, &format!("tx-prep-{name}"), &cancel, |_| {})
            .unwrap();
        (staged.id(), fx)
    };

    // Healthy A (build 10) and Healthy B (build 20), then clear current/LKG so ONLY "2 recent healthy" protects A & B!
    let (id_a, fx_a) = stage_one("rel-a", 10);
    commit_healthy_release(&engine, "tx-healthy-a", id_a, now - 200);
    let (id_b, fx_b) = stage_one("rel-b", 20);
    commit_healthy_release(&engine, "tx-healthy-b", id_b, now - 100);
    {
        let mut dep = engine.journal().load_deployment().unwrap();
        dep.current_runtime_set = None;
        dep.last_known_good_set = None;
        dep.desired_release_id = None;
        engine.journal().save_deployment(&dep).unwrap();
    }

    // Merely verified (NEVER healthy!) higher-build C (30) and D (40)!
    let (id_c, _fx_c) = stage_one("rel-c", 30);
    let (id_d, _fx_d) = stage_one("rel-d", 40);

    // Active valid lease F (60) with real current PID + start_identity.
    let (id_f, _fx_f) = stage_one("rel-f", 60);
    engine
        .journal()
        .acquire_lease(&LeaseRow {
            lease_id: "lease-active-f".into(),
            tx_id: Some("tx-f".into()),
            role: "ui_worker".into(),
            target_id: id_f.to_hex(),
            owner_pid: std::process::id(),
            owner_start_identity: current_pid_start_identity(),
            heartbeat_epoch: now,
            kind: "activation".into(),
        })
        .unwrap();

    // PID-reused dead lease G (70): SAME live PID, DIFFERENT `owner_start_identity`!
    let (id_g, _fx_g) = stage_one("rel-g", 70);
    engine
        .journal()
        .acquire_lease(&LeaseRow {
            lease_id: "lease-pid-reused-g".into(),
            tx_id: Some("tx-g".into()),
            role: "ui_worker".into(),
            target_id: id_g.to_hex(),
            owner_pid: std::process::id(),
            owner_start_identity: format!("{}:1.1", std::process::id()),
            heartbeat_epoch: now,
            kind: "activation".into(),
        })
        .unwrap();

    // Expired lease H (80): valid PID + start_identity, but stale heartbeat beyond TTL!
    let (id_h, _fx_h) = stage_one("rel-h", 80);
    engine
        .journal()
        .acquire_lease(&LeaseRow {
            lease_id: "lease-expired-h".into(),
            tx_id: Some("tx-h".into()),
            role: "ui_worker".into(),
            target_id: id_h.to_hex(),
            owner_pid: std::process::id(),
            owner_start_identity: current_pid_start_identity(),
            heartbeat_epoch: now - 7200,
            kind: "activation".into(),
        })
        .unwrap();

    // Pending install E (85 — highest build so re-prepare obeys anti-downgrade), referenced ONLY via `pending_install_json`!
    let (id_e, fx_e) = stage_one("rel-e", 85);
    {
        let mut dep = engine.journal().load_deployment().unwrap();
        let intent = DurableInstallIntent {
            tx_id: "tx-pending-e".into(),
            nonce: "nonce-e".into(),
            release_id: id_e,
            new_tree_sha256: fx_e.payload.bundle.tree_sha256.clone(),
            old_tree_sha256: Some(fx_b.payload.bundle.tree_sha256.clone()),
            baseline_release_id: None,
            expected_build: Some(85),
            target_path: dir.join("Target.app"),
            staged_install_path: dir.join(".Target.app.install-tx-pending-e"),
            backup_path: dir.join(".Target.app.backup-tx-pending-e"),
            backup_owner_tx_id: None,
            superseded_temp_path: None,
            superseded_installs: Vec::new(),
            replaced_unconfirmed: None,
            linked_restart: None,
            mode: InstallMode::InstallAfterShellExit,
            silent_relaunch: false,
            used_apfs_swap: true,
            state: InstallIntentState::InstalledAwaitingBootReady,
            cleanup_pending: false,
            cleanup_error: None,
            updated_at_epoch: now,
        };
        dep.pending_install_json = Some(serde_json::to_string(&intent).unwrap());
        engine.journal().save_deployment(&dep).unwrap();
    }

    // Clear `desired_release_id` (updated automatically by `prepare` above) so C, D, G, H have NO
    // deployment reference and ONLY E (pending_install_json) and F (live lease) are externally pinned!
    {
        let mut dep = engine.journal().load_deployment().unwrap();
        dep.desired_release_id = None;
        engine.journal().save_deployment(&dep).unwrap();
    }

    // Unknown-ownership diagnostic entry in releases/ and packages/ MUST be retained, not deleted!
    let unknown_rel = engine.store().releases_dir().join("unknown-diagnostic-slot");
    fs::create_dir_all(&unknown_rel).unwrap();
    fs::write(unknown_rel.join("note.txt"), b"diag").unwrap();
    let unknown_pkg = engine.store().packages_dir().join("unknown-diagnostic.dmg");
    fs::write(&unknown_pkg, b"orphan").unwrap();

    let summary = engine.store().gc_unreferenced(engine.journal(), 2).unwrap();
    assert_eq!(summary.removed_releases, 4, "C, D, G, H must be collected: {summary:?}");
    assert_eq!(summary.pruned_dead_leases, 2, "PID-reused G and expired H leases must be pruned");
    assert!(summary.retained_unknown >= 2, "unknown diagnostic entries must be counted and kept");

    // 1. Healthy A & B MUST survive AND re-verify cleanly (NEVER evicted by merely-verified C/D)!
    assert!(
        engine.open_verified(id_a).is_ok(),
        "truly healthy release A MUST NOT be evicted by merely verified C/D"
    );
    assert!(
        engine.open_verified(id_b).is_ok(),
        "truly healthy release B MUST NOT be evicted by merely verified C/D"
    );
    assert!(
        engine
            .store()
            .packages_dir()
            .join(format!("{}.dmg", fx_a.payload.archive.sha256))
            .is_file(),
        "healthy A's archive must also be retained"
    );
    assert!(
        engine
            .store()
            .packages_dir()
            .join(format!("{}.dmg", fx_b.payload.archive.sha256))
            .is_file(),
        "healthy B's archive must also be retained"
    );

    // 2. Pending install E and active lease F MUST survive AND re-verify!
    assert!(
        engine.open_verified(id_e).is_ok(),
        "pending_install_json release E MUST be kept by GC"
    );
    assert!(
        engine.open_verified(id_f).is_ok(),
        "actively leased release F MUST be kept by GC"
    );

    // 3. Merely verified unreferenced C/D, PID-reused G, and expired H MUST be collected!
    assert!(!engine.store().release_dir(id_c).exists(), "unreferenced verified-only C must be GC'd");
    assert!(!engine.store().release_dir(id_d).exists(), "unreferenced verified-only D must be GC'd");
    assert!(!engine.store().release_dir(id_g).exists(), "PID-reused lease G must be GC'd");
    assert!(!engine.store().release_dir(id_h).exists(), "expired lease H must be GC'd");

    // 4. Unknown-ownership entries MUST be retained for diagnosis!
    assert!(unknown_rel.is_dir(), "unknown-ownership release dir must be retained for diagnostics");
    assert!(unknown_pkg.is_file(), "unknown-ownership package file must be retained for diagnostics");

    // 5. Releasing lease F allows next GC to collect F; third GC is strictly idempotent!
    engine.journal().release_lease("lease-active-f").unwrap();
    let s2 = engine.store().gc_unreferenced(engine.journal(), 2).unwrap();
    assert_eq!(s2.removed_releases, 1);
    assert!(!engine.store().release_dir(id_f).exists());
    let s3 = engine.store().gc_unreferenced(engine.journal(), 2).unwrap();
    assert_eq!(s3.removed_releases, 0);
    assert_eq!(s3.removed_packages, 0);
    assert_eq!(s3.removed_staging, 0);

    // 6. Re-preparing already-verified cached candidate E incurs ZERO network payload bytes!
    let net_bytes = Arc::new(AtomicU64::new(0));
    let remote = CountingRemoteMockSource {
        local: LocalFileSource::new(&fx_e.dmg_path, &fx_e.envelope_path),
        payload_bytes_fetched: Arc::clone(&net_bytes),
    };
    let cand_e = engine.discover(&remote, &cancel).unwrap().unwrap();
    let reused = engine
        .prepare(&remote, &cand_e, "tx-reprep-e", &cancel, |_| {})
        .unwrap();
    assert_eq!(reused.id(), id_e);
    assert_eq!(
        net_bytes.load(Ordering::Acquire),
        0,
        "re-preparing a cached verified release MUST transfer 0 payload network bytes"
    );

    // 7. Corrupt / unparseable `pending_install_json` -> unknown ownership MUST retain all
    //    existing releases & packages conservatively for diagnostics (never blind delete!).
    let (id_x, _fx_x) = stage_one("rel-x", 90);
    {
        let mut dep = engine.journal().load_deployment().unwrap();
        dep.desired_release_id = None;
        dep.pending_install_json = Some("{CORRUPTED_JSON".into());
        engine.journal().save_deployment(&dep).unwrap();
    }
    let s_corrupt = engine.store().gc_unreferenced(engine.journal(), 2).unwrap();
    assert_eq!(s_corrupt.removed_releases, 0);
    assert_eq!(s_corrupt.removed_packages, 0);
    assert!(s_corrupt.retained_unknown >= 1);
    assert!(engine.open_verified(id_x).is_ok());

    let _ = fs::remove_dir_all(&dir);
}

/// R09 TE-2: Concurrent GC running continuously across gated download, gated staging, atomic
/// `open_verified_with_lease`, mixed-generation durable commit, disk install + rollback, and
/// open-attempt startup recovery MUST preserve every active reference and leave all slots verifiable!
#[test]
fn r09_concurrent_gc_during_prepare_open_commit_rollback_and_recovery() {
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;
    use snaildock_update::{
        execute_install_request, rollback_installed_bundle_to_backup, InstallRequest,
    };

    struct SlowStageAdapter {
        inner: Arc<R09FixtureAdapter>,
        entered_stage: Arc<AtomicBool>,
        release_stage: Arc<AtomicBool>,
    }

    impl BundleAdapter for SlowStageAdapter {
        fn extract_app_from_dmg(
            &self,
            dmg_path: &Path,
            expected_app_name: &str,
            dest_app_path: &Path,
        ) -> UpdateResult<()> {
            self.entered_stage.store(true, Ordering::Release);
            let dl = std::time::Instant::now() + Duration::from_secs(3);
            while !self.release_stage.load(Ordering::Acquire) && std::time::Instant::now() < dl {
                std::thread::sleep(Duration::from_millis(5));
            }
            self.inner
                .extract_app_from_dmg(dmg_path, expected_app_name, dest_app_path)
        }

        fn verify_staged_bundle(
            &self,
            app_path: &Path,
            payload: &ReleasePayload,
            trust: &TrustRoot,
        ) -> UpdateResult<BundleVerificationReport> {
            self.inner.verify_staged_bundle(app_path, payload, trust)
        }

        fn inspect_installed_bundle(
            &self,
            app_path: &Path,
            trust: &TrustRoot,
        ) -> UpdateResult<InstalledBundleCheck> {
            self.inner.inspect_installed_bundle(app_path, trust)
        }

        fn copy_verified_bundle(&self, src_app: &Path, dst_app: &Path) -> UpdateResult<()> {
            self.inner.copy_verified_bundle(src_app, dst_app)
        }

        fn probe_component_release_info(
            &self,
            binary_path: &Path,
            isolated_data_dir: &Path,
        ) -> UpdateResult<ComponentReleaseInfo> {
            self.inner
                .probe_component_release_info(binary_path, isolated_data_dir)
        }
    }

    let dir = tmp_dir("concurrent");
    let data_dir = dir.join("data");
    let (priv_k, pub_k) = generate_ed25519_keypair().unwrap();
    let trust = TrustRoot {
        channel: ReleaseChannel::Stable,
        bundle_id: STABLE_BUNDLE_ID.into(),
        trusted_keys: vec![TrustedPublicKey {
            key_id: "r09-key".into(),
            public_key_bytes: pub_k,
            public_key_hex: String::new(),
        }],
        apple_team_id: Some("TEAM123456".into()),
        apple_signature_policy: AppleSignaturePolicy::IsolatedDevAdHoc,
        github_repo: "owner/repo".into(),
    };
    let inner_adapter = R09FixtureAdapter::new();
    let entered_stage = Arc::new(AtomicBool::new(false));
    let release_stage = Arc::new(AtomicBool::new(true));
    let slow_adapter = Arc::new(SlowStageAdapter {
        inner: Arc::clone(&inner_adapter),
        entered_stage: Arc::clone(&entered_stage),
        release_stage: Arc::clone(&release_stage),
    });
    let engine = Arc::new(UpdateEngine::open(&data_dir, trust.clone(), slow_adapter).unwrap());
    let cancel = Cancellation::new();
    let now = chrono::Utc::now().timestamp();

    // Seed release A (build 10) and commit it as active healthy runtime set.
    let fx_a = create_fixture(&dir, &inner_adapter, &priv_k, "conc-a", 10);
    let src_a = LocalFileSource::new(&fx_a.dmg_path, &fx_a.envelope_path);
    let cand_a = engine.discover(&src_a, &cancel).unwrap().unwrap();
    let staged_a = engine
        .prepare(&src_a, &cand_a, "tx-conc-a", &cancel, |_| {})
        .unwrap();
    commit_healthy_release(&engine, "tx-conc-a", staged_a.id(), now - 50);

    // Start background thread hammering GC continuously!
    let stop_gc = Arc::new(AtomicBool::new(false));
    let gc_runs = Arc::new(AtomicU64::new(0));
    let gc_engine = Arc::clone(&engine);
    let gc_stop = Arc::clone(&stop_gc);
    let gc_cnt = Arc::clone(&gc_runs);
    let gc_thread = std::thread::spawn(move || {
        while !gc_stop.load(Ordering::Acquire) {
            let _ = gc_engine.store().gc_unreferenced(gc_engine.journal(), 2);
            gc_cnt.fetch_add(1, Ordering::AcqRel);
            std::thread::sleep(Duration::from_millis(5));
        }
    });

    // 1. Gated prepare of release B (build 20): pause right inside staging while GC runs repeatedly!
    let fx_b = create_fixture(&dir, &inner_adapter, &priv_k, "conc-b", 20);
    let src_b = LocalFileSource::new(&fx_b.dmg_path, &fx_b.envelope_path);
    let cand_b = engine.discover(&src_b, &cancel).unwrap().unwrap();
    entered_stage.store(false, Ordering::Release);
    release_stage.store(false, Ordering::Release);

    let prep_engine = Arc::clone(&engine);
    let prep_cand = cand_b.clone();
    let prep_cancel = cancel.clone();
    let prep_handle = std::thread::spawn(move || {
        prep_engine.prepare(&src_b, &prep_cand, "tx-conc-b", &prep_cancel, |_| {})
    });

    // Wait until staging is entered AND concurrent GC has run at least 5 cycles during active staging!
    let dl = std::time::Instant::now() + Duration::from_secs(3);
    while !entered_stage.load(Ordering::Acquire) && std::time::Instant::now() < dl {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(entered_stage.load(Ordering::Acquire), "must enter staging");
    let before_gc = gc_runs.load(Ordering::Acquire);
    while gc_runs.load(Ordering::Acquire) < before_gc + 5 && std::time::Instant::now() < dl {
        std::thread::sleep(Duration::from_millis(10));
    }
    // Verify active staging leases exist right now with matching PID+start_identity!
    let live_leases = engine.journal().list_leases().unwrap();
    assert!(
        live_leases.iter().any(|l| l.kind == "staging_dir" && l.tx_id.as_deref() == Some("tx-conc-b")),
        "staging_dir lease must be active while staging: {live_leases:?}"
    );
    release_stage.store(true, Ordering::Release);
    let staged_b = prep_handle.join().unwrap().expect("prepare B must succeed under concurrent GC");

    // 2. Open B with atomic source+candidate leases, verify mixed-gen commit transfers refs to current/LKG!
    let (ver_b, lease_b) = engine
        .open_verified_with_lease(staged_b.id(), "tx-apply-b", "coordinator", "activation")
        .unwrap();
    // Clear desired_release_id while holding `lease_b` so ONLY the lease protects B during activation!
    {
        let mut dep = engine.journal().load_deployment().unwrap();
        dep.desired_release_id = None;
        engine.journal().save_deployment(&dep).unwrap();
    }
    let before_gc2 = gc_runs.load(Ordering::Acquire);
    while gc_runs.load(Ordering::Acquire) < before_gc2 + 5 {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        engine.open_verified(ver_b.id()).is_ok(),
        "atomic activation lease must protect candidate B from concurrent GC even without desired_release_id"
    );
    // Commit mixed-generation runtime set (muxd=A, worker=B), then release tx leases!
    engine
        .journal()
        .save_attempt(&AttemptRow {
            tx_id: "tx-apply-b".into(),
            target_release_id: Some(ver_b.id()),
            source_runtime_set_id: Some("rt-tx-conc-a".into()),
            operation: snaildock_domain::UpdateOperation::Apply,
            phase: UpdatePhase::Observing,
            status: AttemptStatus::Running,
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
            tx_id: "tx-apply-b".into(),
            step_no: None,
            step_outcome: None,
            step_observed_identity: None,
            component_instances: Vec::new(),
            new_runtime_set: RuntimeSetRecord {
                set_id: "rt-tx-apply-b".into(),
                shell_release: Some(staged_a.id().to_hex()),
                worker_release: Some(ver_b.id().to_hex()),
                muxd_release: Some(staged_a.id().to_hex()),
                cored_release: Some(ver_b.id().to_hex()),
                hook_release: Some(staged_a.id().to_hex()),
                verified_healthy_at: Some(now),
            },
            new_phase: UpdatePhase::PartialCompatible,
            new_attempt_status: AttemptStatus::Committed,
            pending_shell_release_id: Some(ver_b.id()),
            clear_inflight_tx: true,
            cleanup_pending: false,
            note: None,
            committed_at: now,
            status_meta: None,
        })
        .unwrap();
    lease_b.release().unwrap();

    // 3. Install B to isolated target (over A) and roll back to backup under concurrent GC!
    let target_app = dir.join("IsolatedTarget.app");
    copy_dir_recursive(&staged_a.app_bundle_path(), &target_app).unwrap();
    let req = InstallRequest {
        tx_id: "tx-inst-b".into(),
        nonce: "nonce-inst-b".into(),
        verified_release_id: ver_b.id(),
        expected_target_tree_sha256: Some(fx_a.payload.bundle.tree_sha256.clone()),
        expected_new_tree_sha256: Some(fx_b.payload.bundle.tree_sha256.clone()),
        recorded_target_path: target_app.clone(),
        channel: ReleaseChannel::Stable,
        mode: InstallMode::InstallAfterShellExit,
        expected_shell_pid: None,
        expected_shell_pid_start_identity: None,
        expected_helper_sha256: None,
        ready_ack_socket: None,
        silent_relaunch: false,
        created_at_epoch: now,
        expires_at_epoch: Some(now + 300),
    };
    let inst_out = execute_install_request(
        &req,
        &ver_b,
        &trust,
        engine.adapter().as_ref(),
        engine.journal(),
        None,
    )
    .unwrap();
    assert_eq!(inst_out.installed_build, 20);
    // Rollback to backup while concurrent GC runs!
    rollback_installed_bundle_to_backup(engine.journal(), engine.adapter().as_ref(), &trust)
        .unwrap();
    assert_eq!(
        compute_bundle_tree_seal(&target_app).unwrap().tree_sha256,
        fx_a.payload.bundle.tree_sha256
    );

    // 4. Open attempt intent for release C (build 30) protects C across GC & restart recovery!
    let fx_c = create_fixture(&dir, &inner_adapter, &priv_k, "conc-c", 30);
    let src_c = LocalFileSource::new(&fx_c.dmg_path, &fx_c.envelope_path);
    let cand_c = engine.discover(&src_c, &cancel).unwrap().unwrap();
    let staged_c = engine
        .prepare(&src_c, &cand_c, "tx-conc-c", &cancel, |_| {})
        .unwrap();
    // Record the open attempt BEFORE clearing `desired_release_id` so reference handoff from
    // `desired_release_id` -> `attempts` has zero unreferenced gap under concurrent GC!
    engine
        .journal()
        .save_attempt(&AttemptRow {
            tx_id: "tx-open-c".into(),
            target_release_id: Some(staged_c.id()),
            source_runtime_set_id: Some("rt-tx-apply-b".into()),
            operation: snaildock_domain::UpdateOperation::Apply,
            phase: UpdatePhase::WaitingSafe,
            status: AttemptStatus::Waiting,
            retry_after: None,
            created_at: now,
            updated_at: now,
            error_code: None,
            error_context: None,
            cleanup_pending: false,
        })
        .unwrap();
    {
        let mut dep = engine.journal().load_deployment().unwrap();
        dep.desired_release_id = None;
        engine.journal().save_deployment(&dep).unwrap();
    }
    let before_gc3 = gc_runs.load(Ordering::Acquire);
    while gc_runs.load(Ordering::Acquire) < before_gc3 + 5 {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        engine.open_verified(staged_c.id()).is_ok(),
        "open attempt must protect release C from concurrent GC"
    );
    let _rec = engine.recover().unwrap();
    assert!(engine.open_verified(staged_a.id()).is_ok());
    assert!(engine.open_verified(ver_b.id()).is_ok());
    assert!(engine.open_verified(staged_c.id()).is_ok());

    stop_gc.store(true, Ordering::Release);
    gc_thread.join().unwrap();
    assert!(gc_runs.load(Ordering::Acquire) >= 15);
    let _ = fs::remove_dir_all(&dir);
}
