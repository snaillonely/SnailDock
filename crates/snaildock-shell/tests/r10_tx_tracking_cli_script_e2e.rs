//! R10 Comprehensive E2E Verification Suite:
//! - Fake control server: `tx-A` busy -> `tx-B` FullyApplied -> `tx-A` pending (must NOT exit 0 for A!)
//! - Transport error classification: PeerClosed / Timeout / MalformedResponse MUST NOT fall back to offline bootstrap!
//! - Exact CLI exit code matrix per command semantics + offline `status` (`live-not-probed`) + read-only `doctor` + `--stage-only`
//! - `UpgradeCoordinator`: `cancel(wrong_tx)` leaves active `tx-A` untouched, rejects critical phases,
//!   `retry(tx_id)` strictly locks original `target_release_id` (never silently switches candidates),
//!   concurrent multi-window clicks merge into ONE upgrade with ONE stable `tx_id`,
//!   `snapshot_for_tx(tx_a)` never confused by later `tx_b`!
//! - Pre-established Dev trust root immutability (cannot be weakened or redirected by new candidate)
//! - Scripts: `bash -n`, `--offline --notarize`, `--adhoc-dev` restricted to debug, corrupted build counter resilience.

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;
use parking_lot::Mutex;
use snaildock_domain::{
    build_component_release_info, ComponentReleaseInfo, RemoteCursorStyle, RemoteDisplayInfo,
    RemoteMenu, RemoteWindowAction, RemoteWindowDescriptor, ShellControlResponse, UpdateErrorDto,
    UpdateOperation, UpdatePhase, UpdateSnapshotDto,
};
use snaildock_shell::{
    exit_code_for_command_snapshot, CliUpdateCommandKind, OrchestratorConfig, ShellOrchestrator,
    ShellPresenter, UpgradeCoordinator,
};
use snaildock_sys::SharedPixelSurface;
use snaildock_update::{
    compute_bundle_tree_seal, generate_ed25519_keypair, init_or_load_dev_trust_profile,
    init_or_load_local_trust_profile, sha256_file_hex, sign_release_payload, AppleSignaturePolicy, ArchiveSpec, BundleAdapter,
    BundleSpec, BundleVerificationReport, Cancellation, ComponentId, ComponentSpec,
    DownloadProgress, ErrorStage, InstalledBundleCheck, LocalFileSource, ProtocolRange,
    ReleaseCandidate, ReleaseChannel, ReleasePayload, ReleaseSource, TrustRoot, TrustedPublicKey,
    UpdateEngine, UpdateError, UpdateErrorCode, UpdatePolicy, UpdateProxy, UpdateResult,
    ENVELOPE_FORMAT_V1, PRODUCT_NAME, STABLE_BUNDLE_ID, UPDATE_ENGINE_SCHEMA_V1,
};

fn tmp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "sd-r10-{tag}-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple().to_string().get(..8).unwrap_or("0")
    ));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn cli_bin() -> PathBuf {
    snaildock_sys::locate_workspace_binary("snaildock")
}

struct DummyPresenter;

impl ShellPresenter for DummyPresenter {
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

struct R10TestAdapter {
    dmg_map: Mutex<BTreeMap<String, PathBuf>>,
}

impl R10TestAdapter {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            dmg_map: Mutex::new(BTreeMap::new()),
        })
    }
    fn register_dmg(&self, sha: &str, app_dir: PathBuf) {
        self.dmg_map.lock().insert(sha.to_string(), app_dir);
    }
}

fn copy_dir(src: &Path, dst: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dst)?;
    for ent in fs::read_dir(src)? {
        let ent = ent?;
        let dp = dst.join(ent.file_name());
        if ent.file_type()?.is_dir() {
            copy_dir(&ent.path(), &dp)?;
        } else {
            fs::copy(ent.path(), &dp)?;
            fs::set_permissions(&dp, ent.metadata()?.permissions())?;
        }
    }
    Ok(())
}

impl BundleAdapter for R10TestAdapter {
    fn extract_app_from_dmg(
        &self,
        dmg_path: &Path,
        _expected_app_name: &str,
        dest_app_path: &Path,
    ) -> UpdateResult<()> {
        let sha = sha256_file_hex(dmg_path)?;
        let src = self.dmg_map.lock().get(&sha).cloned().ok_or_else(|| {
            UpdateError::new(ErrorStage::Stage, UpdateErrorCode::NotFound, "unknown dmg")
        })?;
        copy_dir(&src, dest_app_path).map_err(|e| {
            UpdateError::with_source(
                ErrorStage::Stage,
                UpdateErrorCode::DiskInstallFailed,
                "copy app",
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
                "tree mismatch",
            ));
        }
        Ok(BundleVerificationReport {
            verified_at_epoch: chrono::Utc::now().timestamp(),
            bundle_id: payload.bundle_id.clone(),
            version: payload.version.clone(),
            build: payload.build,
            team_id: trust.apple_team_id.clone(),
            signature_policy: trust.apple_signature_policy,
            notarization_status: "test_ok".into(),
            tree_seal: seal,
        })
    }

    fn inspect_installed_bundle(
        &self,
        app_path: &Path,
        trust: &TrustRoot,
    ) -> UpdateResult<InstalledBundleCheck> {
        let seal = compute_bundle_tree_seal(app_path)?;
        Ok(InstalledBundleCheck {
            bundle_id: trust.bundle_id.clone(),
            version: "0.2.0".into(),
            build: 1,
            team_id: trust.apple_team_id.clone(),
            tree_seal: seal,
        })
    }

    fn copy_verified_bundle(&self, src_app: &Path, dst_app: &Path) -> UpdateResult<()> {
        copy_dir(src_app, dst_app).map_err(|e| {
            UpdateError::with_source(
                ErrorStage::Install,
                UpdateErrorCode::DiskInstallFailed,
                "copy bundle",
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

fn create_r10_fixture(
    root: &Path,
    adapter: &R10TestAdapter,
    priv_k: &[u8],
    name: &str,
    build: u64,
) -> (PathBuf, PathBuf) {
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
            handoff_read: Some(ProtocolRange(1, 1)),
            handoff_write: Some(1),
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
    fs::write(&dmg_path, format!("DMG-R10-{name}-{build}")).unwrap();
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
        key_id: "r10-key".into(),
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
    let (env, raw_env) = sign_release_payload(priv_k, "r10-key", &payload).unwrap();
    assert_eq!(env.format, ENVELOPE_FORMAT_V1);
    let env_path = root.join(format!("{name}-b{build}.release.json"));
    fs::write(&env_path, raw_env).unwrap();
    (dmg_path, env_path)
}

/// R10 TS-1: Fake control server returns `tx-A` busy, then unrelated `tx-B` `FullyApplied` on
/// global `Status`, while `StatusForTx(tx-A)` stays pending -> CLI `--wait` MUST stay bound to
/// `tx-A` and exit 2 (NEVER exit 0 with `tx-B`!). Also verifies `StatusForTx(tx-A)` completing
/// later DOES exit 0 with `tx-A`!
#[test]
fn r10_cli_wait_for_tx_a_must_not_accept_unrelated_tx_b_success() {
    let dir = tmp_dir("tx-iso");
    let sock = dir.join("ctl.sock");
    let data_dir = dir.join("data");
    fs::create_dir_all(&data_dir).unwrap();
    let dmg = dir.join("dummy.dmg");
    let env_file = dir.join("dummy.release.json");
    fs::write(&dmg, b"dmg").unwrap();
    fs::write(&env_file, b"{}").unwrap();

    let listener = UnixListener::bind(&sock).unwrap();
    let polls = Arc::new(AtomicUsize::new(0));
    let polls_srv = Arc::clone(&polls);
    let finish_tx_a = Arc::new(AtomicBool::new(false));
    let finish_srv = Arc::clone(&finish_tx_a);

    let srv = thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                continue;
            }
            let req: serde_json::Value = serde_json::from_str(line.trim()).unwrap_or_default();
            let req_type = req.get("type").and_then(|v| v.as_str()).unwrap_or("");
            if req_type == "stop_test_server" {
                break;
            }
            let resp = match req_type {
                "update_import_local" => ShellControlResponse::Snapshot {
                    snapshot: UpdateSnapshotDto {
                        seq: 1,
                        live_probed: true,
                        tx_id: Some("tx-A".into()),
                        operation: Some(UpdateOperation::ImportLocal),
                        phase: UpdatePhase::Downloading,
                        result: "in_progress".into(),
                        ..Default::default()
                    },
                },
                "status_for_tx" => {
                    polls_srv.fetch_add(1, Ordering::AcqRel);
                    let qtx = req.get("tx_id").and_then(|v| v.as_str()).unwrap_or("");
                    if qtx == "tx-A" {
                        if finish_srv.load(Ordering::Acquire) {
                            ShellControlResponse::Snapshot {
                                snapshot: UpdateSnapshotDto {
                                    seq: 4,
                                    live_probed: true,
                                    tx_id: Some("tx-A".into()),
                                    operation: Some(UpdateOperation::ImportLocal),
                                    phase: UpdatePhase::FullyApplied,
                                    result: "ok".into(),
                                    ..Default::default()
                                },
                            }
                        } else {
                            ShellControlResponse::Snapshot {
                                snapshot: UpdateSnapshotDto {
                                    seq: 3,
                                    live_probed: true,
                                    tx_id: Some("tx-A".into()),
                                    operation: Some(UpdateOperation::ImportLocal),
                                    phase: UpdatePhase::Downloading,
                                    result: "pending".into(),
                                    ..Default::default()
                                },
                            }
                        }
                    } else {
                        ShellControlResponse::Snapshot {
                            snapshot: UpdateSnapshotDto {
                                seq: 2,
                                live_probed: true,
                                tx_id: Some("tx-B".into()),
                                operation: Some(UpdateOperation::Apply),
                                phase: UpdatePhase::FullyApplied,
                                result: "ok".into(),
                                ..Default::default()
                            },
                        }
                    }
                }
                "status" => ShellControlResponse::Snapshot {
                    snapshot: UpdateSnapshotDto {
                        seq: 2,
                        live_probed: true,
                        tx_id: Some("tx-B".into()),
                        operation: Some(UpdateOperation::Apply),
                        phase: UpdatePhase::FullyApplied,
                        result: "ok".into(),
                        ..Default::default()
                    },
                },
                _ => ShellControlResponse::Error {
                    code: "unexpected".into(),
                    stage: "test".into(),
                    retryable: false,
                    message: format!("unexpected request: {line}"),
                },
            };
            let mut s = stream;
            let _ = s.write_all(&serde_json::to_vec(&resp).unwrap());
            let _ = s.write_all(b"\n");
            let _ = s.flush();
        }
    });

    // Phase 1: tx-A stays pending while tx-B succeeded -> CLI --wait MUST exit 2 with tx-A!
    let out = Command::new(cli_bin())
        .args([
            "update",
            "import-local",
            dmg.to_str().unwrap(),
            env_file.to_str().unwrap(),
            "--shell-ctl-socket",
            sock.to_str().unwrap(),
            "--data-dir",
            data_dir.to_str().unwrap(),
            "--wait",
            "--wait-timeout-secs",
            "1",
            "--json",
        ])
        .output()
        .expect("run snaildock CLI");

    let code = out.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let parsed: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(code, 2, "pending tx-A must exit 2, got {code}; stdout={stdout}");
    assert_eq!(parsed["tx_id"].as_str(), Some("tx-A"));
    assert_eq!(parsed["result"].as_str(), Some("pending_timeout"));
    assert!(polls.load(Ordering::Acquire) >= 1);

    // Phase 2: Now tx-A completes -> CLI --wait exits 0 with tx-A!
    finish_tx_a.store(true, Ordering::Release);
    let out2 = Command::new(cli_bin())
        .args([
            "update",
            "import-local",
            dmg.to_str().unwrap(),
            env_file.to_str().unwrap(),
            "--shell-ctl-socket",
            sock.to_str().unwrap(),
            "--data-dir",
            data_dir.to_str().unwrap(),
            "--wait",
            "--wait-timeout-secs",
            "3",
            "--json",
        ])
        .output()
        .expect("run snaildock CLI #2");
    let code2 = out2.status.code().unwrap_or(-1);
    let stdout2 = String::from_utf8_lossy(&out2.stdout);
    let parsed2: serde_json::Value = serde_json::from_str(stdout2.trim()).unwrap();
    assert_eq!(code2, 0, "completed tx-A must exit 0; stdout={stdout2}");
    assert_eq!(parsed2["tx_id"].as_str(), Some("tx-A"));

    if let Ok(mut s) = std::os::unix::net::UnixStream::connect(&sock) {
        let _ = s.write_all(b"{\"type\":\"stop_test_server\"}\n");
    }
    let _ = srv.join();
    let _ = fs::remove_dir_all(&dir);
}

/// R10 TS-2: Transport errors (PeerClosed / EOF without ACK, Timeout, MalformedResponse) MUST NOT
/// fall back to offline bootstrap! Plus full CLI exit-code matrix & offline status/doctor checks!
#[test]
fn r10_transport_errors_refuse_offline_bootstrap_and_exit_code_matrix() {
    let dir = tmp_dir("transport");
    let data_dir = dir.join("data");
    fs::create_dir_all(&data_dir).unwrap();
    let dmg = dir.join("dummy.dmg");
    let env_file = dir.join("dummy.release.json");
    fs::write(&dmg, b"dmg").unwrap();
    fs::write(&env_file, b"{}").unwrap();

    // 1. PeerClosed (server accepts and immediately closes without ACK) -> exit 1, NO offline bootstrap!
    let sock_eof = dir.join("eof.sock");
    let l_eof = UnixListener::bind(&sock_eof).unwrap();
    let t_eof = thread::spawn(move || {
        if let Ok((stream, _)) = l_eof.accept() {
            let mut r = BufReader::new(stream);
            let mut line = String::new();
            let _ = r.read_line(&mut line);
            // Drop immediately without sending a response!
        }
    });
    let out_eof = Command::new(cli_bin())
        .args([
            "update",
            "import-local",
            dmg.to_str().unwrap(),
            env_file.to_str().unwrap(),
            "--shell-ctl-socket",
            sock_eof.to_str().unwrap(),
            "--data-dir",
            data_dir.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    let _ = t_eof.join();
    assert_eq!(out_eof.status.code(), Some(1));
    let j_eof: serde_json::Value = serde_json::from_slice(&out_eof.stdout).unwrap();
    assert_eq!(j_eof["error"]["code"].as_str(), Some("peer_closed"));
    assert!(
        !data_dir.join("update/state.db").exists(),
        "PeerClosed MUST NOT fall back to offline bootstrap and touch update/state.db!"
    );

    // 2. Malformed JSON response -> exit 1, NO offline bootstrap!
    let sock_bad = dir.join("bad.sock");
    let l_bad = UnixListener::bind(&sock_bad).unwrap();
    let t_bad = thread::spawn(move || {
        if let Ok((mut stream, _)) = l_bad.accept() {
            let mut r = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            let _ = r.read_line(&mut line);
            let _ = stream.write_all(b"NOT_VALID_JSON\n");
            let _ = stream.flush();
        }
    });
    let out_bad = Command::new(cli_bin())
        .args([
            "update",
            "import-local",
            dmg.to_str().unwrap(),
            env_file.to_str().unwrap(),
            "--shell-ctl-socket",
            sock_bad.to_str().unwrap(),
            "--data-dir",
            data_dir.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    let _ = t_bad.join();
    assert_eq!(out_bad.status.code(), Some(1));
    let j_bad: serde_json::Value = serde_json::from_slice(&out_bad.stdout).unwrap();
    assert_eq!(j_bad["error"]["code"].as_str(), Some("malformed_response"));
    assert!(!data_dir.join("update/state.db").exists());

    // 3. Timeout on control socket -> exit 2 (pending timeout), NO offline bootstrap!
    let sock_to = dir.join("to.sock");
    let l_to = UnixListener::bind(&sock_to).unwrap();
    let t_to = thread::spawn(move || {
        if let Ok((_stream, _)) = l_to.accept() {
            thread::sleep(Duration::from_millis(1600));
        }
    });
    let out_to = Command::new(cli_bin())
        .args([
            "update",
            "import-local",
            dmg.to_str().unwrap(),
            env_file.to_str().unwrap(),
            "--shell-ctl-socket",
            sock_to.to_str().unwrap(),
            "--data-dir",
            data_dir.to_str().unwrap(),
            "--wait",
            "--wait-timeout-secs",
            "1",
            "--json",
        ])
        .output()
        .unwrap();
    let _ = t_to.join();
    assert_eq!(
        out_to.status.code(),
        Some(2),
        "control timeout MUST exit 2 (pending), not fall back to offline bootstrap: {}",
        String::from_utf8_lossy(&out_to.stdout)
    );
    let j_to: serde_json::Value = serde_json::from_slice(&out_to.stdout).unwrap();
    assert_eq!(j_to["error"]["code"].as_str(), Some("timeout"));
    assert!(!data_dir.join("update/state.db").exists());

    // 4. Offline `status` shows `live_probed=false (live-not-probed)` and exits 0;
    //    offline `doctor` runs read-only and exits 0!
    let offline_sock = dir.join("missing.sock");
    let st_out = Command::new(cli_bin())
        .args([
            "update",
            "status",
            "--shell-ctl-socket",
            offline_sock.to_str().unwrap(),
            "--data-dir",
            data_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(st_out.status.code(), Some(0));
    let st_txt = String::from_utf8_lossy(&st_out.stdout);
    assert!(
        st_txt.contains("live_probed=false (live-not-probed)"),
        "offline status must clearly indicate live-not-probed: {st_txt}"
    );

    let doc_out = Command::new(cli_bin())
        .args([
            "update",
            "doctor",
            "--shell-ctl-socket",
            offline_sock.to_str().unwrap(),
            "--data-dir",
            data_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(doc_out.status.code(), Some(0));
    let doc_json: serde_json::Value = serde_json::from_slice(&doc_out.stdout).unwrap();
    assert_eq!(doc_json["live_probed"].as_bool(), Some(false));

    // 5. Complete command exit-code matrix check (R10):
    let mk = |phase: UpdatePhase, result: &str, bundle_pend: bool, shell_rest: bool, part: bool, err: bool| {
        UpdateSnapshotDto {
            phase,
            result: result.into(),
            bundle_sync_pending: bundle_pend,
            shell_restart_required: shell_rest,
            partial_compatible: part,
            error: err.then(|| UpdateErrorDto {
                code: "err".into(),
                stage: "test".into(),
                retryable: false,
                display_message: "boom".into(),
            }),
            ..Default::default()
        }
    };
    let imp = CliUpdateCommandKind::ImportLocal { stage_only: false };
    let imp_stage = CliUpdateCommandKind::ImportLocal { stage_only: true };
    assert_eq!(exit_code_for_command_snapshot(&mk(UpdatePhase::FullyApplied, "ok", false, false, false, false), imp), 0);
    assert_eq!(exit_code_for_command_snapshot(&mk(UpdatePhase::Ready, "ready", false, false, false, false), imp), 2, "non-stage-only import-local Ready MUST return 2, NOT 0!");
    assert_eq!(exit_code_for_command_snapshot(&mk(UpdatePhase::Ready, "staged", false, false, false, false), imp_stage), 0);
    assert_eq!(exit_code_for_command_snapshot(&mk(UpdatePhase::WaitingSafe, "deferred", false, false, false, false), imp), 2);
    assert_eq!(exit_code_for_command_snapshot(&mk(UpdatePhase::RuntimeCommitted, "runtime_committed", true, false, false, true), imp), 2);
    assert_eq!(exit_code_for_command_snapshot(&mk(UpdatePhase::AwaitingShellRestart, "awaiting_shell_restart", false, true, false, false), imp), 2);
    assert_eq!(exit_code_for_command_snapshot(&mk(UpdatePhase::PartialCompatible, "partial_compatible", false, false, true, false), imp), 2);
    assert_eq!(exit_code_for_command_snapshot(&mk(UpdatePhase::Downloading, "pending_timeout", false, false, false, false), imp), 2);
    assert_eq!(exit_code_for_command_snapshot(&mk(UpdatePhase::RecoveryRequired, "recovery_required", false, false, false, true), imp), 1);
    assert_eq!(exit_code_for_command_snapshot(&mk(UpdatePhase::Ready, "rolled_back", false, false, false, true), imp), 1);
    assert_eq!(exit_code_for_command_snapshot(&mk(UpdatePhase::Idle, "already_latest", false, false, false, false), CliUpdateCommandKind::Apply), 0);
    assert_eq!(exit_code_for_command_snapshot(&mk(UpdatePhase::Idle, "available", false, false, false, false), CliUpdateCommandKind::Check), 0);
    assert_eq!(exit_code_for_command_snapshot(&mk(UpdatePhase::RecoveryRequired, "recovery_required", false, false, false, true), CliUpdateCommandKind::Status), 0);

    let _ = fs::remove_dir_all(&dir);
}

/// R10 TS-3: `UpgradeCoordinator` transaction tracking:
/// - `cancel(wrong_tx)` does NOT affect active `tx-A`; `cancel(active_tx)` cancels cleanly!
/// - `cancel()` during non-cancellable phase fails with `BusySafePoint`!
/// - Concurrent duplicate `prepare_sync` calls (multi-window clicks) merge into ONE tx_id & 1 fetch!
/// - `retry_sync(tx_id)` strictly locks original `target_release_id` (NEVER silently switches to newer candidate B)!
/// - `snapshot_for_tx(tx_a)` stays bound to `tx_a` even after a later `tx_b` completes!
#[test]
fn r10_coordinator_cancel_wrong_tx_retry_target_lock_and_multiwindow_dedupe() {
    struct GatedSource {
        local: LocalFileSource,
        discover_calls: Arc<AtomicUsize>,
        fetch_calls: Arc<AtomicUsize>,
        entered_fetch: Arc<AtomicBool>,
        release_fetch: Arc<AtomicBool>,
    }

    impl ReleaseSource for GatedSource {
        fn label(&self) -> &str {
            "r10_gated_source"
        }
        fn discover(
            &self,
            trust: &TrustRoot,
            cancel: &Cancellation,
        ) -> UpdateResult<Option<ReleaseCandidate>> {
            self.discover_calls.fetch_add(1, Ordering::AcqRel);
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
            self.fetch_calls.fetch_add(1, Ordering::AcqRel);
            self.entered_fetch.store(true, Ordering::Release);
            let dl = Instant::now() + Duration::from_secs(4);
            while !self.release_fetch.load(Ordering::Acquire) && Instant::now() < dl {
                if cancel.is_cancelled() {
                    return Err(UpdateError::new(
                        ErrorStage::Download,
                        UpdateErrorCode::Cancelled,
                        "download cancelled cleanly",
                    ));
                }
                thread::sleep(Duration::from_millis(10));
            }
            self.local
                .fetch_archive(candidate, downloads_dir, packages_dir, cancel, on_progress)
        }
    }

    let dir = tmp_dir("coord-tx");
    let data_dir = dir.join("data");
    fs::create_dir_all(&data_dir).unwrap();
    let (priv_k, pub_k) = generate_ed25519_keypair().unwrap();
    let trust = TrustRoot {
        channel: ReleaseChannel::Stable,
        bundle_id: STABLE_BUNDLE_ID.into(),
        trusted_keys: vec![TrustedPublicKey {
            key_id: "r10-key".into(),
            public_key_bytes: pub_k,
            public_key_hex: String::new(),
        }],
        apple_team_id: Some("TEAM123456".into()),
        apple_signature_policy: AppleSignaturePolicy::IsolatedDevAdHoc,
        github_repo: "owner/repo".into(),
    };
    let adapter = R10TestAdapter::new();
    let (dmg_a, env_a) = create_r10_fixture(&dir, &adapter, &priv_k, "rel-a", 10);
    let (dmg_b, env_b) = create_r10_fixture(&dir, &adapter, &priv_k, "rel-b", 20);

    let discover_calls = Arc::new(AtomicUsize::new(0));
    let fetch_calls = Arc::new(AtomicUsize::new(0));
    let entered_fetch = Arc::new(AtomicBool::new(false));
    let release_fetch = Arc::new(AtomicBool::new(false));
    let gated = Arc::new(GatedSource {
        local: LocalFileSource::new(&dmg_a, &env_a),
        discover_calls: Arc::clone(&discover_calls),
        fetch_calls: Arc::clone(&fetch_calls),
        entered_fetch: Arc::clone(&entered_fetch),
        release_fetch: Arc::clone(&release_fetch),
    });

    let engine = Arc::new(UpdateEngine::open(&data_dir, trust, adapter).unwrap());
    let orch = ShellOrchestrator::new(
        OrchestratorConfig {
            data_dir: data_dir.clone(),
            shell_version: "0.2.0".into(),
            shell_build: 1,
            prefer_iosurface: false,
            ..Default::default()
        },
        Arc::new(DummyPresenter),
    );
    let coord = UpgradeCoordinator::new_with_source(
        Arc::clone(&engine),
        orch,
        UpdatePolicy::default(),
        UpdateProxy::default(),
        Some(gated),
    );

    // 1. Start prepare on thread 1 (pauses inside gated fetch_archive).
    let c1 = coord.clone();
    let h1 = thread::spawn(move || c1.prepare_sync());
    let dl = Instant::now() + Duration::from_secs(3);
    while !entered_fetch.load(Ordering::Acquire) && Instant::now() < dl {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(entered_fetch.load(Ordering::Acquire));

    let active_snap = coord.snapshot();
    let tx_a = active_snap.tx_id.clone().expect("active prepare must have tx_id");

    // 2. Concurrent multi-window GPUI click AND duplicate CLI control request merge into the SAME
    //    in-flight `tx_id` without spawning duplicate fetches!
    coord.dispatch_worker_action_async(snaildock_domain::WorkerUpdateAction::Apply);
    coord.dispatch_worker_action_async(snaildock_domain::WorkerUpdateAction::Prepare);
    let dedup_resp = coord.handle_control_request(snaildock_domain::ShellControlRequest::UpdatePrepare);
    let ShellControlResponse::Snapshot { snapshot: dedup_snap } = dedup_resp else {
        panic!("expected deduplicated Snapshot, got {dedup_resp:?}");
    };
    assert_eq!(dedup_snap.tx_id.as_deref(), Some(tx_a.as_str()));
    assert_eq!(fetch_calls.load(Ordering::Acquire), 1);

    // 3. `cancel(Some("tx-WRONG"))` MUST BE REJECTED and MUST NOT cancel active `tx-A`!
    let wrong_cancel = coord
        .cancel(Some("tx-WRONG"))
        .expect_err("cancel with wrong tx_id MUST fail");
    assert_eq!(wrong_cancel.code, UpdateErrorCode::NotFound);
    assert_eq!(coord.snapshot().phase, UpdatePhase::Downloading);

    // 4. `cancel(Some(tx_a))` cancels `tx-A` cleanly!
    coord.cancel(Some(&tx_a)).expect("cancel matching active tx_a must succeed");
    let res1 = h1.join().unwrap().expect_err("cancelled prepare must return Cancelled");
    assert_eq!(res1.code, UpdateErrorCode::Cancelled);

    // 5. After `tx-A` is cancelled (not in cancellable phase), `cancel(None)` MUST fail with BusySafePoint!
    let idle_cancel = coord.cancel(None).expect_err("cancel when idle must fail");
    assert_eq!(idle_cancel.code, UpdateErrorCode::BusySafePoint);

    // 6. Stage candidate A (via import-local stage_only) and then stage candidate B; delete A's slot
    //    and confirm `retry_sync(tx_of_A)` REFUSES to silently switch to candidate B!
    let snap_stage_a = coord.import_local_sync(&dmg_a, &env_a, true, false).unwrap();
    let tx_stage_a = snap_stage_a.tx_id.clone().unwrap();
    let rid_a = snaildock_update::ReleaseId::from_hex(
        &snap_stage_a.staged_release.as_ref().unwrap().release_id,
    )
    .unwrap();
    let snap_stage_b = coord.import_local_sync(&dmg_b, &env_b, true, false).unwrap();
    let tx_stage_b = snap_stage_b.tx_id.clone().unwrap();
    assert_ne!(tx_stage_a, tx_stage_b);

    // `snapshot_for_tx(tx_a)` (cancelled earlier) STILL reports `tx-A`'s cancelled state even after tx_stage_b succeeded!
    let old_a_snap = coord.snapshot_for_tx(&tx_a).unwrap();
    assert_eq!(old_a_snap.tx_id.as_deref(), Some(tx_a.as_str()));
    assert_eq!(old_a_snap.result, "cancelled");

    // Remove A's slot on disk while B is verified and staged -> `retry_sync(&tx_stage_a)` MUST FAIL
    // instead of silently applying candidate B!
    fs::remove_dir_all(engine.store().release_dir(rid_a)).unwrap();
    let retry_err = coord
        .retry_sync(&tx_stage_a)
        .expect_err("retry(tx_A) MUST NOT silently switch to candidate B when A is missing!");
    assert!(
        retry_err.message.contains("refusing to switch candidates"),
        "expected explicit refusal to switch candidates, got: {retry_err}"
    );

    let _ = fs::remove_dir_all(&dir);
}

/// R10 TS-4: Pre-established dev trust root MUST NOT be overwritten, weakened, or redirected!
#[test]
fn r10_existing_dev_trust_must_not_be_overwritten_or_weakened() {
    let dir = tmp_dir("trust-immut");
    let dev_data = dir.join("SnailDockDev");
    let (prof1, _) = init_or_load_dev_trust_profile(
        &dev_data,
        Some("com.isnailbook.snaildock.dev"),
        Some("TEAMSTRICT1".into()),
        AppleSignaturePolicy::DeveloperIdNotarized,
    )
    .unwrap();
    assert_eq!(
        prof1.apple_signature_policy,
        AppleSignaturePolicy::DeveloperIdNotarized
    );

    // 1. Weakening policy via library call MUST fail and leave profile.json byte-for-byte intact!
    let before_bytes = fs::read(dev_data.join("dev-trust/profile.json")).unwrap();
    let res = init_or_load_dev_trust_profile(
        &dev_data,
        Some("com.isnailbook.snaildock.dev"),
        None,
        AppleSignaturePolicy::IsolatedDevAdHoc,
    );
    assert!(res.is_err());
    assert_eq!(
        before_bytes,
        fs::read(dev_data.join("dev-trust/profile.json")).unwrap()
    );

    // 2. CLI `release init-dev-trust` sets target_app ONCE on bootstrap, and REJECTS changing it later!
    let dev_data2 = dir.join("SnailDockDev2");
    let app1 = dir.join("SnailDock Dev.app");
    let app2 = dir.join("Hijacked.app");
    let init1 = Command::new(cli_bin())
        .args([
            "release",
            "init-dev-trust",
            "--data-dir",
            dev_data2.to_str().unwrap(),
            "--bundle-id",
            "com.isnailbook.snaildock.dev",
            "--target-app",
            app1.to_str().unwrap(),
            "--allow-adhoc-dev",
        ])
        .output()
        .unwrap();
    assert!(init1.status.success(), "first bootstrap init must succeed");
    let init2 = Command::new(cli_bin())
        .args([
            "release",
            "init-dev-trust",
            "--data-dir",
            dev_data2.to_str().unwrap(),
            "--bundle-id",
            "com.isnailbook.snaildock.dev",
            "--target-app",
            app2.to_str().unwrap(),
            "--allow-adhoc-dev",
        ])
        .output()
        .unwrap();
    assert!(
        !init2.status.success(),
        "overwriting pre-established target_app MUST be rejected!"
    );

    let _ = fs::remove_dir_all(&dir);
}

/// R10 TS-5: Script syntax (`bash -n`) and isolated guard-rail contract verification:
/// - `--offline --notarize` rejected
/// - legacy `--force-fullscreen` / `--skip-signature` / `--target` rejected
/// - `bundle_macos_app.sh release --channel dev --adhoc-dev` and `stable --adhoc-dev` rejected
/// - corrupted `build_counter.txt` recovers monotonic build from `state.db` instead of resetting to 1!
#[test]
fn r10_scripts_syntax_guard_rails_and_corrupted_counter_resilience() {
    let root = repo_root();
    let hot = root.join("scripts/hot_upgrade_macos.sh");
    let bundle = root.join("scripts/bundle_macos_app.sh");
    let bump = root.join("scripts/bump_patch_version.sh");

    // 1. bash -n across all scripts
    let syn = Command::new("bash")
        .arg("-n")
        .arg(&hot)
        .arg(&bundle)
        .arg(&bump)
        .output()
        .unwrap();
    assert!(
        syn.status.success(),
        "bash -n failed: {}",
        String::from_utf8_lossy(&syn.stderr)
    );

    // 2. --offline + --notarize MUST error out!
    let r_off_not = Command::new("bash")
        .arg(&hot)
        .args(["release", "--offline", "--notarize"])
        .output()
        .unwrap();
    assert_eq!(r_off_not.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&r_off_not.stderr).contains("--offline"));

    // 3. Legacy unsupported options MUST error out!
    for legacy in ["--force-fullscreen", "--skip-signature", "--target"] {
        let r = Command::new("bash").arg(&hot).arg(legacy).output().unwrap();
        assert_eq!(r.status.code(), Some(1), "legacy flag {legacy} must fail");
    }

    // 4. Ad-hoc signing MUST be rejected on `release` dev AND on `stable`!
    let r_rel_adhoc = Command::new("bash")
        .arg(&bundle)
        .args(["release", "--channel", "dev", "--adhoc-dev"])
        .output()
        .unwrap();
    assert_eq!(r_rel_adhoc.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&r_rel_adhoc.stderr).contains("debug"),
        "expected debug-only adhoc error: {}",
        String::from_utf8_lossy(&r_rel_adhoc.stderr)
    );

    let r_stable_adhoc = Command::new("bash")
        .arg(&bundle)
        .args(["debug", "--channel", "stable", "--adhoc-dev"])
        .output()
        .unwrap();
    assert_eq!(r_stable_adhoc.status.code(), Some(1));

    // 5. `hot_upgrade_macos.sh release --offline` (without Developer ID) MUST reject ad-hoc fallback!
    let fake_home = tmp_dir("script-home");
    let r_hot_rel = Command::new("bash")
        .arg(&hot)
        .args(["release", "--offline", "--profile", "r10test"])
        .env("HOME", &fake_home)
        .env_remove("APPLE_SIGN_IDENTITY")
        .output()
        .unwrap();
    assert_eq!(r_hot_rel.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&r_hot_rel.stderr).contains("Developer ID"),
        "release profile without Developer ID must fail closed: {}",
        String::from_utf8_lossy(&r_hot_rel.stderr)
    );

    // 6. Verify corrupted `build_counter.txt` + `state.db` high_water_build=42 allocates 43 (NEVER 1)!
    let dev_data = fake_home.join("Library/Application Support/SnailDockDev-r10corrupt");
    fs::create_dir_all(dev_data.join("dev-trust")).unwrap();
    fs::write(dev_data.join("dev-trust/build_counter.txt"), "CORRUPTED_GARBAGE!!!\n").unwrap();
    let (_, pub_k) = generate_ed25519_keypair().unwrap();
    let trust = TrustRoot {
        channel: ReleaseChannel::Dev,
        bundle_id: "com.isnailbook.snaildock.dev.r10corrupt".into(),
        trusted_keys: vec![TrustedPublicKey {
            key_id: "k".into(),
            public_key_bytes: pub_k,
            public_key_hex: String::new(),
        }],
        apple_team_id: None,
        apple_signature_policy: AppleSignaturePolicy::IsolatedDevAdHoc,
        github_repo: "owner/repo".into(),
    };
    let engine = UpdateEngine::open(&dev_data, trust, R10TestAdapter::new()).unwrap();
    let mut dep = engine.journal().load_deployment().unwrap();
    dep.high_water_build = 42;
    engine.journal().save_deployment(&dep).unwrap();
    drop(engine);

    // Trigger counter allocation inside hot_upgrade_macos.sh (fails fast at signing step AFTER counter allocation!)
    let _ = Command::new("bash")
        .arg(&hot)
        .args(["release", "--offline", "--profile", "r10corrupt"])
        .env("HOME", &fake_home)
        .env_remove("APPLE_SIGN_IDENTITY")
        .output()
        .unwrap();
    let new_counter = fs::read_to_string(dev_data.join("dev-trust/build_counter.txt"))
        .unwrap()
        .trim()
        .parse::<u64>()
        .unwrap();
    assert_eq!(
        new_counter, 43,
        "corrupted build_counter.txt MUST recover monotonic high_water_build(42)+1=43, NEVER roll back to 1!"
    );
    assert!(dev_data.join("dev-trust/build_counter.txt.corrupt").is_file());

    // 7. Regression: `release` profile with Developer ID in Keychain and WITHOUT `--notarize`
    //    leaves `SIGN_MODE_FLAGS=()` empty; under macOS `/bin/bash` 3.2 `set -u`, `hot_upgrade_macos.sh`
    //    MUST NOT abort with `SIGN_MODE_FLAGS[@]: unbound variable` before reaching `bundle_macos_app.sh`!
    let dev_local_data = fake_home.join("Library/Application Support/SnailDockDev-r10devid");
    let (_, _pub_dev_id) = init_or_load_dev_trust_profile(
        &dev_local_data,
        Some("com.isnailbook.snaildock.dev.r10devid"),
        None,
        AppleSignaturePolicy::DeveloperIdLocal,
    )
    .unwrap();
    let stub_bin = fake_home.join("stub-bin");
    fs::create_dir_all(&stub_bin).unwrap();
    let stub_cargo = stub_bin.join("cargo");
    fs::write(&stub_cargo, "#!/bin/sh\nexit 0\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&stub_cargo, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let path_with_stub = format!(
        "{}:{}",
        stub_bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let r_dev_id = Command::new("/bin/bash")
        .arg(&hot)
        .args(["release", "--profile", "r10devid"])
        .env("HOME", &fake_home)
        .env("PATH", &path_with_stub)
        .env("CARGO_TARGET_DIR", fake_home.join("empty-target"))
        .env(
            "APPLE_SIGN_IDENTITY",
            "Developer ID Application: SYNTH_R10_DEV (SYNTH12345)",
        )
        .output()
        .unwrap();
    let dev_id_combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&r_dev_id.stdout),
        String::from_utf8_lossy(&r_dev_id.stderr)
    );
    assert!(
        !dev_id_combined.contains("unbound variable"),
        "hot_upgrade_macos.sh hit Bash 3.2 nounset unbound variable on empty SIGN_MODE_FLAGS: {dev_id_combined}"
    );
    assert!(
        dev_id_combined.contains("[hot-upgrade] Packaging & verifying immutable local candidate"),
        "expected hot_upgrade_macos.sh to enter bundle_macos_app.sh packaging stage: {dev_id_combined}"
    );

    // 8. Default `hot_upgrade_macos.sh` (NO `--profile`) directly targets `SnailDock.app`
    //    (`com.isnailbook.snaildock`, `local-trust`) instead of creating `SnailDock Dev`!
    let direct_data = fake_home.join("Library/Application Support/SnailDock");
    let direct_target = fake_home.join("Applications/SnailDock.app");
    let (_, _) = init_or_load_local_trust_profile(
        &direct_data,
        Some("SYNTH12345".into()),
        AppleSignaturePolicy::DeveloperIdLocal,
    )
    .unwrap();
    let r_direct = Command::new("/bin/bash")
        .arg(&hot)
        .args(["release"])
        .env("HOME", &fake_home)
        .env("PATH", &path_with_stub)
        .env("CARGO_TARGET_DIR", fake_home.join("empty-target"))
        .env("SNAILDOCK_DATA_DIR", &direct_data)
        .env("SNAILDOCK_TARGET_APP", &direct_target)
        .env(
            "APPLE_SIGN_IDENTITY",
            "Developer ID Application: SYNTH_R10_DEV (SYNTH12345)",
        )
        .output()
        .unwrap();
    let direct_combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&r_direct.stdout),
        String::from_utf8_lossy(&r_direct.stderr)
    );
    assert!(
        direct_combined.contains("target=~/Applications/SnailDock.app"),
        "default hot_upgrade_macos.sh must target SnailDock.app directly: {direct_combined}"
    );
    assert!(
        direct_combined.contains("[hot-upgrade] Packaging & verifying immutable local candidate"),
        "default hot_upgrade_macos.sh must enter packaging stage for SnailDock.app: {direct_combined}"
    );

    let _ = fs::remove_dir_all(&fake_home);
}
