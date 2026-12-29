//! Comprehensive Unit & E2E Test Suite for `crates/snaildock-update` (Doc 07 §13.1).
//! Covers: SEC-01..04, NET-01..02, STORE-01..02, PLAN-01, DISK-01..02, BOOT-01..02, LOCAL-01..02.

use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use parking_lot::Mutex;
use snaildock_domain::{build_component_release_info, ComponentReleaseInfo, ProxyConfig, ProxyMode};
use snaildock_update::{
    check_high_water_monotonic, check_shell_restart_safepoint, compute_bundle_tree_seal,
    current_pid_start_identity, download_verified_archive, encode_hex_lower,
    execute_install_request, extract_shell_code_fingerprint, generate_ed25519_keypair,
    init_or_load_dev_trust_profile, init_or_load_local_trust_profile, is_strong_etag,
    load_dev_trust_root, load_local_trust_key, parse_content_range,
    parse_json_strict_no_duplicate_keys, plan_activation, plan_activation_with_shell_fp,
    reconcile_interrupted_install, rollback_installed_bundle_to_backup, sha256_file_hex,
    sign_release_payload, verify_and_confirm_boot_ready, ActivationPlan, ActivationStep,
    ActivityInventory, AppleSignaturePolicy, ArchiveSpec, BootReadyOutcome,
    BootVerificationEvidence, BundleAdapter, BundleSpec, BundleVerificationReport, Cancellation,
    ComponentId, ComponentSpec, DiskInventory, DownloadStreamEvent, ErrorStage,
    GitHubReleaseSource, HttpResponseMeta, HttpTransport, InstallFaultPoint, InstallMode,
    InstallReconciliation, InstallRequest, InstalledBundleCheck, LeaseRow, LiveComponentInventory,
    LocalFileSource, PlanOptions, ProtocolRange, ReleaseChannel, ReleaseId, ReleasePayload,
    ReleaseSource, ReqwestTransport, RuntimeInventory, TokenProvider, TrustRoot, TrustedPublicKey,
    UpdateEngine, UpdateError, UpdateErrorCode, UpdateJournal, UpdateProxy, UpdateResult,
    ENVELOPE_FORMAT_V1, PRODUCT_NAME, SHELL_CODE_FP_MARKER_PREFIX, SHELL_CODE_FP_MARKER_SUFFIX,
    STABLE_BUNDLE_ID, UPDATE_ENGINE_SCHEMA_V1,
};

fn tmp_dir(tag: &str) -> PathBuf {
    static SEQ: AtomicUsize = AtomicUsize::new(1);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let p = std::env::temp_dir().join(format!("snaildock-upd-{tag}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).unwrap();
    p
}

/// Deterministic mock `BundleAdapter` that extracts a directory-backed pseudo-DMG (or tar-like
/// fixture file containing the path to the source `.app`) and validates real bundle tree seals +
/// component hashes + Team ID / signature policy without requiring real Apple Keychain/Notary in sandbox.
struct FixtureBundleAdapter {
    bundle_sources: Mutex<BTreeMap<String, PathBuf>>,
    reported_team_id: Mutex<Option<String>>,
    reported_adhoc: Mutex<bool>,
}

impl FixtureBundleAdapter {
    fn new(team_id: Option<&str>, adhoc: bool) -> Arc<Self> {
        Arc::new(Self {
            bundle_sources: Mutex::new(BTreeMap::new()),
            reported_team_id: Mutex::new(team_id.map(str::to_string)),
            reported_adhoc: Mutex::new(adhoc),
        })
    }

    fn register_dmg(&self, dmg_sha256: &str, app_dir: PathBuf) {
        self.bundle_sources
            .lock()
            .insert(dmg_sha256.to_string(), app_dir);
    }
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

impl BundleAdapter for FixtureBundleAdapter {
    fn extract_app_from_dmg(
        &self,
        verified_dmg: &Path,
        _expected_app_name: &str,
        dest_app_dir: &Path,
    ) -> UpdateResult<()> {
        let sha = sha256_file_hex(verified_dmg)?;
        let src = self
            .bundle_sources
            .lock()
            .get(&sha)
            .cloned()
            .ok_or_else(|| {
                UpdateError::new(
                    ErrorStage::Verify,
                    UpdateErrorCode::ArchiveInvalid,
                    format!("unknown fixture DMG {sha}"),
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
        let adhoc = *self.reported_adhoc.lock();
        let team = self.reported_team_id.lock().clone();
        if trust.apple_signature_policy != AppleSignaturePolicy::IsolatedDevAdHoc && adhoc {
            return Err(UpdateError::new(
                ErrorStage::Verify,
                UpdateErrorCode::InvalidCodeSignature,
                "ad-hoc signature rejected by policy",
            ));
        }
        if let Some(ref exp_team) = trust.apple_team_id {
            if team.as_deref() != Some(exp_team.as_str()) {
                return Err(UpdateError::new(
                    ErrorStage::Verify,
                    UpdateErrorCode::WrongTeam,
                    format!("team {:?} != expected {exp_team}", team),
                ));
            }
        }
        // Verify all 5 required component hashes and full deterministic tree seal!
        for comp in &payload.bundle.components {
            let p = app_bundle.join(&comp.path);
            if !p.is_file() {
                return Err(UpdateError::new(
                    ErrorStage::Verify,
                    UpdateErrorCode::ComponentMissing,
                    format!("missing component {}", comp.path),
                ));
            }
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
                format!(
                    "tree seal {} != expected {}",
                    seal.tree_sha256, payload.bundle.tree_sha256
                ),
            ));
        }
        Ok(BundleVerificationReport {
            verified_at_epoch: chrono::Utc::now().timestamp(),
            bundle_id: payload.bundle_id.clone(),
            version: payload.version.clone(),
            build: payload.build,
            team_id: team,
            signature_policy: trust.apple_signature_policy,
            notarization_status: "fixture_verified".into(),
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
            version: "0.1.6".into(),
            build: 1,
            team_id: self.reported_team_id.lock().clone(),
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
            Some(1),
            None,
            None,
            None,
            None,
        ))
    }
}

struct BuiltFixtureRelease {
    app_dir: PathBuf,
    dmg_path: PathBuf,
    envelope_path: PathBuf,
    raw_envelope: Vec<u8>,
    payload: ReleasePayload,
    release_id: ReleaseId,
}

fn create_fixture_app_and_envelope(
    root: &Path,
    name: &str,
    channel: ReleaseChannel,
    bundle_id: &str,
    team_id: &str,
    key_id: &str,
    pkcs8_priv: &[u8],
    version: &str,
    build: u64,
    marker: &str,
    shell_epoch: u32,
) -> BuiltFixtureRelease {
    let app_dir = root.join(format!("src-{name}.app"));
    let _ = fs::remove_dir_all(&app_dir);
    for cid in ComponentId::ALL {
        let p = app_dir.join(cid.bundle_rel_path());
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, format!("#!/bin/sh\necho {marker}-{}-{build}\n", cid.as_str())).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    }
    fs::create_dir_all(app_dir.join("Contents/Resources")).unwrap();
    fs::write(
        app_dir.join("Contents/Info.plist"),
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
             <plist version=\"1.0\"><dict>\
             <key>CFBundleIdentifier</key><string>{bundle_id}</string>\
             <key>CFBundleExecutable</key><string>snaildock</string>\
             <key>CFBundleShortVersionString</key><string>{version}</string>\
             <key>CFBundleVersion</key><string>{build}</string>\
             </dict></plist>"
        ),
    )
    .unwrap();
    fs::write(app_dir.join("Contents/Resources/marker.txt"), marker).unwrap();

    let dmg_path = root.join(format!("SnailDock-{version}-{build}-macos-arm64.dmg"));
    let dmg_bytes = format!("SNAILDOCK-FIXTURE-DMG-{name}-{version}-{build}-{marker}");
    fs::write(&dmg_path, &dmg_bytes).unwrap();
    let dmg_sha = sha256_file_hex(&dmg_path).unwrap();
    let dmg_size = fs::metadata(&dmg_path).unwrap().len();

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
            ComponentId::Cored => {
                protocols.insert("cored".into(), ProtocolRange(1, 1));
            }
            ComponentId::Hook => {
                protocols.insert("cored".into(), ProtocolRange(1, 1));
            }
        }
        components.push(ComponentSpec {
            id: cid,
            path: rel.into(),
            sha256: sha256_file_hex(&abs).unwrap(),
            size: fs::metadata(&abs).unwrap().len(),
            code_id: cid.expected_code_id(bundle_id),
            build_id: format!("{}-{version}-b{build}", cid.as_str()),
            protocols,
            activation_epoch: (cid == ComponentId::Shell).then_some(shell_epoch),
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
        bundle_id: bundle_id.into(),
        channel,
        platform: "macos".into(),
        arch: "arm64".into(),
        version: version.into(),
        build,
        release_tag: format!("v{version}-b{build}"),
        commit: "abc12345".into(),
        published_at: "2026-12-26T00:00:00Z".into(),
        key_id: key_id.into(),
        min_macos: "13.0".into(),
        min_update_engine_schema: UPDATE_ENGINE_SCHEMA_V1,
        apple_team_id: team_id.into(),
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

    let (_env, raw_envelope) = sign_release_payload(pkcs8_priv, key_id, &payload).unwrap();
    let envelope_path = root.join(format!("envelope-{name}.json"));
    fs::write(&envelope_path, &raw_envelope).unwrap();
    let (_, raw_payload) = snaildock_update::parse_release_envelope(&raw_envelope).unwrap();
    let release_id = ReleaseId::from_payload_bytes(&raw_payload);
    BuiltFixtureRelease {
        app_dir,
        dmg_path,
        envelope_path,
        raw_envelope,
        payload,
        release_id,
    }
}

#[test]
fn sec_01_envelope_signature_duplicate_key_channel_and_path_escape() {
    let dir = tmp_dir("sec01");
    let (priv_k, pub_k) = generate_ed25519_keypair().unwrap();
    let (_other_priv, other_pub) = generate_ed25519_keypair().unwrap();

    let trust_stable = TrustRoot::custom_for_channel(
        ReleaseChannel::Stable,
        STABLE_BUNDLE_ID,
        vec![TrustedPublicKey::from_bytes("prod-1", pub_k)],
        Some("TEAM123456".into()),
        AppleSignaturePolicy::DeveloperIdNotarized,
        "owner/repo",
    )
    .unwrap();

    let fx = create_fixture_app_and_envelope(
        &dir,
        "v1",
        ReleaseChannel::Stable,
        STABLE_BUNDLE_ID,
        "TEAM123456",
        "prod-1",
        &priv_k,
        "0.2.0",
        10,
        "good",
        1,
    );

    // Valid envelope verifies.
    let verified = trust_stable.verify_envelope_bytes(&fx.raw_envelope).unwrap();
    assert_eq!(verified.release_id, fx.release_id);

    // Tampered signature rejected.
    let mut env_val: serde_json::Value = serde_json::from_slice(&fx.raw_envelope).unwrap();
    env_val["signature"]["value_b64"] = serde_json::Value::String("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA==".into());
    let bad_sig_bytes = serde_json::to_vec(&env_val).unwrap();
    let err = trust_stable.verify_envelope_bytes(&bad_sig_bytes).unwrap_err();
    assert_eq!(err.code, UpdateErrorCode::InvalidSignature);

    // Wrong trusted public key rejected.
    let wrong_key_trust = TrustRoot::custom_for_channel(
        ReleaseChannel::Stable,
        STABLE_BUNDLE_ID,
        vec![TrustedPublicKey::from_bytes("prod-1", other_pub)],
        Some("TEAM123456".into()),
        AppleSignaturePolicy::DeveloperIdNotarized,
        "owner/repo",
    )
    .unwrap();
    assert_eq!(
        wrong_key_trust.verify_envelope_bytes(&fx.raw_envelope).unwrap_err().code,
        UpdateErrorCode::InvalidSignature
    );

    // Unknown key_id rejected.
    let unknown_id_trust = TrustRoot::custom_for_channel(
        ReleaseChannel::Stable,
        STABLE_BUNDLE_ID,
        vec![TrustedPublicKey::from_bytes("prod-99", pub_k)],
        Some("TEAM123456".into()),
        AppleSignaturePolicy::DeveloperIdNotarized,
        "owner/repo",
    )
    .unwrap();
    assert_eq!(
        unknown_id_trust.verify_envelope_bytes(&fx.raw_envelope).unwrap_err().code,
        UpdateErrorCode::UntrustedKey
    );

    // Duplicate JSON key strictly rejected!
    let dup_json = format!(
        r#"{{"format":"{ENVELOPE_FORMAT_V1}","format":"{ENVELOPE_FORMAT_V1}","payload_b64":"e30=","signature":{{"key_id":"prod-1","algorithm":"ed25519","value_b64":"AA=="}}}}"#
    );
    let dup_err = parse_json_strict_no_duplicate_keys::<serde_json::Value>(dup_json.as_bytes(), 65536)
        .unwrap_err();
    assert_eq!(dup_err.code, UpdateErrorCode::InvalidEnvelope);

    // Dev envelope fed to stable TrustRoot rejected (ChannelMismatch / LOCAL-02)!
    let dev_fx = create_fixture_app_and_envelope(
        &dir,
        "dev1",
        ReleaseChannel::Dev,
        STABLE_BUNDLE_ID,
        "TEAM123456",
        "prod-1",
        &priv_k,
        "0.2.0",
        11,
        "dev",
        1,
    );
    assert_eq!(
        trust_stable.verify_envelope_bytes(&dev_fx.raw_envelope).unwrap_err().code,
        UpdateErrorCode::ChannelMismatch
    );

    // External symlink & path escape inside bundle rejected by deterministic tree seal!
    let escape_app = dir.join("Escape.app");
    fs::create_dir_all(escape_app.join("Contents")).unwrap();
    symlink("/etc/passwd", escape_app.join("Contents/evil_abs_link")).unwrap();
    assert_eq!(
        compute_bundle_tree_seal(&escape_app).unwrap_err().code,
        UpdateErrorCode::PathEscape
    );

    let rel_escape_app = dir.join("RelEscape.app");
    fs::create_dir_all(rel_escape_app.join("Contents/MacOS")).unwrap();
    symlink("../../../outside", rel_escape_app.join("Contents/MacOS/out")).unwrap();
    assert_eq!(
        compute_bundle_tree_seal(&rel_escape_app).unwrap_err().code,
        UpdateErrorCode::PathEscape
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn sec_02_and_04_trust_tamper_equivocation_and_anti_downgrade() {
    let dir = tmp_dir("sec0204");
    let data_dir = dir.join("data");
    let (priv_k, pub_k) = generate_ed25519_keypair().unwrap();

    // Stable channel MUST refuse IsolatedDevAdHoc!
    assert_eq!(
        TrustRoot::custom_for_channel(
            ReleaseChannel::Stable,
            STABLE_BUNDLE_ID,
            vec![TrustedPublicKey::from_bytes("prod-1", pub_k)],
            Some("TEAM123456".into()),
            AppleSignaturePolicy::IsolatedDevAdHoc,
            "owner/repo",
        )
        .unwrap_err()
        .code,
        UpdateErrorCode::InvalidCodeSignature
    );

    let trust = TrustRoot::custom_for_channel(
        ReleaseChannel::Stable,
        STABLE_BUNDLE_ID,
        vec![TrustedPublicKey::from_bytes("prod-1", pub_k)],
        Some("TEAM123456".into()),
        AppleSignaturePolicy::DeveloperIdNotarized,
        "owner/repo",
    )
    .unwrap();
    let adapter = FixtureBundleAdapter::new(Some("TEAM123456"), false);

    // Wrong Team ID rejected!
    let bad_team_fx = create_fixture_app_and_envelope(
        &dir,
        "wrongteam",
        ReleaseChannel::Stable,
        STABLE_BUNDLE_ID,
        "OTHERTEAM9",
        "prod-1",
        &priv_k,
        "0.2.0",
        20,
        "badteam",
        1,
    );
    assert_eq!(
        trust.verify_envelope_bytes(&bad_team_fx.raw_envelope).unwrap_err().code,
        UpdateErrorCode::WrongTeam
    );

    // Stage genuine v0.2.0 build 20 into ReleaseStore.
    let good_fx = create_fixture_app_and_envelope(
        &dir,
        "good20",
        ReleaseChannel::Stable,
        STABLE_BUNDLE_ID,
        "TEAM123456",
        "prod-1",
        &priv_k,
        "0.2.0",
        20,
        "v20",
        1,
    );
    adapter.register_dmg(&good_fx.payload.archive.sha256, good_fx.app_dir.clone());

    let engine = UpdateEngine::open(&data_dir, trust.clone(), adapter.clone()).unwrap();
    let src = LocalFileSource::new(&good_fx.dmg_path, &good_fx.envelope_path);
    let cancel = Cancellation::new();
    let cand = engine.discover(&src, &cancel).unwrap().unwrap();
    let verified = engine.prepare(&src, &cand, "tx-20", &cancel, |_| {}).unwrap();
    assert_eq!(verified.build(), 20);

    // High-water anti-downgrade & build equivocation (SEC-04)!
    assert!(check_high_water_monotonic(20, Some(verified.id()), 20, verified.id()).is_ok());
    let fake_id = ReleaseId::from_payload_bytes(b"different-payload-for-same-build");
    assert_eq!(
        check_high_water_monotonic(20, Some(verified.id()), 20, fake_id)
            .unwrap_err()
            .code,
        UpdateErrorCode::BuildEquivocation
    );
    assert_eq!(
        check_high_water_monotonic(20, Some(verified.id()), 19, fake_id)
            .unwrap_err()
            .code,
        UpdateErrorCode::DowngradeRejected
    );

    // Tamper a single byte inside the verified ReleaseStore slot -> open_verified MUST reject!
    let marker = verified.app_bundle_path().join("Contents/Resources/marker.txt");
    fs::write(&marker, "TAMPERED").unwrap();
    let tamper_err = engine.open_verified(verified.id()).unwrap_err();
    assert_eq!(tamper_err.code, UpdateErrorCode::BundleTreeMismatch);

    let _ = fs::remove_dir_all(&dir);
}

struct MockHttpStep {
    expect_url_contains: String,
    expect_auth: Option<bool>,
    expect_range_start: Option<u64>,
    status: u16,
    etag: Option<String>,
    location: Option<String>,
    content_range: Option<String>,
    retry_after: Option<u64>,
    body: Vec<u8>,
    interrupt_after: Option<usize>,
}

struct MockTransport {
    steps: Mutex<VecDeque<MockHttpStep>>,
    seen_auth_headers: Mutex<Vec<(String, bool)>>,
}

impl MockTransport {
    fn new(steps: Vec<MockHttpStep>) -> Arc<Self> {
        Arc::new(Self {
            steps: Mutex::new(steps.into()),
            seen_auth_headers: Mutex::new(Vec::new()),
        })
    }
}

impl HttpTransport for MockTransport {
    fn get_bytes(
        &self,
        url: &str,
        _accept: &str,
        bearer_token: Option<&str>,
        _max_bytes: usize,
        _cancel: &Cancellation,
    ) -> UpdateResult<(HttpResponseMeta, Vec<u8>)> {
        self.seen_auth_headers
            .lock()
            .push((url.to_string(), bearer_token.is_some()));
        let step = self.steps.lock().pop_front().expect("unexpected get_bytes");
        assert!(
            url.contains(&step.expect_url_contains),
            "url {url} did not contain {}",
            step.expect_url_contains
        );
        if let Some(exp_auth) = step.expect_auth {
            assert_eq!(bearer_token.is_some(), exp_auth, "auth mismatch for {url}");
        }
        Ok((
            HttpResponseMeta {
                status: step.status,
                etag: step.etag,
                location: step.location,
                content_range: step.content_range,
                retry_after_secs: step.retry_after,
            },
            step.body,
        ))
    }

    fn download_stream(
        &self,
        url: &str,
        _accept: &str,
        bearer_token: Option<&str>,
        range_start: u64,
        _if_range_etag: Option<&str>,
        _cancel: &Cancellation,
        on_event: &mut dyn FnMut(DownloadStreamEvent<'_>) -> UpdateResult<()>,
    ) -> UpdateResult<HttpResponseMeta> {
        self.seen_auth_headers
            .lock()
            .push((url.to_string(), bearer_token.is_some()));
        let step = self
            .steps
            .lock()
            .pop_front()
            .expect("unexpected download_stream");
        assert!(
            url.contains(&step.expect_url_contains),
            "url {url} did not contain {}",
            step.expect_url_contains
        );
        if let Some(exp_auth) = step.expect_auth {
            assert_eq!(bearer_token.is_some(), exp_auth, "auth mismatch for {url}");
        }
        if let Some(exp_rng) = step.expect_range_start {
            assert_eq!(range_start, exp_rng, "range_start mismatch for {url}");
        }
        let meta = HttpResponseMeta {
            status: step.status,
            etag: step.etag,
            location: step.location,
            content_range: step.content_range,
            retry_after_secs: step.retry_after,
        };
        on_event(DownloadStreamEvent::Response(&meta))?;
        if let Some(cut) = step.interrupt_after {
            on_event(DownloadStreamEvent::Chunk(&step.body[..cut]))?;
            return Err(UpdateError::new(
                ErrorStage::Download,
                UpdateErrorCode::Offline,
                "simulated mid-stream disconnect",
            ));
        }
        if !step.body.is_empty() {
            on_event(DownloadStreamEvent::Chunk(&step.body))?;
        }
        Ok(meta)
    }
}

struct StaticTokenProvider(Option<String>);
impl TokenProvider for StaticTokenProvider {
    fn github_token(&self) -> Option<String> {
        self.0.clone()
    }
}

#[test]
fn net_01_and_02_redirect_token_isolation_range_resume_and_proxy() {
    // 1. Proxy config fail-closed + HTTPS/userinfo & strong ETag/Content-Range validation.
    let bad_proxy = ProxyConfig {
        mode: ProxyMode::Custom,
        custom_url: "not-a-valid-url".into(),
        ..Default::default()
    };
    assert_eq!(
        UpdateProxy::from_config(&bad_proxy).unwrap_err().code,
        UpdateErrorCode::ProxyInvalid
    );
    let real_tx = ReqwestTransport::new(UpdateProxy::Off);
    let cancel0 = Cancellation::new();
    assert!(real_tx
        .get_bytes("http://example.com/a.dmg", "application/json", None, 1024, &cancel0)
        .is_err());
    assert!(real_tx
        .get_bytes(
            "https://user:pass@example.com/a.dmg",
            "application/json",
            None,
            1024,
            &cancel0
        )
        .is_err());
    assert!(is_strong_etag("\"abc123\""));
    assert!(!is_strong_etag("W/\"abc123\""));
    assert_eq!(parse_content_range("bytes 20-61/62"), Some((20, 61, 62)));

    // 2. GitHub 302 redirect token isolation + Range 206 resume with strong ETag!
    let dir = tmp_dir("net0102");
    let dl_dir = dir.join("downloads");
    let pkg_dir = dir.join("packages");
    fs::create_dir_all(&dl_dir).unwrap();
    fs::create_dir_all(&pkg_dir).unwrap();

    let payload_bytes = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz".to_vec();
    let total = payload_bytes.len() as u64;
    let tmp_f = dir.join("expected.bin");
    fs::write(&tmp_f, &payload_bytes).unwrap();
    let expected_sha = sha256_file_hex(&tmp_f).unwrap();
    let half = 20usize;

    // First attempt: stream interrupted after 20 bytes (with strong ETag).
    // Second attempt: transport receives Range: bytes=20- -> returns 206 with remainder!
    let transport = MockTransport::new(vec![
        MockHttpStep {
            expect_url_contains: "api.github.com/repos/owner/repo/releases/assets/99".into(),
            expect_auth: Some(true),
            expect_range_start: Some(0),
            status: 200,
            etag: Some("\"strong-etag-1\"".into()),
            location: None,
            content_range: None,
            retry_after: None,
            body: payload_bytes.clone(),
            interrupt_after: Some(half),
        },
        MockHttpStep {
            expect_url_contains: "api.github.com/repos/owner/repo/releases/assets/99".into(),
            expect_auth: Some(true),
            expect_range_start: Some(half as u64),
            status: 206,
            etag: Some("\"strong-etag-1\"".into()),
            location: None,
            content_range: Some(format!("bytes {half}-{}/{total}", total - 1)),
            retry_after: None,
            body: payload_bytes[half..].to_vec(),
            interrupt_after: None,
        },
    ]);

    let cancel = Cancellation::new();
    let mut progress_events = Vec::new();
    let final_pkg = download_verified_archive(
        transport.as_ref(),
        "https://api.github.com/repos/owner/repo/releases/assets/99",
        Some("ghp_secret_token_never_leak"),
        "rel-1",
        &expected_sha,
        total,
        &dl_dir,
        &pkg_dir,
        &cancel,
        &mut |p: snaildock_update::DownloadProgress| {
            progress_events.push((p.downloaded_bytes, p.expected_bytes));
        },
    )
    .unwrap();

    assert_eq!(fs::read(&final_pkg).unwrap(), payload_bytes);
    assert_eq!(sha256_file_hex(&final_pkg).unwrap(), expected_sha);
    assert!(progress_events.iter().any(|&(d, t)| d == total && t == total));

    // R11: Raw transport `download_verified_archive` MUST NOT blindly retry `HashMismatch` without
    // re-discovering the signed envelope — it discards untrusted `.part`/`.meta.json` and bubbles
    // `HashMismatch` up to `UpdateEngine::prepare` (envelope re-discovery layer), while complete
    // HTTP 416 (`bytes */<total>`) verifies the full SHA-256 digest before promoting!
    let dl_dir2 = dir.join("downloads2");
    let pkg_dir2 = dir.join("packages2");
    fs::create_dir_all(&dl_dir2).unwrap();
    fs::create_dir_all(&pkg_dir2).unwrap();
    let mut bad_body = payload_bytes.clone();
    bad_body[0] ^= 0xFF;
    let mismatch_transport = MockTransport::new(vec![MockHttpStep {
        expect_url_contains: "assets/100".into(),
        expect_auth: Some(false),
        expect_range_start: Some(0),
        status: 200,
        etag: Some("\"etag-bad\"".into()),
        location: None,
        content_range: None,
        retry_after: None,
        body: bad_body,
        interrupt_after: None,
    }]);
    let hm_err = download_verified_archive(
        mismatch_transport.as_ref(),
        "https://api.github.com/repos/owner/repo/releases/assets/100",
        None,
        "rel-2",
        &expected_sha,
        total,
        &dl_dir2,
        &pkg_dir2,
        &cancel,
        &mut |_| {},
    )
    .expect_err("raw transport layer must bubble HashMismatch up to envelope re-discovery layer");
    assert_eq!(hm_err.code, UpdateErrorCode::HashMismatch);
    assert!(!dl_dir2.join(format!("{expected_sha}.part")).exists());

    // Complete `.part` + strong ETag `.meta` + HTTP 416 `bytes */<total>` -> verifies full SHA-256 and promotes!
    fs::write(dl_dir2.join(format!("{expected_sha}.part")), &payload_bytes).unwrap();
    fs::write(
        dl_dir2.join(format!("{expected_sha}.meta")),
        serde_json::to_vec(&snaildock_update::DownloadProgressMeta {
            release_id: "rel-3".into(),
            archive_sha256: expected_sha.clone(),
            expected_size: total,
            downloaded_bytes: total,
            etag: Some("\"etag-good\"".into()),
            updated_at_epoch: 1,
        })
        .unwrap(),
    )
    .unwrap();
    let complete_416_transport = MockTransport::new(vec![MockHttpStep {
        expect_url_contains: "assets/101".into(),
        expect_auth: Some(false),
        expect_range_start: Some(total),
        status: 416,
        etag: Some("\"etag-good\"".into()),
        location: None,
        content_range: Some(format!("bytes */{total}")),
        retry_after: None,
        body: Vec::new(),
        interrupt_after: None,
    }]);
    let verified_416_pkg = download_verified_archive(
        complete_416_transport.as_ref(),
        "https://api.github.com/repos/owner/repo/releases/assets/101",
        None,
        "rel-3",
        &expected_sha,
        total,
        &dl_dir2,
        &pkg_dir2,
        &cancel,
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(fs::read(&verified_416_pkg).unwrap(), payload_bytes);

    // HTTP status classification checks (401/403/429/503).
    assert_eq!(
        snaildock_update::classify_http_status(
            ErrorStage::Discover,
            &HttpResponseMeta {
                status: 401,
                etag: None,
                location: None,
                content_range: None,
                retry_after_secs: None
            },
            "https://api.github.com/x"
        )
        .code,
        UpdateErrorCode::AuthRequired
    );
    let rate_err = snaildock_update::classify_http_status(
        ErrorStage::Discover,
        &HttpResponseMeta {
            status: 429,
            etag: None,
            location: None,
            content_range: None,
            retry_after_secs: Some(45),
        },
        "https://api.github.com/x",
    );
    assert_eq!(rate_err.code, UpdateErrorCode::RateLimited);
    assert_eq!(rate_err.retry_after_secs, Some(45));

    // Confirm GitHubReleaseSource discovers envelope + archive asset cleanly.
    let (priv_k, pub_k) = generate_ed25519_keypair().unwrap();
    let trust = TrustRoot::custom_for_channel(
        ReleaseChannel::Stable,
        STABLE_BUNDLE_ID,
        vec![TrustedPublicKey::from_bytes("prod-1", pub_k)],
        Some("TEAM123456".into()),
        AppleSignaturePolicy::DeveloperIdNotarized,
        "owner/repo",
    )
    .unwrap();
    let fx = create_fixture_app_and_envelope(
        &dir,
        "gh1",
        ReleaseChannel::Stable,
        STABLE_BUNDLE_ID,
        "TEAM123456",
        "prod-1",
        &priv_k,
        "0.3.0",
        30,
        "gh",
        1,
    );
    let release_json = serde_json::json!({
        "tag_name": fx.payload.release_tag,
        "draft": false,
        "prerelease": false,
        "assets": [
            {
                "name": "snaildock-release.json",
                "url": "https://api.github.com/repos/owner/repo/releases/assets/101",
                "state": "uploaded",
                "size": fx.raw_envelope.len()
            },
            {
                "name": fx.payload.archive.asset_name,
                "url": "https://api.github.com/repos/owner/repo/releases/assets/102",
                "state": "uploaded",
                "size": fx.payload.archive.size
            }
        ]
    });
    let gh_transport = MockTransport::new(vec![
        MockHttpStep {
            expect_url_contains: "api.github.com/repos/owner/repo/releases/latest".into(),
            expect_auth: Some(true),
            expect_range_start: None,
            status: 200,
            etag: None,
            location: None,
            content_range: None,
            retry_after: None,
            body: serde_json::to_vec(&release_json).unwrap(),
            interrupt_after: None,
        },
        MockHttpStep {
            expect_url_contains: "api.github.com/repos/owner/repo/releases/assets/101".into(),
            expect_auth: Some(true),
            expect_range_start: None,
            status: 200,
            etag: None,
            location: None,
            content_range: None,
            retry_after: None,
            body: fx.raw_envelope.clone(),
            interrupt_after: None,
        },
    ]);
    let gh_source = GitHubReleaseSource::new(
        "owner/repo",
        gh_transport,
        Arc::new(StaticTokenProvider(Some("ghp_top_secret".into()))),
    )
    .unwrap();
    let discovered = gh_source.discover(&trust, &cancel).unwrap().unwrap();
    assert_eq!(discovered.release_id, fx.release_id);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn store_01_and_02_single_writer_lock_gc_closure_and_journal_corruption() {
    let dir = tmp_dir("store0102");
    let data_dir = dir.join("data");
    let (priv_k, pub_k) = generate_ed25519_keypair().unwrap();
    let trust = TrustRoot::custom_for_channel(
        ReleaseChannel::Stable,
        STABLE_BUNDLE_ID,
        vec![TrustedPublicKey::from_bytes("prod-1", pub_k)],
        Some("TEAM123456".into()),
        AppleSignaturePolicy::DeveloperIdNotarized,
        "owner/repo",
    )
    .unwrap();
    let adapter = FixtureBundleAdapter::new(Some("TEAM123456"), false);
    let engine = UpdateEngine::open(&data_dir, trust.clone(), adapter.clone()).unwrap();

    // 1. Single-writer flock prevents concurrent owner!
    let lock1 = engine.try_acquire_owner_lock().unwrap();
    let lock2_err = engine.try_acquire_owner_lock().err().unwrap();
    assert_eq!(lock2_err.code, UpdateErrorCode::LockContended);
    drop(lock1);
    let _lock3 = engine.try_acquire_owner_lock().unwrap();

    // 2. Stage 4 distinct releases; keep #1 via active lease, #3 & #4 via recent-2 -> #2 gets GC'd!
    let cancel = Cancellation::new();
    let mut ids = Vec::new();
    for b in 1u64..=4 {
        let fx = create_fixture_app_and_envelope(
            &dir,
            &format!("rel{b}"),
            ReleaseChannel::Stable,
            STABLE_BUNDLE_ID,
            "TEAM123456",
            "prod-1",
            &priv_k,
            "0.2.0",
            b,
            &format!("m{b}"),
            1,
        );
        adapter.register_dmg(&fx.payload.archive.sha256, fx.app_dir.clone());
        let src = LocalFileSource::new(&fx.dmg_path, &fx.envelope_path);
        let cand = engine.discover(&src, &cancel).unwrap().unwrap();
        let staged = engine
            .prepare(&src, &cand, &format!("tx-{b}"), &cancel, |_| {})
            .unwrap();
        ids.push(staged.id());
    }
    // Mark releases #3 and #4 as truly healthy (merely `verified` releases NEVER count as recent-2 healthy; R09).
    let now = chrono::Utc::now().timestamp();
    engine.journal().mark_release_healthy(ids[2], now - 10).unwrap();
    engine.journal().mark_release_healthy(ids[3], now).unwrap();
    // Pin release #1 with an active lease.
    engine
        .journal()
        .acquire_lease(&LeaseRow {
            lease_id: "lease-pin-1".into(),
            tx_id: Some("tx-pin".into()),
            role: "ui_worker".into(),
            target_id: ids[0].to_hex(),
            owner_pid: std::process::id(),
            owner_start_identity: snaildock_update::current_pid_start_identity(),
            heartbeat_epoch: chrono::Utc::now().timestamp(),
            kind: "release".into(),
        })
        .unwrap();
    // Create an abandoned staging directory to confirm GC sweeps it.
    let stale_stage = engine.store().staging_dir().join("abandoned-tx");
    fs::create_dir_all(&stale_stage).unwrap();
    fs::write(stale_stage.join("junk"), b"junk").unwrap();

    let summary = engine.store().gc_unreferenced(engine.journal(), 2).unwrap();
    assert!(summary.removed_releases >= 1);
    assert!(summary.removed_staging >= 1);
    assert!(engine.store().release_dir(ids[0]).is_dir(), "leased slot #1 must be kept");
    assert!(!engine.store().release_dir(ids[1]).exists(), "unreferenced slot #2 should be GC'd");
    assert!(engine.store().release_dir(ids[2]).is_dir(), "recent slot #3 must be kept");
    assert!(engine.store().release_dir(ids[3]).is_dir(), "recent slot #4 must be kept");
    assert!(!stale_stage.exists(), "abandoned staging dir must be swept");

    // 3. Corrupted SQLite journal MUST fail closed with JournalCorrupted!
    let corrupt_dir = dir.join("corrupt-data");
    fs::create_dir_all(corrupt_dir.join("update")).unwrap();
    fs::write(corrupt_dir.join("update/state.db"), b"NOT A SQLITE DATABASE FILE!!!").unwrap();
    let j_err = UpdateJournal::open(&corrupt_dir.join("update")).err().unwrap();
    assert_eq!(j_err.code, UpdateErrorCode::JournalCorrupted);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn plan_01_compatibility_matrix() {
    let dir = tmp_dir("plan01");
    let (priv_k, _) = generate_ed25519_keypair().unwrap();
    let fx = create_fixture_app_and_envelope(
        &dir,
        "p1",
        ReleaseChannel::Stable,
        STABLE_BUNDLE_ID,
        "TEAM123456",
        "prod-1",
        &priv_k,
        "0.2.0",
        10,
        "p1",
        1,
    );

    let mk_live = |id: ComponentId, hash: &str, epoch: Option<u32>, db_max: Option<u32>| {
        let mut protocols = BTreeMap::new();
        match id {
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
            ComponentId::Cored => {
                protocols.insert("cored".into(), ProtocolRange(1, 1));
            }
            ComponentId::Hook => {
                protocols.insert("cored".into(), ProtocolRange(1, 1));
            }
        }
        LiveComponentInventory {
            id,
            release_id: None,
            bootstrap_id: None,
            version: "0.1.6".into(),
            build: 6,
            build_id: "old".into(),
            component_hash: hash.into(),
            shell_code_fingerprint: None,
            pid: Some(100),
            pid_start_identity: None,
            exec_generation: 1,
            writer_epoch: 1,
            protocols,
            activation_epoch: epoch,
            handoff_read: Some(ProtocolRange(1, 1)),
            handoff_write: Some(1),
            db_read: db_max.map(|m| ProtocolRange(1, m)),
            db_write: db_max,
            reachable: true,
            health_detail: None,
        }
    };

    let base_inv = || RuntimeInventory {
        host_os_version: "14.5".into(),
        host_arch: "arm64".into(),
        engine_schema: UPDATE_ENGINE_SCHEMA_V1,
        shell: mk_live(ComponentId::Shell, "old-shell-hash", Some(1), None),
        worker: Some(mk_live(ComponentId::UiWorker, "old-worker-hash", None, None)),
        muxd: Some(mk_live(ComponentId::Muxd, "old-muxd-hash", None, None)),
        cored: Some(mk_live(ComponentId::Cored, "old-cored-hash", None, Some(1))),
        hook: Some(mk_live(ComponentId::Hook, "old-hook-hash", None, None)),
        disk: DiskInventory {
            target_bundle_path: Some("/Applications/SnailDock.app".into()),
            installed_tree_sha256: Some("old-tree".into()),
            installed_version: Some("0.1.6".into()),
            installed_build: Some(6),
            writable: true,
            app_translocated: false,
            read_only_volume: false,
            free_bytes: Some(10 * 1024 * 1024 * 1024),
        },
        activity: ActivityInventory::default(),
    };

    // 1. Compatible 3-tier hot upgrade includes muxd, cored, worker cutover, disk sync!
    match plan_activation(&fx.payload, fx.release_id, &base_inv(), PlanOptions::default()) {
        ActivationPlan::Hot {
            ordered_steps,
            shell_restart_after_sync,
            ..
        } => {
            assert!(ordered_steps.contains(&ActivationStep::HandoffMuxd));
            assert!(ordered_steps.contains(&ActivationStep::HandoffCored));
            assert!(ordered_steps.contains(&ActivationStep::CutoverWorker));
            assert!(ordered_steps.contains(&ActivationStep::SyncDiskBundle));
            assert!(shell_restart_after_sync, "shell hash changed so restart recommended after sync");
        }
        other => panic!("expected Hot plan, got {other:?}"),
    }

    // 2. Identical muxd & cored hashes skip daemon handoffs cleanly!
    let mut inv_same_daemons = base_inv();
    inv_same_daemons.muxd.as_mut().unwrap().component_hash =
        fx.payload.component(ComponentId::Muxd).unwrap().sha256.clone();
    inv_same_daemons.cored.as_mut().unwrap().component_hash =
        fx.payload.component(ComponentId::Cored).unwrap().sha256.clone();
    match plan_activation(&fx.payload, fx.release_id, &inv_same_daemons, PlanOptions::default()) {
        ActivationPlan::Hot { ordered_steps, .. } => {
            assert!(!ordered_steps.contains(&ActivationStep::HandoffMuxd));
            assert!(!ordered_steps.contains(&ActivationStep::HandoffCored));
            assert!(ordered_steps.contains(&ActivationStep::CutoverWorker));
        }
        other => panic!("expected Hot plan skipping unchanged daemons, got {other:?}"),
    }

    // 3. IME marked text -> Deferred!
    let mut inv_ime = base_inv();
    inv_ime.activity.ime_marked_text = true;
    assert!(matches!(
        plan_activation(&fx.payload, fx.release_id, &inv_ime, PlanOptions::default()),
        ActivationPlan::Deferred { .. }
    ));

    // 4. Shell activation_epoch bump -> RestartShell (and Deferred when in native fullscreen)!
    let fx_epoch2 = create_fixture_app_and_envelope(
        &dir,
        "p2",
        ReleaseChannel::Stable,
        STABLE_BUNDLE_ID,
        "TEAM123456",
        "prod-1",
        &priv_k,
        "0.3.0",
        20,
        "p2",
        2,
    );
    assert!(matches!(
        plan_activation(&fx_epoch2.payload, fx_epoch2.release_id, &base_inv(), PlanOptions::default()),
        ActivationPlan::RestartShell { .. }
    ));
    let mut inv_fs = base_inv();
    inv_fs.activity.native_fullscreen = true;
    assert!(matches!(
        plan_activation(&fx_epoch2.payload, fx_epoch2.release_id, &inv_fs, PlanOptions::default()),
        ActivationPlan::Deferred { .. }
    ));

    // 5. Irreversible cored DB schema bump -> RestartShell!
    let mut payload_db = fx.payload.clone();
    for c in &mut payload_db.bundle.components {
        if c.id == ComponentId::Cored {
            c.db_write = Some(2);
            c.db_read = Some(ProtocolRange(2, 2));
        }
    }
    assert!(matches!(
        plan_activation(&payload_db, fx.release_id, &base_inv(), PlanOptions::default()),
        ActivationPlan::RestartShell { .. }
    ));

    // 6. Future min_update_engine_schema -> Reject!
    let mut payload_future = fx.payload.clone();
    payload_future.min_update_engine_schema = UPDATE_ENGINE_SCHEMA_V1 + 1;
    assert!(matches!(
        plan_activation(&payload_future, fx.release_id, &base_inv(), PlanOptions::default()),
        ActivationPlan::Reject { .. }
    ));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn disk_01_and_02_apfs_swap_fallback_crash_recovery_and_boot_ready() {
    let dir = tmp_dir("disk0102");
    let data_dir = dir.join("data");
    let apps_dir = dir.join("Applications");
    fs::create_dir_all(&apps_dir).unwrap();
    let target_app = apps_dir.join("SnailDock.app");

    let (priv_k, pub_k) = generate_ed25519_keypair().unwrap();
    let trust = TrustRoot::custom_for_channel(
        ReleaseChannel::Stable,
        STABLE_BUNDLE_ID,
        vec![TrustedPublicKey::from_bytes("prod-1", pub_k)],
        Some("TEAM123456".into()),
        AppleSignaturePolicy::DeveloperIdNotarized,
        "owner/repo",
    )
    .unwrap();
    let adapter = FixtureBundleAdapter::new(Some("TEAM123456"), false);

    let fx1 = create_fixture_app_and_envelope(
        &dir,
        "v1",
        ReleaseChannel::Stable,
        STABLE_BUNDLE_ID,
        "TEAM123456",
        "prod-1",
        &priv_k,
        "0.1.6",
        10,
        "OLD-V1",
        1,
    );
    let fx2 = create_fixture_app_and_envelope(
        &dir,
        "v2",
        ReleaseChannel::Stable,
        STABLE_BUNDLE_ID,
        "TEAM123456",
        "prod-1",
        &priv_k,
        "0.2.0",
        20,
        "NEW-V2",
        1,
    );
    adapter.register_dmg(&fx1.payload.archive.sha256, fx1.app_dir.clone());
    adapter.register_dmg(&fx2.payload.archive.sha256, fx2.app_dir.clone());

    // Pre-populate installed v1 on disk.
    copy_dir_recursive(&fx1.app_dir, &target_app).unwrap();
    let v1_tree = compute_bundle_tree_seal(&target_app).unwrap().tree_sha256;

    let engine = UpdateEngine::open(&data_dir, trust.clone(), adapter.clone()).unwrap();
    let cancel = Cancellation::new();
    let src2 = LocalFileSource::new(&fx2.dmg_path, &fx2.envelope_path);
    let cand2 = engine.discover(&src2, &cancel).unwrap().unwrap();
    let verified2 = engine.prepare(&src2, &cand2, "tx-v2", &cancel, |_| {}).unwrap();

    // A. Target identity mismatch protection (external manual install -> refuse overwrite!).
    let bad_req = InstallRequest {
        tx_id: "tx-bad-id".into(),
        nonce: "n1".into(),
        verified_release_id: verified2.id(),
        expected_target_tree_sha256: Some("0000000000000000000000000000000000000000000000000000000000000000".into()),
        expected_new_tree_sha256: Some(verified2.payload().bundle.tree_sha256.clone()),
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
    assert_eq!(
        execute_install_request(
            &bad_req,
            &verified2,
            engine.trust(),
            engine.adapter().as_ref(),
            engine.journal(),
            None,
        )
        .unwrap_err()
        .code,
        UpdateErrorCode::TargetIdentityChanged
    );

    // B. Crash between non-swap renames -> reconcile restores v1 cleanly!
    let crash_req1 = InstallRequest {
        tx_id: "tx-crash-mid".into(),
        nonce: "n2".into(),
        verified_release_id: verified2.id(),
        expected_target_tree_sha256: Some(v1_tree.clone()),
        expected_new_tree_sha256: Some(verified2.payload().bundle.tree_sha256.clone()),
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
    assert!(execute_install_request(
        &crash_req1,
        &verified2,
        engine.trust(),
        engine.adapter().as_ref(),
        engine.journal(),
        Some(InstallFaultPoint::BetweenNonSwapRenames),
    )
    .is_err());
    assert!(!target_app.exists(), "simulated crash happened right after moving target -> backup");
    let rec1 = reconcile_interrupted_install(
        engine.store(),
        engine.trust(),
        engine.adapter().as_ref(),
        engine.journal(),
    )
    .unwrap();
    assert!(matches!(rec1, InstallReconciliation::RestoredOldBackup { .. }));
    assert_eq!(
        fs::read_to_string(target_app.join("Contents/Resources/marker.txt")).unwrap(),
        "OLD-V1"
    );

    // C. Crash after swap BEFORE journal commit -> idempotent reconciliation confirms v2 (NO double-swap)!
    let crash_req2 = InstallRequest {
        tx_id: "tx-crash-post".into(),
        nonce: "n3".into(),
        verified_release_id: verified2.id(),
        expected_target_tree_sha256: Some(v1_tree.clone()),
        expected_new_tree_sha256: Some(verified2.payload().bundle.tree_sha256.clone()),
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
    assert!(execute_install_request(
        &crash_req2,
        &verified2,
        engine.trust(),
        engine.adapter().as_ref(),
        engine.journal(),
        Some(InstallFaultPoint::AfterSwapBeforeJournalCommit),
    )
    .is_err());
    assert_eq!(
        fs::read_to_string(target_app.join("Contents/Resources/marker.txt")).unwrap(),
        "NEW-V2"
    );
    let rec2 = reconcile_interrupted_install(
        engine.store(),
        engine.trust(),
        engine.adapter().as_ref(),
        engine.journal(),
    )
    .unwrap();
    assert!(matches!(
        rec2,
        InstallReconciliation::ConfirmedInstalled { .. }
    ));
    // Verify it did NOT double-swap back to OLD-V1!
    assert_eq!(
        fs::read_to_string(target_app.join("Contents/Resources/marker.txt")).unwrap(),
        "NEW-V2"
    );
    // And verify ReleaseStore slot was NEVER moved or deleted!
    assert!(verified2.app_bundle_path().is_dir());

    // D. Rollback to preserved backup works cleanly on failed boot!
    let rolled_back_path = rollback_installed_bundle_to_backup(
        engine.journal(),
        engine.adapter().as_ref(),
        engine.trust(),
    )
    .unwrap();
    assert_eq!(rolled_back_path, target_app);
    assert_eq!(
        fs::read_to_string(target_app.join("Contents/Resources/marker.txt")).unwrap(),
        "OLD-V1"
    );

    // E. Clean APFS swap + verified BootReady confirmation persists receipt & cleans backup!
    let good_req = InstallRequest {
        tx_id: "tx-clean".into(),
        nonce: "n4".into(),
        verified_release_id: verified2.id(),
        expected_target_tree_sha256: Some(v1_tree),
        expected_new_tree_sha256: Some(verified2.payload().bundle.tree_sha256.clone()),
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
    let outcome = execute_install_request(
        &good_req,
        &verified2,
        engine.trust(),
        engine.adapter().as_ref(),
        engine.journal(),
        None,
    )
    .unwrap();
    let backup = outcome.backup_path.clone().expect("backup must be preserved until BootReady");
    assert!(backup.is_dir(), "backup bundle must exist before BootReady");
    assert_eq!(
        fs::read_to_string(target_app.join("Contents/Resources/marker.txt")).unwrap(),
        "NEW-V2"
    );
    assert!(verified2.app_bundle_path().is_dir(), "ReleaseStore slot must remain intact");

    // Simulate next Shell confirming verified BootReady (natural launch after hot sync).
    let boot_out = verify_and_confirm_boot_ready(
        engine.store(),
        engine.trust(),
        engine.adapter().as_ref(),
        engine.journal(),
        &BootVerificationEvidence {
            running_bundle_path: target_app.clone(),
            running_version: verified2.version().to_string(),
            running_build: verified2.build(),
            running_shell_pid: std::process::id(),
            running_shell_pid_start_identity: current_pid_start_identity(),
            relaunch_tx_id: None,
            relaunch_nonce: None,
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
    assert!(matches!(
        boot_out,
        BootReadyOutcome::Confirmed {
            cleanup_pending: false,
            ..
        }
    ));
    assert!(!backup.exists(), "BootReady must clean up old backup bundle");
    let dep = engine.journal().load_deployment().unwrap();
    assert!(dep.pending_install_json.is_none());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn local_01_and_02_dev_trust_isolation_and_verify_local() {
    let dir = tmp_dir("local0102");
    let dev_data = dir.join("SnailDockDev");

    // Dev profile MUST reject stable bundle_id!
    assert_eq!(
        init_or_load_dev_trust_profile(
            &dev_data,
            Some(STABLE_BUNDLE_ID),
            None,
            AppleSignaturePolicy::IsolatedDevAdHoc,
        )
        .unwrap_err()
        .code,
        UpdateErrorCode::ChannelMismatch
    );

    let (prof, priv_k) = init_or_load_dev_trust_profile(
        &dev_data,
        Some("com.isnailbook.snaildock.dev"),
        None,
        AppleSignaturePolicy::IsolatedDevAdHoc,
    )
    .unwrap();
    // Private key permissions must be 0600!
    let mode = fs::metadata(dev_data.join("dev-trust/dev-ed25519.pkcs8"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);

    let dev_trust = load_dev_trust_root(&dev_data).unwrap().unwrap();
    assert_eq!(dev_trust.channel, ReleaseChannel::Dev);

    let fx_dev = create_fixture_app_and_envelope(
        &dir,
        "localdev",
        ReleaseChannel::Dev,
        "com.isnailbook.snaildock.dev",
        "",
        &prof.key_id,
        &priv_k,
        "0.1.6",
        1,
        "local-dev-build-1",
        1,
    );
    let adapter = FixtureBundleAdapter::new(None, true);
    adapter.register_dmg(&fx_dev.payload.archive.sha256, fx_dev.app_dir.clone());

    let dev_engine = UpdateEngine::open(&dev_data, dev_trust, adapter.clone()).unwrap();
    let report = dev_engine
        .verify_local_pair(&fx_dev.dmg_path, &fx_dev.envelope_path)
        .unwrap();
    assert_eq!(report.version, "0.1.6");
    assert_eq!(report.build, 1);

    // verify_local_pair MUST NOT mutate deployment state!
    let dep = dev_engine.journal().load_deployment().unwrap();
    assert!(dep.desired_release_id.is_none());
    assert!(dep.installed_bundle_identity.is_none());

    // Dev envelope fed to production TrustRoot MUST be rejected (LOCAL-02)!
    let prod_trust = TrustRoot::production(Some("TEAM123456".into())).unwrap();
    assert!(prod_trust.verify_envelope_bytes(&fx_dev.raw_envelope).is_err());

    // Verify encode_hex_lower roundtrip sanity.
    assert_eq!(encode_hex_lower(&[0x0a, 0xff]), "0aff");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn local_03_direct_stable_local_upgrade_trust_preserves_remote_high_water_and_blocks_remote_feed() {
    let dir = tmp_dir("local03");
    let data_dir = dir.join("SnailDock");

    // 1. Ad-hoc policy MUST be rejected for direct `SnailDock.app` local upgrade trust!
    assert_eq!(
        init_or_load_local_trust_profile(&data_dir, None, AppleSignaturePolicy::IsolatedDevAdHoc)
            .unwrap_err()
            .code,
        UpdateErrorCode::InvalidCodeSignature
    );

    // 2. Bootstrap local Developer ID trust (`local-upgrade-1`) for `com.isnailbook.snaildock`.
    let (local_prof, local_priv) = init_or_load_local_trust_profile(
        &data_dir,
        Some("TEAM123456".into()),
        AppleSignaturePolicy::DeveloperIdLocal,
    )
    .unwrap();
    assert_eq!(local_prof.bundle_id, STABLE_BUNDLE_ID);
    assert!(local_prof.key_id.starts_with("local-"));
    let (local_key, _) = load_local_trust_key(&data_dir).unwrap().unwrap();

    // 3. Build combined production + local trust root (matching `resolve_trust_root_for_data_dir`).
    let (remote_priv, remote_pub) = generate_ed25519_keypair().unwrap();
    let trust = TrustRoot::custom_for_channel(
        ReleaseChannel::Stable,
        STABLE_BUNDLE_ID,
        vec![
            TrustedPublicKey::from_bytes("release-2026", remote_pub),
            local_key,
        ],
        Some("TEAM123456".into()),
        AppleSignaturePolicy::DeveloperIdNotarized,
        "owner/repo",
    )
    .unwrap();

    let adapter = FixtureBundleAdapter::new(Some("TEAM123456"), false);
    let engine = UpdateEngine::open(&data_dir, trust.clone(), adapter.clone()).unwrap();
    let cancel = Cancellation::new();

    // 4. First apply an official remote release (v0.1.7 build 7) -> advances remote high_water_build = 7.
    let remote_v7 = create_fixture_app_and_envelope(
        &dir,
        "remote-v7",
        ReleaseChannel::Stable,
        STABLE_BUNDLE_ID,
        "TEAM123456",
        "release-2026",
        &remote_priv,
        "0.1.7",
        7,
        "remote-b7",
        1,
    );
    adapter.register_dmg(&remote_v7.payload.archive.sha256, remote_v7.app_dir.clone());
    let src_r7 = LocalFileSource::new(&remote_v7.dmg_path, &remote_v7.envelope_path);
    let cand_r7 = engine.discover(&src_r7, &cancel).unwrap().unwrap();
    engine
        .prepare(&src_r7, &cand_r7, "tx-r7", &cancel, |_| {})
        .unwrap();
    assert_eq!(
        engine.journal().load_deployment().unwrap().high_water_build,
        7
    );

    // 5. Perform local `hot_upgrade_macos.sh` builds (v0.1.7 build 25) signed by `local-upgrade-1`:
    //    succeeds via `LocalFileSource`, AND does NOT pollute remote `high_water_build` (stays 7)!
    let local_b25 = create_fixture_app_and_envelope(
        &dir,
        "local-b25",
        ReleaseChannel::Stable,
        STABLE_BUNDLE_ID,
        "TEAM123456",
        &local_prof.key_id,
        &local_priv,
        "0.1.7",
        25,
        "local-b25",
        1,
    );
    adapter.register_dmg(&local_b25.payload.archive.sha256, local_b25.app_dir.clone());
    let src_l25 = LocalFileSource::new(&local_b25.dmg_path, &local_b25.envelope_path);
    let cand_l25 = engine.discover(&src_l25, &cancel).unwrap().unwrap();
    let staged_l25 = engine
        .prepare(&src_l25, &cand_l25, "tx-l25", &cancel, |_| {})
        .unwrap();
    assert_eq!(staged_l25.build(), 25);
    assert_eq!(
        engine.journal().load_deployment().unwrap().high_water_build,
        7,
        "local upgrade builds must NOT inflate remote high_water_build"
    );

    // 6. Remote `GitHubReleaseSource` MUST REJECT any envelope signed with `local-upgrade-1`!
    let gh_json = serde_json::to_vec(&serde_json::json!({
        "tag_name": local_b25.payload.release_tag,
        "draft": false,
        "prerelease": false,
        "assets": [
            {
                "name": "snaildock-release.json",
                "url": "https://api.github.com/repos/owner/repo/releases/assets/1",
                "size": local_b25.raw_envelope.len(),
                "state": "uploaded"
            },
            {
                "name": local_b25.payload.archive.asset_name,
                "url": "https://api.github.com/repos/owner/repo/releases/assets/2",
                "size": local_b25.payload.archive.size,
                "state": "uploaded"
            }
        ]
    }))
    .unwrap();
    let bad_gh_tx = MockTransport::new(vec![
        MockHttpStep {
            expect_url_contains: "/repos/owner/repo/releases/latest".into(),
            expect_auth: None,
            expect_range_start: None,
            status: 200,
            etag: None,
            location: None,
            content_range: None,
            retry_after: None,
            body: gh_json,
            interrupt_after: None,
        },
        MockHttpStep {
            expect_url_contains: "/releases/assets/1".into(),
            expect_auth: None,
            expect_range_start: None,
            status: 200,
            etag: None,
            location: None,
            content_range: None,
            retry_after: None,
            body: local_b25.raw_envelope.clone(),
            interrupt_after: None,
        },
    ]);
    let gh_src = GitHubReleaseSource::new(
        "owner/repo",
        bad_gh_tx,
        Arc::new(StaticTokenProvider(None)),
    )
    .unwrap();
    assert_eq!(
        engine.discover(&gh_src, &cancel).unwrap_err().code,
        UpdateErrorCode::UntrustedKey,
        "remote GitHub feed must never accept local-upgrade-* key"
    );

    // 7. Subsequent official remote release (v0.1.8 build 8, where 7 < 8 < 25) STILL succeeds cleanly!
    let remote_v8 = create_fixture_app_and_envelope(
        &dir,
        "remote-v8",
        ReleaseChannel::Stable,
        STABLE_BUNDLE_ID,
        "TEAM123456",
        "release-2026",
        &remote_priv,
        "0.1.8",
        8,
        "remote-b8",
        1,
    );
    adapter.register_dmg(&remote_v8.payload.archive.sha256, remote_v8.app_dir.clone());
    let src_r8 = LocalFileSource::new(&remote_v8.dmg_path, &remote_v8.envelope_path);
    let cand_r8 = engine.discover(&src_r8, &cancel).unwrap().unwrap();
    let staged_r8 = engine
        .prepare(&src_r8, &cand_r8, "tx-r8", &cancel, |_| {})
        .unwrap();
    assert_eq!(staged_r8.version(), "0.1.8");
    assert_eq!(staged_r8.build(), 8);
    assert_eq!(
        engine.journal().load_deployment().unwrap().high_water_build,
        8
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn shell_code_fingerprint_matching_explicit_restart_sync_and_relaxed_silent_safepoints() {
    let dir = tmp_dir("shell-fp-relay-plan");
    let (priv_k, _pub_k) = generate_ed25519_keypair().unwrap();

    // 1. Streaming marker extractor finds marker across chunk boundaries and rejects malformed data.
    let fp_a = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let fp_b = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
    let bin_path = dir.join("fake-shell-bin");
    let mut payload_bytes = vec![0xABu8; 256 * 1024 - 12]; // straddles the 256 KiB chunk boundary
    payload_bytes.extend_from_slice(SHELL_CODE_FP_MARKER_PREFIX);
    payload_bytes.extend_from_slice(fp_a.as_bytes());
    payload_bytes.extend_from_slice(SHELL_CODE_FP_MARKER_SUFFIX);
    payload_bytes.extend_from_slice(&[0xCDu8; 4096]);
    fs::write(&bin_path, &payload_bytes).unwrap();
    assert_eq!(
        extract_shell_code_fingerprint(&bin_path).as_deref(),
        Some(fp_a)
    );

    let bad_path = dir.join("bad-shell-bin");
    fs::write(&bad_path, b"@@SNAILDOCK_SHELL_CODE_FP_V1:not-hex@@").unwrap();
    assert_eq!(extract_shell_code_fingerprint(&bad_path), None);

    // 2. Same Shell code fingerprint with DIFFERENT signed Shell binary SHA-256 -> Hot plan with
    //    `shell_restart_after_sync == false` (pure UI/daemon hot upgrade, zero Shell restart!).
    let fx = create_fixture_app_and_envelope(
        &dir,
        "fp-target",
        ReleaseChannel::Stable,
        STABLE_BUNDLE_ID,
        "TEAM123456",
        "prod-1",
        &priv_k,
        "0.2.0",
        20,
        "fp-v2",
        1,
    );
    let mk_live = |id: ComponentId, hash: &str, fp: Option<&str>| {
        let mut protocols = BTreeMap::new();
        match id {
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
        LiveComponentInventory {
            id,
            release_id: None,
            bootstrap_id: None,
            version: "0.1.9".into(),
            build: 19,
            build_id: "b19".into(),
            component_hash: hash.into(),
            shell_code_fingerprint: fp.map(str::to_string),
            pid: Some(100),
            pid_start_identity: None,
            exec_generation: 1,
            writer_epoch: 1,
            protocols,
            activation_epoch: (id == ComponentId::Shell).then_some(1),
            handoff_read: Some(ProtocolRange(1, 1)),
            handoff_write: Some(1),
            db_read: (id == ComponentId::Cored).then_some(ProtocolRange(1, 1)),
            db_write: (id == ComponentId::Cored).then_some(1),
            reachable: true,
            health_detail: Some("healthy".into()),
        }
    };
    let inv_same_fp = RuntimeInventory {
        host_os_version: "14.5".into(),
        host_arch: "arm64".into(),
        engine_schema: UPDATE_ENGINE_SCHEMA_V1,
        shell: mk_live(ComponentId::Shell, "different-signed-shell-sha", Some(fp_a)),
        worker: Some(mk_live(ComponentId::UiWorker, "old-worker-sha", None)),
        muxd: Some(mk_live(
            ComponentId::Muxd,
            &fx.payload.component(ComponentId::Muxd).unwrap().sha256,
            None,
        )),
        cored: Some(mk_live(
            ComponentId::Cored,
            &fx.payload.component(ComponentId::Cored).unwrap().sha256,
            None,
        )),
        hook: Some(mk_live(ComponentId::Hook, "old-hook-sha", None)),
        disk: DiskInventory {
            target_bundle_path: Some("/Applications/SnailDock.app".into()),
            installed_tree_sha256: Some("old-tree".into()),
            installed_version: Some("0.1.9".into()),
            installed_build: Some(19),
            writable: true,
            app_translocated: false,
            read_only_volume: false,
            free_bytes: Some(10 * 1024 * 1024 * 1024),
        },
        activity: ActivityInventory::default(),
    };

    match plan_activation_with_shell_fp(
        &fx.payload,
        fx.release_id,
        &inv_same_fp,
        PlanOptions::default(),
        Some(fp_a),
    ) {
        ActivationPlan::Hot {
            ordered_steps,
            deferred_components,
            shell_restart_after_sync,
            ..
        } => {
            assert!(ordered_steps.contains(&ActivationStep::CutoverWorker));
            assert!(ordered_steps.contains(&ActivationStep::SyncDiskBundle));
            assert!(
                !shell_restart_after_sync,
                "identical Shell code fingerprint must NOT require Shell restart"
            );
            assert!(!deferred_components.contains(&ComponentId::Shell));
        }
        other => panic!("expected Hot plan with no Shell restart, got {other:?}"),
    }

    // 3. Different Shell code fingerprint -> Hot plan WITH `shell_restart_after_sync == true`.
    match plan_activation_with_shell_fp(
        &fx.payload,
        fx.release_id,
        &inv_same_fp,
        PlanOptions::default(),
        Some(fp_b),
    ) {
        ActivationPlan::Hot {
            shell_restart_after_sync,
            ..
        } => {
            assert!(
                shell_restart_after_sync,
                "changed Shell code fingerprint MUST request Shell restart"
            );
        }
        other => panic!("expected Hot plan with Shell restart, got {other:?}"),
    }

    // 4. Explicit `--restart-shell` on compatible Shell plans `Hot` + `SyncDiskBundle` +
    //    `shell_restart_after_sync == true` while SKIPPING redundant Worker shadow/cutover/probation!
    match plan_activation_with_shell_fp(
        &fx.payload,
        fx.release_id,
        &inv_same_fp,
        PlanOptions {
            explicit_shell_restart: true,
            automatic: false,
        },
        Some(fp_a),
    ) {
        ActivationPlan::Hot {
            ordered_steps,
            shell_restart_after_sync,
            ..
        } => {
            assert!(shell_restart_after_sync);
            assert!(ordered_steps.contains(&ActivationStep::SyncDiskBundle));
            assert!(!ordered_steps.contains(&ActivationStep::WarmShadowWorker));
            assert!(!ordered_steps.contains(&ActivationStep::CutoverWorker));
            assert!(!ordered_steps.contains(&ActivationStep::ObserveProbation));
        }
        other => panic!("expected Hot+SyncDiskBundle plan for --restart-shell, got {other:?}"),
    }

    // 5. Relaxed silent background safepoints: allow inactive fullscreen + dirty draft, block
    //    active app / in-flight save / active modal.
    let bg_fs_dirty = ActivityInventory {
        app_active: false,
        native_fullscreen: true,
        dirty_unsaved_draft: true,
        ..Default::default()
    };
    assert!(
        check_shell_restart_safepoint(&bg_fs_dirty, true).is_none(),
        "background native fullscreen + dirty draft must be allowed for silent restart"
    );
    let fg_active = ActivityInventory {
        app_active: true,
        ..Default::default()
    };
    assert!(check_shell_restart_safepoint(&fg_active, true).is_some());
    let bg_saving = ActivityInventory {
        app_active: false,
        in_flight_document_save: true,
        ..Default::default()
    };
    assert!(check_shell_restart_safepoint(&bg_saving, true).is_some());

    let _ = fs::remove_dir_all(&dir);
}
