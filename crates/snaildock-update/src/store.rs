use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

use crate::bundle::{BundleAdapter, BundleVerificationReport};
use crate::contract::{ComponentId, ReleaseId, ReleasePayload};
use crate::errors::{ErrorStage, UpdateError, UpdateErrorCode, UpdateResult};
use crate::install::{current_pid_start_identity, DurableInstallIntent, InstallRequest};
use crate::journal::{
    is_lease_live_at, DeploymentRecord, LeaseGuard, LeaseRow, StoredReleaseRow, StoredReleaseState,
    UpdateJournal,
};
use crate::trust::{TrustRoot, VerifiedEnvelope};

/// Unforgeable handle to a verified, content-addressed, staged complete `.app` release inside
/// `ReleaseStore` (Doc 07 §0, §2.2, §5.3).
///
/// Private fields + private constructor guarantee that NO caller (UI, IPC, CLI, script) can
/// construct a `VerifiedRelease` without going through `ReleaseStore::stage_verified` or
/// `ReleaseStore::open_verified` (both of which verify Ed25519 + Apple signature + full bundle tree).
#[derive(Debug, Clone)]
pub struct VerifiedRelease {
    id: ReleaseId,
    payload: ReleasePayload,
    release_dir: PathBuf,
    app_bundle_path: PathBuf,
    envelope_path: PathBuf,
    report: BundleVerificationReport,
}

impl VerifiedRelease {
    pub fn id(&self) -> ReleaseId {
        self.id
    }

    pub fn payload(&self) -> &ReleasePayload {
        &self.payload
    }

    pub fn version(&self) -> &str {
        &self.payload.version
    }

    pub fn build(&self) -> u64 {
        self.payload.build
    }

    pub fn release_dir(&self) -> &Path {
        &self.release_dir
    }

    pub fn app_bundle_path(&self) -> &Path {
        &self.app_bundle_path
    }

    pub fn envelope_path(&self) -> &Path {
        &self.envelope_path
    }

    pub fn report(&self) -> &BundleVerificationReport {
        &self.report
    }

    /// Resolve a component executable STRICTLY inside the verified `.app` bundle (no flat slot copies).
    pub fn component_path(&self, id: ComponentId) -> PathBuf {
        self.app_bundle_path.join(id.bundle_rel_path())
    }
}

/// Process-scoped single-writer lock on `<data_dir>/update/locks/engine.lock`.
pub struct EngineOwnerLock {
    file: File,
}

impl Drop for EngineOwnerLock {
    fn drop(&mut self) {
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

/// Content-addressed candidate release store under `<data_dir>/update/` (Doc 07 §6).
#[derive(Debug, Clone)]
pub struct ReleaseStore {
    root_dir: PathBuf,
}

impl ReleaseStore {
    pub fn new(data_dir: &Path) -> UpdateResult<Self> {
        let root_dir = data_dir.join("update");
        for sub in [
            "",
            "locks",
            "packages",
            "downloads",
            "staging",
            "releases",
            "quarantine",
            "logs",
        ] {
            fs::create_dir_all(root_dir.join(sub)).map_err(|e| {
                UpdateError::with_source(
                    ErrorStage::Store,
                    UpdateErrorCode::PermissionDenied,
                    format!("create store dir {}", root_dir.join(sub).display()),
                    e,
                )
            })?;
        }
        Ok(Self { root_dir })
    }

    pub fn root_dir(&self) -> &Path {
        &self.root_dir
    }

    pub fn locks_dir(&self) -> PathBuf {
        self.root_dir.join("locks")
    }

    pub fn packages_dir(&self) -> PathBuf {
        self.root_dir.join("packages")
    }

    pub fn downloads_dir(&self) -> PathBuf {
        self.root_dir.join("downloads")
    }

    pub fn staging_dir(&self) -> PathBuf {
        self.root_dir.join("staging")
    }

    pub fn releases_dir(&self) -> PathBuf {
        self.root_dir.join("releases")
    }

    pub fn quarantine_dir(&self) -> PathBuf {
        self.root_dir.join("quarantine")
    }

    pub fn release_dir(&self, id: ReleaseId) -> PathBuf {
        self.releases_dir().join(id.to_hex())
    }

    /// Acquire the single-writer engine lock for this data root (non-blocking).
    pub fn try_acquire_engine_lock(&self) -> UpdateResult<EngineOwnerLock> {
        let lock_path = self.locks_dir().join("engine.lock");
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .custom_flags(libc::O_CLOEXEC)
            .mode(0o600)
            .open(&lock_path)
            .map_err(|e| {
                UpdateError::with_source(
                    ErrorStage::Store,
                    UpdateErrorCode::PermissionDenied,
                    format!("open engine lock {}", lock_path.display()),
                    e,
                )
            })?;
        let acquired = snaildock_sys::try_flock_exclusive(&file).map_err(|e| {
            UpdateError::with_source(
                ErrorStage::Store,
                UpdateErrorCode::LockContended,
                "flock engine.lock failed",
                e,
            )
        })?;
        if !acquired {
            return Err(UpdateError::new(
                ErrorStage::Store,
                UpdateErrorCode::LockContended,
                format!("engine lock {} is held by another writer", lock_path.display()),
            ));
        }
        Ok(EngineOwnerLock { file })
    }

    /// Extract a verified DMG into private `staging/<tx-uuid>/`, run full Apple + tree + component
    /// verification, atomically publish into `releases/<full-release-id>/`, and re-verify at final
    /// path BEFORE marking Verified in the journal (Doc 07 §5.3 step 5 & §6).
    pub fn stage_verified_from_dmg(
        &self,
        tx_id: &str,
        verified_envelope: &VerifiedEnvelope,
        verified_dmg: &Path,
        trust: &TrustRoot,
        adapter: &dyn BundleAdapter,
        journal: &UpdateJournal,
    ) -> UpdateResult<VerifiedRelease> {
        let release_id = verified_envelope.release_id;
        let payload = &verified_envelope.payload;
        let target_dir = self.release_dir(release_id);

        // If the exact content-addressed slot already exists and passes full verification, reuse it!
        if target_dir.is_dir() {
            if let Ok(existing) = self.open_verified(release_id, trust, adapter) {
                return Ok(existing);
            }
            // Existing slot is corrupted: only quarantine it if no live lease (PID+start_identity+TTL) references it!
            let leases = journal.list_leases()?;
            let now = chrono::Utc::now().timestamp();
            let id_hex = release_id.to_hex();
            let in_use = leases
                .iter()
                .any(|l| l.target_id == id_hex && is_lease_live_at(l, now));
            if in_use {
                return Err(UpdateError::new(
                    ErrorStage::Store,
                    UpdateErrorCode::RecoveryRequired,
                    format!("corrupted release slot {id_hex} still has live process leases"),
                ));
            }
            let q_dest = self
                .quarantine_dir()
                .join(format!("{id_hex}-corrupt-{}", uuid::Uuid::new_v4()));
            let _ = fs::rename(&target_dir, &q_dest);
        }

        // Private collision-free staging directory protected by an atomic `PID + start_identity`
        // lease BEFORE creation so concurrent GC can never sweep or evict the in-flight stage (R09).
        let stage_dir_name = format!("{tx_id}-{}", uuid::Uuid::new_v4());
        let stage_dir = self.staging_dir().join(&stage_dir_name);
        let now_stage = chrono::Utc::now().timestamp();
        let stage_lease_ids = vec![
            format!("stage-dir-{stage_dir_name}"),
            format!("stage-rel-{stage_dir_name}"),
            format!("stage-pkg-{stage_dir_name}"),
        ];
        let owner_pid = std::process::id();
        let owner_start_identity = current_pid_start_identity();
        journal.acquire_leases_atomic(&[
            LeaseRow {
                lease_id: stage_lease_ids[0].clone(),
                tx_id: Some(tx_id.to_string()),
                role: "stage".into(),
                target_id: stage_dir_name.clone(),
                owner_pid,
                owner_start_identity: owner_start_identity.clone(),
                heartbeat_epoch: now_stage,
                kind: "staging_dir".into(),
            },
            LeaseRow {
                lease_id: stage_lease_ids[1].clone(),
                tx_id: Some(tx_id.to_string()),
                role: "stage".into(),
                target_id: release_id.to_hex(),
                owner_pid,
                owner_start_identity: owner_start_identity.clone(),
                heartbeat_epoch: now_stage,
                kind: "staging".into(),
            },
            LeaseRow {
                lease_id: stage_lease_ids[2].clone(),
                tx_id: Some(tx_id.to_string()),
                role: "stage".into(),
                target_id: payload.archive.sha256.clone(),
                owner_pid,
                owner_start_identity,
                heartbeat_epoch: now_stage,
                kind: "staging_archive".into(),
            },
        ])?;
        let _stage_lease_guard = LeaseGuard::new(journal, stage_lease_ids);

        fs::create_dir_all(&stage_dir).map_err(|e| {
            UpdateError::with_source(
                ErrorStage::Stage,
                UpdateErrorCode::PermissionDenied,
                "create private staging dir",
                e,
            )
        })?;

        let stage_res: UpdateResult<VerifiedRelease> = (|| {
            let staged_app = stage_dir.join(&payload.bundle.name);
            adapter.extract_app_from_dmg(verified_dmg, &payload.bundle.name, &staged_app)?;

            // Full Apple signature + Team ID + Info.plist + Mach-O + 5 components + tree seal check!
            let report = adapter.verify_staged_bundle(&staged_app, payload, trust)?;

            let env_dst = stage_dir.join("release.json");
            snaildock_sys::write_atomic_durable(&env_dst, &verified_envelope.raw_envelope)
                .map_err(|e| {
                    UpdateError::with_source(
                        ErrorStage::Stage,
                        UpdateErrorCode::DiskInsufficient,
                        "write release.json into staging",
                        e,
                    )
                })?;

            let report_dst = stage_dir.join("verified.json");
            snaildock_sys::write_json_durable(&report_dst, &report).map_err(|e| {
                UpdateError::with_source(
                    ErrorStage::Stage,
                    UpdateErrorCode::DiskInsufficient,
                    "write verified.json diagnostic cache",
                    e,
                )
            })?;

            // Atomically publish `staging/<uuid>` -> `releases/<full-release-id>`.
            fs::rename(&stage_dir, &target_dir).map_err(|e| {
                UpdateError::with_source(
                    ErrorStage::Stage,
                    UpdateErrorCode::DiskInstallFailed,
                    format!(
                        "publish staged release {} -> {}",
                        stage_dir.display(),
                        target_dir.display()
                    ),
                    e,
                )
            })?;
            if let Ok(d) = File::open(self.releases_dir()) {
                let _ = d.sync_all();
            }

            // Re-verify from the ACTUAL published target directory before returning VerifiedRelease!
            let verified = self.open_verified(release_id, trust, adapter)?;
            journal.upsert_release(&StoredReleaseRow {
                release_id,
                channel: payload.channel,
                version: payload.version.clone(),
                build: payload.build,
                release_tag: payload.release_tag.clone(),
                payload_digest: release_id.to_hex(),
                archive_digest: payload.archive.sha256.clone(),
                tree_sha256: payload.bundle.tree_sha256.clone(),
                state: StoredReleaseState::Verified,
                verified_at: Some(chrono::Utc::now().timestamp()),
                last_healthy_at: None,
                last_error_code: None,
                last_error_message: None,
            })?;
            Ok(verified)
        })();

        if stage_res.is_err() {
            let _ = fs::remove_dir_all(&stage_dir);
        }
        stage_res
    }

    /// Load and cryptographically verify ONLY the stored `release.json` Ed25519 envelope & digest
    /// (fast read-only metadata lookup for provenance/status evaluation without re-hashing the
    /// full `.app` tree; launching or installing ALWAYS uses full [`Self::open_verified`]).
    pub fn load_verified_envelope(
        &self,
        id: ReleaseId,
        trust: &TrustRoot,
    ) -> UpdateResult<VerifiedEnvelope> {
        let release_dir = self.release_dir(id);
        let envelope_path = release_dir.join("release.json");
        let raw_envelope = fs::read(&envelope_path).map_err(|e| {
            UpdateError::with_source(
                ErrorStage::Verify,
                UpdateErrorCode::NotFound,
                format!("read stored release envelope {}", envelope_path.display()),
                e,
            )
        })?;
        let verified_env = trust.verify_envelope_bytes(&raw_envelope)?;
        if verified_env.release_id != id {
            return Err(UpdateError::new(
                ErrorStage::Verify,
                UpdateErrorCode::InvalidEnvelope,
                format!(
                    "stored release envelope digest {} != slot directory id {}",
                    verified_env.release_id.to_hex(),
                    id.to_hex()
                ),
            ));
        }
        Ok(verified_env)
    }

    /// Re-open a stored release by `ReleaseId` and re-verify its signed envelope, bundle tree seal,
    /// all 5 component hashes, and Apple signature from disk (Doc 07 §2.2, §5.3 step 6).
    /// NEVER relies on `verified.json` as a trust source.
    pub fn open_verified(
        &self,
        id: ReleaseId,
        trust: &TrustRoot,
        adapter: &dyn BundleAdapter,
    ) -> UpdateResult<VerifiedRelease> {
        let release_dir = self.release_dir(id);
        let envelope_path = release_dir.join("release.json");
        let verified_env = self.load_verified_envelope(id, trust)?;

        let app_bundle_path = release_dir.join(&verified_env.payload.bundle.name);
        let report = adapter.verify_staged_bundle(&app_bundle_path, &verified_env.payload, trust)?;

        Ok(VerifiedRelease {
            id,
            payload: verified_env.payload,
            release_dir,
            app_bundle_path,
            envelope_path,
            report,
        })
    }

    /// Clean unverified temp directories under `staging/` that have no live owner lease
    /// (verified via `PID + start_identity + TTL`, R09).
    pub fn sweep_abandoned_staging(&self, leases: &[LeaseRow]) -> usize {
        self.sweep_abandoned_staging_at(leases, &HashSet::new(), chrono::Utc::now().timestamp())
    }

    pub fn sweep_abandoned_staging_at(
        &self,
        leases: &[LeaseRow],
        open_running_txs: &HashSet<String>,
        now_epoch: i64,
    ) -> usize {
        let mut active_txs: HashSet<&str> = HashSet::new();
        let mut active_stage_names: HashSet<&str> = HashSet::new();
        for l in leases {
            if is_lease_live_at(l, now_epoch) {
                if let Some(tx) = l.tx_id.as_deref() {
                    active_txs.insert(tx);
                }
                if l.kind == "staging_dir" {
                    active_stage_names.insert(l.target_id.as_str());
                }
            }
        }
        let Ok(rd) = fs::read_dir(self.staging_dir()) else {
            return 0;
        };
        let mut removed = 0;
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let stripped_installer = name.strip_prefix("installer-").unwrap_or(name.as_str());
            if active_stage_names.contains(name.as_str())
                || active_txs.iter().any(|tx| {
                    !tx.is_empty() && (name.starts_with(tx) || stripped_installer.starts_with(tx))
                })
                || open_running_txs.iter().any(|tx| {
                    !tx.is_empty()
                        && (name.starts_with(tx.as_str())
                            || stripped_installer.starts_with(tx.as_str()))
                })
            {
                continue;
            }
            let path = entry.path();
            let remove_res = match fs::symlink_metadata(&path) {
                Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {
                    fs::remove_dir_all(&path)
                }
                Ok(_) => fs::remove_file(&path),
                Err(e) => Err(e),
            };
            if remove_res.is_ok() {
                removed += 1;
            }
        }
        removed
    }

    /// Reference-closure garbage collection (Doc 07 §6.2, R09):
    /// Atomically snapshots the SQLite journal and preserves:
    /// - active runtime set releases (including mixed generations) & LKG runtime set releases
    /// - installed (`release_id` + matching `tree_sha256`), bootstrap anchor, desired, pending_shell
    /// - `pending_install_json` target, new tree, and backup (`old_tree_sha256`) releases
    /// - all `component_instances`, open `attempts`, and open `steps` intent references
    /// - all live leases verified by `PID + start_identity + TTL`
    /// - `keep_recent_healthy.max(2)` most recent **truly healthy** releases (NOT merely `verified`!)
    /// - archives (`.dmg`) for every retained release
    /// - unknown-ownership entries (not present in `releases` table, or when `pending_install_json`
    ///   is corrupt/unparseable) are retained for diagnosis instead of blindly deleted.
    pub fn gc_unreferenced(
        &self,
        journal: &UpdateJournal,
        keep_recent_healthy: usize,
    ) -> UpdateResult<GcSummary> {
        self.gc_unreferenced_at(journal, keep_recent_healthy, chrono::Utc::now().timestamp())
    }

    pub fn gc_unreferenced_at(
        &self,
        journal: &UpdateJournal,
        keep_recent_healthy: usize,
        now_epoch: i64,
    ) -> UpdateResult<GcSummary> {
        let snap = journal.load_gc_snapshot()?;
        let dep = &snap.deployment;

        let mut keep_releases: HashSet<String> = HashSet::new();
        let mut keep_packages: HashSet<String> = HashSet::new();
        let mut keep_tree_hashes: HashSet<String> = HashSet::new();
        let mut unknown_pending_owner = false;

        // 1. Active mixed-generation runtime set + LKG runtime set.
        collect_runtime_set_refs(dep, &mut keep_releases);
        if let Some(id) = dep.desired_release_id {
            keep_releases.insert(id.to_hex());
        }
        if let Some(id) = dep.pending_shell_release_id {
            keep_releases.insert(id.to_hex());
        }
        if let Some(id) = dep.status_meta.shell_code_matched_release_id {
            keep_releases.insert(id.to_hex());
        }
        if let Some(ref inst) = dep.installed_bundle_identity {
            if let Some(id) = inst.release_id {
                keep_releases.insert(id.to_hex());
            }
            if !inst.tree_sha256.is_empty() {
                keep_tree_hashes.insert(inst.tree_sha256.clone());
            }
        }
        if let Some(ref anchor) = dep.bootstrap_anchor {
            if !anchor.tree_sha256.is_empty() {
                keep_tree_hashes.insert(anchor.tree_sha256.clone());
            }
        }

        // 2. Pending install intent / request (target + baseline backup + mid-swap replaced bundle).
        // Unparseable JSON -> retain all!
        if let Some(ref raw_pending) = dep.pending_install_json {
            if let Ok(intent) = serde_json::from_str::<DurableInstallIntent>(raw_pending) {
                keep_releases.insert(intent.release_id.to_hex());
                if let Some(base_id) = intent.baseline_release_id {
                    keep_releases.insert(base_id.to_hex());
                }
                if !intent.new_tree_sha256.is_empty() {
                    keep_tree_hashes.insert(intent.new_tree_sha256);
                }
                if let Some(old_tree) = intent.old_tree_sha256 {
                    if !old_tree.is_empty() {
                        keep_tree_hashes.insert(old_tree);
                    }
                }
                if !matches!(
                    intent.state,
                    crate::install::InstallIntentState::InstalledAwaitingBootReady
                        | crate::install::InstallIntentState::Completed
                        | crate::install::InstallIntentState::RolledBack
                ) {
                    if let Some(rep) = intent.replaced_unconfirmed {
                        keep_releases.insert(rep.release_id.to_hex());
                        if !rep.tree_sha256.is_empty() {
                            keep_tree_hashes.insert(rep.tree_sha256);
                        }
                    }
                }
            } else if let Ok(req) = serde_json::from_str::<InstallRequest>(raw_pending) {
                keep_releases.insert(req.verified_release_id.to_hex());
                if let Some(t) = req.expected_new_tree_sha256 {
                    if !t.is_empty() {
                        keep_tree_hashes.insert(t);
                    }
                }
                if let Some(t) = req.expected_target_tree_sha256 {
                    if !t.is_empty() {
                        keep_tree_hashes.insert(t);
                    }
                }
            } else {
                unknown_pending_owner = true;
            }
        }

        // 3. Component instances + open attempts + open step intents.
        for ci in &snap.component_instances {
            if let Some(id) = ci.release_id {
                keep_releases.insert(id.to_hex());
            }
        }
        let mut open_running_txs: HashSet<String> = HashSet::new();
        for att in &snap.open_attempts {
            if let Some(id) = att.target_release_id {
                keep_releases.insert(id.to_hex());
            }
            if !att.status.is_terminal() {
                open_running_txs.insert(att.tx_id.clone());
            }
        }
        for step in &snap.open_steps {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&step.intent_json) {
                collect_release_ids_from_json(&val, &mut keep_releases);
            }
        }

        // 4. Live leases verified via `PID + start_identity + TTL`; prune dead/reused/expired leases.
        let mut dead_lease_ids: Vec<String> = Vec::new();
        for lease in &snap.leases {
            if is_lease_live_at(lease, now_epoch) {
                keep_releases.insert(lease.target_id.clone());
                keep_packages.insert(lease.target_id.clone());
            } else {
                dead_lease_ids.push(lease.lease_id.clone());
            }
        }

        // 5. Truly healthy releases (proven by durable runtime commit or verified BootReady receipt),
        //    NEVER merely `verified` staged releases! Keep the `keep_recent_healthy.max(2)` newest.
        let mut boot_healthy_ts: HashMap<String, i64> = HashMap::new();
        for receipt in &snap.boot_receipts {
            if let Some(rid) = receipt.release_id {
                let hex = rid.to_hex();
                boot_healthy_ts
                    .entry(hex)
                    .and_modify(|ts| *ts = (*ts).max(receipt.verified_at))
                    .or_insert(receipt.verified_at);
            }
        }
        let mut healthy_candidates: Vec<(&StoredReleaseRow, i64)> = snap
            .all_releases
            .iter()
            .filter(|row| row.state == StoredReleaseState::Verified)
            .filter_map(|row| {
                let boot_ts = boot_healthy_ts.get(&row.release_id.to_hex()).copied();
                let effective_ts = match (row.last_healthy_at, boot_ts) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    (Some(a), None) => Some(a),
                    (None, Some(b)) => Some(b),
                    (None, None) => None,
                }?;
                Some((row, effective_ts))
            })
            .collect();
        healthy_candidates.sort_by(|(a, a_ts), (b, b_ts)| {
            b_ts.cmp(a_ts).then_with(|| b.build.cmp(&a.build))
        });
        for (row, _) in healthy_candidates.into_iter().take(keep_recent_healthy.max(2)) {
            keep_releases.insert(row.release_id.to_hex());
            keep_packages.insert(row.archive_digest.clone());
        }

        // 6. Match kept bundle tree seals (e.g., installed bundle / backup old_tree) back to releases,
        //    and keep archives for EVERY retained release so cached prepare transfers 0 network bytes.
        let mut known_release_ids: HashSet<String> = HashSet::new();
        let mut known_archive_digests: HashSet<String> = HashSet::new();
        for row in &snap.all_releases {
            let hex = row.release_id.to_hex();
            known_release_ids.insert(hex.clone());
            if !row.archive_digest.is_empty() {
                known_archive_digests.insert(row.archive_digest.clone());
            }
            if !row.tree_sha256.is_empty() && keep_tree_hashes.contains(&row.tree_sha256) {
                keep_releases.insert(hex.clone());
            }
        }
        for row in &snap.all_releases {
            if keep_releases.contains(&row.release_id.to_hex()) && !row.archive_digest.is_empty() {
                keep_packages.insert(row.archive_digest.clone());
            }
        }

        let mut summary = GcSummary::default();
        if let Ok(rd) = fs::read_dir(self.releases_dir()) {
            for entry in rd.flatten() {
                if !entry.path().is_dir() {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().into_owned();
                if keep_releases.contains(&name) {
                    continue;
                }
                if unknown_pending_owner || !known_release_ids.contains(&name) {
                    // Retain unknown-ownership entries for diagnosis instead of blind deletion!
                    summary.retained_unknown += 1;
                    continue;
                }
                if fs::remove_dir_all(entry.path()).is_ok() {
                    summary.removed_releases += 1;
                }
            }
        }
        if let Ok(rd) = fs::read_dir(self.packages_dir()) {
            for entry in rd.flatten() {
                if !entry.path().is_file() {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().into_owned();
                let sha = name.strip_suffix(".dmg").unwrap_or(&name);
                if keep_packages.contains(sha) {
                    continue;
                }
                if unknown_pending_owner || !known_archive_digests.contains(sha) {
                    summary.retained_unknown += 1;
                    continue;
                }
                if fs::remove_file(entry.path()).is_ok() {
                    summary.removed_packages += 1;
                }
            }
        }
        summary.removed_staging =
            self.sweep_abandoned_staging_at(&snap.leases, &open_running_txs, now_epoch);
        if !dead_lease_ids.is_empty() {
            summary.pruned_dead_leases = journal.release_leases_by_ids(&dead_lease_ids)?;
        }
        Ok(summary)
    }
}

fn collect_release_ids_from_json(val: &serde_json::Value, keep: &mut HashSet<String>) {
    match val {
        serde_json::Value::String(s) => {
            if ReleaseId::from_hex(s).is_ok() {
                keep.insert(s.clone());
            }
        }
        serde_json::Value::Array(arr) => {
            for v in arr {
                collect_release_ids_from_json(v, keep);
            }
        }
        serde_json::Value::Object(map) => {
            for v in map.values() {
                collect_release_ids_from_json(v, keep);
            }
        }
        _ => {}
    }
}

fn collect_runtime_set_refs(dep: &DeploymentRecord, keep: &mut HashSet<String>) {
    for set in [
        dep.current_runtime_set.as_ref(),
        dep.last_known_good_set.as_ref(),
    ]
    .into_iter()
    .flatten()
    {
        for r in [
            set.shell_release.as_deref(),
            set.worker_release.as_deref(),
            set.muxd_release.as_deref(),
            set.cored_release.as_deref(),
            set.hook_release.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            keep.insert(r.to_string());
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct GcSummary {
    pub removed_releases: usize,
    pub removed_packages: usize,
    pub removed_staging: usize,
    pub retained_unknown: usize,
    pub pruned_dead_leases: usize,
}
