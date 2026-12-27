//! R02 Journal Transaction, Schema Migration & Step Recovery E2E Tests
//! (`docs/updates.md`).

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use rusqlite::Connection;
use snaildock_domain::{
    build_component_release_info, ComponentReleaseInfo, UpdateOperation, UpdatePhase,
    SHELL_ACTIVATION_EPOCH,
};
use snaildock_update::{
    generate_ed25519_keypair, AppleSignaturePolicy, AttemptRecoveryOutcome, AttemptRow,
    AttemptStatus, BundleAdapter, BundleVerificationReport, ComponentId, ComponentInstanceRow,
    ErrorStage, InstalledBundleCheck, JournalFaultPoint, LeaseRow, ObservedStepProbe,
    ReleaseChannel, ReleaseId, ReleasePayload, RuntimeCommitBatch, RuntimeSetRecord,
    StepRecoveryDisposition, TrustRoot, TrustedPublicKey, UpdateEngine, UpdateError,
    UpdateErrorCode, UpdateResult, JOURNAL_SCHEMA_VERSION, STABLE_BUNDLE_ID,
};

fn make_temp_dir(tag: &str) -> PathBuf {
    static SEQ: AtomicUsize = AtomicUsize::new(1);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = PathBuf::from(format!("/tmp/snaildock-r02-upd-{tag}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

struct DummyAdapter;
impl BundleAdapter for DummyAdapter {
    fn extract_app_from_dmg(
        &self,
        _: &std::path::Path,
        _: &str,
        _: &std::path::Path,
    ) -> UpdateResult<()> {
        Err(UpdateError::new(
            ErrorStage::Extract,
            UpdateErrorCode::Internal,
            "unused",
        ))
    }
    fn verify_staged_bundle(
        &self,
        _: &std::path::Path,
        _: &ReleasePayload,
        _: &TrustRoot,
    ) -> UpdateResult<BundleVerificationReport> {
        Err(UpdateError::new(
            ErrorStage::Verify,
            UpdateErrorCode::Internal,
            "unused",
        ))
    }
    fn inspect_installed_bundle(
        &self,
        _: &std::path::Path,
        _: &TrustRoot,
    ) -> UpdateResult<InstalledBundleCheck> {
        Err(UpdateError::new(
            ErrorStage::Verify,
            UpdateErrorCode::Internal,
            "unused",
        ))
    }
    fn copy_verified_bundle(&self, _: &std::path::Path, _: &std::path::Path) -> UpdateResult<()> {
        Ok(())
    }
    fn probe_component_release_info(
        &self,
        _: &std::path::Path,
        _: &std::path::Path,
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

fn test_trust() -> TrustRoot {
    let (_priv_k, pub_k) = generate_ed25519_keypair().unwrap();
    TrustRoot::custom_for_channel(
        ReleaseChannel::Stable,
        STABLE_BUNDLE_ID,
        vec![TrustedPublicKey::from_bytes("k1", pub_k)],
        Some("TESTTEAM01".into()),
        AppleSignaturePolicy::DeveloperIdNotarized,
        "owner/repo",
    )
    .unwrap()
}

fn make_component_set(
    rid: ReleaseId,
    tag: &str,
    tx_id: &str,
    now: i64,
) -> Vec<ComponentInstanceRow> {
    ComponentId::ALL
        .into_iter()
        .enumerate()
        .map(|(i, role)| ComponentInstanceRow {
            role,
            release_id: Some(rid),
            bootstrap_id: None,
            component_hash: format!("hash-{tag}-{}", role.as_str()),
            build_id: format!("build-{tag}-{}", role.as_str()),
            pid: 1000 + i as u32,
            pid_start_identity: format!("{}:100.0", 1000 + i),
            exec_generation: 1,
            protocol_json: "{}".into(),
            writer_epoch: 1,
            health: "healthy".into(),
            tx_id: Some(tx_id.to_string()),
            updated_at: now,
        })
        .collect()
}

#[test]
fn r02_recover_must_detect_ambiguous_unrecorded_daemon_step() {
    let dir = make_temp_dir("ambiguous");
    let engine = UpdateEngine::open(&dir, test_trust(), Arc::new(DummyAdapter)).unwrap();

    let now = chrono::Utc::now().timestamp();
    engine
        .journal()
        .save_attempt(&AttemptRow {
            tx_id: "tx-ambig-1".into(),
            target_release_id: None,
            source_runtime_set_id: None,
            operation: UpdateOperation::Apply,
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
    engine
        .journal()
        .record_step_intent(
            "tx-ambig-1",
            3,
            "handoff_muxd",
            &serde_json::json!({
                "tx_id": "tx-ambig-1",
                "target_component_hash": "aaaa",
                "source_component_hash": "bbbb",
                "expected_epoch": 1
            }),
        )
        .unwrap();

    // Run recover TWICE: both MUST report needs_manual_recovery (stable, never cleared).
    let plan1 = engine.recover().unwrap();
    assert!(
        plan1.needs_manual_recovery,
        "recover() must require manual recovery for unrecorded ambiguous handoff_muxd step, got: {plan1:?}"
    );
    assert_eq!(plan1.attempt_recoveries.len(), 1);
    assert!(matches!(
        plan1.attempt_recoveries[0].outcome,
        AttemptRecoveryOutcome::RecoveryRequired { .. }
    ));

    let plan2 = engine.recover().unwrap();
    assert!(plan2.needs_manual_recovery);
    assert_eq!(plan2.attempt_recoveries.len(), 1);
    assert!(matches!(
        plan2.attempt_recoveries[0].outcome,
        AttemptRecoveryOutcome::RecoveryRequired { .. }
    ));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn r02_v1_to_v2_journal_migration_is_idempotent_and_preserves_rows() {
    let dir = make_temp_dir("migrate-v1");
    let update_root = dir.join("update");
    fs::create_dir_all(&update_root).unwrap();
    let db_path = update_root.join("state.db");

    // Create an authentic legacy v1 schema DB (WITHOUT cleanup_pending, boot_receipts, install_recovery_state).
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             INSERT INTO meta (key, value) VALUES ('schema_version', '1');
             CREATE TABLE releases (
                release_id TEXT PRIMARY KEY, channel TEXT NOT NULL, version TEXT NOT NULL,
                build INTEGER NOT NULL, release_tag TEXT NOT NULL, payload_digest TEXT NOT NULL,
                archive_digest TEXT NOT NULL, tree_sha256 TEXT NOT NULL, state TEXT NOT NULL,
                verified_at INTEGER, last_error_code TEXT, last_error_message TEXT
             );
             CREATE TABLE attempts (
                tx_id TEXT PRIMARY KEY, target_release_id TEXT, source_runtime_set_id TEXT,
                operation TEXT NOT NULL, phase TEXT NOT NULL, status TEXT NOT NULL,
                retry_after INTEGER, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL,
                error_code TEXT, error_context TEXT
             );
             CREATE TABLE steps (
                tx_id TEXT NOT NULL, step_no INTEGER NOT NULL, step_kind TEXT NOT NULL,
                intent_json TEXT NOT NULL, outcome_json TEXT, observed_identity_json TEXT,
                created_at INTEGER NOT NULL, UNIQUE(tx_id, step_no)
             );
             CREATE TABLE component_instances (
                role TEXT PRIMARY KEY, release_id TEXT, bootstrap_id TEXT, component_hash TEXT NOT NULL,
                build_id TEXT NOT NULL, pid INTEGER NOT NULL, pid_start_identity TEXT NOT NULL,
                exec_generation INTEGER NOT NULL, protocol_json TEXT NOT NULL, writer_epoch INTEGER NOT NULL,
                health TEXT NOT NULL, tx_id TEXT, updated_at INTEGER NOT NULL
             );
             CREATE TABLE deployment (
                id INTEGER PRIMARY KEY CHECK (id = 1), current_runtime_set_json TEXT,
                last_known_good_set_json TEXT, installed_bundle_identity_json TEXT,
                desired_release_id TEXT, pending_shell_release_id TEXT, inflight_tx_id TEXT,
                boot_epoch INTEGER NOT NULL DEFAULT 0, high_water_build INTEGER NOT NULL DEFAULT 0,
                high_water_release_id TEXT, bootstrap_anchor_json TEXT, pending_install_json TEXT
             );
             CREATE TABLE leases (
                lease_id TEXT PRIMARY KEY, tx_id TEXT, role TEXT NOT NULL, target_id TEXT NOT NULL,
                owner_pid INTEGER NOT NULL, owner_start_identity TEXT NOT NULL,
                heartbeat_epoch INTEGER NOT NULL, kind TEXT NOT NULL
             );
             CREATE TABLE quarantines (
                target_key TEXT PRIMARY KEY, target_kind TEXT NOT NULL, stage TEXT NOT NULL,
                reason TEXT NOT NULL, failure_count INTEGER NOT NULL, last_failure_epoch INTEGER NOT NULL,
                retry_policy TEXT NOT NULL, reviewed_at INTEGER
             );
             INSERT INTO attempts (tx_id, operation, phase, status, created_at, updated_at)
             VALUES ('legacy-tx-1', '\"apply\"', '\"fully_applied\"', 'completed', 100, 100);
             INSERT INTO deployment (id, boot_epoch, high_water_build) VALUES (1, 7, 42);",
        )
        .unwrap();
    }

    let trust = test_trust();
    // Open #1 migrates v1 -> v2 cleanly and preserves rows!
    {
        let eng = UpdateEngine::open(&dir, trust.clone(), Arc::new(DummyAdapter)).unwrap();
        let att = eng.journal().load_attempt("legacy-tx-1").unwrap().unwrap();
        assert_eq!(att.status, AttemptStatus::Completed);
        assert!(!att.cleanup_pending);
        let dep = eng.journal().load_deployment().unwrap();
        assert_eq!(dep.boot_epoch, 7);
        assert_eq!(dep.high_water_build, 42);
    }
    // Open #2 is idempotent!
    {
        let eng = UpdateEngine::open(&dir, trust.clone(), Arc::new(DummyAdapter)).unwrap();
        let conn = Connection::open(&db_path).unwrap();
        let ver: String = conn
            .query_row("SELECT value FROM meta WHERE key = 'schema_version'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ver, JOURNAL_SCHEMA_VERSION.to_string());
        assert_eq!(eng.journal().load_deployment().unwrap().high_water_build, 42);
    }
    // Unsupported future schema version MUST fail closed with SchemaUnsupported.
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute("UPDATE meta SET value = '999' WHERE key = 'schema_version'", [])
            .unwrap();
    }
    let err = UpdateEngine::open(&dir, trust, Arc::new(DummyAdapter))
        .err()
        .expect("future schema version must be rejected");
    assert_eq!(err.code, UpdateErrorCode::SchemaUnsupported);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn r02_atomic_runtime_commit_rolls_back_component_rows_on_write_and_disk_full_faults() {
    let dir = make_temp_dir("atomic-tx");
    let engine = UpdateEngine::open(&dir, test_trust(), Arc::new(DummyAdapter)).unwrap();
    let now = chrono::Utc::now().timestamp();
    let rid_v1 = ReleaseId::from_payload_bytes(b"v1-release");
    let rid_v2 = ReleaseId::from_payload_bytes(b"v2-release");

    // Seed baseline healthy v1 runtime set + all 5 component rows.
    engine
        .journal()
        .save_attempt(&AttemptRow {
            tx_id: "tx-v1".into(),
            target_release_id: Some(rid_v1),
            source_runtime_set_id: None,
            operation: UpdateOperation::Apply,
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
            tx_id: "tx-v1".into(),
            step_no: None,
            step_outcome: None,
            step_observed_identity: None,
            component_instances: make_component_set(rid_v1, "v1", "tx-v1", now),
            new_runtime_set: RuntimeSetRecord {
                set_id: "rt-tx-v1".into(),
                shell_release: Some(rid_v1.to_hex()),
                worker_release: Some(rid_v1.to_hex()),
                muxd_release: Some(rid_v1.to_hex()),
                cored_release: Some(rid_v1.to_hex()),
                hook_release: Some(rid_v1.to_hex()),
                verified_healthy_at: Some(now),
            },
            new_phase: UpdatePhase::FullyApplied,
            new_attempt_status: AttemptStatus::Completed,
            pending_shell_release_id: None,
            clear_inflight_tx: true,
            cleanup_pending: false,
            note: None,
            committed_at: now,
            status_meta: None,
        })
        .unwrap();

    // Prepare v2 attempt + cutover_worker intent.
    engine
        .journal()
        .save_attempt(&AttemptRow {
            tx_id: "tx-v2".into(),
            target_release_id: Some(rid_v2),
            source_runtime_set_id: Some("rt-tx-v1".into()),
            operation: UpdateOperation::Apply,
            phase: UpdatePhase::Observing,
            status: AttemptStatus::Running,
            retry_after: None,
            created_at: now + 1,
            updated_at: now + 1,
            error_code: None,
            error_context: None,
            cleanup_pending: false,
        })
        .unwrap();
    engine
        .journal()
        .record_step_intent(
            "tx-v2",
            5,
            "cutover_worker",
            &serde_json::json!({"release_id": rid_v2.to_hex()}),
        )
        .unwrap();

    let v2_batch = RuntimeCommitBatch {
        tx_id: "tx-v2".into(),
        step_no: Some(5),
        step_outcome: Some(serde_json::json!({"ok": true})),
        step_observed_identity: Some(serde_json::json!({"pid": 2001})),
        component_instances: make_component_set(rid_v2, "v2", "tx-v2", now + 2),
        new_runtime_set: RuntimeSetRecord {
            set_id: "rt-tx-v2".into(),
            shell_release: Some(rid_v2.to_hex()),
            worker_release: Some(rid_v2.to_hex()),
            muxd_release: Some(rid_v2.to_hex()),
            cored_release: Some(rid_v2.to_hex()),
            hook_release: Some(rid_v2.to_hex()),
            verified_healthy_at: Some(now + 2),
        },
        new_phase: UpdatePhase::RuntimeCommitted,
        new_attempt_status: AttemptStatus::Committed,
        pending_shell_release_id: None,
        clear_inflight_tx: true,
        cleanup_pending: true,
        note: None,
        committed_at: now + 2,
        status_meta: None,
    };

    // Fault 1: Failure mid-way after writing 2 of 5 component rows -> ZERO half-set rows!
    engine.journal().set_fault_hook_for_tests(Some(Arc::new(|pt| {
        if matches!(pt, JournalFaultPoint::DuringComponentRowWrite { after_rows: 2 }) {
            return Err(UpdateError::new(
                ErrorStage::Journal,
                UpdateErrorCode::DiskInsufficient,
                "injected ENOSPC after 2 component rows",
            ));
        }
        Ok(())
    })));
    let err1 = engine
        .journal()
        .commit_runtime_transaction(&v2_batch)
        .expect_err("mid-component fault must roll back entire SQLite tx");
    assert_eq!(err1.code, UpdateErrorCode::DiskInsufficient);

    // Every single component row MUST still be v1 (zero half-written v2 rows!), deployment unchanged!
    let rows_after_1 = engine.journal().list_component_instances().unwrap();
    assert_eq!(rows_after_1.len(), 5);
    assert!(
        rows_after_1.iter().all(|r| r.release_id == Some(rid_v1) && r.component_hash.starts_with("hash-v1-")),
        "expected ZERO half-written v2 component rows after rollback: {rows_after_1:?}"
    );
    let dep1 = engine.journal().load_deployment().unwrap();
    assert_eq!(dep1.current_runtime_set.as_ref().unwrap().set_id, "rt-tx-v1");
    assert!(dep1.last_known_good_set.is_none());
    let steps1 = engine.journal().list_steps("tx-v2").unwrap();
    assert!(steps1[0].outcome_json.is_none());

    // Fault 2: Disk full right BEFORE SQLite COMMIT -> entire tx rolled back!
    engine.journal().set_fault_hook_for_tests(Some(Arc::new(|pt| {
        if matches!(pt, JournalFaultPoint::BeforeRuntimeCommit) {
            return Err(UpdateError::new(
                ErrorStage::Journal,
                UpdateErrorCode::DiskInsufficient,
                "injected SQLITE_FULL right before COMMIT",
            ));
        }
        Ok(())
    })));
    let err2 = engine
        .journal()
        .commit_runtime_transaction(&v2_batch)
        .expect_err("pre-commit fault must roll back");
    assert_eq!(err2.code, UpdateErrorCode::DiskInsufficient);
    let rows_after_2 = engine.journal().list_component_instances().unwrap();
    assert!(rows_after_2.iter().all(|r| r.release_id == Some(rid_v1)));
    assert_eq!(
        engine
            .journal()
            .load_deployment()
            .unwrap()
            .current_runtime_set
            .unwrap()
            .set_id,
        "rt-tx-v1"
    );

    // Clear fault -> single atomic COMMIT updates ALL 5 rows, current set, LKG, step outcome, attempt!
    engine.journal().set_fault_hook_for_tests(None);
    engine.journal().commit_runtime_transaction(&v2_batch).unwrap();

    let rows_ok = engine.journal().list_component_instances().unwrap();
    assert_eq!(rows_ok.len(), 5);
    assert!(rows_ok.iter().all(|r| r.release_id == Some(rid_v2)));
    let dep_ok = engine.journal().load_deployment().unwrap();
    assert_eq!(dep_ok.current_runtime_set.unwrap().set_id, "rt-tx-v2");
    assert_eq!(dep_ok.last_known_good_set.unwrap().set_id, "rt-tx-v1");
    let att_ok = engine.journal().load_attempt("tx-v2").unwrap().unwrap();
    assert_eq!(att_ok.status, AttemptStatus::Committed);
    assert!(att_ok.cleanup_pending);
    assert!(engine.journal().list_steps("tx-v2").unwrap()[0].outcome_json.is_some());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn r02_recover_with_probes_covers_unexecuted_backfilled_and_post_commit_cleanup_idempotently() {
    let dir = make_temp_dir("probes");
    let engine = UpdateEngine::open(&dir, test_trust(), Arc::new(DummyAdapter)).unwrap();
    let now = chrono::Utc::now().timestamp();
    let rid_v2 = ReleaseId::from_payload_bytes(b"v2-probe-release");

    // Case 1: Intent written, action NEVER executed -> probe proves source hash + same epoch -> NotExecuted!
    engine
        .journal()
        .save_attempt(&AttemptRow {
            tx_id: "tx-unexec".into(),
            target_release_id: Some(rid_v2),
            source_runtime_set_id: None,
            operation: UpdateOperation::Apply,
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
    engine
        .journal()
        .record_step_intent(
            "tx-unexec",
            3,
            "handoff_muxd",
            &serde_json::json!({
                "tx_id": "tx-unexec",
                "release_id": rid_v2.to_hex(),
                "source_component_hash": "hash-old-muxd",
                "source_pid": 4242,
                "source_pid_start_identity": "4242:10.0",
                "target_component_hash": "hash-new-muxd",
                "expected_epoch": 2
            }),
        )
        .unwrap();
    let probe_old = vec![ObservedStepProbe {
        role: ComponentId::Muxd,
        pid: Some(4242),
        pid_start_identity: Some("4242:10.0".into()),
        component_hash: Some("hash-old-muxd".into()),
        build_id: Some("muxd-old".into()),
        exec_generation: Some(2),
        writer_epoch: None,
        last_tx_id: None,
        healthy: true,
    }];
    let r1 = engine.recover_with_probes(&probe_old).unwrap();
    assert!(!r1.needs_manual_recovery);
    assert_eq!(r1.attempt_recoveries[0].outcome, AttemptRecoveryOutcome::AbortedBeforeMutation);
    assert!(matches!(
        r1.attempt_recoveries[0].steps[0].disposition,
        StepRecoveryDisposition::NotExecuted { .. }
    ));
    // Second recover is completely clean & stable!
    let r1_again = engine.recover_with_probes(&probe_old).unwrap();
    assert!(!r1_again.needs_manual_recovery);
    assert!(r1_again.open_attempts.is_empty());

    // Case 2: Action EXECUTED (muxd upgraded!), outcome write lost -> probe proves target hash + epoch 3 -> Backfilled!
    engine
        .journal()
        .save_attempt(&AttemptRow {
            tx_id: "tx-backfill".into(),
            target_release_id: Some(rid_v2),
            source_runtime_set_id: None,
            operation: UpdateOperation::Apply,
            phase: UpdatePhase::Activating,
            status: AttemptStatus::Running,
            retry_after: None,
            created_at: now + 10,
            updated_at: now + 10,
            error_code: None,
            error_context: None,
            cleanup_pending: false,
        })
        .unwrap();
    engine
        .journal()
        .record_step_intent(
            "tx-backfill",
            3,
            "handoff_muxd",
            &serde_json::json!({
                "tx_id": "tx-backfill",
                "release_id": rid_v2.to_hex(),
                "source_component_hash": "hash-old-muxd",
                "source_pid": 4242,
                "source_pid_start_identity": "4242:10.0",
                "target_component_hash": "hash-new-muxd",
                "expected_epoch": 2
            }),
        )
        .unwrap();
    let probe_new = vec![ObservedStepProbe {
        role: ComponentId::Muxd,
        pid: Some(4242),
        pid_start_identity: Some("4242:10.0".into()),
        component_hash: Some("hash-new-muxd".into()),
        build_id: Some("muxd-v2".into()),
        exec_generation: Some(3),
        writer_epoch: None,
        last_tx_id: Some("tx-backfill".into()),
        healthy: true,
    }];
    let r2 = engine.recover_with_probes(&probe_new).unwrap();
    assert!(!r2.needs_manual_recovery);
    assert!(matches!(
        r2.attempt_recoveries[0].outcome,
        AttemptRecoveryOutcome::BackfilledAndResumable { .. }
    ));
    assert!(matches!(
        r2.attempt_recoveries[0].steps[0].disposition,
        StepRecoveryDisposition::ExecutedUnrecordedBackfilled { .. }
    ));
    // Verify outcome AND component_instances were atomically backfilled!
    let backfilled_step = &engine.journal().list_steps("tx-backfill").unwrap()[0];
    assert!(backfilled_step.outcome_json.as_deref().unwrap().contains("\"ok\":true"));
    let mux_inst = engine
        .journal()
        .list_component_instances()
        .unwrap()
        .into_iter()
        .find(|c| c.role == ComponentId::Muxd)
        .expect("muxd component row backfilled");
    assert_eq!(mux_inst.component_hash, "hash-new-muxd");
    assert_eq!(mux_inst.exec_generation, 3);
    // Second recover is stable & clean!
    let r2_again = engine.recover_with_probes(&probe_new).unwrap();
    assert!(!r2_again.needs_manual_recovery);
    assert!(r2_again.open_attempts.is_empty());

    // Case 3: Already durably committed attempt with cleanup_pending=true + leftover lease ->
    // MUST NEVER roll back; MUST only retry cleanup & keep disk_sync_pending!
    engine
        .journal()
        .save_attempt(&AttemptRow {
            tx_id: "tx-committed".into(),
            target_release_id: Some(rid_v2),
            source_runtime_set_id: None,
            operation: UpdateOperation::Apply,
            phase: UpdatePhase::RuntimeCommitted,
            status: AttemptStatus::Committed,
            retry_after: None,
            created_at: now + 20,
            updated_at: now + 20,
            error_code: None,
            error_context: None,
            cleanup_pending: true,
        })
        .unwrap();
    engine
        .journal()
        .commit_runtime_transaction(&RuntimeCommitBatch {
            tx_id: "tx-committed".into(),
            step_no: None,
            step_outcome: None,
            step_observed_identity: None,
            component_instances: make_component_set(rid_v2, "v2", "tx-committed", now + 20),
            new_runtime_set: RuntimeSetRecord {
                set_id: "rt-tx-committed".into(),
                shell_release: Some(rid_v2.to_hex()),
                worker_release: Some(rid_v2.to_hex()),
                muxd_release: Some(rid_v2.to_hex()),
                cored_release: Some(rid_v2.to_hex()),
                hook_release: Some(rid_v2.to_hex()),
                verified_healthy_at: Some(now + 20),
            },
            new_phase: UpdatePhase::RuntimeCommitted,
            new_attempt_status: AttemptStatus::Committed,
            pending_shell_release_id: None,
            clear_inflight_tx: true,
            cleanup_pending: true,
            note: None,
            committed_at: now + 20,
            status_meta: None,
        })
        .unwrap();
    engine
        .journal()
        .acquire_lease(&LeaseRow {
            lease_id: "standby-tx-committed".into(),
            tx_id: Some("tx-committed".into()),
            role: "standby_worker".into(),
            target_id: rid_v2.to_hex(),
            owner_pid: 999999,
            owner_start_identity: "999999:0.0".into(),
            heartbeat_epoch: now + 20,
            kind: "standby".into(),
        })
        .unwrap();

    let r3 = engine.recover_with_probes(&probe_new).unwrap();
    assert!(!r3.needs_manual_recovery);
    assert_eq!(
        r3.attempt_recoveries[0].outcome,
        AttemptRecoveryOutcome::CommittedCleanupCompleted {
            disk_sync_pending: true
        }
    );
    assert!(engine.journal().list_leases().unwrap().is_empty());
    assert!(!engine.journal().load_attempt("tx-committed").unwrap().unwrap().cleanup_pending);
    assert_eq!(
        engine
            .journal()
            .load_deployment()
            .unwrap()
            .current_runtime_set
            .unwrap()
            .set_id,
        "rt-tx-committed"
    );
    // Second recover produces the exact same stable outcome without rolling back!
    let r3_again = engine.recover_with_probes(&probe_new).unwrap();
    assert!(!r3_again.needs_manual_recovery);
    assert_eq!(
        r3_again.attempt_recoveries[0].outcome,
        AttemptRecoveryOutcome::CommittedCleanupCompleted {
            disk_sync_pending: true
        }
    );
    assert_eq!(
        engine
            .journal()
            .load_deployment()
            .unwrap()
            .current_runtime_set
            .unwrap()
            .set_id,
        "rt-tx-committed"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn p1_05_daemon_step_probe_rejects_pid_reuse_single_field_conflicts_and_converges_twice() {
    let rid_v2 = ReleaseId::from_payload_bytes(b"p1-05-v2-release");
    let now = chrono::Utc::now().timestamp();

    let run_case = |tag: &str,
                    step_kind: &str,
                    intent: serde_json::Value,
                    probes: Vec<ObservedStepProbe>|
     -> (snaildock_update::RecoveryPlan, snaildock_update::RecoveryPlan) {
        let dir = make_temp_dir(tag);
        let engine = UpdateEngine::open(&dir, test_trust(), Arc::new(DummyAdapter)).unwrap();
        let tx_id = format!("tx-{tag}");
        engine
            .journal()
            .save_attempt(&AttemptRow {
                tx_id: tx_id.clone(),
                target_release_id: Some(rid_v2),
                source_runtime_set_id: None,
                operation: UpdateOperation::Apply,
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
        let mut full_intent = intent;
        full_intent["tx_id"] = serde_json::Value::String(tx_id);
        full_intent["release_id"] = serde_json::Value::String(rid_v2.to_hex());
        engine
            .journal()
            .record_step_intent(&full_intent["tx_id"].as_str().unwrap(), 2, step_kind, &full_intent)
            .unwrap();
        let first = engine.recover_with_probes(&probes).unwrap();
        let second = engine.recover_with_probes(&probes).unwrap();
        let _ = fs::remove_dir_all(&dir);
        (first, second)
    };

    let mux_intent = serde_json::json!({
        "source_component_hash": "hash-mux-v1",
        "source_pid": 4242,
        "source_pid_start_identity": "4242:10.0",
        "target_component_hash": "hash-mux-v2",
        "expected_epoch": 2
    });

    // 1. Unreachable / missing probe -> AmbiguousRecoveryRequired across BOTH consecutive startups!
    let (r_unreach_1, r_unreach_2) = run_case("unreach", "handoff_muxd", mux_intent.clone(), vec![]);
    assert!(r_unreach_1.needs_manual_recovery);
    assert!(r_unreach_2.needs_manual_recovery);
    assert!(matches!(
        r_unreach_1.attempt_recoveries[0].steps[0].disposition,
        StepRecoveryDisposition::AmbiguousRecoveryRequired { .. }
    ));

    // 2. PID reuse on target hash + matching tx_id (same PID 4242, different pid_start_identity) ->
    // MUST fail closed to AmbiguousRecoveryRequired (in-place execv preserves pid_start_identity!).
    let (r_pid_reuse_target_1, r_pid_reuse_target_2) = run_case(
        "pid-reuse-target",
        "handoff_muxd",
        mux_intent.clone(),
        vec![ObservedStepProbe {
            role: ComponentId::Muxd,
            pid: Some(4242),
            pid_start_identity: Some("4242:99.0".into()),
            component_hash: Some("hash-mux-v2".into()),
            build_id: Some("muxd-v2".into()),
            exec_generation: Some(3),
            writer_epoch: None,
            last_tx_id: Some("tx-pid-reuse-target".into()),
            healthy: true,
        }],
    );
    assert!(r_pid_reuse_target_1.needs_manual_recovery);
    assert!(r_pid_reuse_target_2.needs_manual_recovery);

    // 3. PID reuse on source hash (same PID 4242, different pid_start_identity) ->
    // MUST NOT falsely claim NotExecuted!
    let (r_pid_reuse_src_1, r_pid_reuse_src_2) = run_case(
        "pid-reuse-src",
        "handoff_muxd",
        mux_intent.clone(),
        vec![ObservedStepProbe {
            role: ComponentId::Muxd,
            pid: Some(4242),
            pid_start_identity: Some("4242:99.0".into()),
            component_hash: Some("hash-mux-v1".into()),
            build_id: Some("muxd-v1".into()),
            exec_generation: Some(2),
            writer_epoch: None,
            last_tx_id: None,
            healthy: true,
        }],
    );
    assert!(r_pid_reuse_src_1.needs_manual_recovery);
    assert!(r_pid_reuse_src_2.needs_manual_recovery);

    // 4. Identity conflict: `last_tx_id` matches attempt tx_id + `exec_generation` advanced,
    //    while `component_hash` conflicts with `target_component_hash` -> MUST NEVER backfill!
    let (r_hash_conflict_1, r_hash_conflict_2) = run_case(
        "hash-conflict",
        "handoff_muxd",
        mux_intent.clone(),
        vec![ObservedStepProbe {
            role: ComponentId::Muxd,
            pid: Some(4242),
            pid_start_identity: Some("4242:10.0".into()),
            component_hash: Some("hash-ROGUE-binary".into()),
            build_id: Some("muxd-rogue".into()),
            exec_generation: Some(3),
            writer_epoch: None,
            last_tx_id: Some("tx-hash-conflict".into()),
            healthy: true,
        }],
    );
    assert!(r_hash_conflict_1.needs_manual_recovery);
    assert!(r_hash_conflict_2.needs_manual_recovery);

    // 5. Identity conflict: `component_hash` matches `target_component_hash` + `exec_generation`
    //    advanced, while `last_tx_id` belongs to a conflicting transaction -> MUST NEVER backfill!
    let (r_tx_conflict_1, _) = run_case(
        "tx-conflict",
        "handoff_muxd",
        mux_intent,
        vec![ObservedStepProbe {
            role: ComponentId::Muxd,
            pid: Some(4242),
            pid_start_identity: Some("4242:10.0".into()),
            component_hash: Some("hash-mux-v2".into()),
            build_id: Some("muxd-v2".into()),
            exec_generation: Some(3),
            writer_epoch: None,
            last_tx_id: Some("tx-DIFFERENT".into()),
            healthy: true,
        }],
    );
    assert!(r_tx_conflict_1.needs_manual_recovery);

    // 6. Cored blue-green handoff: writer_epoch conflict vs full zero-conflict match + double convergence!
    let cored_intent = serde_json::json!({
        "source_component_hash": "hash-cored-v1",
        "source_pid": 7001,
        "source_pid_start_identity": "7001:10.0",
        "target_component_hash": "hash-cored-v2",
        "expected_epoch": 5
    });
    let (r_cored_epoch_conflict, _) = run_case(
        "cored-epoch-conflict",
        "handoff_cored",
        cored_intent.clone(),
        vec![ObservedStepProbe {
            role: ComponentId::Cored,
            pid: Some(7002),
            pid_start_identity: Some("7002:11.0".into()),
            component_hash: Some("hash-cored-v2".into()),
            build_id: Some("cored-v2".into()),
            exec_generation: None,
            writer_epoch: Some(9),
            last_tx_id: Some("tx-cored-epoch-conflict".into()),
            healthy: true,
        }],
    );
    assert!(r_cored_epoch_conflict.needs_manual_recovery);

    let (r_cored_ok_1, r_cored_ok_2) = run_case(
        "cored-backfill-ok",
        "handoff_cored",
        cored_intent,
        vec![ObservedStepProbe {
            role: ComponentId::Cored,
            pid: Some(7002),
            pid_start_identity: Some("7002:11.0".into()),
            component_hash: Some("hash-cored-v2".into()),
            build_id: Some("cored-v2".into()),
            exec_generation: None,
            writer_epoch: Some(5),
            last_tx_id: Some("tx-cored-backfill-ok".into()),
            healthy: true,
        }],
    );
    assert!(!r_cored_ok_1.needs_manual_recovery);
    assert!(matches!(
        r_cored_ok_1.attempt_recoveries[0].steps[0].disposition,
        StepRecoveryDisposition::ExecutedUnrecordedBackfilled { .. }
    ));
    assert!(!r_cored_ok_2.needs_manual_recovery);
    assert!(r_cored_ok_2.open_attempts.is_empty());
}
