//! R11 Coordinator Integration Suite (`crates/snaildock-shell`):
//! - Startup & `sync_policy` with invalid custom proxy NEVER fall back to `System` and block
//!   `check_sync`/`prepare_sync` with `ProxyInvalid` and 0 source `discover` requests!
//! - Transient failure increments `consecutive_transient_failures` and schedules long-term
//!   `retry_after_epoch` (60s -> 300s -> 900s -> 3600s); `wake_scheduler()` wakes background
//!   scheduler immediately and success resets backoff to 0!

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use snaildock_domain::{
    build_component_release_info, ComponentReleaseInfo, ProxyConfig, ProxyMode, RemoteCursorStyle,
    RemoteDisplayInfo, RemoteMenu, RemoteWindowAction, RemoteWindowDescriptor, UpdatePhase,
    UpdatePolicyDto,
};
use snaildock_shell::{
    OrchestratorConfig, ShellOrchestrator, ShellPresenter, UpgradeCoordinator,
};
use snaildock_sys::SharedPixelSurface;
use snaildock_update::{
    compute_bundle_tree_seal, generate_ed25519_keypair, AppleSignaturePolicy, BundleAdapter,
    BundleVerificationReport, Cancellation, DownloadProgress, ErrorStage, InstalledBundleCheck,
    ReleaseCandidate, ReleaseChannel, ReleasePayload, ReleaseSource, TrustRoot, TrustedPublicKey,
    UpdateEngine, UpdateError, UpdateErrorCode, UpdatePolicy, UpdateProxy, UpdateResult,
    STABLE_BUNDLE_ID,
};

struct NoopPres;

impl ShellPresenter for NoopPres {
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
    fn open_window(&self, _: &str, _: &str, _: f32, _: f32, _: bool, _: bool) -> Result<RemoteWindowDescriptor> {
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

struct MinAdapter;

impl BundleAdapter for MinAdapter {
    fn extract_app_from_dmg(&self, _: &Path, _: &str, _: &Path) -> UpdateResult<()> {
        Ok(())
    }
    fn verify_staged_bundle(&self, app: &Path, p: &ReleasePayload, t: &TrustRoot) -> UpdateResult<BundleVerificationReport> {
        Ok(BundleVerificationReport {
            verified_at_epoch: 0,
            bundle_id: p.bundle_id.clone(),
            version: p.version.clone(),
            build: p.build,
            team_id: t.apple_team_id.clone(),
            signature_policy: t.apple_signature_policy,
            notarization_status: "ok".into(),
            tree_seal: compute_bundle_tree_seal(app)?,
        })
    }
    fn inspect_installed_bundle(&self, app: &Path, t: &TrustRoot) -> UpdateResult<InstalledBundleCheck> {
        Ok(InstalledBundleCheck {
            bundle_id: t.bundle_id.clone(),
            version: "0.2.0".into(),
            build: 1,
            team_id: t.apple_team_id.clone(),
            tree_seal: compute_bundle_tree_seal(app)?,
        })
    }
    fn copy_verified_bundle(&self, _: &Path, _: &Path) -> UpdateResult<()> {
        Ok(())
    }
    fn probe_component_release_info(&self, _: &Path, _: &Path) -> UpdateResult<ComponentReleaseInfo> {
        Ok(build_component_release_info("shell", &[("surface", (1, 1))], Some(1), None, None, None, None))
    }
}

struct ToggleSource {
    discover_calls: AtomicUsize,
    fail_transient: AtomicBool,
}

impl ReleaseSource for ToggleSource {
    fn label(&self) -> &str {
        "r11_toggle_source"
    }
    fn discover(&self, _trust: &TrustRoot, _cancel: &Cancellation) -> UpdateResult<Option<ReleaseCandidate>> {
        self.discover_calls.fetch_add(1, Ordering::AcqRel);
        if self.fail_transient.load(Ordering::Acquire) {
            return Err(UpdateError::new(
                ErrorStage::Discover,
                UpdateErrorCode::Offline,
                "simulated offline network",
            ));
        }
        Ok(None)
    }
    fn fetch_archive(
        &self,
        _: &ReleaseCandidate,
        _: &Path,
        _: &Path,
        _: &Cancellation,
        _: &mut dyn FnMut(DownloadProgress),
    ) -> UpdateResult<PathBuf> {
        Err(UpdateError::new(ErrorStage::Download, UpdateErrorCode::Internal, "unused"))
    }
}

#[test]
fn r11_coordinator_proxy_validation_zero_requests_long_term_backoff_and_manual_wake() {
    let dir = std::env::temp_dir().join(format!(
        "sd-r11-coord-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple().to_string().get(..8).unwrap_or("0")
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let (_, pub_k) = generate_ed25519_keypair().unwrap();
    let trust = TrustRoot {
        channel: ReleaseChannel::Stable,
        bundle_id: STABLE_BUNDLE_ID.into(),
        trusted_keys: vec![TrustedPublicKey {
            key_id: "k".into(),
            public_key_bytes: pub_k,
            public_key_hex: String::new(),
        }],
        apple_team_id: Some("TEAM123456".into()),
        apple_signature_policy: AppleSignaturePolicy::IsolatedDevAdHoc,
        github_repo: "owner/repo".into(),
    };
    let engine = Arc::new(UpdateEngine::open(&dir, trust, Arc::new(MinAdapter)).unwrap());
    let orch = ShellOrchestrator::new(
        OrchestratorConfig {
            data_dir: dir.clone(),
            shell_version: "0.2.0".into(),
            shell_build: 1,
            prefer_iosurface: false,
            ..Default::default()
        },
        Arc::new(NoopPres),
    );
    let src = Arc::new(ToggleSource {
        discover_calls: AtomicUsize::new(0),
        fail_transient: AtomicBool::new(true),
    });

    // 1. Startup with invalid custom proxy (`from_config_unchecked`) MUST report `ProxyInvalid`
    //    and emit ZERO discover calls!
    let startup_proxy = UpdateProxy::from_config_unchecked(&ProxyConfig {
        mode: ProxyMode::Custom,
        custom_url: "".into(),
        ..ProxyConfig::default()
    });
    let coord = UpgradeCoordinator::new_with_source(
        Arc::clone(&engine),
        orch,
        UpdatePolicy {
            auto_check: true,
            auto_install: false,
            allow_background_shell_restart: false,
            check_interval_secs: 60,
            keep_recent_healthy_releases: 2,
        },
        startup_proxy,
        Some(Arc::clone(&src) as Arc<dyn ReleaseSource>),
    );
    assert_eq!(
        coord.snapshot().error.as_ref().map(|e| e.code.as_str()),
        Some("proxy_invalid")
    );
    let p_err = coord.check_sync().expect_err("invalid startup proxy must block check_sync");
    assert_eq!(p_err.code, UpdateErrorCode::ProxyInvalid);
    assert_eq!(src.discover_calls.load(Ordering::Acquire), 0, "0 requests on invalid proxy");

    // 2. Syncing empty custom proxy via settings (`sync_policy`) ALSO stays `ProxyInvalid` (never System)!
    coord.sync_policy(UpdatePolicyDto {
        auto_check: true,
        auto_install: false,
        allow_background_shell_restart: false,
        check_interval_secs: 60,
        proxy_mode: "custom".into(),
        proxy_custom_url: "   ".into(),
    });
    assert_eq!(coord.check_sync().unwrap_err().code, UpdateErrorCode::ProxyInvalid);
    assert_eq!(src.discover_calls.load(Ordering::Acquire), 0);

    // 3. Switch to `off` -> transient offline failures advance long-term schedule (1m -> 5m -> 15m -> 60m)!
    coord.sync_policy(UpdatePolicyDto {
        auto_check: true,
        auto_install: false,
        allow_background_shell_restart: false,
        check_interval_secs: 60,
        proxy_mode: "off".into(),
        proxy_custom_url: String::new(),
    });
    for (i, min_secs) in [(1u32, 55i64), (2, 290), (3, 890), (4, 3590)] {
        let now = chrono::Utc::now().timestamp();
        assert_eq!(coord.check_sync().unwrap_err().code, UpdateErrorCode::Offline);
        assert_eq!(coord.consecutive_transient_failures(), i);
        let ra = coord.snapshot().retry_after_epoch.expect("retry_after_epoch must be set");
        assert!(ra - now >= min_secs, "failure #{i} expected retry_after >= {min_secs}s, got {}", ra - now);
    }

    // 4. Start background scheduler (normally sleeps 8s initial + 60m backoff), restore network,
    //    and call `wake_scheduler()` -> wakes IMMEDIATELY, runs check, and resets failure count to 0!
    src.fail_transient.store(false, Ordering::Release);
    let before_calls = src.discover_calls.load(Ordering::Acquire);
    coord.start_background_scheduler();
    std::thread::sleep(Duration::from_millis(60));
    coord.wake_scheduler();
    let dl = Instant::now() + Duration::from_secs(2);
    while src.discover_calls.load(Ordering::Acquire) == before_calls && Instant::now() < dl {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        src.discover_calls.load(Ordering::Acquire) > before_calls,
        "wake_scheduler() must wake background scheduler immediately out of initial/backoff sleep"
    );
    let dl2 = Instant::now() + Duration::from_secs(1);
    while coord.consecutive_transient_failures() != 0 && Instant::now() < dl2 {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(coord.consecutive_transient_failures(), 0);
    assert_eq!(coord.snapshot().phase, UpdatePhase::Idle);
    assert_eq!(coord.snapshot().result, "already_latest");

    coord.shutdown();
    let _ = fs::remove_dir_all(&dir);
    let _ = BTreeMap::<u8, u8>::new();
}
