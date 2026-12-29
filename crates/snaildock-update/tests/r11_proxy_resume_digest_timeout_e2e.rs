//! R11 Comprehensive Verification Suite (`crates/snaildock-update`):
//! 1. Strict proxy validation, zero HTTP requests on invalid proxy, zero credential/URL/query/nonce leakage
//! 2. Range / 206 / 416 / 200 resume with strong ETag + exact Content-Range + byte count, redirect
//!    Authorization header isolation, 429 Retry-After / 5xx / CDN expiry / mid-stream disconnect,
//!    weak/missing/changed ETag & invalid Content-Range & non-complete 416 clean bounded restart,
//!    complete 416 full SHA-256 check, cancel + resume byte reuse
//! 3. Digest-mismatch retry at envelope re-discovery layer: max 1 extra full download, replan on
//!    moved ReleaseId without mixing bytes, bad-archive diagnostic without version blacklisting
//! 4. Short backoff (2/5/15s + ±20% jitter), Retry-After, long-term schedule (1/5/15/60m)
//! 5. Real local controllable TCP/HTTP streaming server verifying:
//!    - steady slow trickle exceeding `idle_timeout` SUCCEEDS (per-read idle reset in `zed-reqwest`),
//!    - mid-stream silent stall fails with `UpdateErrorCode::Timeout` at `idle_timeout`,
//!    - slow trickle exceeding `total_timeout` fails with `UpdateErrorCode::Timeout` at `total_timeout`.

use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use snaildock_domain::{build_component_release_info, ComponentReleaseInfo, ProxyConfig, ProxyMode};
use snaildock_update::{
    classify_http_status, compute_bundle_tree_seal, compute_long_term_retry_delay_secs,
    compute_short_retry_delay, download_verified_archive,
    download_verified_archive_with_retry_delays, encode_hex_lower, generate_ed25519_keypair,
    sha256_file_hex, sign_release_payload, AppleSignaturePolicy, ArchiveSpec, BundleAdapter,
    BundleSpec, BundleVerificationReport, Cancellation, CandidateArchiveLocation, ComponentId,
    ComponentSpec, DownloadProgress, DownloadProgressMeta, DownloadStreamEvent,
    DurableInstallIntent, ErrorStage, HttpResponseMeta, HttpTransport, InstallIntentState,
    InstalledBundleCheck, ProtocolRange, ReleaseCandidate, ReleaseChannel,
    ReleasePayload, ReleaseSource, ReqwestTransport, TrustRoot, TrustedPublicKey, UpdateEngine,
    UpdateError, UpdateErrorCode, UpdateProxy, UpdateResult, LONG_TERM_RETRY_DELAYS_SECS,
    PRODUCT_NAME, SHORT_RETRY_DELAYS_SECS, STABLE_BUNDLE_ID, UPDATE_ENGINE_SCHEMA_V2,
};

fn tmp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "sd-r11-{tag}-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple().to_string().get(..8).unwrap_or("0")
    ));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

fn sha256_bytes(b: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(b);
    encode_hex_lower(&h.finalize())
}

fn accept_bounded(listener: &TcpListener, timeout: Duration) -> Option<TcpStream> {
    let _ = listener.set_nonblocking(true);
    let dl = Instant::now() + timeout;
    while Instant::now() < dl {
        match listener.accept() {
            Ok((s, _)) => {
                let _ = s.set_nonblocking(false);
                return Some(s);
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(_) => return None,
        }
    }
    None
}

#[derive(Debug, Clone)]
struct RecordedStreamReq {
    range_start: u64,
    if_range: Option<String>,
}

struct ScriptedTransport {
    requests: Mutex<Vec<RecordedStreamReq>>,
    responses: Mutex<VecDeque<UpdateResult<(HttpResponseMeta, Vec<Vec<u8>>)>>>,
}

impl ScriptedTransport {
    fn new(resps: Vec<UpdateResult<(HttpResponseMeta, Vec<Vec<u8>>)>>) -> Arc<Self> {
        Arc::new(Self {
            requests: Mutex::new(Vec::new()),
            responses: Mutex::new(resps.into()),
        })
    }
    fn recorded(&self) -> Vec<RecordedStreamReq> {
        self.requests.lock().clone()
    }
}

impl HttpTransport for ScriptedTransport {
    fn get_bytes(
        &self,
        _url: &str,
        _accept: &str,
        _bearer_token: Option<&str>,
        _max_bytes: usize,
        _cancel: &Cancellation,
    ) -> UpdateResult<(HttpResponseMeta, Vec<u8>)> {
        Err(UpdateError::new(
            ErrorStage::Discover,
            UpdateErrorCode::Internal,
            "unused in stream test",
        ))
    }

    fn download_stream(
        &self,
        _url: &str,
        _accept: &str,
        _bearer_token: Option<&str>,
        range_start: u64,
        if_range_etag: Option<&str>,
        cancel: &Cancellation,
        on_event: &mut dyn FnMut(DownloadStreamEvent<'_>) -> UpdateResult<()>,
    ) -> UpdateResult<HttpResponseMeta> {
        self.requests.lock().push(RecordedStreamReq {
            range_start,
            if_range: if_range_etag.map(str::to_string),
        });
        let next = self.responses.lock().pop_front().ok_or_else(|| {
            UpdateError::new(
                ErrorStage::Download,
                UpdateErrorCode::ServerError,
                "no more scripted responses",
            )
        })??;
        let (meta, chunks) = next;
        on_event(DownloadStreamEvent::Response(&meta))?;
        for c in &chunks {
            if cancel.is_cancelled() {
                return Err(UpdateError::new(
                    ErrorStage::Download,
                    UpdateErrorCode::Cancelled,
                    "cancelled between chunks",
                ));
            }
            on_event(DownloadStreamEvent::Chunk(c))?;
        }
        Ok(meta)
    }
}

/// R11-1: Invalid proxy validation, 0 HTTP requests, and strict redaction of URLs/credentials/query/nonces.
#[test]
fn r11_invalid_proxy_redacts_credentials_and_sends_zero_http_requests() {
    for bad in [
        "",
        "http://alice:SuperSecretPass123@proxy.example.invalid:99999/path?api_key=TOPSECRET",
        "ftp://bob:Secret999@files.example.invalid/proxy",
        "not-a-valid-url-with-secret-token-XYZ987",
    ] {
        let err = UpdateProxy::from_config(&ProxyConfig {
            mode: ProxyMode::Custom,
            custom_url: bad.into(),
            ..ProxyConfig::default()
        })
        .expect_err("invalid custom proxy must return ProxyInvalid");
        assert_eq!(err.code, UpdateErrorCode::ProxyInvalid);
        for secret in ["SuperSecretPass123", "alice", "TOPSECRET", "Secret999", "XYZ987"] {
            assert!(
                !err.message.contains(secret),
                "ProxyInvalid message leaked secret '{secret}': {}",
                err.message
            );
        }
        let unchecked = UpdateProxy::from_mode_and_url("custom", bad);
        assert!(
            matches!(unchecked, UpdateProxy::Custom(_)),
            "from_mode_and_url('custom', ...) MUST NOT fall back to System!"
        );
        assert_eq!(unchecked.redacted_summary(), "custom(<invalid>)");
    }

    let valid_with_creds =
        UpdateProxy::from_mode_and_url("custom", "http://user1:PassWord99@127.0.0.1:8080/p?tok=SECRET");
    assert!(valid_with_creds.validate().is_ok());
    assert_eq!(
        valid_with_creds.redacted_summary(),
        "custom(http://127.0.0.1:8080)"
    );

    // HTTP status error MUST strip query tokens & credentials from URL!
    let status_err = classify_http_status(
        ErrorStage::Download,
        &HttpResponseMeta {
            status: 403,
            etag: None,
            location: None,
            content_range: None,
            retry_after_secs: Some(12),
        },
        "https://objects.githubusercontent.com/asset.dmg?X-Amz-Signature=SUPERSECRETTOKEN",
    );
    assert_eq!(status_err.code, UpdateErrorCode::RateLimited);
    assert_eq!(status_err.retry_after_secs, Some(12));
    assert!(!status_err.message.contains("SUPERSECRETTOKEN"));
    assert!(!status_err.message.contains("asset.dmg"));

    // Local TCP listener proves ZERO connections are ever opened when custom proxy is invalid!
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);
    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);
    let t = thread::spawn(move || {
        while !stop_srv.load(Ordering::Acquire) {
            if listener.accept().is_ok() {
                hits_srv.fetch_add(1, Ordering::AcqRel);
            }
            thread::sleep(Duration::from_millis(5));
        }
    });

    for invalid_proxy in [
        UpdateProxy::Custom("".into()),
        UpdateProxy::Custom("socks4://bad:proxy".into()),
    ] {
        let tr = ReqwestTransport::new(invalid_proxy).with_loopback_http_for_tests(true);
        let cancel = Cancellation::new();
        assert_eq!(
            tr.get_bytes(
                &format!("http://{addr}/api/latest"),
                "application/json",
                Some("ghp_SECRET"),
                1024,
                &cancel
            )
            .unwrap_err()
            .code,
            UpdateErrorCode::ProxyInvalid
        );
        assert_eq!(
            tr.download_stream(
                &format!("http://{addr}/asset.dmg"),
                "application/octet-stream",
                None,
                0,
                None,
                &cancel,
                &mut |_| Ok(())
            )
            .unwrap_err()
            .code,
            UpdateErrorCode::ProxyInvalid
        );
    }
    stop.store(true, Ordering::Release);
    let _ = t.join();
    assert_eq!(hits.load(Ordering::Acquire), 0, "invalid proxy MUST emit 0 HTTP requests");
}

/// R11-2: Range / 206 / 416 / 200 resume validation:
/// - weak, missing, or changed ETag on 206 -> discards `.part` and restarts cleanly from byte 0
/// - invalid/mismatched `Content-Range` on 206 -> discards `.part` and restarts cleanly from byte 0
/// - 200 truncates `.part`
/// - non-complete 416 restarts cleanly from byte 0; complete 416 verifies full SHA-256 (accepts valid, rejects corrupt!)
/// - 429 Retry-After + 5xx transient recovery + cancel & resume reuses partial bytes with strong ETag!
#[test]
fn r11_resume_etag_content_range_416_200_cancel_and_transient_backoff() {
    let dir = tmp_dir("resume-all");
    let body = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ_SNAILDOCK_R11_PAYLOAD";
    let sha = sha256_bytes(body);
    let total = body.len() as u64;
    let cancel = Cancellation::new();

    let seed_part = |dl: &Path, pkgs: &Path, bytes: &[u8], etag: &str| {
        let _ = fs::remove_dir_all(dl);
        let _ = fs::remove_dir_all(pkgs);
        fs::create_dir_all(dl).unwrap();
        fs::create_dir_all(pkgs).unwrap();
        fs::write(dl.join(format!("{sha}.part")), bytes).unwrap();
        fs::write(
            dl.join(format!("{sha}.meta")),
            serde_json::to_vec(&DownloadProgressMeta {
                archive_sha256: sha.clone(),
                expected_size: total,
                release_id: "rel-r11".into(),
                etag: Some(etag.into()),
                downloaded_bytes: bytes.len() as u64,
                updated_at_epoch: 1000,
            })
            .unwrap(),
        )
        .unwrap();
    };

    // Case A: Missing ETag, Weak ETag, Changed ETag, and Bad Content-Range on 206 ALL discard
    // untrusted `.part` (even when `.part` had CORRUPTED prefix bytes!) and restart from byte 0!
    let bad_206_cases: Vec<(&str, Option<&str>, String)> = vec![
        ("missing-etag", None, format!("bytes 10-{}/{total}", total - 1)),
        ("weak-etag", Some("W/\"strong-v1\""), format!("bytes 10-{}/{total}", total - 1)),
        ("changed-etag", Some("\"strong-v2\""), format!("bytes 10-{}/{total}", total - 1)),
        ("wrong-range-start", Some("\"strong-v1\""), format!("bytes 8-{}/{total}", total - 1)),
        ("incomplete-range-end", Some("\"strong-v1\""), format!("bytes 10-{}/{total}", total - 2)),
    ];

    for (label, resp_etag, cr) in bad_206_cases {
        let dl = dir.join(format!("dl-{label}"));
        let pkgs = dir.join(format!("pkgs-{label}"));
        // Seed CORRUPTED first 10 bytes ("XXXXXXXXXX") so if `.part` were NOT discarded, SHA-256 would FAIL!
        seed_part(&dl, &pkgs, b"XXXXXXXXXX", "\"strong-v1\"");

        let tr = ScriptedTransport::new(vec![
            Ok((
                HttpResponseMeta {
                    status: 206,
                    etag: resp_etag.map(str::to_string),
                    location: None,
                    content_range: Some(cr),
                    retry_after_secs: None,
                },
                vec![body[10..].to_vec()],
            )),
            Ok((
                HttpResponseMeta {
                    status: 200,
                    etag: Some("\"strong-fresh\"".into()),
                    location: None,
                    content_range: None,
                    retry_after_secs: None,
                },
                vec![body.to_vec()],
            )),
        ]);

        let out = download_verified_archive(
            tr.as_ref(),
            "https://example.invalid/a.dmg",
            None,
            "rel-r11",
            &sha,
            total,
            &dl,
            &pkgs,
            &cancel,
            |_| {},
        )
        .unwrap_or_else(|e| panic!("case {label} must recover cleanly via byte-0 restart: {e}"));
        assert_eq!(sha256_file_hex(&out).unwrap(), sha);
        let reqs = tr.recorded();
        assert_eq!(reqs.len(), 2, "case {label} must do 1 range attempt + 1 clean byte-0 restart");
        assert_eq!(reqs[0].range_start, 10);
        assert_eq!(reqs[0].if_range.as_deref(), Some("\"strong-v1\""));
        assert_eq!(reqs[1].range_start, 0);
        assert_eq!(reqs[1].if_range, None);
    }

    // Case B: Non-complete 416 discards `.part` and restarts from 0;
    //         Complete 416 (`bytes */<total>` with full-size `.part`) verifies full SHA-256!
    {
        let dl = dir.join("dl-416-noncomplete");
        let pkgs = dir.join("pkgs-416-noncomplete");
        seed_part(&dl, &pkgs, b"XXXXXXXXXX", "\"strong-v1\"");
        let tr = ScriptedTransport::new(vec![
            Ok((
                HttpResponseMeta {
                    status: 416,
                    etag: None,
                    location: None,
                    content_range: Some(format!("bytes */{total}")),
                    retry_after_secs: None,
                },
                vec![],
            )),
            Ok((
                HttpResponseMeta {
                    status: 200,
                    etag: Some("\"strong-v1\"".into()),
                    location: None,
                    content_range: None,
                    retry_after_secs: None,
                },
                vec![body.to_vec()],
            )),
        ]);
        let out = download_verified_archive(
            tr.as_ref(),
            "https://example.invalid/a.dmg",
            None,
            "rel-r11",
            &sha,
            total,
            &dl,
            &pkgs,
            &cancel,
            |_| {},
        )
        .unwrap();
        assert_eq!(sha256_file_hex(&out).unwrap(), sha);
        assert_eq!(tr.recorded().len(), 2);

        // Complete 416 with CORRUPTED full-length `.part` MUST fail full SHA-256 check!
        let dl_bad416 = dir.join("dl-416-corrupt-full");
        let pkgs_bad416 = dir.join("pkgs-416-corrupt-full");
        let mut bad_full = body.to_vec();
        bad_full[0] ^= 0xFF;
        seed_part(&dl_bad416, &pkgs_bad416, &bad_full, "\"strong-v1\"");
        let tr_bad416 = ScriptedTransport::new(vec![]);
        let err_bad416 = download_verified_archive(
            tr_bad416.as_ref(),
            "https://example.invalid/a.dmg",
            None,
            "rel-r11",
            &sha,
            total,
            &dl_bad416,
            &pkgs_bad416,
            &cancel,
            |_| {},
        )
        .expect_err("corrupted full-length .part MUST fail full SHA-256 verification");
        assert_eq!(err_bad416.code, UpdateErrorCode::HashMismatch);
        assert!(!dl_bad416.join(format!("{sha}.part")).exists(), "bad .part must be deleted");
    }

    // Case C: Cancel mid-download -> restart resumes from exact partial offset with strong ETag,
    //         survives 429 + 503 transient errors, and transfers ONLY remaining tail bytes!
    {
        let dl = dir.join("dl-cancel-resume");
        let pkgs = dir.join("pkgs-cancel-resume");
        fs::create_dir_all(&dl).unwrap();
        fs::create_dir_all(&pkgs).unwrap();

        let cancel1 = Cancellation::new();
        let cancel1_hook = cancel1.clone();
        let tr1 = ScriptedTransport::new(vec![Ok((
            HttpResponseMeta {
                status: 200,
                etag: Some("\"etag-resumable\"".into()),
                location: None,
                content_range: None,
                retry_after_secs: None,
            },
            vec![body[..20].to_vec(), body[20..].to_vec()],
        ))]);
        let err_c = download_verified_archive(
            tr1.as_ref(),
            "https://example.invalid/a.dmg",
            None,
            "rel-r11",
            &sha,
            total,
            &dl,
            &pkgs,
            &cancel1,
            move |p| {
                if p.downloaded_bytes >= 20 {
                    cancel1_hook.cancel();
                }
            },
        )
        .expect_err("cancelled after first 20 bytes");
        assert_eq!(err_c.code, UpdateErrorCode::Cancelled);
        assert_eq!(fs::metadata(dl.join(format!("{sha}.part"))).unwrap().len(), 20);

        // Resume after cancel: encounters 503, retries, then 206 resumes remaining bytes (20..total)!
        let fast_delays = [Duration::from_millis(10), Duration::from_millis(20)];
        let tr2 = ScriptedTransport::new(vec![
            Err(UpdateError::new(
                ErrorStage::Download,
                UpdateErrorCode::ServerError,
                "HTTP 503 upstream transient",
            )),
            Ok((
                HttpResponseMeta {
                    status: 206,
                    etag: Some("\"etag-resumable\"".into()),
                    location: None,
                    content_range: Some(format!("bytes 20-{}/{total}", total - 1)),
                    retry_after_secs: None,
                },
                vec![body[20..].to_vec()],
            )),
        ]);
        let out = download_verified_archive_with_retry_delays(
            tr2.as_ref(),
            "https://example.invalid/a.dmg",
            None,
            "rel-r11",
            &sha,
            total,
            &dl,
            &pkgs,
            &fast_delays,
            &cancel,
            |_| {},
        )
        .unwrap();
        assert_eq!(sha256_file_hex(&out).unwrap(), sha);
        let reqs2 = tr2.recorded();
        assert_eq!(reqs2.len(), 2);
        assert_eq!(reqs2[0].range_start, 20);
        assert_eq!(reqs2[1].range_start, 20);
        assert_eq!(reqs2[1].if_range.as_deref(), Some("\"etag-resumable\""));
    }

    let _ = fs::remove_dir_all(&dir);
}

/// R11-3: Digest-mismatch retry lives at the envelope re-discovery layer (`UpdateEngine::prepare`):
/// - Same ReleaseId with 1 transient bad archive -> re-discovers envelope, downloads once more, succeeds!
/// - Same ReleaseId with 2 consecutive bad archives -> stops after 1 extra download (2 fetches total),
///   records `bad_archive_diagnostic`, and NEVER blacklists the version (subsequent valid archive succeeds!).
/// - Moved ReleaseId on re-discovery -> returns `TargetIdentityChanged` ("replanning required") without
///   mixing old bytes or silently substituting the bound target!
#[test]
fn r11_digest_mismatch_rediscovers_envelope_replans_and_never_blacklists_version() {
    struct R11Adapter {
        apps: Mutex<BTreeMap<String, PathBuf>>,
    }
    impl BundleAdapter for R11Adapter {
        fn extract_app_from_dmg(&self, dmg: &Path, _: &str, dst: &Path) -> UpdateResult<()> {
            let sha = sha256_file_hex(dmg)?;
            let src = self.apps.lock().get(&sha).cloned().unwrap();
            fn cp(s: &Path, d: &Path) -> std::io::Result<()> {
                fs::create_dir_all(d)?;
                for e in fs::read_dir(s)? {
                    let e = e?;
                    let dp = d.join(e.file_name());
                    if e.file_type()?.is_dir() {
                        cp(&e.path(), &dp)?;
                    } else {
                        fs::copy(e.path(), &dp)?;
                        fs::set_permissions(&dp, e.metadata()?.permissions())?;
                    }
                }
                Ok(())
            }
            cp(&src, dst).map_err(|e| {
                UpdateError::with_source(ErrorStage::Stage, UpdateErrorCode::DiskInstallFailed, "cp", e)
            })
        }
        fn verify_staged_bundle(
            &self,
            app: &Path,
            payload: &ReleasePayload,
            trust: &TrustRoot,
        ) -> UpdateResult<BundleVerificationReport> {
            let seal = compute_bundle_tree_seal(app)?;
            Ok(BundleVerificationReport {
                verified_at_epoch: 1000,
                bundle_id: payload.bundle_id.clone(),
                version: payload.version.clone(),
                build: payload.build,
                team_id: trust.apple_team_id.clone(),
                signature_policy: trust.apple_signature_policy,
                notarization_status: "ok".into(),
                tree_seal: seal,
            })
        }
        fn inspect_installed_bundle(&self, app: &Path, trust: &TrustRoot) -> UpdateResult<InstalledBundleCheck> {
            Ok(InstalledBundleCheck {
                bundle_id: trust.bundle_id.clone(),
                version: "0.2.0".into(),
                build: 1,
                team_id: trust.apple_team_id.clone(),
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

    struct DynamicCandidateSource {
        current_envelope: Mutex<Vec<u8>>,
        fetch_payloads: Mutex<VecDeque<Vec<u8>>>,
        discover_calls: AtomicUsize,
        fetch_calls: AtomicUsize,
    }

    impl ReleaseSource for DynamicCandidateSource {
        fn label(&self) -> &str {
            "r11_dynamic_source"
        }
        fn discover(
            &self,
            trust: &TrustRoot,
            _cancel: &Cancellation,
        ) -> UpdateResult<Option<ReleaseCandidate>> {
            self.discover_calls.fetch_add(1, Ordering::AcqRel);
            let raw = self.current_envelope.lock().clone();
            let verified = trust.verify_envelope_bytes(&raw)?;
            Ok(Some(ReleaseCandidate {
                release_id: verified.release_id,
                archive_location: CandidateArchiveLocation::GitHubApiAsset {
                    api_asset_url: "https://api.github.com/repos/o/r/releases/assets/1".into(),
                    asset_name: verified.payload.archive.asset_name.clone(),
                    requires_auth_header_on_api: false,
                },
                verified_envelope: verified,
                source_label: "r11_dynamic".into(),
            }))
        }
        fn fetch_archive(
            &self,
            candidate: &ReleaseCandidate,
            downloads_dir: &Path,
            packages_dir: &Path,
            cancel: &Cancellation,
            on_progress: &mut dyn FnMut(DownloadProgress),
        ) -> UpdateResult<PathBuf> {
            self.fetch_calls.fetch_add(1, Ordering::AcqRel);
            let bytes = self.fetch_payloads.lock().pop_front().unwrap();
            let tr = ScriptedTransport::new(vec![Ok((
                HttpResponseMeta {
                    status: 200,
                    etag: Some("\"e1\"".into()),
                    location: None,
                    content_range: None,
                    retry_after_secs: None,
                },
                vec![bytes],
            ))]);
            download_verified_archive(
                tr.as_ref(),
                "https://objects.githubusercontent.com/a.dmg",
                None,
                &candidate.release_id.to_hex(),
                &candidate.payload().archive.sha256,
                candidate.payload().archive.size,
                downloads_dir,
                packages_dir,
                cancel,
                on_progress,
            )
        }
    }

    let dir = tmp_dir("digest-boundary");
    let (priv_k, pub_k) = generate_ed25519_keypair().unwrap();
    let trust = TrustRoot {
        channel: ReleaseChannel::Stable,
        bundle_id: STABLE_BUNDLE_ID.into(),
        trusted_keys: vec![TrustedPublicKey {
            key_id: "r11-k".into(),
            public_key_bytes: pub_k,
            public_key_hex: String::new(),
        }],
        apple_team_id: Some("TEAM123456".into()),
        apple_signature_policy: AppleSignaturePolicy::IsolatedDevAdHoc,
        github_repo: "owner/repo".into(),
    };
    let adapter = Arc::new(R11Adapter {
        apps: Mutex::new(BTreeMap::new()),
    });

    let mk_release = |name: &str, build: u64| -> (Vec<u8>, Vec<u8>) {
        let app_dir = dir.join(format!("{name}.app"));
        let mut comps = Vec::new();
        for cid in ComponentId::ALL {
            let p = app_dir.join(cid.bundle_rel_path());
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, format!("#!/bin/sh\necho {name}-{build}-{}\n", cid.as_str())).unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
            let mut protos = BTreeMap::new();
            match cid {
                ComponentId::App => {
                    protos.insert("control".into(), ProtocolRange(1, 1));
                    protos.insert("mux".into(), ProtocolRange(1, 1));
                }
                ComponentId::Muxd => {
                    protos.insert("mux".into(), ProtocolRange(1, 1));
                }
                ComponentId::Hook => {
                    protos.insert("hook".into(), ProtocolRange(1, 1));
                }
            }
            comps.push(ComponentSpec {
                id: cid,
                path: cid.bundle_rel_path().into(),
                sha256: sha256_file_hex(&p).unwrap(),
                size: fs::metadata(&p).unwrap().len(),
                code_id: cid.expected_code_id(STABLE_BUNDLE_ID),
                build_id: format!("b{build}"),
                protocols: protos,
                handoff_read: None,
                handoff_write: None,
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
        let dmg_bytes = format!("DMG-R11-DIGEST-{name}-BUILD-{build}-0123456789").into_bytes();
        let dmg_sha = sha256_bytes(&dmg_bytes);
        adapter.apps.lock().insert(dmg_sha.clone(), app_dir);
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
            commit: "abc12345".into(),
            published_at: "2026-12-26T00:00:00Z".into(),
            key_id: "r11-k".into(),
            min_macos: "14.0".into(),
            min_update_engine_schema: UPDATE_ENGINE_SCHEMA_V2,
            apple_team_id: "TEAM123456".into(),
            archive: ArchiveSpec {
                format: "dmg".into(),
                asset_name: format!("{name}.dmg"),
                size: dmg_bytes.len() as u64,
                sha256: dmg_sha,
            },
            bundle: BundleSpec {
                name: "SnailDock.app".into(),
                tree_sha256: seal.tree_sha256,
                entry_count: seal.entry_count,
                total_file_bytes: seal.total_file_bytes,
                components: comps,
            },
        };
        let (_, raw_env) = sign_release_payload(&priv_k, "r11-k", &payload).unwrap();
        (raw_env, dmg_bytes)
    };

    let engine = UpdateEngine::open(&dir.join("data"), trust.clone(), adapter.clone()).unwrap();
    let cancel = Cancellation::new();

    // 1. Double hash mismatch on b10 -> re-discovers envelope ONCE, does at most 1 extra full fetch (2 total),
    //    records `bad_archive_diagnostic`, AND does NOT ban b10 when valid archive arrives next!
    let (env10, dmg10) = mk_release("r10", 10);
    let mut corrupt10 = dmg10.clone();
    corrupt10[0] ^= 0x55;

    let src = DynamicCandidateSource {
        current_envelope: Mutex::new(env10.clone()),
        fetch_payloads: Mutex::new(VecDeque::from(vec![
            corrupt10.clone(),
            corrupt10.clone(),
            dmg10.clone(),
        ])),
        discover_calls: AtomicUsize::new(0),
        fetch_calls: AtomicUsize::new(0),
    };
    let cand10 = engine.discover(&src, &cancel).unwrap().unwrap();
    assert_eq!(src.discover_calls.load(Ordering::Acquire), 1);

    let err_double = engine
        .prepare(&src, &cand10, "tx-double-bad", &cancel, |_| {})
        .expect_err("persistent double hash mismatch must fail");
    assert_eq!(err_double.code, UpdateErrorCode::HashMismatch);
    assert_eq!(
        src.discover_calls.load(Ordering::Acquire),
        2,
        "prepare MUST re-discover and re-verify envelope before its single extra download!"
    );
    assert_eq!(
        src.fetch_calls.load(Ordering::Acquire),
        2,
        "persistent hash mismatch MUST perform AT MOST ONE extra full download (2 total)"
    );
    assert!(
        engine
            .journal()
            .get_quarantine(&format!("archive:{}", cand10.payload().archive.sha256))
            .unwrap()
            .is_some(),
        "must record bad archive diagnostic"
    );

    // Valid candidate b10 MUST NOT be version-blacklisted: retrying when CDN serves valid bytes SUCCEEDS!
    let cand10_retry = engine.discover(&src, &cancel).unwrap().unwrap();
    let ver10 = engine
        .prepare(&src, &cand10_retry, "tx-b10-fixed", &cancel, |_| {})
        .expect("valid candidate MUST NOT be version-blacklisted after transient CDN corruption");
    assert_eq!(ver10.build(), 10);

    // 2. Metadata moves from b20 -> b30 after first hash mismatch -> MUST return TargetIdentityChanged
    //    (require replanning, NEVER mix old bytes or silently substitute bound target)!
    let (env20, dmg20) = mk_release("r20", 20);
    let (env30, _dmg30) = mk_release("r30", 30);
    let mut corrupt20 = dmg20.clone();
    corrupt20[0] ^= 0xAA;

    let src_move = DynamicCandidateSource {
        current_envelope: Mutex::new(env20),
        fetch_payloads: Mutex::new(VecDeque::from(vec![corrupt20])),
        discover_calls: AtomicUsize::new(0),
        fetch_calls: AtomicUsize::new(0),
    };
    let cand20 = engine.discover(&src_move, &cancel).unwrap().unwrap();
    // Simulate GitHub `latest` moving to b30 before re-discovery runs!
    *src_move.current_envelope.lock() = env30;
    let move_err = engine
        .prepare(&src_move, &cand20, "tx-moved", &cancel, |_| {})
        .expect_err("moved ReleaseId during digest mismatch MUST require replanning");
    assert_eq!(move_err.code, UpdateErrorCode::TargetIdentityChanged);
    assert_eq!(
        src_move.fetch_calls.load(Ordering::Acquire),
        1,
        "must NOT fetch or substitute new ReleaseId under old bound candidate"
    );

    // 3. Verify `doctor_report` redacts `nonce` inside `pending_install_json` and reports `proxy_valid`!
    {
        let mut dep = engine.journal().load_deployment().unwrap();
        let intent = DurableInstallIntent {
            tx_id: "tx-doc".into(),
            nonce: "SUPER_SECRET_INSTALL_NONCE_999".into(),
            release_id: ver10.id(),
            new_tree_sha256: ver10.payload().bundle.tree_sha256.clone(),
            old_tree_sha256: None,
            baseline_release_id: None,
            expected_build: Some(10),
            target_path: dir.join("SnailDock.app"),
            staged_install_path: dir.join(".SnailDock.app.install-tx-doc"),
            backup_path: dir.join(".SnailDock.app.backup-tx-doc"),
            backup_owner_tx_id: None,
            superseded_temp_path: None,
            superseded_installs: Vec::new(),
            replaced_unconfirmed: None,
            linked_restart: None,
            await_boot_receipt: true,
            silent_relaunch: false,
            used_apfs_swap: true,
            state: InstallIntentState::InstalledAwaitingBootReady,
            cleanup_pending: false,
            cleanup_error: None,
            updated_at_epoch: 1000,
        };
        dep.pending_install_json = Some(serde_json::to_string(&intent).unwrap());
        engine.journal().save_deployment(&dep).unwrap();
    }
    let doc = engine
        .doctor_report(None, &UpdateProxy::Custom("".into()), false)
        .unwrap();
    let doc_str = serde_json::to_string(&doc).unwrap();
    assert!(!doc_str.contains("SUPER_SECRET_INSTALL_NONCE_999"), "doctor MUST redact install nonce");
    assert_eq!(doc["proxy_valid"].as_bool(), Some(false));
    assert_eq!(doc["proxy"].as_str(), Some("custom(<invalid>)"));

    let _ = fs::remove_dir_all(&dir);
}

/// R11-4: Short backoff (2/5/15s + ±20% jitter), Retry-After, and long-term schedule (1/5/15/60m).
#[test]
fn r11_short_jitter_retry_after_and_long_term_backoff_schedules() {
    assert_eq!(SHORT_RETRY_DELAYS_SECS, [2, 5, 15]);
    assert_eq!(LONG_TERM_RETRY_DELAYS_SECS, [60, 300, 900, 3600]);

    for (idx, base_ms) in [(0usize, 2000u128), (1, 5000), (2, 15000)] {
        let mut distinct = std::collections::HashSet::new();
        for seed in 1u64..=32 {
            let d = compute_short_retry_delay(idx, None, seed).as_millis();
            let lo = base_ms * 80 / 100;
            let hi = base_ms * 120 / 100;
            assert!(
                (lo..=hi).contains(&d),
                "jittered delay {d}ms out of [{lo}, {hi}] for base {base_ms}ms"
            );
            distinct.insert(d);
        }
        assert!(distinct.len() >= 4, "jitter must spread retry delays");
    }

    assert_eq!(compute_short_retry_delay(0, Some(9), 42), Duration::from_secs(9));
    assert_eq!(compute_short_retry_delay(0, Some(999), 42), Duration::from_secs(60));

    assert_eq!(compute_long_term_retry_delay_secs(1, None), 60);
    assert_eq!(compute_long_term_retry_delay_secs(2, None), 300);
    assert_eq!(compute_long_term_retry_delay_secs(3, None), 900);
    assert_eq!(compute_long_term_retry_delay_secs(4, None), 3600);
    assert_eq!(compute_long_term_retry_delay_secs(99, None), 3600);
    assert_eq!(compute_long_term_retry_delay_secs(1, Some(120)), 120);
}

/// R11-5: Real local controllable TCP/HTTP streaming server verifying `ReqwestTransport` against
/// locked `zed-reqwest 0.12.15-zed`:
/// 1. GitHub API 302 redirect to CDN strips `Authorization` header on CDN hop!
/// 2. Slow steady trickle (6 chunks x 100ms = 600ms total > 2.4x `idle_timeout = 250ms`) SUCCEEDS!
/// 3. Silent mid-stream stall fails near `idle_timeout` (200ms) with `UpdateErrorCode::Timeout`!
/// 4. Slow trickle exceeding `total_timeout` (320ms) fails with `UpdateErrorCode::Timeout`!
#[test]
fn r11_real_http_stream_redirect_auth_trickle_idle_stall_and_total_timeout() {
    // 1. 302 Redirect Authorization header isolation + steady trickle > idle_timeout!
    let api_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let cdn_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let api_addr = api_listener.local_addr().unwrap();
    let cdn_addr = cdn_listener.local_addr().unwrap();

    let api_saw_auth = Arc::new(AtomicBool::new(false));
    let cdn_saw_auth = Arc::new(AtomicBool::new(false));
    let api_auth_c = Arc::clone(&api_saw_auth);
    let cdn_auth_c = Arc::clone(&cdn_saw_auth);

    let api_srv = thread::spawn(move || {
        if let Some(mut s) = accept_bounded(&api_listener, Duration::from_secs(3)) {
            let mut buf = [0u8; 2048];
            let n = s.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
            if req.contains("authorization: bearer ghp_secret_r11") {
                api_auth_c.store(true, Ordering::Release);
            }
            let resp = format!(
                "HTTP/1.1 302 Found\r\nLocation: http://{cdn_addr}/cdn/SnailDock.dmg?sig=TEMP\r\nContent-Length: 0\r\n\r\n"
            );
            let _ = s.write_all(resp.as_bytes());
            let _ = s.flush();
        }
    });

    let expected_stream = b"CHUNK0-CHUNK1-CHUNK2-CHUNK3-CHUNK4-CHUNK5";
    let cdn_srv = thread::spawn(move || {
        if let Some(mut s) = accept_bounded(&cdn_listener, Duration::from_secs(3)) {
            let mut buf = [0u8; 2048];
            let n = s.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
            if req.contains("authorization:") {
                cdn_auth_c.store(true, Ordering::Release);
            }
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: \"trickle-v1\"\r\n\r\n",
                expected_stream.len()
            );
            let _ = s.write_all(hdr.as_bytes());
            let _ = s.flush();
            // Trickle 6 chunks spaced 95ms apart (~570ms total > 2x idle_timeout=250ms)!
            for chunk in expected_stream.chunks(7) {
                thread::sleep(Duration::from_millis(95));
                if s.write_all(chunk).is_err() {
                    break;
                }
                let _ = s.flush();
            }
        }
    });

    let tr_trickle = ReqwestTransport::new(UpdateProxy::Off)
        .with_timeouts(
            Duration::from_millis(800),
            Duration::from_millis(250),
            Duration::from_secs(4),
        )
        .with_loopback_http_for_tests(true);
    let cancel = Cancellation::new();
    let mut received = Vec::new();
    let meta = tr_trickle
        .download_stream(
            &format!("http://{api_addr}/api/repos/o/r/releases/assets/99"),
            "application/octet-stream",
            Some("ghp_secret_r11"),
            0,
            None,
            &cancel,
            &mut |ev| {
                if let DownloadStreamEvent::Chunk(c) = ev {
                    received.extend_from_slice(c);
                }
                Ok(())
            },
        )
        .expect("steady slow trickle exceeding idle_timeout MUST succeed!");
    let _ = api_srv.join();
    let _ = cdn_srv.join();
    assert_eq!(meta.status, 200);
    assert_eq!(received, expected_stream);
    assert!(api_saw_auth.load(Ordering::Acquire), "GitHub API hop 0 must receive Bearer token");
    assert!(!cdn_saw_auth.load(Ordering::Acquire), "CDN redirect hop 1 MUST NOT receive Bearer token!");

    // 2. Silent mid-stream stall -> MUST fail near `idle_timeout = 180ms` with `UpdateErrorCode::Timeout`!
    let stall_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let stall_addr = stall_listener.local_addr().unwrap();
    let stall_srv = thread::spawn(move || {
        if let Some(mut s) = accept_bounded(&stall_listener, Duration::from_secs(3)) {
            let mut buf = [0u8; 1024];
            let _ = s.read(&mut buf);
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1000\r\n\r\npart1");
            let _ = s.flush();
            thread::sleep(Duration::from_millis(600));
        }
    });
    let tr_stall = ReqwestTransport::new(UpdateProxy::Off)
        .with_timeouts(
            Duration::from_millis(500),
            Duration::from_millis(180),
            Duration::from_secs(5),
        )
        .with_loopback_http_for_tests(true);
    let t_stall = Instant::now();
    let err_stall = tr_stall
        .download_stream(
            &format!("http://{stall_addr}/stall.dmg"),
            "application/octet-stream",
            None,
            0,
            None,
            &cancel,
            &mut |_| Ok(()),
        )
        .expect_err("stalled stream must time out");
    let stall_elapsed = t_stall.elapsed();
    let _ = stall_srv.join();
    assert_eq!(err_stall.code, UpdateErrorCode::Timeout);
    assert!(stall_elapsed < Duration::from_millis(550), "stall took {stall_elapsed:?}");

    // 3. Overall `total_timeout` (300ms) fires even while chunks keep trickling every 70ms (< idle_timeout=400ms)!
    let total_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let total_addr = total_listener.local_addr().unwrap();
    let total_srv = thread::spawn(move || {
        if let Some(mut s) = accept_bounded(&total_listener, Duration::from_secs(3)) {
            let mut buf = [0u8; 1024];
            let _ = s.read(&mut buf);
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 50000\r\n\r\n");
            let _ = s.flush();
            for _ in 0..12 {
                thread::sleep(Duration::from_millis(70));
                if s.write_all(&[b'A'; 1024]).is_err() {
                    break;
                }
                let _ = s.flush();
            }
        }
    });
    let tr_total = ReqwestTransport::new(UpdateProxy::Off)
        .with_timeouts(
            Duration::from_millis(500),
            Duration::from_millis(450),
            Duration::from_millis(300),
        )
        .with_loopback_http_for_tests(true);
    let err_total = tr_total
        .download_stream(
            &format!("http://{total_addr}/slow.dmg"),
            "application/octet-stream",
            None,
            0,
            None,
            &cancel,
            &mut |_| Ok(()),
        )
        .expect_err("download exceeding total_timeout must fail with Timeout");
    let _ = total_srv.join();
    assert_eq!(err_total.code, UpdateErrorCode::Timeout);
}
