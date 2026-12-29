pub mod bundle;
pub mod contract;
pub mod errors;
pub mod install;
pub mod journal;
pub mod planner;
pub mod source;
pub mod store;
pub mod transport;
pub mod trust;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use snaildock_domain::{
    ComponentRuntimeDto, DeferredComponentDto, ReleaseSummaryDto, UpdateErrorDto, UpdatePhase,
    UpdateSnapshotDto,
};

pub use bundle::{
    read_bundle_plist_meta, verify_bundle_structure_and_components, BundleAdapter,
    BundleVerificationReport, InstalledBundleCheck, MacOsBundleAdapter, PlistMeta,
};
pub use contract::{
    compare_dotted_version, compute_bundle_tree_seal, decode_hex_32, encode_hex_lower,
    extract_shell_code_fingerprint, parse_json_strict_no_duplicate_keys, parse_release_envelope,
    sha256_bytes_hex, sha256_file_bytes, sha256_file_hex, validate_internal_relative_symlink,
    validate_sha256_hex_strict, ArchiveSpec, BundleSpec, BundleTreeSeal, ComponentId,
    ComponentSpec, EnvelopeSignature, ProtocolRange, ReleaseChannel, ReleaseEnvelope, ReleaseId,
    ReleasePayload, DEV_BUNDLE_ID, ENVELOPE_FORMAT_V1, MAX_ARCHIVE_BYTES, MAX_BUNDLE_ENTRY_COUNT,
    MAX_BUNDLE_TOTAL_BYTES, MAX_ENVELOPE_BYTES, MIN_EXTRA_FREE_SPACE_BYTES, PRODUCT_NAME,
    RELEASE_ENVELOPE_ASSET_NAME, RELEASE_SIGNING_DOMAIN_V1, SHELL_CODE_FP_MARKER_PREFIX,
    SHELL_CODE_FP_MARKER_SUFFIX, STABLE_BUNDLE_ID, UPDATE_ENGINE_SCHEMA_V1,
};
pub use errors::{ErrorStage, QuarantinePolicy, UpdateError, UpdateErrorCode, UpdateResult};
pub use install::{
    attempt_bounded_rollback_to_backup, bind_restart_tx_to_synced_install_intent,
    current_pid_start_identity, execute_install_request, has_verified_boot_receipt,
    inspect_target_install_artifacts, is_app_translocated, is_controlled_install_artifact_path,
    is_target_parent_writable, read_pid_start_identity, reconcile_interrupted_install,
    record_relaunch_boot_verification_failure, revoke_linked_restart_tx_from_install_intent,
    rollback_installed_bundle_to_backup, verify_and_confirm_boot_ready,
    wait_for_process_exit_by_identity, BootReadyOutcome, BootVerificationEvidence,
    DurableInstallIntent, InstallArtifactEntry, InstallFaultPoint, InstallIntentState, InstallMode,
    InstallOutcome, InstallReconciliation, InstallRequest, InstallerReadyAck,
    LinkedRestartAuthorization, ReplacedUnconfirmedSnapshot, SupersededInstallRecord,
    TargetInstallArtifactDiagnostics,
};
pub use journal::{
    is_lease_live_at, AttemptRow, AttemptStatus, BootReceiptRow, BootstrapAnchor,
    ComponentInstanceRow, DeploymentRecord, DeploymentStatusMeta, GcJournalSnapshot,
    InstallRecoveryStateRow, InstalledBundleIdentity, JournalFaultHook, JournalFaultPoint,
    LeaseGuard, LeaseRow, QuarantineRow, RuntimeCommitBatch, RuntimeSetRecord, StepRow,
    StoredReleaseRow, StoredReleaseState, UpdateJournal, DEFAULT_LEASE_TTL_SECS,
    JOURNAL_SCHEMA_VERSION,
};
pub use planner::{
    check_hot_activity_deferral, check_shell_restart_safepoint, evaluate_deployment_outcome,
    plan_activation, plan_activation_with_shell_fp, shell_code_matches, ActivationPlan,
    ActivationStep, ActivityInventory, DeferredComponentReason, DeploymentStatusInput,
    DiskInventory, EvaluatedDeploymentStatus, LiveComponentInventory, PlanOptions,
    RollbackSetSpec, RuntimeInventory, SessionPreservationContract,
};
pub use source::{
    validate_github_repo_slug, CandidateArchiveLocation, GitHubReleaseSource, LocalFileSource,
    ReleaseCandidate, ReleaseSource, SystemGitHubTokenProvider, TokenProvider,
};
pub use store::{EngineOwnerLock, GcSummary, ReleaseStore, VerifiedRelease};
pub use transport::{
    available_disk_bytes, check_disk_space_preflight, classify_http_status,
    compute_long_term_retry_delay_secs, compute_short_retry_delay, download_verified_archive,
    download_verified_archive_with_retry_delays, is_strong_etag, parse_content_range,
    parse_unsatisfied_content_range_total, redact_url_for_log, Cancellation, DownloadProgress,
    DownloadProgressMeta, DownloadStreamEvent, HttpResponseMeta, HttpTransport, ReqwestTransport,
    UpdateProxy, LONG_TERM_RETRY_DELAYS_SECS, SHORT_RETRY_DELAYS_SECS,
};
pub use trust::{
    build_signing_input, check_high_water_monotonic, generate_ed25519_keypair,
    init_or_load_dev_trust_profile, init_or_load_local_trust_profile, is_local_upgrade_key_id,
    load_dev_trust_root, load_local_trust_key, parse_trusted_key_spec, sign_release_payload,
    sign_release_payload_b64_key, verify_ed25519_release_signature, AppleSignaturePolicy,
    DevTrustProfileFile, LocalTrustProfileFile, TrustRoot, TrustedPublicKey, VerifiedEnvelope,
    DEFAULT_GITHUB_REPO, DEFAULT_LOCAL_UPGRADE_KEY_ID, DEFAULT_RELEASE_ED25519_PUBKEY_HEX,
    DEFAULT_RELEASE_KEY_ID, LOCAL_UPGRADE_KEY_ID_PREFIX,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdatePolicy {
    pub auto_check: bool,
    pub auto_install: bool,
    pub allow_background_shell_restart: bool,
    pub check_interval_secs: u64,
    pub keep_recent_healthy_releases: usize,
}

impl Default for UpdatePolicy {
    fn default() -> Self {
        Self {
            auto_check: true,
            auto_install: false,
            allow_background_shell_restart: true,
            check_interval_secs: 600,
            keep_recent_healthy_releases: 2,
        }
    }
}

/// Live runtime probe for a single component used during startup recovery to reconcile
/// open step intents against ground-truth OS/RPC state (R02, Doc 07 §11.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservedStepProbe {
    pub role: ComponentId,
    pub pid: Option<u32>,
    pub pid_start_identity: Option<String>,
    pub component_hash: Option<String>,
    pub build_id: Option<String>,
    pub exec_generation: Option<u64>,
    pub writer_epoch: Option<u64>,
    pub last_tx_id: Option<String>,
    pub healthy: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepRecoveryDisposition {
    AlreadyRecorded,
    NotExecuted { reason: String },
    ExecutedUnrecordedBackfilled { reason: String },
    CommittedCleanupRetried { reason: String },
    AmbiguousRecoveryRequired { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepRecoveryDecision {
    pub tx_id: String,
    pub step_no: u32,
    pub step_kind: String,
    pub disposition: StepRecoveryDisposition,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttemptRecoveryOutcome {
    AbortedBeforeMutation,
    BackfilledAndResumable { next_phase: UpdatePhase },
    CommittedCleanupCompleted { disk_sync_pending: bool },
    RecoveryRequired { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptRecoveryRecord {
    pub tx_id: String,
    pub outcome: AttemptRecoveryOutcome,
    pub steps: Vec<StepRecoveryDecision>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryPlan {
    pub install_reconciliation: InstallReconciliation,
    pub open_attempts: Vec<String>,
    pub attempt_recoveries: Vec<AttemptRecoveryRecord>,
    pub cleaned_staging_dirs: usize,
    pub needs_manual_recovery: bool,
    pub summary: String,
}

/// Cryptographically proven origin of a measured running/installed component binary (R07).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedComponentProvenance {
    pub release_id: Option<ReleaseId>,
    pub bootstrap_id: Option<String>,
    pub version: String,
    pub build: u64,
    pub build_id: String,
    pub protocols: BTreeMap<String, ProtocolRange>,
    pub activation_epoch: Option<u32>,
    pub handoff_read: Option<ProtocolRange>,
    pub handoff_write: Option<u32>,
    pub db_read: Option<ProtocolRange>,
    pub db_write: Option<u32>,
}

/// Unified Rust Update Engine facade (Doc 07 §2.2).
///
/// Decouples software delivery (discover, download, verify, stage, durable ledger, disk install)
/// from runtime activation (owned exclusively by Tier 1 Shell's `UpgradeCoordinator`).
pub struct UpdateEngine {
    data_dir: PathBuf,
    trust: TrustRoot,
    store: ReleaseStore,
    journal: UpdateJournal,
    adapter: Arc<dyn BundleAdapter>,
}

impl UpdateEngine {
    pub fn open(
        data_dir: impl AsRef<Path>,
        trust: TrustRoot,
        adapter: Arc<dyn BundleAdapter>,
    ) -> UpdateResult<Self> {
        let data_dir = data_dir.as_ref().to_path_buf();
        let store = ReleaseStore::new(&data_dir)?;
        let journal = UpdateJournal::open(store.root_dir())?;
        Ok(Self {
            data_dir,
            trust,
            store,
            journal,
            adapter,
        })
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn trust(&self) -> &TrustRoot {
        &self.trust
    }

    pub fn store(&self) -> &ReleaseStore {
        &self.store
    }

    pub fn journal(&self) -> &UpdateJournal {
        &self.journal
    }

    pub fn adapter(&self) -> &Arc<dyn BundleAdapter> {
        &self.adapter
    }

    pub fn try_acquire_owner_lock(&self) -> UpdateResult<EngineOwnerLock> {
        self.store.try_acquire_engine_lock()
    }

    /// First-boot import of the running signed `.app` bundle as a `BootstrapAnchor` (Doc 07 §6).
    /// Never impersonates a remote `VerifiedRelease` and never advances remote high-water build.
    pub fn import_bootstrap_anchor(&self, app_bundle: &Path) -> UpdateResult<BootstrapAnchor> {
        let check = self
            .adapter
            .inspect_installed_bundle(app_bundle, &self.trust)?;
        let now = chrono::Utc::now().timestamp();
        let bootstrap_id = format!(
            "boot-{}-{}-{}",
            check.version,
            check.build,
            &check.tree_seal.tree_sha256[..12]
        );
        let mut component_hashes = BTreeMap::new();
        for cid in ComponentId::ALL {
            let bin = app_bundle.join(cid.bundle_rel_path());
            if bin.is_file() {
                if let Ok(hash) = sha256_file_hex(&bin) {
                    component_hashes.insert(cid.as_str().to_string(), hash);
                }
            }
        }
        let anchor = BootstrapAnchor {
            bootstrap_id: bootstrap_id.clone(),
            bundle_path: app_bundle.to_string_lossy().into_owned(),
            bundle_id: check.bundle_id.clone(),
            version: check.version.clone(),
            build: check.build,
            tree_sha256: check.tree_seal.tree_sha256.clone(),
            team_id: check.team_id,
            imported_at: now,
            component_hashes,
        };
        let mut dep = self.journal.load_deployment()?;
        dep.bootstrap_anchor = Some(anchor.clone());
        dep.installed_bundle_identity = Some(InstalledBundleIdentity {
            path: app_bundle.to_string_lossy().into_owned(),
            bundle_id: check.bundle_id,
            version: check.version,
            build: check.build,
            tree_sha256: check.tree_seal.tree_sha256,
            release_id: None,
            bootstrap_id: Some(bootstrap_id),
            verified_at: now,
        });
        dep.boot_epoch = dep.boot_epoch.saturating_add(1);
        self.journal.save_deployment(&dep)?;
        Ok(anchor)
    }

    /// Discover a cryptographically verified candidate from `source`, enforcing anti-downgrade
    /// high-water monotonicity and security digest quarantines (Doc 07 §5.1).
    pub fn discover(
        &self,
        source: &dyn ReleaseSource,
        cancel: &Cancellation,
    ) -> UpdateResult<Option<ReleaseCandidate>> {
        if cancel.is_cancelled() {
            return Err(UpdateError::new(
                ErrorStage::Discover,
                UpdateErrorCode::Cancelled,
                "release discovery cancelled",
            ));
        }
        let Some(candidate) = source.discover(&self.trust, cancel)? else {
            return Ok(None);
        };
        self.validate_candidate_trust_and_high_water(&candidate)?;
        let payload = candidate.payload();
        self.journal.upsert_release(&StoredReleaseRow {
            release_id: candidate.release_id,
            channel: payload.channel,
            version: payload.version.clone(),
            build: payload.build,
            release_tag: payload.release_tag.clone(),
            payload_digest: candidate.release_id.to_hex(),
            archive_digest: payload.archive.sha256.clone(),
            tree_sha256: payload.bundle.tree_sha256.clone(),
            state: StoredReleaseState::Discovered,
            verified_at: None,
            last_healthy_at: None,
            last_error_code: None,
            last_error_message: None,
        })?;
        Ok(Some(candidate))
    }

    /// Download/import, verify archive SHA-256 & size, extract read-only DMG, verify Apple signature
    /// + Team ID + notarization + 5 component hashes + bundle tree seal, and stage into content-addressed
    /// `ReleaseStore` (Doc 07 §5.2, §5.3).
    pub fn prepare(
        &self,
        source: &dyn ReleaseSource,
        candidate: &ReleaseCandidate,
        tx_id: &str,
        cancel: &Cancellation,
        mut on_progress: impl FnMut(DownloadProgress),
    ) -> UpdateResult<VerifiedRelease> {
        if cancel.is_cancelled() {
            return Err(UpdateError::new(
                ErrorStage::Download,
                UpdateErrorCode::Cancelled,
                "release prepare cancelled before start",
            ));
        }
        self.validate_candidate_trust_and_high_water(candidate)?;
        let payload = candidate.payload();
        check_disk_space_preflight(
            self.store.root_dir(),
            payload.archive.size,
            payload.bundle.total_file_bytes,
        )?;

        // Atomically acquire `PID + start_identity` download/prepare leases covering BOTH candidate
        // ReleaseId AND archive digest BEFORE reading cache, downloading, or staging (R09).
        let _prep_leases = self.journal.acquire_source_and_candidate_leases_atomic(
            tx_id,
            Some(candidate.release_id),
            &[payload.archive.sha256.clone()],
            "prepare",
            "download",
        )?;

        // Fast path: already verified & staged in ReleaseStore (0 network bytes!).
        if let Ok(existing) = self.open_verified(candidate.release_id) {
            on_progress(DownloadProgress {
                downloaded_bytes: payload.archive.size,
                expected_bytes: payload.archive.size,
            });
            self.advance_high_water_after_verified(&existing)?;
            return Ok(existing);
        }

        let pkg_path = match source.fetch_archive(
            candidate,
            &self.store.downloads_dir(),
            &self.store.packages_dir(),
            cancel,
            &mut on_progress,
        ) {
            Ok(p) => p,
            Err(first_err)
                if matches!(
                    first_err.code,
                    UpdateErrorCode::HashMismatch | UpdateErrorCode::SizeMismatch
                ) =>
            {
                // R11 Digest-Mismatch Boundary:
                // 1. Ensure bad `.part`/`.meta` for this archive sha are deleted (never mix old bytes!).
                let bad_sha = &candidate.payload().archive.sha256;
                let _ = std::fs::remove_file(self.store.downloads_dir().join(format!("{bad_sha}.part")));
                let _ = std::fs::remove_file(self.store.downloads_dir().join(format!("{bad_sha}.meta")));

                // 2. Re-discover and cryptographically re-verify the envelope BEFORE retrying!
                let fresh_opt = self.discover(source, cancel)?;
                let Some(fresh) = fresh_opt else {
                    let _ = self.journal.record_quarantine(
                        &format!("archive:{bad_sha}"),
                        "archive_digest",
                        first_err.stage,
                        &first_err.message,
                        "bad_archive_diagnostic",
                    );
                    return Err(first_err);
                };

                // 3. If remote metadata has moved to a NEW ReleaseId, require explicit replanning
                //    (NEVER mix old bytes or silently substitute the already-bound target!).
                if fresh.release_id != candidate.release_id {
                    self.journal.append_audit_event(&serde_json::json!({
                        "ts": chrono::Utc::now().to_rfc3339(),
                        "event": "digest_mismatch_metadata_moved_replan_required",
                        "tx_id": tx_id,
                        "bound_release_id": candidate.release_id.to_hex(),
                        "discovered_release_id": fresh.release_id.to_hex(),
                    }));
                    return Err(UpdateError::new(
                        ErrorStage::Download,
                        UpdateErrorCode::TargetIdentityChanged,
                        format!(
                            "remote release metadata moved from {} to {} after archive digest mismatch; replanning required",
                            candidate.release_id.to_hex(),
                            fresh.release_id.to_hex()
                        ),
                    ));
                }

                // 4. Same verified ReleaseId: perform AT MOST ONE extra clean full download!
                match source.fetch_archive(
                    &fresh,
                    &self.store.downloads_dir(),
                    &self.store.packages_dir(),
                    cancel,
                    &mut on_progress,
                ) {
                    Ok(p) => p,
                    Err(second_err) => {
                        let _ = std::fs::remove_file(
                            self.store.downloads_dir().join(format!("{bad_sha}.part")),
                        );
                        let _ = std::fs::remove_file(
                            self.store.downloads_dir().join(format!("{bad_sha}.meta")),
                        );
                        // Record bad archive diagnostic keyed by archive digest (NEVER ban valid candidate by version!).
                        let _ = self.journal.record_quarantine(
                            &format!("archive:{bad_sha}"),
                            "archive_digest",
                            second_err.stage,
                            &second_err.message,
                            "bad_archive_diagnostic",
                        );
                        self.journal.append_audit_event(&serde_json::json!({
                            "ts": chrono::Utc::now().to_rfc3339(),
                            "event": "archive_digest_mismatch_persistent",
                            "tx_id": tx_id,
                            "release_id": fresh.release_id.to_hex(),
                            "archive_sha256": bad_sha,
                            "error_code": second_err.code.as_str(),
                        }));
                        return Err(second_err);
                    }
                }
            }
            Err(err) => {
                if err.is_security_rejection() {
                    let _ = self.journal.record_quarantine(
                        &candidate.release_id.to_hex(),
                        "release_digest",
                        err.stage,
                        &err.message,
                        "reject_digest",
                    );
                }
                return Err(err);
            }
        };

        if cancel.is_cancelled() {
            return Err(UpdateError::new(
                ErrorStage::Stage,
                UpdateErrorCode::Cancelled,
                "release prepare cancelled before staging",
            ));
        }

        let staged = match self.store.stage_verified_from_dmg(
            tx_id,
            &candidate.verified_envelope,
            &pkg_path,
            &self.trust,
            self.adapter.as_ref(),
            &self.journal,
        ) {
            Ok(v) => v,
            Err(err) => {
                if err.is_security_rejection() {
                    let _ = self.journal.record_quarantine(
                        &candidate.release_id.to_hex(),
                        "release_digest",
                        err.stage,
                        &err.message,
                        "reject_digest",
                    );
                }
                return Err(err);
            }
        };

        self.advance_high_water_after_verified(&staged)?;
        self.journal.append_audit_event(&serde_json::json!({
            "ts": chrono::Utc::now().to_rfc3339(),
            "event": "release_prepared",
            "tx_id": tx_id,
            "release_id": staged.id().to_hex(),
            "version": staged.version(),
            "build": staged.build(),
            "source": candidate.source_label,
        }));
        Ok(staged)
    }

    /// Verify a local `(dmg, envelope)` pair without installing or mutating deployment state
    /// (`snaildock update verify-local`, Doc 07 §12.2).
    pub fn verify_local_pair(
        &self,
        dmg_path: &Path,
        envelope_path: &Path,
    ) -> UpdateResult<BundleVerificationReport> {
        let src = LocalFileSource::new(dmg_path, envelope_path);
        let cancel = Cancellation::new();
        let candidate = src.discover(&self.trust, &cancel)?.ok_or_else(|| {
            UpdateError::new(
                ErrorStage::Verify,
                UpdateErrorCode::InvalidEnvelope,
                "no candidate found in local envelope",
            )
        })?;
        let payload = candidate.payload();
        // Verify archive SHA-256 directly on local file before mounting!
        let actual_sha = sha256_file_hex(dmg_path)?;
        if actual_sha != payload.archive.sha256 {
            return Err(UpdateError::new(
                ErrorStage::Verify,
                UpdateErrorCode::HashMismatch,
                format!(
                    "local DMG SHA-256 {actual_sha} != signed {}",
                    payload.archive.sha256
                ),
            ));
        }
        let tmp_dir = self
            .store
            .staging_dir()
            .join(format!("verify-local-{}", uuid::Uuid::new_v4()));
        let staged_app = tmp_dir.join(&payload.bundle.name);
        let res = (|| {
            self.adapter
                .extract_app_from_dmg(dmg_path, &payload.bundle.name, &staged_app)?;
            self.adapter
                .verify_staged_bundle(&staged_app, payload, &self.trust)
        })();
        let _ = fs::remove_dir_all(&tmp_dir);
        res
    }

    /// Re-open a stored release and re-verify it from disk before activation or installation.
    pub fn open_verified(&self, id: ReleaseId) -> UpdateResult<VerifiedRelease> {
        self.store
            .open_verified(id, &self.trust, self.adapter.as_ref())
    }

    /// Pure compatibility planning from a verified release + live runtime inventory.
    pub fn plan(
        &self,
        release: &VerifiedRelease,
        inventory: &RuntimeInventory,
        opts: PlanOptions,
    ) -> ActivationPlan {
        let target_shell_fp =
            extract_shell_code_fingerprint(&release.component_path(ComponentId::Shell));
        plan_activation_with_shell_fp(
            release.payload(),
            release.id(),
            inventory,
            opts,
            target_shell_fp.as_deref(),
        )
    }

    /// Re-open and cryptographically verify a staged release while ATOMICALLY holding a live
    /// `PID + start_identity` lease on both the candidate and current source runtime set BEFORE
    /// reading from `ReleaseStore` (eliminates TOCTOU vs concurrent GC; R09).
    pub fn open_verified_with_lease(
        &self,
        id: ReleaseId,
        tx_id: &str,
        role: &str,
        kind: &str,
    ) -> UpdateResult<(VerifiedRelease, LeaseGuard<'_>)> {
        let guard = self
            .journal
            .acquire_source_and_candidate_leases_atomic(tx_id, Some(id), &[], role, kind)?;
        let verified = self.open_verified(id)?;
        Ok((verified, guard))
    }

    /// Startup crash recovery — MUST run before any new activation (Doc 07 §11.2, R02).
    pub fn recover(&self) -> UpdateResult<RecoveryPlan> {
        self.recover_with_probes(&[])
    }

    /// Startup crash recovery with live OS/RPC probes for open hot-upgrade steps (R02).
    /// Idempotent: calling twice yields stable recovery decisions and never repeats side-effects.
    pub fn recover_with_probes(&self, probes: &[ObservedStepProbe]) -> UpdateResult<RecoveryPlan> {
        // Hold atomic recovery leases on all deployment/open-attempt releases while reconciling (R09);
        // released automatically before return so clean recovery leaves no lingering leases.
        let open_rows_pre = self.journal.list_open_attempts()?;
        let open_targets: Vec<String> = open_rows_pre
            .iter()
            .filter_map(|a| a.target_release_id.map(|r| r.to_hex()))
            .collect();
        let rec_tx = format!("recover-{}", std::process::id());
        let _recovery_leases = self.journal.acquire_source_and_candidate_leases_atomic(
            &rec_tx,
            None,
            &open_targets,
            "recovery",
            "recovery",
        )?;

        let install_reconciliation = reconcile_interrupted_install(
            &self.store,
            &self.trust,
            self.adapter.as_ref(),
            &self.journal,
        )?;
        let leases = self.journal.list_leases()?;
        let cleaned_staging_dirs = self.store.sweep_abandoned_staging(&leases);

        let open_rows = self.journal.list_open_attempts()?;
        let open_attempts: Vec<String> = open_rows.iter().map(|a| a.tx_id.clone()).collect();
        let mut attempt_recoveries = Vec::with_capacity(open_rows.len());
        let mut any_attempt_needs_manual_recovery = false;

        for att in open_rows {
            let rec = self.reconcile_open_attempt(&att, probes)?;
            if matches!(rec.outcome, AttemptRecoveryOutcome::RecoveryRequired { .. }) {
                any_attempt_needs_manual_recovery = true;
            }
            attempt_recoveries.push(rec);
        }

        let needs_manual_recovery = any_attempt_needs_manual_recovery
            || matches!(install_reconciliation, InstallReconciliation::RecoveryRequired { .. });
        let summary = match &install_reconciliation {
            InstallReconciliation::NonePending => {
                if any_attempt_needs_manual_recovery {
                    format!(
                        "startup recovery requires manual intervention ({} open attempt(s), {} abandoned staging dir(s) cleaned)",
                        open_attempts.len(),
                        cleaned_staging_dirs
                    )
                } else {
                    format!(
                        "startup recovery clean ({} open attempt(s) reconciled, {} abandoned staging dir(s) cleaned)",
                        open_attempts.len(),
                        cleaned_staging_dirs
                    )
                }
            }
            InstallReconciliation::ConfirmedInstalled { tx_id, release_id } => format!(
                "reconciled interrupted install tx {tx_id}: target verified as {}",
                release_id.to_hex()
            ),
            InstallReconciliation::RestoredOldBackup { tx_id, reason } => {
                format!("reconciled interrupted install tx {tx_id}: {reason}")
            }
            InstallReconciliation::CleanedUnusedStaging { tx_id } => {
                format!("cleaned unused pre-swap staging for tx {tx_id}")
            }
            InstallReconciliation::RecoveryRequired { tx_id, reason } => {
                format!("manual recovery required for tx {tx_id}: {reason}")
            }
        };

        self.journal.append_audit_event(&serde_json::json!({
            "ts": chrono::Utc::now().to_rfc3339(),
            "event": "startup_recovery",
            "summary": summary,
            "needs_manual_recovery": needs_manual_recovery,
            "attempt_recoveries": attempt_recoveries,
        }));

        Ok(RecoveryPlan {
            install_reconciliation,
            open_attempts,
            attempt_recoveries,
            cleaned_staging_dirs,
            needs_manual_recovery,
            summary,
        })
    }

    fn reconcile_open_attempt(
        &self,
        att: &AttemptRow,
        probes: &[ObservedStepProbe],
    ) -> UpdateResult<AttemptRecoveryRecord> {
        use snaildock_domain::UpdateOperation;

        let now = chrono::Utc::now().timestamp();
        let dep = self.journal.load_deployment()?;
        let steps = self.journal.list_steps(&att.tx_id)?;

        // 1. Non-mutating read/stage operations interrupted by restart -> close cleanly.
        if matches!(
            att.operation,
            UpdateOperation::Check
                | UpdateOperation::Prepare
                | UpdateOperation::ImportLocal
                | UpdateOperation::Cancel
        ) {
            let mut closed = att.clone();
            closed.phase = UpdatePhase::Idle;
            closed.status = AttemptStatus::RetryableFailed;
            closed.cleanup_pending = false;
            closed.updated_at = now;
            closed.error_code = Some(UpdateErrorCode::Timeout.as_str().to_string());
            closed.error_context = Some("interrupted before completion by process restart".into());
            self.journal.save_attempt(&closed)?;
            let _ = self.journal.release_leases_for_tx(&att.tx_id);
            return Ok(AttemptRecoveryRecord {
                tx_id: att.tx_id.clone(),
                outcome: AttemptRecoveryOutcome::AbortedBeforeMutation,
                steps: Vec::new(),
            });
        }

        // 2. Waiting safe-point / awaiting shell restart -> leave stable unless explicitly mutated.
        if att.status == AttemptStatus::Waiting && !att.cleanup_pending {
            return Ok(AttemptRecoveryRecord {
                tx_id: att.tx_id.clone(),
                outcome: AttemptRecoveryOutcome::BackfilledAndResumable {
                    next_phase: att.phase,
                },
                steps: steps
                    .into_iter()
                    .map(|s| StepRecoveryDecision {
                        tx_id: s.tx_id,
                        step_no: s.step_no,
                        step_kind: s.step_kind,
                        disposition: StepRecoveryDisposition::AlreadyRecorded,
                    })
                    .collect(),
            });
        }

        // 3. Already durably committed runtime set -> NEVER roll back or re-exec; retry cleanup only!
        let runtime_committed_for_tx = dep
            .current_runtime_set
            .as_ref()
            .is_some_and(|set| set.set_id == format!("rt-{}", att.tx_id));
        if att.status == AttemptStatus::Committed || runtime_committed_for_tx || att.cleanup_pending {
            let mut decisions = Vec::with_capacity(steps.len());
            for s in &steps {
                if s.outcome_json.is_some() {
                    decisions.push(StepRecoveryDecision {
                        tx_id: s.tx_id.clone(),
                        step_no: s.step_no,
                        step_kind: s.step_kind.clone(),
                        disposition: StepRecoveryDisposition::AlreadyRecorded,
                    });
                } else {
                    let _ = self.journal.record_step_outcome(
                        &s.tx_id,
                        s.step_no,
                        &serde_json::json!({
                            "ok": true,
                            "recovered": "post_commit_cleanup_retried"
                        }),
                        None,
                    );
                    decisions.push(StepRecoveryDecision {
                        tx_id: s.tx_id.clone(),
                        step_no: s.step_no,
                        step_kind: s.step_kind.clone(),
                        disposition: StepRecoveryDisposition::CommittedCleanupRetried {
                            reason: "runtime already durably committed; retried post-commit cleanup only".into(),
                        },
                    });
                }
            }
            let _ = self.journal.release_leases_for_tx(&att.tx_id);
            let mut dep_mut = self.journal.load_deployment()?;
            if dep_mut.inflight_tx_id.as_deref() == Some(att.tx_id.as_str()) {
                dep_mut.inflight_tx_id = None;
                self.journal.save_deployment(&dep_mut)?;
            }
            let disk_sync_pending = dep_mut.pending_install_json.is_some()
                || dep_mut.pending_shell_release_id.is_some()
                || att.phase == UpdatePhase::RuntimeCommitted
                || att.phase == UpdatePhase::AwaitingShellRestart
                || att.target_release_id.is_some_and(|rid| {
                    dep_mut
                        .installed_bundle_identity
                        .as_ref()
                        .and_then(|inst| inst.release_id)
                        != Some(rid)
                });
            let mut updated = att.clone();
            updated.cleanup_pending = false;
            updated.updated_at = now;
            if !disk_sync_pending && att.operation != UpdateOperation::RestartShell {
                updated.phase = UpdatePhase::FullyApplied;
                updated.status = AttemptStatus::Completed;
            }
            self.journal.save_attempt(&updated)?;
            return Ok(AttemptRecoveryRecord {
                tx_id: att.tx_id.clone(),
                outcome: AttemptRecoveryOutcome::CommittedCleanupCompleted { disk_sync_pending },
                steps: decisions,
            });
        }

        // 4. Open `Running` / `Recovering` mutating attempt: probe every step intent in order!
        let mut decisions = Vec::with_capacity(steps.len());
        let mut any_ambiguous: Option<String> = None;
        let mut any_backfilled = false;
        let mut any_previous_succeeded = false;

        for s in &steps {
            if let Some(ref outcome_raw) = s.outcome_json {
                if s.step_kind != "plan"
                    && serde_json::from_str::<serde_json::Value>(outcome_raw)
                        .ok()
                        .and_then(|v| v.get("ok").and_then(|b| b.as_bool()))
                        == Some(true)
                {
                    any_previous_succeeded = true;
                }
                decisions.push(StepRecoveryDecision {
                    tx_id: s.tx_id.clone(),
                    step_no: s.step_no,
                    step_kind: s.step_kind.clone(),
                    disposition: StepRecoveryDisposition::AlreadyRecorded,
                });
                continue;
            }

            let intent: serde_json::Value =
                serde_json::from_str(&s.intent_json).unwrap_or_default();
            let disp = match s.step_kind.as_str() {
                "plan" => {
                    self.journal.record_step_outcome(
                        &s.tx_id,
                        s.step_no,
                        &serde_json::json!({"ok": false, "recovered": "aborted_before_mutation"}),
                        None,
                    )?;
                    StepRecoveryDisposition::NotExecuted {
                        reason: "planning step interrupted before runtime mutation".into(),
                    }
                }
                "standby_cleanup" => {
                    let _ = self.journal.release_leases_for_tx(&s.tx_id);
                    self.journal.record_step_outcome(
                        &s.tx_id,
                        s.step_no,
                        &serde_json::json!({"ok": true, "recovered": "cleanup_retried"}),
                        None,
                    )?;
                    StepRecoveryDisposition::CommittedCleanupRetried {
                        reason: "retried post-commit standby/lease cleanup".into(),
                    }
                }
                "handoff_muxd" | "handoff_cored" => {
                    let role = if s.step_kind == "handoff_muxd" {
                        ComponentId::Muxd
                    } else {
                        ComponentId::Cored
                    };
                    self.probe_and_reconcile_daemon_step(att, s, role, &intent, probes, now)?
                }
                "cutover_worker" => {
                    self.probe_and_reconcile_worker_step(att, s, &intent, probes)?
                }
                other => StepRecoveryDisposition::AmbiguousRecoveryRequired {
                    reason: format!("unknown open step kind '{other}' without outcome"),
                },
            };

            match &disp {
                StepRecoveryDisposition::ExecutedUnrecordedBackfilled { .. } => {
                    any_backfilled = true;
                }
                StepRecoveryDisposition::AmbiguousRecoveryRequired { reason } => {
                    if any_ambiguous.is_none() {
                        any_ambiguous = Some(reason.clone());
                    }
                }
                _ => {}
            }
            decisions.push(StepRecoveryDecision {
                tx_id: s.tx_id.clone(),
                step_no: s.step_no,
                step_kind: s.step_kind.clone(),
                disposition: disp,
            });
        }

        if let Some(reason) = any_ambiguous {
            let mut failed = att.clone();
            failed.phase = UpdatePhase::RecoveryRequired;
            failed.status = AttemptStatus::Recovering;
            failed.updated_at = now;
            failed.error_code = Some(UpdateErrorCode::RecoveryRequired.as_str().to_string());
            failed.error_context = Some(reason.clone());
            self.journal.save_attempt(&failed)?;
            return Ok(AttemptRecoveryRecord {
                tx_id: att.tx_id.clone(),
                outcome: AttemptRecoveryOutcome::RecoveryRequired { reason },
                steps: decisions,
            });
        }

        let _ = self.journal.release_leases_for_tx(&att.tx_id);
        let mut dep_mut = self.journal.load_deployment()?;
        if dep_mut.inflight_tx_id.as_deref() == Some(att.tx_id.as_str()) {
            dep_mut.inflight_tx_id = None;
            self.journal.save_deployment(&dep_mut)?;
        }

        if any_backfilled || any_previous_succeeded {
            // Preserve newly recovered daemon ReleaseId(s) in `current_runtime_set` so GC never
            // reclaims a slot actively backing a live mixed-generation daemon (R07).
            if let Ok(instances) = self.journal.list_component_instances() {
                let mut rt = dep_mut
                    .current_runtime_set
                    .clone()
                    .unwrap_or(RuntimeSetRecord {
                        set_id: format!("rt-rec-{}", att.tx_id),
                        shell_release: None,
                        worker_release: None,
                        muxd_release: None,
                        cored_release: None,
                        hook_release: None,
                        verified_healthy_at: None,
                    });
                let mut changed = false;
                for ci in &instances {
                    if let Some(ref_str) = ci
                        .release_id
                        .map(|r| r.to_hex())
                        .or_else(|| ci.bootstrap_id.clone())
                    {
                        let slot = match ci.role {
                            ComponentId::Shell => &mut rt.shell_release,
                            ComponentId::UiWorker => &mut rt.worker_release,
                            ComponentId::Muxd => &mut rt.muxd_release,
                            ComponentId::Cored => &mut rt.cored_release,
                            ComponentId::Hook => &mut rt.hook_release,
                        };
                        if slot.as_deref() != Some(ref_str.as_str()) {
                            *slot = Some(ref_str);
                            changed = true;
                        }
                    }
                }
                if changed {
                    dep_mut.current_runtime_set = Some(rt);
                }
                if !dep_mut
                    .status_meta
                    .deferred_components
                    .iter()
                    .any(|d| d.role == ComponentId::UiWorker.as_str())
                {
                    dep_mut.status_meta.deferred_components.push(DeferredComponentDto {
                        role: ComponentId::UiWorker.as_str().into(),
                        reason: "daemon step(s) recovered from live probe; remaining components pending".into(),
                    });
                }
                let _ = self.journal.save_deployment(&dep_mut);
            }
            let mut closed = att.clone();
            closed.phase = UpdatePhase::PartialCompatible;
            closed.status = AttemptStatus::RetryableFailed;
            closed.cleanup_pending = false;
            closed.updated_at = now;
            closed.error_code = Some(UpdateErrorCode::DaemonPartialCompatible.as_str().to_string());
            closed.error_context = Some(
                "recovered completed daemon step(s) from live probe; re-plan remaining components without repeating handoff"
                    .into(),
            );
            self.journal.save_attempt(&closed)?;
            Ok(AttemptRecoveryRecord {
                tx_id: att.tx_id.clone(),
                outcome: AttemptRecoveryOutcome::BackfilledAndResumable {
                    next_phase: UpdatePhase::PartialCompatible,
                },
                steps: decisions,
            })
        } else {
            let mut closed = att.clone();
            closed.phase = UpdatePhase::Ready;
            closed.status = AttemptStatus::RetryableFailed;
            closed.cleanup_pending = false;
            closed.updated_at = now;
            closed.error_code = Some(UpdateErrorCode::Timeout.as_str().to_string());
            closed.error_context = Some("aborted unexecuted open attempt during startup recovery".into());
            self.journal.save_attempt(&closed)?;
            Ok(AttemptRecoveryRecord {
                tx_id: att.tx_id.clone(),
                outcome: AttemptRecoveryOutcome::AbortedBeforeMutation,
                steps: decisions,
            })
        }
    }

    fn probe_and_reconcile_daemon_step(
        &self,
        att: &AttemptRow,
        step: &StepRow,
        role: ComponentId,
        intent: &serde_json::Value,
        probes: &[ObservedStepProbe],
        now: i64,
    ) -> UpdateResult<StepRecoveryDisposition> {
        let Some(probe) = probes.iter().find(|p| p.role == role) else {
            return Ok(StepRecoveryDisposition::AmbiguousRecoveryRequired {
                reason: format!(
                    "open {} intent without outcome and no live probe available to prove actual state",
                    step.step_kind
                ),
            });
        };
        if !probe.healthy {
            return Ok(StepRecoveryDisposition::AmbiguousRecoveryRequired {
                reason: format!(
                    "open {} intent without outcome and live {} probe reports unhealthy",
                    step.step_kind,
                    role.as_str()
                ),
            });
        }
        let Some(probe_pid) = probe.pid.filter(|&p| p > 0) else {
            return Ok(StepRecoveryDisposition::AmbiguousRecoveryRequired {
                reason: format!(
                    "open {} intent without outcome and live {} probe lacks verifiable PID",
                    step.step_kind,
                    role.as_str()
                ),
            });
        };
        let Some(probe_start) = probe
            .pid_start_identity
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        else {
            return Ok(StepRecoveryDisposition::AmbiguousRecoveryRequired {
                reason: format!(
                    "open {} intent without outcome and live {} probe lacks pid_start_identity",
                    step.step_kind,
                    role.as_str()
                ),
            });
        };

        if let Some(intent_tx) = intent
            .get("tx_id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            if intent_tx != att.tx_id {
                return Ok(StepRecoveryDisposition::AmbiguousRecoveryRequired {
                    reason: format!(
                        "open {} intent tx_id '{}' conflicts with attempt tx_id '{}'",
                        step.step_kind, intent_tx, att.tx_id
                    ),
                });
            }
        }

        let target_hash = intent
            .get("target_component_hash")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty());
        let source_hash = intent
            .get("source_component_hash")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty());
        let expected_epoch = intent.get("expected_epoch").and_then(|v| v.as_u64());
        let source_pid = intent
            .get("source_pid")
            .and_then(|v| v.as_u64())
            .map(|n| n as u32);
        let source_pid_start = intent
            .get("source_pid_start_identity")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty());
        let target_rid = intent
            .get("release_id")
            .and_then(|v| v.as_str())
            .and_then(|s| ReleaseId::from_hex(s).ok())
            .or(att.target_release_id);

        let tx_matched = probe.last_tx_id.as_deref() == Some(att.tx_id.as_str());
        let tx_conflicts_with_target = !tx_matched;
        let hash_matches_target =
            target_hash.is_some() && probe.component_hash.as_deref() == target_hash;

        // P1-05: Multi-field zero-conflict target verification!
        // Never backfill success based on a single matching field if PID, pid_start_identity,
        // component_hash, last_tx_id, exec_generation, or writer_epoch conflicts or is unverified!
        let target_identity_consistent = match role {
            ComponentId::Muxd => {
                // `muxd` upgrades via in-place `execv`, preserving exact PID + pid_start_identity
                // while advancing `exec_generation` by +1 (`exp -> exp + 1`).
                let pid_preserved = source_pid.is_none_or(|sp| probe_pid == sp)
                    && source_pid_start.is_none_or(|ss| probe_start == ss);
                let exec_gen_advanced = match expected_epoch {
                    Some(exp) => probe.exec_generation == Some(exp + 1),
                    None => probe.exec_generation.is_some_and(|g| g > 0),
                };
                let writer_epoch_ok = probe.writer_epoch.is_none_or(|w| w == 0);
                pid_preserved && exec_gen_advanced && writer_epoch_ok
            }
            ComponentId::Cored => {
                // `cored` upgrades via blue-green socket takeover: `(pid, pid_start_identity)` must
                // transition away from `(source_pid, source_pid_start)` while preserving the active
                // writer authority generation (`writer_epoch == expected_epoch`).
                let process_transitioned = match (source_pid, source_pid_start) {
                    (Some(sp), Some(ss)) => !(probe_pid == sp && probe_start == ss),
                    (Some(sp), None) => probe_pid != sp,
                    _ => true,
                };
                let writer_epoch_consistent = probe.writer_epoch.is_some()
                    && expected_epoch.is_none_or(|exp| probe.writer_epoch == Some(exp));
                let exec_gen_ok = probe.exec_generation.is_none_or(|g| g == 0);
                process_transitioned && writer_epoch_consistent && exec_gen_ok
            }
            _ => false,
        };

        // Case A: Live probe proves target daemon handoff ALREADY succeeded with ZERO conflicts!
        if hash_matches_target && !tx_conflicts_with_target && target_identity_consistent {
            let obs = serde_json::json!({
                "pid": probe_pid,
                "pid_start_identity": probe_start,
                "component_hash": probe.component_hash,
                "exec_generation": probe.exec_generation,
                "writer_epoch": probe.writer_epoch,
                "last_tx_id": probe.last_tx_id,
            });
            let inst = ComponentInstanceRow {
                role,
                release_id: target_rid,
                bootstrap_id: None,
                component_hash: probe
                    .component_hash
                    .clone()
                    .or_else(|| target_hash.map(str::to_string))
                    .unwrap_or_default(),
                build_id: probe
                    .build_id
                    .clone()
                    .unwrap_or_else(|| format!("{}-recovered", role.as_str())),
                pid: probe_pid,
                pid_start_identity: probe_start.to_string(),
                exec_generation: probe.exec_generation.unwrap_or(0),
                protocol_json: "{}".into(),
                writer_epoch: probe.writer_epoch.unwrap_or(0),
                health: "healthy".into(),
                tx_id: Some(att.tx_id.clone()),
                updated_at: now,
            };
            self.journal.record_step_outcome_with_component(
                &step.tx_id,
                step.step_no,
                &serde_json::json!({
                    "ok": true,
                    "recovered_from_live_probe": true
                }),
                Some(&obs),
                Some(&inst),
            )?;
            return Ok(StepRecoveryDisposition::ExecutedUnrecordedBackfilled {
                reason: format!(
                    "live {} probe confirmed all target identity/epoch/tx fields after missing outcome; backfilled without re-exec",
                    role.as_str()
                ),
            });
        }

        // Case B: Live probe proves daemon is STILL running the exact pre-step source process
        // (same PID, same pid_start_identity — catching PID reuse!, same source hash, same epoch,
        // and not bearing this transaction's `last_tx_id`).
        let hash_matches_source =
            source_hash.is_some() && probe.component_hash.as_deref() == source_hash;
        let same_process_and_epoch = match role {
            ComponentId::Muxd => {
                expected_epoch.is_some_and(|exp| probe.exec_generation == Some(exp))
                    && source_pid.is_some_and(|sp| probe_pid == sp)
                    && source_pid_start.is_none_or(|ss| probe_start == ss)
                    && probe.writer_epoch.is_none_or(|w| w == 0)
            }
            ComponentId::Cored => {
                source_pid.is_some_and(|sp| probe_pid == sp)
                    && source_pid_start.is_none_or(|ss| probe_start == ss)
                    && expected_epoch.is_none_or(|exp| probe.writer_epoch == Some(exp))
                    && probe.exec_generation.is_none_or(|g| g == 0)
            }
            _ => false,
        };
        if hash_matches_source && same_process_and_epoch && !tx_matched {
            self.journal.record_step_outcome(
                &step.tx_id,
                step.step_no,
                &serde_json::json!({
                    "ok": false,
                    "recovered": "not_executed"
                }),
                Some(&serde_json::json!({
                    "pid": probe_pid,
                    "pid_start_identity": probe_start,
                    "component_hash": probe.component_hash,
                    "exec_generation": probe.exec_generation,
                    "writer_epoch": probe.writer_epoch,
                })),
            )?;
            return Ok(StepRecoveryDisposition::NotExecuted {
                reason: format!(
                    "live {} probe still on pre-step source identity/epoch; marked not executed",
                    role.as_str()
                ),
            });
        }

        // Case C: Ambiguous or conflicting observation (PID reuse, hash/tx/epoch conflict) -> stop!
        Ok(StepRecoveryDisposition::AmbiguousRecoveryRequired {
            reason: format!(
                "live {} probe conflicts with both pre-step source and target identity/epoch/tx (probe={probe:?})",
                role.as_str()
            ),
        })
    }

    fn probe_and_reconcile_worker_step(
        &self,
        _att: &AttemptRow,
        step: &StepRow,
        intent: &serde_json::Value,
        probes: &[ObservedStepProbe],
    ) -> UpdateResult<StepRecoveryDisposition> {
        let cand_pid = intent
            .get("candidate_pid")
            .and_then(|v| v.as_u64())
            .map(|n| n as u32);
        let cand_start = intent
            .get("candidate_pid_start_identity")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty());

        // If the candidate UI worker process from the interrupted attempt is STILL alive with
        // the exact same PID+start_identity without a durable commit, authority is ambiguous!
        if let (Some(pid), Some(start_id)) = (cand_pid, cand_start) {
            if read_pid_start_identity(pid).as_deref() == Some(start_id) {
                return Ok(StepRecoveryDisposition::AmbiguousRecoveryRequired {
                    reason: format!(
                        "candidate UI worker pid={pid} ({start_id}) is still alive without durable commit"
                    ),
                });
            }
        }
        if let Some(wp) = probes.iter().find(|p| p.role == ComponentId::UiWorker) {
            if wp.healthy && cand_pid.is_some_and(|p| wp.pid == Some(p)) {
                return Ok(StepRecoveryDisposition::AmbiguousRecoveryRequired {
                    reason: format!(
                        "live candidate UI worker pid={:?} still active without durable commit",
                        wp.pid
                    ),
                });
            }
        }

        self.journal.record_step_outcome(
            &step.tx_id,
            step.step_no,
            &serde_json::json!({
                "ok": false,
                "recovered": "worker_cutover_not_committed"
            }),
            None,
        )?;
        Ok(StepRecoveryDisposition::NotExecuted {
            reason: "cutover_worker did not reach durable SQLite commit before Shell exit; previous valid set preserved".into(),
        })
    }

    /// Match a measured component binary SHA-256 against verified `ReleaseStore` envelopes first,
    /// then against the verified `BootstrapAnchor` (Doc 07 §6, R07). Returns `None` if unverified
    /// — callers MUST NEVER fabricate a `ReleaseId` or fake `build` number.
    pub fn resolve_component_provenance_by_hash(
        &self,
        role: ComponentId,
        component_hash: &str,
    ) -> Option<ResolvedComponentProvenance> {
        if component_hash.is_empty() {
            return None;
        }
        if let Ok(rows) = self.journal.list_verified_releases() {
            for row in rows {
                if let Ok(env) = self.store.load_verified_envelope(row.release_id, &self.trust) {
                    if let Some(spec) = env.payload.component(role) {
                        if spec.sha256 == component_hash {
                            return Some(ResolvedComponentProvenance {
                                release_id: Some(row.release_id),
                                bootstrap_id: None,
                                version: env.payload.version.clone(),
                                build: env.payload.build,
                                build_id: spec.build_id.clone(),
                                protocols: spec.protocols.clone(),
                                activation_epoch: spec.activation_epoch,
                                handoff_read: spec.handoff_read,
                                handoff_write: spec.handoff_write,
                                db_read: spec.db_read,
                                db_write: spec.db_write,
                            });
                        }
                    }
                }
            }
        }
        if let Ok(dep) = self.journal.load_deployment() {
            if let Some(anchor) = dep.bootstrap_anchor {
                if anchor
                    .component_hashes
                    .get(role.as_str())
                    .is_some_and(|h| h == component_hash)
                {
                    return Some(ResolvedComponentProvenance {
                        release_id: None,
                        bootstrap_id: Some(anchor.bootstrap_id),
                        version: anchor.version.clone(),
                        build: anchor.build,
                        build_id: format!("{}-{}-b{}", role.as_str(), anchor.version, anchor.build),
                        protocols: BTreeMap::new(),
                        activation_epoch: None,
                        handoff_read: None,
                        handoff_write: None,
                        db_read: None,
                        db_write: None,
                    });
                }
            }
        }
        None
    }

    /// Resolve an installed `.app` bundle's provenance (`release_id`, `bootstrap_id`, `version`, `build`)
    /// strictly from its measured `tree_sha256` against verified releases and the bootstrap anchor,
    /// without ever borrowing the running App process's `release_id` (`P03`).
    pub fn resolve_bundle_provenance_by_tree_sha256(
        &self,
        tree_sha256: &str,
    ) -> Option<(Option<ReleaseId>, Option<String>, String, u64)> {
        if tree_sha256.trim().is_empty() {
            return None;
        }
        if let Ok(verified_rows) = self.journal.list_verified_releases() {
            for row in verified_rows {
                if row.tree_sha256 == tree_sha256 {
                    return Some((Some(row.release_id), None, row.version, row.build));
                }
            }
        }
        if let Ok(dep) = self.journal.load_deployment() {
            if let Some(anchor) = dep.bootstrap_anchor {
                if anchor.tree_sha256 == tree_sha256 {
                    return Some((None, Some(anchor.bootstrap_id), anchor.version, anchor.build));
                }
            }
        }
        None
    }

    /// Evaluate the authoritative deployment status purely from persisted SQLite journal state
    /// (and optional read-only disk inspection when `target_app` is given) using the EXACT SAME
    /// [`evaluate_deployment_outcome`] function as online `UpgradeCoordinator` (R07).
    pub fn evaluate_journal_outcome(
        &self,
        target_app: Option<&Path>,
    ) -> UpdateResult<EvaluatedDeploymentStatus> {
        let dep = self.journal.load_deployment()?;
        let latest = self
            .journal
            .load_latest_deployment_attempt()?
            .or(self.journal.load_latest_attempt()?);
        let instances = self.journal.list_component_instances()?;

        let target_payload = dep
            .desired_release_id
            .and_then(|rid| self.store.load_verified_envelope(rid, &self.trust).ok())
            .map(|e| e.payload);

        let is_two_process_target = target_payload.as_ref().is_some_and(|p| {
            p.component(ComponentId::UiWorker).is_none()
                && p.component(ComponentId::Cored).is_none()
        });

        let role_matches = |role: ComponentId| -> Option<bool> {
            let target_spec = target_payload.as_ref()?.component(role)?;
            let inst = instances.iter().find(|c| c.role == role)?;
            if inst.component_hash.is_empty() {
                return Some(false);
            }
            Some(inst.component_hash == target_spec.sha256)
        };

        let shell_binary_matches_target = role_matches(ComponentId::Shell).unwrap_or(false);
        let shell_code_compat_matches_target = dep.desired_release_id.is_some()
            && dep.status_meta.shell_code_matched_release_id == dep.desired_release_id;
        let shell_matches_target =
            shell_binary_matches_target || shell_code_compat_matches_target;
        let worker_matches_target = if is_two_process_target {
            None
        } else {
            role_matches(ComponentId::UiWorker)
        };
        let muxd_matches_target = if is_two_process_target {
            match (
                target_payload
                    .as_ref()
                    .and_then(|p| p.component(ComponentId::Muxd)),
                instances.iter().find(|c| c.role == ComponentId::Muxd),
            ) {
                (Some(target_spec), Some(inst)) => {
                    let hash_eq =
                        !inst.component_hash.is_empty() && inst.component_hash == target_spec.sha256;
                    let proto_compat = inst.health != "unreachable"
                        && serde_json::from_str::<BTreeMap<String, ProtocolRange>>(
                            &inst.protocol_json,
                        )
                        .ok()
                        .and_then(|m| {
                            let cur = m.get("mux")?;
                            let tgt = target_spec.protocols.get("mux")?;
                            Some(cur.highest_overlap(*tgt).is_some())
                        })
                        .unwrap_or(false);
                    Some(hash_eq || proto_compat)
                }
                _ => None,
            }
        } else {
            role_matches(ComponentId::Muxd)
        };
        let cored_matches_target = if is_two_process_target {
            None
        } else {
            role_matches(ComponentId::Cored)
        };

        let has_managed_disk_bundle = dep.status_meta.has_managed_disk_bundle
            || dep.installed_bundle_identity.is_some()
            || target_app.is_some();

        let (disk_matches_target, disk_writable) = if let Some(ref payload) = target_payload {
            let live_tree = target_app
                .filter(|p| p.is_dir())
                .and_then(|p| compute_bundle_tree_seal(p).ok())
                .map(|s| s.tree_sha256);
            let recorded_tree = dep
                .installed_bundle_identity
                .as_ref()
                .map(|i| i.tree_sha256.clone());
            let tree = live_tree.or(recorded_tree);
            let matches = tree
                .as_deref()
                .is_some_and(|h| h == payload.bundle.tree_sha256);
            let writable = target_app
                .map(is_target_parent_writable)
                .unwrap_or(!dep.status_meta.bundle_sync_pending);
            (matches, writable)
        } else {
            (false, target_app.is_none_or(is_target_parent_writable))
        };

        let pending_install_corrupt = dep.pending_install_json.as_deref().is_some_and(|raw| {
            serde_json::from_str::<DurableInstallIntent>(raw).is_err()
        });
        let boot_receipt_pending = dep.pending_install_json.as_deref().is_some_and(|raw| {
            serde_json::from_str::<DurableInstallIntent>(raw).is_ok_and(|intent| {
                let needs_shell_boot_confirm = !shell_matches_target
                    || dep.pending_shell_release_id.is_some()
                    || intent.mode == InstallMode::InstallAfterShellExit
                    || intent.linked_restart.is_some();
                needs_shell_boot_confirm
                    && self
                        .journal
                        .load_boot_receipt(&intent.tx_id)
                        .ok()
                        .flatten()
                        .is_none()
            })
        });

        let recovery_required = dep.status_meta.recovery_required_reason.is_some()
            || pending_install_corrupt
            || latest
                .as_ref()
                .is_some_and(|a| a.phase == UpdatePhase::RecoveryRequired);
        let recovery_reason = dep
            .status_meta
            .recovery_required_reason
            .clone()
            .or_else(|| {
                pending_install_corrupt
                    .then(|| "corrupted pending_install_json in deployment journal".into())
            })
            .or_else(|| {
                latest
                    .as_ref()
                    .filter(|a| a.phase == UpdatePhase::RecoveryRequired)
                    .and_then(|a| a.error_context.clone().or_else(|| a.error_code.clone()))
            });

        let waiting_safe_reason = dep.status_meta.waiting_safe_reason.clone().or_else(|| {
            latest
                .as_ref()
                .filter(|a| a.phase == UpdatePhase::WaitingSafe)
                .and_then(|a| a.error_context.clone())
        });

        let runtime_committed = dep.current_runtime_set.is_some()
            && (shell_code_compat_matches_target
                || (dep.desired_release_id.is_some()
                    && dep
                        .installed_bundle_identity
                        .as_ref()
                        .and_then(|i| i.release_id)
                        == dep.desired_release_id
                    && shell_binary_matches_target)
                || latest.as_ref().is_some_and(|a| {
                    matches!(
                        a.phase,
                        UpdatePhase::RuntimeCommitted
                            | UpdatePhase::AwaitingShellRestart
                            | UpdatePhase::FullyApplied
                            | UpdatePhase::PartialCompatible
                    ) || a.status == AttemptStatus::Committed
                        || a.status == AttemptStatus::Completed
                }));

        let shell_update_required = dep.pending_shell_release_id.is_some()
            || latest
                .as_ref()
                .is_some_and(|a| a.phase == UpdatePhase::AwaitingShellRestart);

        let disk_sync_error = if disk_matches_target {
            None
        } else {
            dep.status_meta.bundle_sync_error.clone().or_else(|| {
                dep.status_meta
                    .bundle_sync_pending
                    .then(|| "disk bundle sync pending retry".into())
            })
        };

        let cleanup_pending = latest.as_ref().is_some_and(|a| a.cleanup_pending);

        let input = DeploymentStatusInput {
            recovery_required,
            recovery_reason,
            waiting_safe_reason,
            has_target_release: dep.desired_release_id.is_some(),
            runtime_committed,
            shell_matches_target,
            worker_matches_target,
            muxd_matches_target,
            cored_matches_target,
            has_managed_disk_bundle,
            disk_matches_target,
            disk_writable,
            disk_sync_error,
            shell_update_required,
            boot_receipt_pending,
            cleanup_pending,
            deferred_components: dep.status_meta.deferred_components.clone(),
        };
        let mut evaluated = evaluate_deployment_outcome(&input);
        if evaluated.phase == UpdatePhase::FullyApplied
            && !shell_binary_matches_target
            && shell_code_compat_matches_target
        {
            evaluated.result = "installed_next_launch".into();
            if evaluated.deferred_reason.is_none() {
                evaluated.deferred_reason = latest
                    .as_ref()
                    .filter(|a| a.target_release_id == dep.desired_release_id)
                    .and_then(|a| a.error_context.clone())
                    .filter(|s| !s.starts_with("converged_"))
                    .or_else(|| {
                        target_payload.as_ref().map(|p| {
                            format!(
                                "已安装 v{} (build {})，当前运行代码一致，下次启动生效",
                                p.version, p.build
                            )
                        })
                    });
            }
        }
        Ok(evaluated)
    }

    /// Build a read-only `UpdateSnapshotDto` from the authoritative SQLite journal (works even
    /// when Shell is offline, marking live status as not probed per Doc 07 §12.2).
    /// Shares the EXACT SAME [`evaluate_deployment_outcome`] logic as online `UpgradeCoordinator`
    /// and `doctor_report` (R07).
    pub fn snapshot_from_journal(&self, seq: u64, live_probed: bool) -> UpdateResult<UpdateSnapshotDto> {
        self.snapshot_from_journal_with_target(seq, live_probed, None)
    }

    pub fn snapshot_from_journal_with_target(
        &self,
        seq: u64,
        live_probed: bool,
        target_app: Option<&Path>,
    ) -> UpdateResult<UpdateSnapshotDto> {
        let dep = self.journal.load_deployment()?;
        let latest = if dep.desired_release_id.is_some() {
            self.journal
                .load_latest_deployment_attempt()?
                .or(self.journal.load_latest_attempt()?)
        } else {
            self.journal.load_latest_attempt()?
        };
        let instances = self.journal.list_component_instances()?;
        let evaluated = self.evaluate_journal_outcome(target_app)?;
        let is_two_proc = dep
            .desired_release_id
            .and_then(|rid| self.store.load_verified_envelope(rid, &self.trust).ok())
            .is_some_and(|e| {
                e.payload.component(ComponentId::UiWorker).is_none()
                    && e.payload.component(ComponentId::Cored).is_none()
            });

        let summarize = |id: Option<ReleaseId>| -> Option<ReleaseSummaryDto> {
            let rid = id?;
            let row = self.journal.get_release(rid).ok()??;
            Some(ReleaseSummaryDto {
                release_id: row.release_id.to_hex(),
                channel: row.channel.as_str().to_string(),
                version: row.version,
                build: row.build,
                release_tag: row.release_tag,
                published_at: None,
                archive_size: None,
            })
        };

        let installed_release = dep.installed_bundle_identity.as_ref().map(|inst| {
            ReleaseSummaryDto {
                release_id: inst
                    .release_id
                    .map(|r| r.to_hex())
                    .or_else(|| inst.bootstrap_id.clone())
                    .unwrap_or_default(),
                channel: self.trust.channel.as_str().to_string(),
                version: inst.version.clone(),
                build: inst.build,
                release_tag: format!("v{}", inst.version),
                published_at: None,
                archive_size: None,
            }
        });

        let runtime_components = instances
            .into_iter()
            .filter(|c| {
                !is_two_proc || !matches!(c.role, ComponentId::UiWorker | ComponentId::Cored)
            })
            .map(|c| {
                let prov = self.resolve_component_provenance_by_hash(c.role, &c.component_hash);
                let rel_row = c
                    .release_id
                    .and_then(|rid| self.journal.get_release(rid).ok().flatten());
                let (version, build) = if let Some(ref p) = prov {
                    (p.version.clone(), p.build)
                } else if let Some(ref r) = rel_row {
                    (r.version.clone(), r.build)
                } else if let Some(ref anchor) = dep.bootstrap_anchor {
                    if c.bootstrap_id.as_deref() == Some(anchor.bootstrap_id.as_str()) {
                        (anchor.version.clone(), anchor.build)
                    } else {
                        (String::new(), 0)
                    }
                } else {
                    (String::new(), 0)
                };
                let health = if live_probed {
                    c.health
                } else {
                    "live_not_probed".into()
                };
                ComponentRuntimeDto {
                    role: c.role.as_str().to_string(),
                    version,
                    build,
                    build_id: c.build_id,
                    component_hash: c.component_hash,
                    pid: (c.pid > 0).then_some(c.pid),
                    exec_generation: c.exec_generation,
                    health,
                    protocol_summary: c.protocol_json,
                    release_id: c
                        .release_id
                        .map(|r| r.to_hex())
                        .or_else(|| prov.as_ref().and_then(|p| p.release_id.map(|r| r.to_hex()))),
                    bootstrap_id: c
                        .bootstrap_id
                        .or_else(|| prov.and_then(|p| p.bootstrap_id)),
                    pid_start_identity: (!c.pid_start_identity.is_empty())
                        .then_some(c.pid_start_identity),
                    writer_epoch: c.writer_epoch,
                }
            })
            .collect();

        let (tx_id, operation, att_phase, att_status, retry_after, error) = match latest {
            Some(att) => {
                let err = att.error_code.as_ref().map(|code| UpdateErrorDto {
                    code: code.clone(),
                    stage: "journal".into(),
                    retryable: att.status == AttemptStatus::RetryableFailed,
                    display_message: att.error_context.clone().unwrap_or_else(|| code.clone()),
                });
                (
                    Some(att.tx_id),
                    Some(att.operation),
                    Some(att.phase),
                    Some(att.status),
                    att.retry_after,
                    err,
                )
            }
            None => (None, None, None, None, None, None),
        };

        // Preserve actively running transient phases (e.g. Downloading/Installing), or non-target
        // operations (Check/ReloadUi with no desired_release_id); for every settled target state,
        // use the exact shared `evaluate_deployment_outcome` result!
        let (phase, result_str, next_action) = if let Some(ap) = att_phase {
            if ap.is_busy() && !evaluated.recovery_required {
                (
                    ap,
                    att_status
                        .map(|s| s.as_str().to_string())
                        .unwrap_or_else(|| "running".into()),
                    "in_progress".into(),
                )
            } else if dep.desired_release_id.is_none()
                && !evaluated.recovery_required
                && ap == UpdatePhase::FullyApplied
                && operation == Some(snaildock_domain::UpdateOperation::ReloadUi)
            {
                (UpdatePhase::FullyApplied, "ui_reloaded".into(), "none".into())
            } else {
                (
                    evaluated.phase,
                    evaluated.result.clone(),
                    evaluated.next_action.clone(),
                )
            }
        } else {
            (
                evaluated.phase,
                evaluated.result.clone(),
                evaluated.next_action.clone(),
            )
        };

        let hide_pending_release = phase == UpdatePhase::FullyApplied
            || (phase == UpdatePhase::Idle && result_str == "already_latest");

        Ok(UpdateSnapshotDto {
            schema_version: UPDATE_ENGINE_SCHEMA_V1,
            seq,
            live_probed,
            tx_id,
            operation,
            phase,
            result: result_str,
            retry_after_epoch: retry_after,
            downloaded_bytes: 0,
            expected_bytes: 0,
            available_release: if hide_pending_release {
                None
            } else {
                summarize(dep.desired_release_id)
            },
            staged_release: if hide_pending_release {
                None
            } else {
                summarize(dep.desired_release_id)
            },
            installed_release,
            desired_release: summarize(dep.desired_release_id),
            runtime_components,
            shell_restart_required: evaluated.shell_restart_required,
            bundle_sync_pending: evaluated.bundle_sync_pending,
            deferred_reason: evaluated.deferred_reason,
            can_cancel: matches!(
                phase,
                UpdatePhase::Checking | UpdatePhase::Downloading | UpdatePhase::Preparing
            ),
            error,
            unknown_side_effects: Vec::new(),
            deferred_components: evaluated.deferred_components,
            partial_compatible: evaluated.partial_compatible,
            next_action,
            code_compatible_release: summarize(dep.status_meta.shell_code_matched_release_id),
        })
    }

    /// Read-only diagnostic report (`snaildock update doctor`, Doc 07 §12.2).
    /// Includes `evaluated_status` computed by the exact same [`evaluate_deployment_outcome`]
    /// function as online `UpgradeCoordinator` and offline `snapshot_from_journal` (R07).
    pub fn doctor_report(
        &self,
        target_app: Option<&Path>,
        proxy: &UpdateProxy,
        live_probed: bool,
    ) -> UpdateResult<serde_json::Value> {
        let dep = self.journal.load_deployment()?;
        let latest = self.journal.load_latest_attempt()?;
        let open_attempts = self.journal.list_open_attempts()?;
        let verified = self.journal.list_verified_releases()?;
        let leases = self.journal.list_leases()?;
        let quarantines = self.journal.list_quarantines()?;
        let instances = self.journal.list_component_instances()?;
        let evaluated = self.evaluate_journal_outcome(target_app)?;

        let summarize_rel_json = |id: Option<ReleaseId>| -> serde_json::Value {
            let Some(rid) = id else {
                return serde_json::Value::Null;
            };
            match self.journal.get_release(rid).ok().flatten() {
                Some(r) => serde_json::json!({
                    "release_id": r.release_id.to_hex(),
                    "channel": r.channel.as_str(),
                    "version": r.version,
                    "build": r.build,
                    "release_tag": r.release_tag,
                }),
                None => serde_json::json!({
                    "release_id": rid.to_hex(),
                }),
            }
        };
        let running_identities: Vec<serde_json::Value> = instances
            .iter()
            .map(|c| {
                let prov = self.resolve_component_provenance_by_hash(c.role, &c.component_hash);
                let (ver, bld) = if let Some(ref p) = prov {
                    (p.version.clone(), p.build)
                } else if let Some(rid) = c.release_id {
                    self.journal
                        .get_release(rid)
                        .ok()
                        .flatten()
                        .map_or_else(|| (String::new(), 0), |r| (r.version, r.build))
                } else {
                    (String::new(), 0)
                };
                serde_json::json!({
                    "role": c.role.as_str(),
                    "version": ver,
                    "build": bld,
                    "release_id": prov
                        .as_ref()
                        .and_then(|p| p.release_id)
                        .or(c.release_id)
                        .map(|r| r.to_hex()),
                    "bootstrap_id": prov
                        .as_ref()
                        .and_then(|p| p.bootstrap_id.clone())
                        .or_else(|| c.bootstrap_id.clone()),
                    "component_hash": c.component_hash,
                    "pid": c.pid,
                })
            })
            .collect();
        let disk_identity = dep.installed_bundle_identity.as_ref().map(|inst| {
            serde_json::json!({
                "path": inst.path,
                "version": inst.version,
                "build": inst.build,
                "tree_sha256": inst.tree_sha256,
                "release_id": inst.release_id.map(|r| r.to_hex()),
                "bootstrap_id": inst.bootstrap_id,
            })
        });
        let version_identities = serde_json::json!({
            "actual_running": running_identities,
            "disk_installed": disk_identity,
            "code_compatible": summarize_rel_json(dep.status_meta.shell_code_matched_release_id),
            "target_desired": summarize_rel_json(dep.desired_release_id),
        });

        let target_info = target_app.map(|p| {
            serde_json::json!({
                "path": p.to_string_lossy(),
                "exists": p.is_dir(),
                "writable": is_target_parent_writable(p),
                "app_translocated": is_app_translocated(p),
                "free_bytes": available_disk_bytes(p),
            })
        });

        let install_artifacts = target_app
            .map(|p| inspect_target_install_artifacts(p, &self.journal))
            .transpose()?;

        fn redact_nonces_recursive(val: &mut serde_json::Value) {
            match val {
                serde_json::Value::Object(map) => {
                    for (k, v) in map.iter_mut() {
                        if k.to_ascii_lowercase().contains("nonce") && !v.is_null() {
                            *v = serde_json::Value::String("<redacted>".into());
                        } else {
                            redact_nonces_recursive(v);
                        }
                    }
                }
                serde_json::Value::Array(arr) => {
                    for v in arr.iter_mut() {
                        redact_nonces_recursive(v);
                    }
                }
                _ => {}
            }
        }

        let mut redacted_dep = dep.clone();
        if let Some(ref raw_pending) = redacted_dep.pending_install_json {
            if let Ok(mut v) = serde_json::from_str::<serde_json::Value>(raw_pending) {
                redact_nonces_recursive(&mut v);
                if let Ok(s) = serde_json::to_string(&v) {
                    redacted_dep.pending_install_json = Some(s);
                }
            }
        }

        Ok(serde_json::json!({
            "schema_version": UPDATE_ENGINE_SCHEMA_V1,
            "journal_schema_version": JOURNAL_SCHEMA_VERSION,
            "live_probed": live_probed,
            "evaluated_status": evaluated,
            "version_identities": version_identities,
            "open_attempts": open_attempts,
            "data_dir": self.data_dir.to_string_lossy(),
            "update_root": self.store.root_dir().to_string_lossy(),
            "journal_path": self.journal.db_path().to_string_lossy(),
            "audit_log_path": self.journal.log_path().to_string_lossy(),
            "trust": {
                "channel": self.trust.channel.as_str(),
                "bundle_id": self.trust.bundle_id,
                "apple_team_id": self.trust.apple_team_id,
                "apple_signature_policy": self.trust.apple_signature_policy,
                "trusted_key_ids": self.trust.trusted_keys.iter().map(|k| &k.key_id).collect::<Vec<_>>(),
                "github_repo": self.trust.github_repo,
            },
            "proxy": proxy.redacted_summary(),
            "proxy_valid": proxy.validate().is_ok(),
            "target_app": target_info,
            "install_artifacts": install_artifacts,
            "deployment": redacted_dep,
            "latest_attempt": latest,
            "verified_releases": verified,
            "component_instances": instances,
            "active_leases": leases,
            "quarantines": quarantines,
        }))
    }

    fn validate_candidate_trust_and_high_water(&self, candidate: &ReleaseCandidate) -> UpdateResult<()> {
        let id_hex = candidate.release_id.to_hex();
        if let Some(q) = self.journal.get_quarantine(&id_hex)? {
            if q.retry_policy == "reject_digest" {
                return Err(UpdateError::new(
                    ErrorStage::Trust,
                    UpdateErrorCode::InvalidSignature,
                    format!("release {id_hex} was permanently rejected: {}", q.reason),
                ));
            }
        }
        if is_local_upgrade_key_id(&candidate.payload().key_id) {
            for existing in self.journal.list_verified_releases()? {
                if existing.build == candidate.payload().build
                    && existing.release_id != candidate.release_id
                {
                    return Err(UpdateError::new(
                        ErrorStage::Trust,
                        UpdateErrorCode::BuildEquivocation,
                        format!(
                            "refusing local build reuse: build {} already bound to {}, got {}",
                            candidate.payload().build,
                            existing.release_id.to_hex(),
                            candidate.release_id.to_hex()
                        ),
                    ));
                }
            }
            return Ok(());
        }
        let dep = self.journal.load_deployment()?;
        check_high_water_monotonic(
            dep.high_water_build,
            dep.high_water_release_id,
            candidate.payload().build,
            candidate.release_id,
        )
    }

    fn advance_high_water_after_verified(&self, release: &VerifiedRelease) -> UpdateResult<()> {
        let mut dep = self.journal.load_deployment()?;
        let mut changed = false;
        if !is_local_upgrade_key_id(&release.payload().key_id)
            && release.build() > dep.high_water_build
        {
            dep.high_water_build = release.build();
            dep.high_water_release_id = Some(release.id());
            changed = true;
        }
        if dep.desired_release_id != Some(release.id()) {
            dep.desired_release_id = Some(release.id());
            changed = true;
        }
        if changed {
            self.journal.save_deployment(&dep)?;
        }
        Ok(())
    }
}

use std::fs;
