use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use snaildock_domain::{
    CoredMediaColors, CoredMediaMode, CoredRequest, CoredResponse, CtlCommand, CtlRequest,
    HookEnvelope,
};
use snaildock_runtime::CoredClient;

const BIN: &str = env!("CARGO_BIN_EXE_snaildock-cored");

struct CoredHarness {
    child: Child,
    dir: PathBuf,
    rpc_sock: PathBuf,
    hook_sock: PathBuf,
    ctl_sock: PathBuf,
}

impl CoredHarness {
    fn start(tag: &str) -> Self {
        let dir = PathBuf::from(format!("/tmp/snaildock-cored-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let rpc_sock = dir.join("cored.sock");
        let hook_sock = dir.join("hook.sock");
        let ctl_sock = dir.join("ctl.sock");
        let child = Command::new(BIN)
            .args(["--data-dir"])
            .arg(&dir)
            .args(["--socket"])
            .arg(&rpc_sock)
            .args(["--hook-socket"])
            .arg(&hook_sock)
            .args(["--ctl-socket"])
            .arg(&ctl_sock)
            .env("SNAILDOCK_DATA_DIR", &dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn snaildock-cored");
        let dl = Instant::now() + Duration::from_secs(5);
        while Instant::now() < dl {
            if UnixStream::connect(&rpc_sock).is_ok()
                && UnixStream::connect(&hook_sock).is_ok()
                && UnixStream::connect(&ctl_sock).is_ok()
            {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(UnixStream::connect(&rpc_sock).is_ok(), "cored failed to bind");
        Self {
            child,
            dir,
            rpc_sock,
            hook_sock,
            ctl_sock,
        }
    }
}

impl Drop for CoredHarness {
    fn drop(&mut self) {
        let client = CoredClient::new(self.rpc_sock.clone());
        // Query live PID first so post-`blue_green_upgrade` v2 daemons (which detach via setsid
        // with a different PID from `self.child`) are always shut down and reaped even on panic.
        let live_pid = client.ping().ok().map(|(pid, _, _, _)| pid);
        let _ = client.shutdown();
        if let Some(pid) = live_pid.filter(|&p| p > 1 && p != std::process::id()) {
            let dl = Instant::now() + Duration::from_secs(2);
            while snaildock_sys::is_pid_alive(pid) && Instant::now() < dl {
                thread::sleep(Duration::from_millis(20));
            }
            #[cfg(unix)]
            if snaildock_sys::is_pid_alive(pid) {
                unsafe { libc::kill(pid as i32, libc::SIGTERM) };
                let dl2 = Instant::now() + Duration::from_millis(500);
                while snaildock_sys::is_pid_alive(pid) && Instant::now() < dl2 {
                    thread::sleep(Duration::from_millis(20));
                }
                if snaildock_sys::is_pid_alive(pid) {
                    unsafe { libc::kill(pid as i32, libc::SIGKILL) };
                }
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn http_get_body(port: u16, path: &str) -> Result<String, String> {
    let mut s = TcpStream::connect(("127.0.0.1", port)).map_err(|e| e.to_string())?;
    let _ = s.set_read_timeout(Some(Duration::from_secs(3)));
    let req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    s.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
    let mut resp = String::new();
    s.read_to_string(&mut resp).map_err(|e| e.to_string())?;
    Ok(resp)
}

#[test]
fn cored_fencing_token_and_blue_green_scm_rights_upgrade_zero_drop() {
    let h = CoredHarness::start("bg-scm");
    let c = CoredClient::new(h.rpc_sock.clone());

    // 1. Fencing token verification: Shadow (gen=0) reads OK, writes REJECTED.
    let (v1_pid, init_gen, v1_media_port, _) = c.ping().unwrap();
    assert_eq!(v1_pid, h.child.id());
    assert!(init_gen >= 1);
    assert!(c.persist_workspace("{\"shadow\":true}".into()).is_err());

    // Claim active generation for worker v1
    let gen1 = c.claim_active_generation(1001).unwrap();
    assert!(gen1 > init_gen);
    c.persist_workspace("{\"worker\":\"v1\"}".into()).unwrap();

    // Grant a media preview URL backed by cored's persistent HostedMediaServer
    let asset = h.dir.join("preview.txt");
    fs::write(&asset, b"LIVE_MEDIA_SURVIVES_CORED_UPGRADE").unwrap();
    let colors = CoredMediaColors {
        bg: 0x10131a,
        fg: 0xeef2fa,
        card_bg: 0x181c26,
        accent: 0x4f9cff,
        muted: 0x8e98ad,
    };
    let (media_url, media_port) = match c
        .call(&snaildock_domain::CoredRequest::GrantMediaPreview {
            generation_id: c.generation_id(),
            window_id: 77,
            project_root: None,
            file_path: asset.to_string_lossy().into_owned(),
            mode: CoredMediaMode::RawDocument,
            colors,
        })
        .unwrap()
    {
        snaildock_domain::CoredResponse::MediaGranted { url, port } => (url, port),
        other => panic!("unexpected GrantMediaPreview response: {other:?}"),
    };
    assert_eq!(media_port, v1_media_port);
    let media_path = media_url
        .strip_prefix(&format!("http://127.0.0.1:{media_port}"))
        .unwrap()
        .to_string();
    let body0 = http_get_body(media_port, &media_path).unwrap();
    assert!(body0.starts_with("HTTP/1.1 200") && body0.ends_with("LIVE_MEDIA_SURVIVES_CORED_UPGRADE"));

    // 2. Rollback / preflight guard: upgrading to invalid binary fails cleanly and v1 keeps serving.
    assert!(c
        .blue_green_upgrade(&h.dir.join("missing-bin"), None)
        .is_err());
    assert!(c.blue_green_upgrade(PathBuf::from(BIN).as_path(), Some("99.0.0")).is_err());

    // 3. Hammer hook socket, CTL socket, AND HTTP media server concurrently DURING live SCM_RIGHTS Blue-Green upgrade!
    let stop = Arc::new(AtomicBool::new(false));
    let hook_ok = Arc::new(AtomicUsize::new(0));
    let hook_err = Arc::new(AtomicUsize::new(0));
    let ctl_ok = Arc::new(AtomicUsize::new(0));
    let ctl_err = Arc::new(AtomicUsize::new(0));
    let http_ok = Arc::new(AtomicUsize::new(0));
    let http_err = Arc::new(AtomicUsize::new(0));

    let t_hook = {
        let (stop, ok, err, sock) = (
            Arc::clone(&stop),
            Arc::clone(&hook_ok),
            Arc::clone(&hook_err),
            h.hook_sock.clone(),
        );
        thread::spawn(move || {
            let mut idx = 0u64;
            while !stop.load(Ordering::Acquire) {
                let env = HookEnvelope {
                    agent_kind: "claude".into(),
                    event_name: "TurnStart".into(),
                    native_session_id: None,
                    managed_session_id: Some(format!("hook-s-{idx}")),
                    surface_id: None,
                    account_id: None,
                    tty_name: None,
                    cwd: None,
                    model: None,
                    model_display_name: None,
                    payload: serde_json::Value::Null,
                    sent_at_ms: idx as i64,
                };
                match snaildock_sys::send_hook_envelope(&env, &sock) {
                    Ok(()) => {
                        ok.fetch_add(1, Ordering::Relaxed);
                        idx += 1;
                    }
                    Err(_) => {
                        err.fetch_add(1, Ordering::Relaxed);
                    }
                }
                thread::sleep(Duration::from_millis(5));
            }
        })
    };

    let t_ctl = {
        let (stop, ok, err, sock) = (
            Arc::clone(&stop),
            Arc::clone(&ctl_ok),
            Arc::clone(&ctl_err),
            h.ctl_sock.clone(),
        );
        thread::spawn(move || {
            while !stop.load(Ordering::Acquire) {
                let req = CtlRequest {
                    caller_token: None,
                    command: CtlCommand::Ping,
                };
                match snaildock_sys::send_ctl_request(&req, &sock, 5) {
                    Ok(resp) if resp.ok => {
                        ok.fetch_add(1, Ordering::Relaxed);
                    }
                    _ => {
                        err.fetch_add(1, Ordering::Relaxed);
                    }
                }
                thread::sleep(Duration::from_millis(8));
            }
        })
    };

    let t_http = {
        let (stop, ok, err, mp) = (
            Arc::clone(&stop),
            Arc::clone(&http_ok),
            Arc::clone(&http_err),
            media_path.clone(),
        );
        thread::spawn(move || {
            while !stop.load(Ordering::Acquire) {
                match http_get_body(media_port, &mp) {
                    Ok(resp)
                        if resp.starts_with("HTTP/1.1 200")
                            && resp.ends_with("LIVE_MEDIA_SURVIVES_CORED_UPGRADE") =>
                    {
                        ok.fetch_add(1, Ordering::Relaxed);
                    }
                    _ => {
                        err.fetch_add(1, Ordering::Relaxed);
                    }
                }
                thread::sleep(Duration::from_millis(8));
            }
        })
    };

    thread::sleep(Duration::from_millis(60));
    let v2_bin = h.dir.join("snaildock-cored-v2");
    fs::copy(BIN, &v2_bin).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&v2_bin, fs::Permissions::from_mode(0o755)).unwrap();
    }

    let (old_pid, new_pid, handed_media_port) = c
        .blue_green_upgrade(&v2_bin, Some(env!("CARGO_PKG_VERSION")))
        .expect("blue_green_upgrade should succeed");
    assert_eq!(old_pid, v1_pid);
    assert_ne!(new_pid, v1_pid);
    assert_eq!(handed_media_port, v1_media_port);

    thread::sleep(Duration::from_millis(200));
    stop.store(true, Ordering::Release);
    t_hook.join().unwrap();
    t_ctl.join().unwrap();
    t_http.join().unwrap();

    // ZERO dropped connections across Hook, CTL, and HTTP Media Server during SCM_RIGHTS handoff!
    assert_eq!(hook_err.load(Ordering::Relaxed), 0, "hook errors during cored upgrade");
    assert_eq!(ctl_err.load(Ordering::Relaxed), 0, "ctl errors during cored upgrade");
    assert_eq!(http_err.load(Ordering::Relaxed), 0, "http media errors during cored upgrade");
    assert!(hook_ok.load(Ordering::Relaxed) >= 5);
    assert!(ctl_ok.load(Ordering::Relaxed) >= 5);
    assert!(http_ok.load(Ordering::Relaxed) >= 5);

    // Verify v2 now owns all sockets with preserved media port, secret token, hooks, and generation!
    // `send_hook_envelope` is a one-way NDJSON write into the Unix socket buffer; allow bounded
    // draining of any final frame still in v2's kernel receive buffer right after `t_hook.join()`,
    // then strictly verify sequence count AND exact contiguous `0..expected_hooks` payloads.
    let expected_hooks = hook_ok.load(Ordering::Acquire) as u64;
    let settle_dl = Instant::now() + Duration::from_secs(1);
    let (mut v2_pid, mut v2_gen, mut v2_media_port, mut v2_hook_seq) = c.ping().unwrap();
    while v2_hook_seq < expected_hooks && Instant::now() < settle_dl {
        thread::sleep(Duration::from_millis(5));
        (v2_pid, v2_gen, v2_media_port, v2_hook_seq) = c.ping().unwrap();
    }
    assert_eq!(v2_pid, new_pid);
    assert_eq!(v2_gen, gen1);
    assert_eq!(v2_media_port, v1_media_port);
    assert!(
        v2_hook_seq >= expected_hooks,
        "v2_hook_seq ({v2_hook_seq}) < hook_ok ({expected_hooks}): hook event lost across blue-green upgrade"
    );
    match c
        .call(&CoredRequest::DrainHooks { since_seq: 0 })
        .unwrap()
    {
        CoredResponse::HooksDrained { latest_seq, hooks } => {
            assert_eq!(latest_seq, expected_hooks);
            assert_eq!(hooks.len(), expected_hooks as usize);
            for (i, item) in hooks.iter().enumerate() {
                assert_eq!(item.seq, (i as u64) + 1);
                assert_eq!(
                    item.envelope.managed_session_id.as_deref(),
                    Some(format!("hook-s-{i}").as_str())
                );
            }
        }
        other => panic!("unexpected DrainHooks response: {other:?}"),
    }

    // Verify the exact same pre-upgrade media URL still serves 200 OK from v2!
    let body_after = http_get_body(media_port, &media_path).unwrap();
    assert!(
        body_after.starts_with("HTTP/1.1 200")
            && body_after.ends_with("LIVE_MEDIA_SURVIVES_CORED_UPGRADE")
    );

    // Verify Fencing Token rejects old worker v1 once worker v2 claims next generation!
    let gen2 = c.claim_active_generation(2002).unwrap();
    assert_eq!(gen2, gen1 + 1);
    let stale_write = c
        .call(&CoredRequest::PersistWorkspace {
            generation_id: gen1,
            workspace_json: "{\"stale\":true}".into(),
        })
        .unwrap();
    assert!(matches!(
        stale_write,
        CoredResponse::Error { ref code, .. } if code == "stale_generation"
    ));
    c.persist_workspace("{\"worker\":\"v2\"}".into()).unwrap();

    // Cleanly shut down v2
    c.shutdown().unwrap();
    let dl = Instant::now() + Duration::from_secs(3);
    while Instant::now() < dl && snaildock_sys::is_pid_alive(new_pid) {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(!snaildock_sys::is_pid_alive(new_pid));
}

#[test]
fn cored_side_effect_op_idempotency_survives_blue_green_upgrade() {
    let h = CoredHarness::start("op-idem");
    let c = CoredClient::new(h.rpc_sock.clone());

    let p1 = c.ping_detailed().unwrap();
    assert_eq!(p1.daemon_pid, h.child.id());
    assert_eq!(p1.daemon_version, env!("CARGO_PKG_VERSION"));
    assert_eq!(p1.protocol_version, snaildock_domain::CORED_PROTOCOL_VERSION);

    let _gen1 = c.claim_active_generation(1001).unwrap();
    // First claim succeeds (newly claimed), second claim with same op_id returns false (deduped).
    assert!(c.claim_side_effect_op("op-ctl-1").unwrap());
    assert!(!c.claim_side_effect_op("op-ctl-1").unwrap());

    let v2_bin = h.dir.join("snaildock-cored-v2");
    fs::copy(BIN, &v2_bin).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&v2_bin, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let (_old_pid, new_pid, _port) = c
        .blue_green_upgrade(&v2_bin, Some(env!("CARGO_PKG_VERSION")))
        .expect("blue_green_upgrade must succeed");
    assert_ne!(new_pid, p1.daemon_pid);

    let p2 = c.ping_detailed().unwrap();
    assert_eq!(p2.daemon_pid, new_pid);
    assert_eq!(p2.daemon_version, env!("CARGO_PKG_VERSION"));

    // Ledger MUST survive SCM_RIGHTS handoff: op-ctl-1 stays deduped, new op-ctl-2 succeeds once,
    // and read-only query_side_effect_op reflects exact committed status!
    assert!(c.query_side_effect_op("op-ctl-1").unwrap());
    assert!(!c.query_side_effect_op("op-ctl-2").unwrap());
    assert!(!c.claim_side_effect_op("op-ctl-1").unwrap());
    assert!(c.claim_side_effect_op("op-ctl-2").unwrap());
    assert!(c.query_side_effect_op("op-ctl-2").unwrap());
    assert!(!c.claim_side_effect_op("op-ctl-2").unwrap());

    c.shutdown().unwrap();
}

/// R08: Production takeover forbids blind ClaimActiveGeneration without expected_generation,
/// enforces strict `(tx_id, action, target_identity, expected_epoch)` idempotency & conflict
/// rejection across BOTH ClaimActiveGeneration and BlueGreenUpgrade (and across SCM_RIGHTS handoff),
/// drains in-flight writes before granting new epoch, and keeps upgrade tx dedupe strictly separate
/// from business side-effect op dedupe!
#[test]
fn r08_cored_tx_idempotency_conflict_blind_claim_rejection_and_drain_isolation() {
    let h = CoredHarness::start("r08-tx");
    let c = CoredClient::new(h.rpc_sock.clone());
    let p0 = c.ping_detailed().unwrap();
    assert_eq!(p0.active_worker_pid, 0);

    // 1. Initial registration when no worker owns cored yet succeeds cleanly.
    let gen1 = c
        .claim_active_generation_cas(1001, Some(p0.active_generation), Some("tx-init-1"))
        .expect("initial CAS claim must succeed");
    assert_eq!(gen1, p0.active_generation + 1);

    // 2. Production transactional takeover WITHOUT expected_generation MUST BE REJECTED!
    let blind_resp = c
        .call(&CoredRequest::ClaimActiveGeneration {
            worker_pid: 2002,
            expected_generation: None,
            tx_id: Some("tx-blind-takeover".into()),
        })
        .unwrap();
    assert!(
        matches!(
            blind_resp,
            CoredResponse::Error { ref code, .. } if code == "missing_expected_generation"
        ),
        "transactional takeover without expected_generation MUST fail with missing_expected_generation, got: {blind_resp:?}"
    );
    assert_eq!(c.ping_detailed().unwrap().active_generation, gen1);

    // 3. Idempotent ClaimActiveGeneration replay (simulating lost ACK retry):
    //    exact same (tx_id, worker_pid, expected_generation) returns the ALREADY-COMMITTED gen2
    //    WITHOUT bumping generation a second time!
    let gen2 = c
        .claim_active_generation_cas(2002, Some(gen1), Some("tx-claim-2"))
        .unwrap();
    assert_eq!(gen2, gen1 + 1);
    let gen2_replay = c
        .claim_active_generation_cas(2002, Some(gen1), Some("tx-claim-2"))
        .expect("retrying exact same (tx_id, worker_pid, expected_generation) must return stored result");
    assert_eq!(gen2_replay, gen2, "idempotent replay must NOT double-increment generation");
    assert_eq!(c.ping_detailed().unwrap().active_generation, gen2);

    // 4. Conflicting request reusing SAME tx_id with different worker_pid OR different expected_generation
    //    MUST be rejected with `tx_id_conflict`!
    let conflict_pid = c
        .call(&CoredRequest::ClaimActiveGeneration {
            worker_pid: 9999,
            expected_generation: Some(gen1),
            tx_id: Some("tx-claim-2".into()),
        })
        .unwrap();
    assert!(
        matches!(conflict_pid, CoredResponse::Error { ref code, .. } if code == "tx_id_conflict"),
        "conflicting worker_pid for existing tx_id must fail with tx_id_conflict, got: {conflict_pid:?}"
    );
    let conflict_epoch = c
        .call(&CoredRequest::ClaimActiveGeneration {
            worker_pid: 2002,
            expected_generation: Some(gen2),
            tx_id: Some("tx-claim-2".into()),
        })
        .unwrap();
    assert!(
        matches!(conflict_epoch, CoredResponse::Error { ref code, .. } if code == "tx_id_conflict"),
        "conflicting expected_generation for existing tx_id must fail with tx_id_conflict, got: {conflict_epoch:?}"
    );

    // 5. Business op dedupe (`op_id`) MUST remain completely independent from upgrade/claim `tx_id`!
    assert!(c.claim_side_effect_op("tx-claim-2").unwrap());
    assert!(!c.claim_side_effect_op("tx-claim-2").unwrap());

    // 6. Stale old-epoch write is rejected (zero double-write), while current gen2 write commits to WAL!
    let stale = c
        .call(&CoredRequest::PersistWorkspace {
            generation_id: gen1,
            workspace_json: "{\"stale\":true}".into(),
        })
        .unwrap();
    assert!(matches!(stale, CoredResponse::Error { ref code, .. } if code == "stale_generation"));
    c.persist_workspace("{\"authoritative\":\"gen2\"}".into())
        .unwrap();

    // 7. Blue-green SCM_RIGHTS upgrade with tx_id:
    //    - exact same (tx_id, target_bin, expected_generation) replay on v2 returns stored UpgradeCommitted
    //      WITHOUT spawning a third process!
    //    - conflicting binary OR conflicting expected_generation on same tx_id is REJECTED with `tx_id_conflict`!
    let v2_bin = h.dir.join("snaildock-cored-v2");
    fs::copy(BIN, &v2_bin).unwrap();
    let v2_other = h.dir.join("snaildock-cored-v2-other");
    fs::copy(BIN, &v2_other).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&v2_bin, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&v2_other, fs::Permissions::from_mode(0o755)).unwrap();
    }
    // Make v2_other have a distinct SHA-256 hash by appending a harmless trailing comment or ad-hoc resign.
    #[cfg(target_os = "macos")]
    {
        let out = Command::new("/usr/bin/codesign")
            .args([
                "--force",
                "--sign",
                "-",
                "--identifier",
                "com.isnailbook.snaildock.r08.cored.other",
            ])
            .arg(&v2_other)
            .output()
            .unwrap();
        assert!(out.status.success());
    }

    let (old_pid, new_pid, port1) = c
        .blue_green_upgrade_with_tx(
            &v2_bin,
            Some(env!("CARGO_PKG_VERSION")),
            Some("tx-bg-1"),
            Some(gen2),
        )
        .expect("blue_green_upgrade_with_tx must succeed");
    assert_eq!(old_pid, p0.daemon_pid);
    assert_ne!(new_pid, old_pid);
    assert_eq!(port1, p0.media_port);

    // Wait for v2 to answer and check exact idempotent replay + conflict rejection!
    let dl = Instant::now() + Duration::from_secs(3);
    while Instant::now() < dl {
        if c.ping_detailed().is_ok_and(|p| p.daemon_pid == new_pid) {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    let p_v2 = c.ping_detailed().unwrap();
    assert_eq!(p_v2.daemon_pid, new_pid);
    assert_eq!(p_v2.media_port, p0.media_port);
    assert_eq!(p_v2.active_generation, gen2);
    assert_eq!(p_v2.active_worker_pid, 2002);
    assert!(c.query_side_effect_op("tx-claim-2").unwrap());

    // Exact replay on v2 -> returns stored result with SAME new_pid (NO second spawn!).
    let (_rp_old, rp_new, rp_port) = c
        .blue_green_upgrade_with_tx(
            &v2_bin,
            Some(env!("CARGO_PKG_VERSION")),
            Some("tx-bg-1"),
            Some(gen2),
        )
        .expect("exact same BlueGreenUpgrade tx replay must be idempotent");
    assert_eq!(rp_new, new_pid);
    assert_eq!(rp_port, port1);
    assert_eq!(c.ping_detailed().unwrap().daemon_pid, new_pid);

    // Conflicting binary with SAME tx_id -> MUST reject with tx_id_conflict!
    let bg_conflict_bin = c
        .call(&CoredRequest::BlueGreenUpgrade {
            binary_path: v2_other.to_string_lossy().into_owned(),
            expected_version: Some(env!("CARGO_PKG_VERSION").into()),
            tx_id: Some("tx-bg-1".into()),
            expected_generation: Some(gen2),
        })
        .unwrap();
    assert!(
        matches!(bg_conflict_bin, CoredResponse::Error { ref code, .. } if code == "tx_id_conflict"),
        "conflicting binary for existing BlueGreenUpgrade tx_id must fail with tx_id_conflict, got: {bg_conflict_bin:?}"
    );
    // Conflicting expected_generation with SAME tx_id -> MUST reject with tx_id_conflict!
    let bg_conflict_epoch = c
        .call(&CoredRequest::BlueGreenUpgrade {
            binary_path: v2_bin.to_string_lossy().into_owned(),
            expected_version: Some(env!("CARGO_PKG_VERSION").into()),
            tx_id: Some("tx-bg-1".into()),
            expected_generation: Some(gen2 + 99),
        })
        .unwrap();
    assert!(
        matches!(bg_conflict_epoch, CoredResponse::Error { ref code, .. } if code == "tx_id_conflict"),
        "conflicting expected_generation for existing BlueGreenUpgrade tx_id must fail with tx_id_conflict, got: {bg_conflict_epoch:?}"
    );

    // Previous ClaimActiveGeneration tx_id also survived SCM_RIGHTS handoff to v2!
    let replay_after_bg = c
        .claim_active_generation_cas(2002, Some(gen1), Some("tx-claim-2"))
        .expect("ClaimActiveGeneration tx_ledger must survive SCM_RIGHTS handoff");
    assert_eq!(replay_after_bg, gen2);
    assert_eq!(c.ping_detailed().unwrap().active_generation, gen2);

    // 8. Concurrent write-drain vs ClaimActiveGeneration race check:
    //    hammer PersistWorkspace under old gen2 while promoting to gen3; once ClaimActiveGeneration
    //    returns gen3, writing authoritative gen3 MUST NEVER be clobbered by a late gen2 write!
    let stop_race = Arc::new(AtomicBool::new(false));
    let race_sock = h.rpc_sock.clone();
    let stop_c = Arc::clone(&stop_race);
    let old_writer = thread::spawn(move || {
        let old_cli = CoredClient::new(race_sock);
        while !stop_c.load(Ordering::Acquire) {
            let _ = old_cli.call(&CoredRequest::PersistWorkspace {
                generation_id: gen2,
                workspace_json: "{\"stale_race\":\"gen2\"}".into(),
            });
        }
    });
    thread::sleep(Duration::from_millis(25));
    let gen3 = c
        .claim_active_generation_cas(3003, Some(gen2), Some("tx-drain-race-3"))
        .expect("CAS promotion during concurrent old-epoch writes must drain & succeed");
    assert_eq!(gen3, gen2 + 1);
    c.persist_workspace("{\"authoritative\":\"gen3_after_drain\"}".into())
        .unwrap();
    thread::sleep(Duration::from_millis(40));
    stop_race.store(true, Ordering::Release);
    old_writer.join().unwrap();
    let disk_ws = fs::read_to_string(h.dir.join("workspace_state.json")).unwrap();
    assert_eq!(
        disk_ws, "{\"authoritative\":\"gen3_after_drain\"}",
        "stale gen2 writer clobbered authoritative gen3 state after ClaimActiveGeneration!"
    );

    c.shutdown().unwrap();
}
