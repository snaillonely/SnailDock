//! R01 Regression & Deadlock Verification Suite (`docs/updates.md`).
//!
//! Verifies:
//! 1. Empty-state `prepare_sync()` and `apply_or_prepare_and_apply()` do NOT self-deadlock on
//!    `CoordinatorState` lock (executed inside a timeout-bounded child subprocess so a deadlock
//!    fails fast and cleanly reaps the child).
//! 2. No-update `apply_or_prepare_and_apply()` returns an explicit no-update snapshot (`already_latest`),
//!    not an error.
//! 3. Concurrent `status` does not block while `prepare` is downloading; concurrent duplicate `prepare`
//!    for the same candidate does not duplicate downloads or store writes.
//! 4. Cancelling during `prepare` cleans up `active_tx_id`, `active_cancel`, journal attempt, and
//!    allows subsequent retry to succeed.
//! 5. Early exits on discovery error and `build_remote_source()` failure clean up `active_tx_id`,
//!    `active_cancel`, `can_cancel`, finalize the attempt in SQLite, and allow subsequent queries/checks.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex as StdMutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;
use parking_lot::Mutex;
use snaildock_domain::{
    build_component_release_info, ComponentReleaseInfo, RemoteCursorStyle, RemoteDisplayInfo,
    RemoteMenu, RemoteWindowAction, RemoteWindowDescriptor, ShellControlRequest,
    ShellControlResponse, UpdatePhase, SHELL_ACTIVATION_EPOCH,
};
use snaildock_shell::{
    OrchestratorConfig, ShellOrchestrator, ShellPresenter, UpgradeCoordinator,
};
use snaildock_sys::SharedPixelSurface;
use snaildock_update::{
    compute_bundle_tree_seal, generate_ed25519_keypair, sha256_file_hex, sign_release_payload,
    AppleSignaturePolicy, ArchiveSpec, AttemptStatus, BundleAdapter, BundleSpec,
    BundleVerificationReport, Cancellation, CandidateArchiveLocation, ComponentId, ComponentSpec,
    DownloadProgress, ErrorStage, InstalledBundleCheck, ProtocolRange, ReleaseCandidate,
    ReleaseChannel, ReleasePayload, ReleaseSource, TrustRoot, TrustedPublicKey, UpdateEngine,
    UpdateError, UpdateErrorCode, UpdatePolicy, UpdateProxy, UpdateResult, PRODUCT_NAME,
    STABLE_BUNDLE_ID, UPDATE_ENGINE_SCHEMA_V1,
};

fn make_temp_dir(tag: &str) -> PathBuf {
    static SEQ: AtomicUsize = AtomicUsize::new(1);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = PathBuf::from(format!("/tmp/snaildock-r01-{tag}-{}-{n}", std::process::id()));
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

struct CountingTestAdapter {
    dmg_to_app: Mutex<BTreeMap<String, PathBuf>>,
    extract_calls: AtomicUsize,
}

impl CountingTestAdapter {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            dmg_to_app: Mutex::new(BTreeMap::new()),
            extract_calls: AtomicUsize::new(0),
        })
    }

    fn register(&self, dmg_sha256: &str, app_dir: PathBuf) {
        self.dmg_to_app.lock().insert(dmg_sha256.to_string(), app_dir);
    }

    fn extract_calls(&self) -> usize {
        self.extract_calls.load(Ordering::SeqCst)
    }
}

impl BundleAdapter for CountingTestAdapter {
    fn extract_app_from_dmg(
        &self,
        verified_dmg: &Path,
        _expected_app_name: &str,
        dest_app_dir: &Path,
    ) -> UpdateResult<()> {
        self.extract_calls.fetch_add(1, Ordering::SeqCst);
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

struct NoopPresenter;

impl ShellPresenter for NoopPresenter {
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
    fn request_quit(&self) {}
}

#[derive(Clone)]
enum FakeSourceMode {
    NoUpdate,
    Candidate {
        candidate: ReleaseCandidate,
        dmg_path: PathBuf,
    },
    DiscoverError {
        code: UpdateErrorCode,
        message: String,
    },
}

struct FetchGate {
    paused: AtomicBool,
    entered: StdMutex<bool>,
    entered_cv: Condvar,
    release: StdMutex<bool>,
    release_cv: Condvar,
}

impl FetchGate {
    fn new(paused: bool) -> Arc<Self> {
        Arc::new(Self {
            paused: AtomicBool::new(paused),
            entered: StdMutex::new(false),
            entered_cv: Condvar::new(),
            release: StdMutex::new(!paused),
            release_cv: Condvar::new(),
        })
    }

    fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::SeqCst);
        *self.entered.lock().unwrap() = false;
        let mut rel = self.release.lock().unwrap();
        *rel = !paused;
        if !paused {
            self.release_cv.notify_all();
        }
    }

    fn wait_until_entered(&self, timeout: Duration) -> bool {
        let dl = Instant::now() + timeout;
        let mut guard = self.entered.lock().unwrap();
        while !*guard {
            let rem = dl.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return false;
            }
            let (g, _) = self.entered_cv.wait_timeout(guard, rem).unwrap();
            guard = g;
        }
        true
    }

    fn release(&self) {
        let mut rel = self.release.lock().unwrap();
        *rel = true;
        self.release_cv.notify_all();
    }

    fn wait_or_cancel(&self, cancel: &Cancellation) -> UpdateResult<()> {
        if !self.paused.load(Ordering::SeqCst) {
            return Ok(());
        }
        {
            let mut ent = self.entered.lock().unwrap();
            *ent = true;
            self.entered_cv.notify_all();
        }
        let mut rel = self.release.lock().unwrap();
        while !*rel {
            if cancel.is_cancelled() {
                return Err(UpdateError::new(
                    ErrorStage::Download,
                    UpdateErrorCode::Cancelled,
                    "fake fetch cancelled",
                ));
            }
            let (g, _) = self
                .release_cv
                .wait_timeout(rel, Duration::from_millis(20))
                .unwrap();
            rel = g;
        }
        if cancel.is_cancelled() {
            return Err(UpdateError::new(
                ErrorStage::Download,
                UpdateErrorCode::Cancelled,
                "fake fetch cancelled after release",
            ));
        }
        Ok(())
    }
}

struct CountingFakeSource {
    mode: Mutex<FakeSourceMode>,
    discover_calls: AtomicUsize,
    fetch_calls: AtomicUsize,
    gate: Arc<FetchGate>,
}

impl CountingFakeSource {
    fn new(mode: FakeSourceMode, gate: Arc<FetchGate>) -> Arc<Self> {
        Arc::new(Self {
            mode: Mutex::new(mode),
            discover_calls: AtomicUsize::new(0),
            fetch_calls: AtomicUsize::new(0),
            gate,
        })
    }

    fn set_mode(&self, mode: FakeSourceMode) {
        *self.mode.lock() = mode;
    }

    fn discover_calls(&self) -> usize {
        self.discover_calls.load(Ordering::SeqCst)
    }

    fn fetch_calls(&self) -> usize {
        self.fetch_calls.load(Ordering::SeqCst)
    }
}

impl ReleaseSource for CountingFakeSource {
    fn label(&self) -> &str {
        "counting_fake"
    }

    fn discover(
        &self,
        _trust: &TrustRoot,
        cancel: &Cancellation,
    ) -> UpdateResult<Option<ReleaseCandidate>> {
        self.discover_calls.fetch_add(1, Ordering::SeqCst);
        if cancel.is_cancelled() {
            return Err(UpdateError::new(
                ErrorStage::Discover,
                UpdateErrorCode::Cancelled,
                "discover cancelled",
            ));
        }
        let mode = self.mode.lock().clone();
        match mode {
            FakeSourceMode::NoUpdate => Ok(None),
            FakeSourceMode::Candidate { candidate, .. } => Ok(Some(candidate)),
            FakeSourceMode::DiscoverError { code, message } => {
                Err(UpdateError::new(ErrorStage::Discover, code, message))
            }
        }
    }

    fn fetch_archive(
        &self,
        candidate: &ReleaseCandidate,
        _downloads_dir: &Path,
        packages_dir: &Path,
        cancel: &Cancellation,
        on_progress: &mut dyn FnMut(DownloadProgress),
    ) -> UpdateResult<PathBuf> {
        self.fetch_calls.fetch_add(1, Ordering::SeqCst);
        let expected = candidate.payload().archive.size;
        on_progress(DownloadProgress {
            downloaded_bytes: expected / 2,
            expected_bytes: expected,
        });
        self.gate.wait_or_cancel(cancel)?;
        let mode = self.mode.lock().clone();
        let dmg_path = match mode {
            FakeSourceMode::Candidate { dmg_path, .. } => dmg_path,
            _ => {
                return Err(UpdateError::new(
                    ErrorStage::Download,
                    UpdateErrorCode::NotFound,
                    "no candidate dmg configured",
                ))
            }
        };
        let dest = packages_dir.join(format!("{}.dmg", candidate.payload().archive.sha256));
        if let Some(parent) = dest.parent() {
            let _ = fs::create_dir_all(parent);
        }
        fs::copy(&dmg_path, &dest).map_err(|e| {
            UpdateError::with_source(
                ErrorStage::Download,
                UpdateErrorCode::DiskInstallFailed,
                "copy fake dmg",
                e,
            )
        })?;
        on_progress(DownloadProgress {
            downloaded_bytes: expected,
            expected_bytes: expected,
        });
        Ok(dest)
    }
}

fn build_signed_fixture_candidate(
    root: &Path,
    adapter: &CountingTestAdapter,
    trust: &TrustRoot,
    pkcs8_priv: &[u8],
    version: &str,
    build: u64,
) -> (ReleaseCandidate, PathBuf) {
    let app_dir = root.join(format!("fixture-{version}-b{build}.app"));
    let _ = fs::remove_dir_all(&app_dir);
    for cid in ComponentId::ALL {
        let p = app_dir.join(cid.bundle_rel_path());
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, format!("#!/bin/sh\necho {}-{version}-{build}\n", cid.as_str())).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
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

    let dmg_path = root.join(format!("SnailDock-{version}-b{build}.dmg"));
    fs::write(&dmg_path, format!("DMG-{version}-b{build}")).unwrap();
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
            path: rel.to_string(),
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
        commit: "0123456789abcdef0123456789abcdef01234567".into(),
        published_at: "2026-12-26T00:00:00Z".into(),
        key_id: "r01-test-key".into(),
        min_macos: "14.0".into(),
        min_update_engine_schema: UPDATE_ENGINE_SCHEMA_V1,
        apple_team_id: "TESTTEAM99".into(),
        archive: ArchiveSpec {
            format: "dmg".into(),
            asset_name: dmg_path.file_name().unwrap().to_string_lossy().into_owned(),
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

    let (_env, raw_env) = sign_release_payload(pkcs8_priv, "r01-test-key", &payload).unwrap();
    let verified = trust.verify_envelope_bytes(&raw_env).unwrap();
    let candidate = ReleaseCandidate {
        release_id: verified.release_id,
        verified_envelope: verified,
        archive_location: CandidateArchiveLocation::LocalFile {
            dmg_path: dmg_path.clone(),
        },
        source_label: "counting_fake".into(),
    };
    (candidate, dmg_path)
}

fn setup_coordinator(
    dir: &Path,
    source: Option<Arc<dyn ReleaseSource>>,
    github_repo: &str,
) -> (UpgradeCoordinator, Arc<CountingTestAdapter>, TrustRoot, Vec<u8>) {
    let (priv_k, pub_k) = generate_ed25519_keypair().unwrap();
    let trust = TrustRoot {
        channel: ReleaseChannel::Stable,
        bundle_id: STABLE_BUNDLE_ID.into(),
        apple_team_id: Some("TESTTEAM99".into()),
        apple_signature_policy: AppleSignaturePolicy::DeveloperIdNotarized,
        trusted_keys: vec![TrustedPublicKey::from_bytes("r01-test-key", pub_k)],
        github_repo: github_repo.into(),
    };
    let adapter = CountingTestAdapter::new();
    let engine = Arc::new(
        UpdateEngine::open(dir.join("data"), trust.clone(), adapter.clone()).unwrap(),
    );
    let cfg = OrchestratorConfig {
        shell_version: "0.1.6".into(),
        shell_build: 6,
        ..Default::default()
    };
    let orch = ShellOrchestrator::new(cfg, Arc::new(NoopPresenter));
    let coord = UpgradeCoordinator::new_with_source(
        engine,
        orch,
        UpdatePolicy {
            auto_check: false,
            auto_install: false,
            allow_background_shell_restart: false,
            check_interval_secs: 3600,
            keep_recent_healthy_releases: 2,
        },
        UpdateProxy::Off,
        source,
    );
    (coord, adapter, trust, priv_k)
}

fn run_subprocess_case(case: &str, timeout: Duration) {
    let exe = std::env::current_exe().expect("current_exe");
    let mut child = Command::new(&exe)
        .args([
            "--exact",
            "r01_subprocess_driver",
            "--ignored",
            "--nocapture",
            "--quiet",
        ])
        .env("SNAILDOCK_R01_SUBPROCESS_CASE", case)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn r01 child test process");

    let dl = Instant::now() + timeout;
    loop {
        match child.try_wait().expect("try_wait") {
            Some(status) => {
                let out = child.wait_with_output().expect("wait_with_output");
                assert!(
                    status.success(),
                    "subprocess case '{case}' failed with {status}\nstdout:\n{}\nstderr:\n{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                );
                return;
            }
            None if Instant::now() < dl => thread::sleep(Duration::from_millis(20)),
            None => {
                let _ = child.kill();
                let _ = child.wait();
                panic!(
                    "DEADLOCK DETECTED: subprocess case '{case}' exceeded timeout {:?} and was reaped",
                    timeout
                );
            }
        }
    }
}

#[test]
#[ignore]
fn r01_subprocess_driver() {
    let case = std::env::var("SNAILDOCK_R01_SUBPROCESS_CASE")
        .expect("SNAILDOCK_R01_SUBPROCESS_CASE must be set");
    let dir = make_temp_dir(&case);
    let gate = FetchGate::new(false);
    let fake = CountingFakeSource::new(FakeSourceMode::NoUpdate, Arc::clone(&gate));
    let (coord, adapter, trust, priv_k) =
        setup_coordinator(&dir, Some(fake.clone()), "isnailbook/SnailDock");

    match case.as_str() {
        "empty_prepare_no_update" => {
            let snap = coord.prepare_sync().expect("prepare_sync on empty no-update");
            assert_eq!(snap.phase, UpdatePhase::Idle);
            assert_eq!(snap.result, "already_latest");
            assert!(snap.error.is_none());
            assert!(!snap.can_cancel);
            assert_eq!(fake.discover_calls(), 1);
            assert_eq!(fake.fetch_calls(), 0);
            assert!(coord.engine().journal().list_open_attempts().unwrap().is_empty());
        }
        "empty_apply_no_update" => {
            let snap = coord
                .apply_or_prepare_and_apply(false)
                .expect("apply on empty state with no update must return explicit no-update result");
            assert_eq!(snap.phase, UpdatePhase::Idle);
            assert_eq!(snap.result, "already_latest");
            assert!(snap.error.is_none());
            assert!(!snap.can_cancel);
            assert_eq!(fake.discover_calls(), 1);
            assert_eq!(fake.fetch_calls(), 0);
            assert!(coord.engine().journal().list_open_attempts().unwrap().is_empty());
        }
        "empty_prepare_valid_candidate" => {
            let (cand, dmg) =
                build_signed_fixture_candidate(&dir, &adapter, &trust, &priv_k, "0.2.0", 20);
            fake.set_mode(FakeSourceMode::Candidate {
                candidate: cand.clone(),
                dmg_path: dmg,
            });
            let snap = coord
                .prepare_sync()
                .expect("prepare_sync on empty state with valid candidate");
            assert_eq!(snap.phase, UpdatePhase::Ready);
            assert_eq!(snap.result, "ready");
            assert!(!snap.can_cancel);
            assert_eq!(
                snap.staged_release.as_ref().map(|r| r.release_id.as_str()),
                Some(cand.release_id.to_hex().as_str())
            );
            assert_eq!(fake.discover_calls(), 1);
            assert_eq!(fake.fetch_calls(), 1);
            assert_eq!(adapter.extract_calls(), 1);
            assert!(coord.engine().journal().list_open_attempts().unwrap().is_empty());
        }
        other => panic!("unknown r01 subprocess case: {other}"),
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn r01_empty_prepare_and_apply_no_deadlock_in_isolated_subprocess() {
    run_subprocess_case("empty_prepare_no_update", Duration::from_secs(5));
    run_subprocess_case("empty_apply_no_update", Duration::from_secs(5));
    run_subprocess_case("empty_prepare_valid_candidate", Duration::from_secs(5));
}

#[test]
fn r01_concurrent_status_duplicate_prepare_and_cancel_retry() {
    let dir = make_temp_dir("concurrent");
    let gate = FetchGate::new(true);
    let fake = CountingFakeSource::new(FakeSourceMode::NoUpdate, Arc::clone(&gate));
    let (coord, adapter, trust, priv_k) =
        setup_coordinator(&dir, Some(fake.clone()), "isnailbook/SnailDock");

    let (cand, dmg) =
        build_signed_fixture_candidate(&dir, &adapter, &trust, &priv_k, "0.2.0", 25);
    fake.set_mode(FakeSourceMode::Candidate {
        candidate: cand.clone(),
        dmg_path: dmg,
    });

    // 1. Start prepare #1 (blocks inside fetch_archive).
    let c1 = coord.clone();
    let t1 = thread::spawn(move || c1.prepare_sync());
    assert!(
        gate.wait_until_entered(Duration::from_secs(3)),
        "prepare #1 should enter fetch_archive"
    );

    // 2. Concurrent status MUST NOT block while prepare #1 holds op_lock!
    let t_status = Instant::now();
    let status_resp = coord.handle_control_request(ShellControlRequest::Status);
    assert!(
        t_status.elapsed() < Duration::from_secs(1),
        "status blocked during prepare: {:?}",
        t_status.elapsed()
    );
    match status_resp {
        ShellControlResponse::Snapshot { snapshot } => {
            assert_eq!(snapshot.phase, UpdatePhase::Downloading);
            assert!(snapshot.can_cancel);
        }
        other => panic!("expected Snapshot from status, got {other:?}"),
    }

    // 3. Cancel while downloading -> must wake prepare #1 and clean up state!
    let cancel_snap = coord.cancel(None).expect("cancel during Downloading");
    assert!(!cancel_snap.can_cancel);
    let err1 = t1.join().unwrap().expect_err("prepare #1 must fail with Cancelled");
    assert_eq!(err1.code, UpdateErrorCode::Cancelled);

    let after_cancel = coord.snapshot();
    assert_eq!(after_cancel.phase, UpdatePhase::Idle);
    assert_eq!(after_cancel.result, "cancelled");
    assert!(!after_cancel.can_cancel);
    assert!(coord.engine().journal().list_open_attempts().unwrap().is_empty());
    let latest_att = coord
        .engine()
        .journal()
        .load_latest_attempt()
        .unwrap()
        .expect("attempt row");
    assert_eq!(latest_att.status, AttemptStatus::Cancelled);

    // 4. Retry after cancel with two concurrent prepare_sync() calls -> zero duplicate downloads/writes!
    gate.set_paused(true);
    let c2 = coord.clone();
    let c3 = coord.clone();
    let t2 = thread::spawn(move || c2.prepare_sync());
    assert!(
        gate.wait_until_entered(Duration::from_secs(3)),
        "retry prepare should enter fetch_archive"
    );
    let t3 = thread::spawn(move || c3.prepare_sync());
    thread::sleep(Duration::from_millis(80));
    gate.release();

    let s2 = t2.join().unwrap().expect("prepare #2 succeeds");
    let s3 = t3.join().unwrap().expect("duplicate prepare #3 succeeds");
    assert_eq!(s2.phase, UpdatePhase::Ready);
    assert_eq!(s3.phase, UpdatePhase::Ready);
    assert_eq!(
        s3.staged_release.as_ref().map(|r| r.release_id.as_str()),
        Some(cand.release_id.to_hex().as_str())
    );
    // discover was called once on initial empty prepare #1; retry reused available_candidate;
    // fetch_archive was called once for cancelled #1 and once for #2, NOT again for duplicate #3;
    // ReleaseStore extraction happened strictly ONCE!
    assert_eq!(fake.discover_calls(), 1);
    assert_eq!(fake.fetch_calls(), 2);
    assert_eq!(adapter.extract_calls(), 1);
    assert!(coord.engine().journal().list_open_attempts().unwrap().is_empty());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn r01_error_and_source_build_failure_cleanup_allows_requery_and_recheck() {
    // Part A: Discovery error cleans up attempt & allows subsequent check_sync().
    let dir = make_temp_dir("errors");
    let gate = FetchGate::new(false);
    let fake = CountingFakeSource::new(
        FakeSourceMode::DiscoverError {
            code: UpdateErrorCode::Offline,
            message: "simulated offline".into(),
        },
        Arc::clone(&gate),
    );
    let (coord, _adapter, _trust, _priv_k) =
        setup_coordinator(&dir, Some(fake.clone()), "isnailbook/SnailDock");

    let err = coord.prepare_sync().expect_err("discover failure should err");
    assert_eq!(err.code, UpdateErrorCode::Offline);
    assert!(
        coord.engine().journal().list_open_attempts().unwrap().is_empty(),
        "failed discover must finalize attempt in SQLite"
    );
    let snap = coord.snapshot();
    assert_eq!(snap.phase, UpdatePhase::Idle);
    assert!(!snap.can_cancel);
    assert_eq!(
        snap.error.as_ref().map(|e| e.code.as_str()),
        Some("offline")
    );

    // Subsequent status & check_sync recover cleanly!
    fake.set_mode(FakeSourceMode::NoUpdate);
    let snap2 = coord.check_sync().expect("recheck after error succeeds");
    assert_eq!(snap2.phase, UpdatePhase::Idle);
    assert_eq!(snap2.result, "already_latest");
    assert!(snap2.error.is_none());
    assert!(!snap2.can_cancel);

    // Part B: build_remote_source() failure (invalid github_repo slug) must NOT leak active_tx_id / Running attempt!
    let dir_b = make_temp_dir("badsource");
    let (coord_b, _, _, _) = setup_coordinator(&dir_b, None, "invalid-repo-slug-without-slash");
    let err_b = coord_b
        .check_sync()
        .expect_err("invalid repo slug must fail in build_remote_source");
    assert_eq!(err_b.code, UpdateErrorCode::InvalidEnvelope);
    let open_b = coord_b.engine().journal().list_open_attempts().unwrap();
    assert!(
        open_b.is_empty(),
        "build_remote_source failure must NOT leave open Running attempts in SQLite: {open_b:?}"
    );
    let snap_b = coord_b.snapshot();
    assert_eq!(snap_b.phase, UpdatePhase::Idle);
    assert!(!snap_b.can_cancel);
    assert_eq!(
        snap_b.error.as_ref().map(|e| e.code.as_str()),
        Some("invalid_envelope")
    );
    // Subsequent status & check_sync still work without hanging or stale running state!
    let ctl = coord_b.handle_control_request(ShellControlRequest::Status);
    match ctl {
        ShellControlResponse::Snapshot { snapshot } => {
            assert_eq!(snapshot.phase, UpdatePhase::Idle);
            assert!(!snapshot.can_cancel);
        }
        other => panic!("unexpected status response: {other:?}"),
    }

    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&dir_b);
}
