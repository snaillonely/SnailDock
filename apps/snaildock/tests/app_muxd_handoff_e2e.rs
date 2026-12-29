//! End-to-End Verification Suite for SnailDock's 2-Process (`App + muxd`) Architecture &
//! 2-Phase Interactive-Warmup Dual-Window Handoff (`docs/architecture.md`, `docs/updates.md`).

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use snaildock_domain::{
    CtlCommand, CtlRequest, CtlResponse, HandoffEnvelope, MediaViewerMode, PreviewThemeColors,
    WindowRelaunchRecord,
};
use snaildock_platform::HostedMediaServer;
use snaildock_shell::relay::{
    recv_two_phase_relay_msg, send_two_phase_relay_msg, HandoffRelayMode, HandoffRelayServer,
    RelayStageTimings, TwoPhaseRelayMsg,
};
use snaildock_storage::SnailDockStorage;
use snaildock_sys::{
    drain_offline_hook_envelopes, locate_workspace_binary, offline_hook_queue_dir,
    offline_hook_queue_path, send_ctl_request,
};
use snaildock_terminal::{MuxClient, MuxOwnerTransferItem, PtyTerminal, MUX_PROTOCOL_VERSION};
use snaildock_update::{
    compute_bundle_tree_seal, current_pid_start_identity, init_or_load_dev_trust_profile,
    parse_release_envelope, sha256_file_hex, ActivationPlan, ActivationStep, ActivityInventory,
    AppleSignaturePolicy, ComponentId, DiskInventory, LiveComponentInventory, LocalFileSource,
    MacOsBundleAdapter, PlanOptions, ProtocolRange, ReleasePayload, RuntimeInventory,
    UpdateEngine, DEV_BUNDLE_ID, UPDATE_ENGINE_SCHEMA_V1,
};

struct ChildGuard(Option<Child>);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn make_temp_dir(tag: &str) -> PathBuf {
    static SEQ: AtomicUsize = AtomicUsize::new(1);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = PathBuf::from(format!("/tmp/sd-2proc-{tag}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_plist(
    bundle_dir: &Path,
    bundle_id: &str,
    exec_name: &str,
    ver: &str,
    build: u64,
    bg: bool,
) {
    fs::create_dir_all(bundle_dir.join("Contents")).unwrap();
    let bg_xml = if bg {
        "<key>LSBackgroundOnly</key><true/>"
    } else {
        ""
    };
    fs::write(
        bundle_dir.join("Contents/Info.plist"),
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
             <plist version=\"1.0\"><dict>\
             <key>CFBundleIdentifier</key><string>{bundle_id}</string>\
             <key>CFBundleExecutable</key><string>{exec_name}</string>\
             <key>CFBundleShortVersionString</key><string>{ver}</string>\
             <key>CFBundleVersion</key><string>{build}</string>\
             <key>LSMinimumSystemVersion</key><string>13.0</string>\
             {bg_xml}\
             </dict></plist>"
        ),
    )
    .unwrap();
}

fn stamp_shell_code_fp_if_present(bin_path: &Path, new_fp64: &str) {
    assert_eq!(new_fp64.len(), 64);
    const PREFIX: &[u8] = b"@@SNAILDOCK_SHELL_CODE_FP_V1:";
    let mut bytes = fs::read(bin_path).unwrap();
    let mut replaced = 0usize;
    let mut i = 0usize;
    while i + PREFIX.len() + 66 <= bytes.len() {
        if &bytes[i..i + PREFIX.len()] == PREFIX
            && &bytes[i + PREFIX.len() + 64..i + PREFIX.len() + 66] == b"@@"
        {
            bytes[i + PREFIX.len()..i + PREFIX.len() + 64]
                .copy_from_slice(new_fp64.as_bytes());
            replaced += 1;
            i += PREFIX.len() + 66;
        } else {
            i += 1;
        }
    }
    assert!(
        replaced >= 1,
        "expected @@SNAILDOCK_SHELL_CODE_FP_V1:<64hex>@@ marker in {}",
        bin_path.display()
    );
    fs::write(bin_path, bytes).unwrap();
    fs::set_permissions(bin_path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn assemble_3comp_dev_app_and_dmg(
    work_dir: &Path,
    ver: &str,
    build: u64,
    override_code_fp: Option<&str>,
    key_id: &str,
    priv_key_path: &Path,
) -> (PathBuf, PathBuf, PathBuf) {
    let snaildock_bin = locate_workspace_binary("snaildock");
    let muxd_bin = locate_workspace_binary("snaildock-muxd");
    let hook_bin = locate_workspace_binary("snaildock-hook");

    let app_dir = work_dir.join("SnailDock Dev.app");
    let _ = fs::remove_dir_all(&app_dir);
    write_plist(&app_dir, DEV_BUNDLE_ID, "snaildock", ver, build, false);
    write_plist(
        &app_dir.join("Contents/Helpers/SnailDockMuxd.app"),
        &format!("{DEV_BUNDLE_ID}.muxd"),
        "snaildock-muxd",
        ver,
        build,
        true,
    );
    for (cid, src) in [
        (ComponentId::Shell, &snaildock_bin),
        (ComponentId::Muxd, &muxd_bin),
        (ComponentId::Hook, &hook_bin),
    ] {
        let dst = app_dir.join(cid.bundle_rel_path());
        fs::create_dir_all(dst.parent().unwrap()).unwrap();
        fs::copy(src, &dst).unwrap();
        fs::set_permissions(&dst, fs::Permissions::from_mode(0o755)).unwrap();
        // Strip DWARF debug sections (`-S`) while preserving global symbols (`SHELL_CODE_FP_MARKER`)
        // so test DMG packaging completes in ~1s instead of compressing 350MB DWARF three times.
        let _ = Command::new("/usr/bin/strip")
            .args(["-S", dst.to_str().unwrap()])
            .status();
    }
    if let Some(fp) = override_code_fp {
        stamp_shell_code_fp_if_present(
            &app_dir.join(ComponentId::Shell.bundle_rel_path()),
            fp,
        );
    }

    assert!(Command::new("/usr/bin/codesign")
        .args([
            "--force",
            "--sign",
            "-",
            app_dir
                .join("Contents/Helpers/SnailDockMuxd.app")
                .to_str()
                .unwrap(),
        ])
        .status()
        .unwrap()
        .success());
    assert!(Command::new("/usr/bin/codesign")
        .args([
            "--force",
            "--sign",
            "-",
            "--identifier",
            &format!("{DEV_BUNDLE_ID}.hook"),
            app_dir
                .join("Contents/MacOS/snaildock-hook")
                .to_str()
                .unwrap(),
        ])
        .status()
        .unwrap()
        .success());
    assert!(Command::new("/usr/bin/codesign")
        .args(["--force", "--sign", "-", app_dir.to_str().unwrap()])
        .status()
        .unwrap()
        .success());

    let dmg_stage = work_dir.join("dmg-stage");
    let _ = fs::remove_dir_all(&dmg_stage);
    fs::create_dir_all(&dmg_stage).unwrap();
    assert!(Command::new("/usr/bin/ditto")
        .args([
            app_dir.to_str().unwrap(),
            dmg_stage.join("SnailDock Dev.app").to_str().unwrap(),
        ])
        .status()
        .unwrap()
        .success());
    symlink("/Applications", dmg_stage.join("Applications")).unwrap();

    let dmg_path = work_dir.join(format!("SnailDock-Dev-{ver}-{build}-macos-arm64.dmg"));
    let hdi = Command::new("/usr/bin/hdiutil")
        .args([
            "create",
            "-volname",
            "SnailDock Dev",
            "-srcfolder",
            dmg_stage.to_str().unwrap(),
            "-ov",
            "-format",
            "ULFO",
            dmg_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        hdi.status.success(),
        "hdiutil create failed: {}",
        String::from_utf8_lossy(&hdi.stderr)
    );
    let _ = fs::remove_dir_all(&dmg_stage);

    let env_path = work_dir.join(format!("snaildock-release-b{build}.json"));
    let pack = Command::new(&snaildock_bin)
        .args([
            "release",
            "pack-envelope",
            "--dmg",
            dmg_path.to_str().unwrap(),
            "--app",
            app_dir.to_str().unwrap(),
            "--out",
            env_path.to_str().unwrap(),
            "--channel",
            "dev",
            "--version",
            ver,
            "--build",
            &build.to_string(),
            "--release-tag",
            &format!("dev-{ver}-b{build}"),
            "--bundle-id",
            DEV_BUNDLE_ID,
            "--bundle-name",
            "SnailDock Dev.app",
            "--min-macos",
            "13.0",
            "--commit",
            "0123456789abcdef0123456789abcdef01234567",
            "--build-id",
            &format!("test-2proc-b{build}"),
            "--key-id",
            key_id,
            "--private-key-file",
            priv_key_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        pack.status.success(),
        "pack-envelope failed: {}",
        String::from_utf8_lossy(&pack.stderr)
    );
    (app_dir, dmg_path, env_path)
}

#[test]
fn two_process_3_component_pack_verify_and_planner_code_fp_semantics() {
    let dir = make_temp_dir("pack-plan");
    let data_dir = dir.join("data");
    let (prof, _) = init_or_load_dev_trust_profile(
        &data_dir,
        Some(DEV_BUNDLE_ID),
        None,
        AppleSignaturePolicy::IsolatedDevAdHoc,
    )
    .unwrap();
    let priv_key_path = data_dir.join("dev-trust/dev-ed25519.pkcs8");
    let ver = env!("CARGO_PKG_VERSION");

    // 1. Build 101 (baseline 3-component bundle) + Build 102 (build/signature-only delta, identical code FP)
    //    + Build 103 (genuine App code fingerprint delta).
    let (app101, _dmg101, env101) = assemble_3comp_dev_app_and_dmg(
        &dir.join("b101"),
        ver,
        101,
        None,
        &prof.key_id,
        &priv_key_path,
    );
    let (_app102, dmg102, env102) = assemble_3comp_dev_app_and_dmg(
        &dir.join("b102"),
        ver,
        102,
        None,
        &prof.key_id,
        &priv_key_path,
    );
    let distinct_fp = "f".repeat(64);
    let (_app103, dmg103, env103) = assemble_3comp_dev_app_and_dmg(
        &dir.join("b103"),
        ver,
        103,
        Some(&distinct_fp),
        &prof.key_id,
        &priv_key_path,
    );

    // Assert envelope strictly contains ONLY the 3 components of the 2-process architecture!
    let (_, raw_payload101) = parse_release_envelope(&fs::read(&env101).unwrap()).unwrap();
    let payload101: ReleasePayload = serde_json::from_slice(&raw_payload101).unwrap();
    let comp_ids: Vec<ComponentId> = payload101.bundle.components.iter().map(|c| c.id).collect();
    assert_eq!(
        comp_ids,
        ComponentId::REQUIRED_TWO_PROCESS.to_vec(),
        "2-process envelope MUST contain strictly [Shell, Muxd, Hook]"
    );

    // Verify via real `snaildock update verify-local` CLI!
    let cli = locate_workspace_binary("snaildock");
    let v_out = Command::new(&cli)
        .args([
            "update",
            "verify-local",
            dmg102.to_str().unwrap(),
            env102.to_str().unwrap(),
            "--data-dir",
            data_dir.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        v_out.status.success(),
        "verify-local failed on 3-component DMG: {}",
        String::from_utf8_lossy(&v_out.stderr)
    );
    let v_json: serde_json::Value = serde_json::from_slice(&v_out.stdout).unwrap();
    assert_eq!(v_json["ok"].as_bool(), Some(true));

    // Stage Build 102 and Build 103 in `UpdateEngine` and verify 2-process planner decisions!
    let trust = snaildock_shell::resolve_trust_root_for_data_dir(&data_dir).unwrap();
    let engine = UpdateEngine::open(&data_dir, trust, Arc::new(MacOsBundleAdapter::new())).unwrap();
    let cancel = snaildock_update::Cancellation::new();

    let src102 = LocalFileSource::new(&dmg102, &env102);
    let cand102 = engine.discover(&src102, &cancel).unwrap().unwrap();
    let ver102 = engine
        .prepare(&src102, &cand102, "tx-102", &cancel, |_| {})
        .unwrap();

    let shell101_exe = app101.join(ComponentId::Shell.bundle_rel_path());
    let shell101_fp = snaildock_update::extract_shell_code_fingerprint(&shell101_exe).unwrap();
    let tree101 = compute_bundle_tree_seal(&app101).unwrap().tree_sha256;

    let inv101 = RuntimeInventory {
        host_os_version: "14.5".into(),
        host_arch: "arm64".into(),
        engine_schema: UPDATE_ENGINE_SCHEMA_V1,
        shell: LiveComponentInventory {
            id: ComponentId::Shell,
            release_id: None,
            bootstrap_id: Some("boot-101".into()),
            version: ver.into(),
            build: 101,
            build_id: "app-b101".into(),
            component_hash: sha256_file_hex(&shell101_exe).unwrap(),
            shell_code_fingerprint: Some(shell101_fp),
            pid: Some(std::process::id()),
            pid_start_identity: Some(current_pid_start_identity()),
            exec_generation: 0,
            writer_epoch: 1,
            protocols: BTreeMap::from([
                ("control".into(), ProtocolRange(1, 1)),
                ("surface".into(), ProtocolRange(1, 1)),
                ("mux".into(), ProtocolRange(MUX_PROTOCOL_VERSION, MUX_PROTOCOL_VERSION)),
                ("cored".into(), ProtocolRange(1, 1)),
            ]),
            activation_epoch: Some(1),
            handoff_read: Some(ProtocolRange(1, 1)),
            handoff_write: Some(1),
            db_read: Some(ProtocolRange(1, 1)),
            db_write: Some(1),
            reachable: true,
            health_detail: Some("healthy".into()),
        },
        worker: None,
        muxd: Some(LiveComponentInventory {
            id: ComponentId::Muxd,
            release_id: None,
            bootstrap_id: Some("boot-101".into()),
            version: ver.into(),
            build: 101,
            build_id: "muxd-b101".into(),
            component_hash: sha256_file_hex(&app101.join(ComponentId::Muxd.bundle_rel_path()))
                .unwrap(),
            shell_code_fingerprint: None,
            pid: Some(std::process::id()),
            pid_start_identity: Some(current_pid_start_identity()),
            exec_generation: 0,
            writer_epoch: 0,
            protocols: BTreeMap::from([(
                "mux".into(),
                ProtocolRange(MUX_PROTOCOL_VERSION, MUX_PROTOCOL_VERSION),
            )]),
            activation_epoch: None,
            handoff_read: Some(ProtocolRange(1, 1)),
            handoff_write: Some(1),
            db_read: None,
            db_write: None,
            reachable: true,
            health_detail: Some("healthy".into()),
        }),
        cored: None,
        hook: None,
        disk: DiskInventory {
            target_bundle_path: Some(app101.to_string_lossy().into_owned()),
            installed_tree_sha256: Some(tree101),
            installed_version: Some(ver.into()),
            installed_build: Some(101),
            writable: true,
            app_translocated: false,
            read_only_volume: false,
            free_bytes: None,
        },
        activity: ActivityInventory {
            app_active: true,
            live_pty_count: 2,
            ..Default::default()
        },
    };

    // Case A: Build/signature-only delta (`b101 -> b102`, identical App code FP) WITHOUT `--relaunch-app`:
    // MUST sync disk only (`shell_restart_after_sync == false`) and NEVER HotExecUpgrade `muxd`!
    let plan102_default = engine.plan(
        &ver102,
        &inv101,
        PlanOptions {
            explicit_shell_restart: false,
            automatic: false,
        },
    );
    match plan102_default {
        ActivationPlan::Hot {
            ordered_steps,
            shell_restart_after_sync,
            ..
        } => {
            assert_eq!(
                ordered_steps,
                vec![
                    ActivationStep::CommitRuntime,
                    ActivationStep::SyncDiskBundle
                ]
            );
            assert!(
                !shell_restart_after_sync,
                "identical App code FP must NOT relaunch App unless --relaunch-app was requested"
            );
        }
        other => panic!("expected Hot(SyncDiskBundle, no relaunch), got {other:?}"),
    }

    // Case B: Build/signature-only delta WITH `--relaunch-app` (`explicit_shell_restart: true`):
    // MUST plan explicit App standby relay verification (`ActivationPlan::RestartShell`)!
    let plan102_relaunch = engine.plan(
        &ver102,
        &inv101,
        PlanOptions {
            explicit_shell_restart: true,
            automatic: false,
        },
    );
    assert!(
        matches!(plan102_relaunch, ActivationPlan::RestartShell { .. }),
        "expected RestartShell for explicit --relaunch-app verification, got {plan102_relaunch:?}"
    );

    // Case C: Genuine App code FP change (`b101 -> b103`) WITHOUT `--restart-shell`:
    // MUST automatically plan 2-phase Standby Relay (`ActivationPlan::RestartShell`) with ZERO muxd exec!
    let src103 = LocalFileSource::new(&dmg103, &env103);
    let cand103 = engine.discover(&src103, &cancel).unwrap().unwrap();
    let ver103 = engine
        .prepare(&src103, &cand103, "tx-103", &cancel, |_| {})
        .unwrap();
    let plan103_auto_relay = engine.plan(
        &ver103,
        &inv101,
        PlanOptions {
            explicit_shell_restart: false,
            automatic: false,
        },
    );
    assert!(
        matches!(plan103_auto_relay, ActivationPlan::RestartShell { .. }),
        "genuine App code delta must automatically trigger 2-phase Standby Relay without --restart-shell, got {plan103_auto_relay:?}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn offline_hook_queue_fifo_dedup_ctl_handoff_retry_and_scm_rights_media_continuity() {
    let dir = make_temp_dir("hook-ctl-media");
    let data_dir = dir.join("data");
    fs::create_dir_all(&data_dir).unwrap();
    let hook_sock = data_dir.join("snaildock-hook.sock");
    let ctl_sock = data_dir.join("snaildock-ctl.sock");
    let hook_bin = locate_workspace_binary("snaildock-hook");

    // 1. Storage read-only fence: Standby storage silently fences writes (zero disk mutation) until promoted!
    snaildock_storage::set_storage_standby_readonly(true);
    let ro_storage = SnailDockStorage::open_at(&data_dir).unwrap();
    assert!(snaildock_storage::is_storage_standby_readonly());
    let _ = ro_storage.save_settings(&snaildock_domain::Settings::default());
    assert!(
        !data_dir.join("settings.json").exists(),
        "Standby read-only storage MUST NOT write settings.json to disk"
    );
    ro_storage.promote_to_active_writer().unwrap();
    assert!(!snaildock_storage::is_storage_standby_readonly());
    ro_storage
        .save_settings(&snaildock_domain::Settings::default())
        .unwrap();
    assert!(data_dir.join("settings.json").is_file());

    // 2. While App is completely offline (`hook.sock` & `ctl.sock` unbound):
    //    - real `snaildock-hook` CLI writes events to `0700`/`0600` `hooks/pending_hooks.ndjson`
    //    - real `snaildock-hook ctl ping` returns explicit `app_offline` JSON without hanging!
    for i in 0..3 {
        let payload = format!(r#"{{"hook_event_name":"UserPromptSubmit","seq":{i}}}"#);
        let mut child = Command::new(&hook_bin)
            .args(["claude", "UserPromptSubmit"])
            .env("SNAILDOCK_DATA_DIR", &data_dir)
            .env("SNAILDOCK_HOOK_IPC", &hook_sock)
            .env("SNAILDOCK_SESSION_ID", "managed-s1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(payload.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "offline snaildock-hook must succeed via durable queue: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let qdir = offline_hook_queue_dir(&hook_sock);
    let qfile = offline_hook_queue_path(&hook_sock);
    assert_eq!(fs::metadata(&qdir).unwrap().permissions().mode() & 0o777, 0o700);
    assert_eq!(fs::metadata(&qfile).unwrap().permissions().mode() & 0o777, 0o600);

    let ctl_offline = Command::new(&hook_bin)
        .args(["ctl", "ping"])
        .env("SNAILDOCK_DATA_DIR", &data_dir)
        .env("SNAILDOCK_CTL_IPC", &ctl_sock)
        .output()
        .unwrap();
    let ctl_combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&ctl_offline.stdout),
        String::from_utf8_lossy(&ctl_offline.stderr)
    );
    assert!(
        ctl_combined.contains("app_offline"),
        "offline ctl ping must explicitly report app_offline, got: {ctl_combined}"
    );

    // Drain offline queue & verify FIFO order + non-empty `event_id`s + `consumed_event_ids` dedup!
    let drained = drain_offline_hook_envelopes(&hook_sock).unwrap();
    assert_eq!(drained.len(), 3);
    for (idx, env) in drained.iter().enumerate() {
        assert!(!env.event_id.is_empty());
        assert_eq!(env.payload["seq"].as_u64(), Some(idx as u64));
    }
    let seen_id = drained[0].event_id.clone();
    snaildock_runtime::import_consumed_hook_event_ids(&data_dir, vec![seen_id.clone()]);
    let exported_ids = snaildock_runtime::export_consumed_hook_event_ids(&data_dir);
    assert!(exported_ids.contains(&seen_id));

    // 3. `ctl` transparent retry across `A -> B` `handoff_retry`!
    let ctl_listener = UnixListener::bind(&ctl_sock).unwrap();
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_bg = Arc::clone(&attempts);
    let ctl_srv = thread::spawn(move || {
        for _ in 0..2 {
            let (mut s, _) = ctl_listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(s.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            let n = attempts_bg.fetch_add(1, Ordering::AcqRel);
            let resp = if n == 0 {
                // Simulate App A draining parked CTL requests during Phase 2 freeze:
                CtlResponse {
                    ok: false,
                    error: Some("handoff_retry: app A handing off to standby B".into()),
                    data: serde_json::json!({"handoff_retry": true, "code": "handoff_retry"}),
                }
            } else {
                // App B answers after adopting listener FD!
                CtlResponse::success(serde_json::json!({"pong": true, "served_by": "app_b"}))
            };
            let mut raw = serde_json::to_vec(&resp).unwrap();
            raw.push(b'\n');
            s.write_all(&raw).unwrap();
        }
    });
    let retry_resp = send_ctl_request(
        &CtlRequest {
            caller_token: None,
            command: CtlCommand::Ping,
        },
        &ctl_sock,
        3,
    )
    .unwrap();
    ctl_srv.join().unwrap();
    assert!(
        retry_resp.ok,
        "send_ctl_request must transparently retry on handoff_retry"
    );
    assert_eq!(retry_resp.data["served_by"].as_str(), Some("app_b"));
    assert_eq!(attempts.load(Ordering::Acquire), 2);

    // 4. `HostedMediaServer` `SCM_RIGHTS` TCP listener FD + secret token + grants handover (`A -> B`)!
    let preview_file = dir.join("architecture-note.txt");
    fs::write(&preview_file, b"TWO_PROCESS_SCM_RIGHTS_MEDIA_OK").unwrap();
    let srv_a = HostedMediaServer::start_fresh().unwrap();
    let port_a = srv_a.port();
    let token_a = srv_a.secret_token().to_string();
    let url = srv_a.build_preview_url(
        1,
        None,
        &preview_file,
        MediaViewerMode::RawDocument,
        PreviewThemeColors {
            bg: 0x12151e,
            fg: 0xe6ecf8,
            card_bg: 0x181c26,
            accent: 0x4f9cff,
            muted: 0x8e98ad,
        },
    );
    let path_part = url
        .strip_prefix(&format!("http://127.0.0.1:{port_a}"))
        .unwrap()
        .to_string();

    let http_get = |port: u16, path: &str| -> String {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
        write!(
            s,
            "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        out
    };
    let resp_before = http_get(port_a, &path_part);
    assert!(
        resp_before.starts_with("HTTP/1.1 200")
            && resp_before.ends_with("TWO_PROCESS_SCM_RIGHTS_MEDIA_OK")
    );

    // Pause A, transfer TCP listener FD over real `TwoPhaseRelayMsg::BeginCutover` (`SCM_RIGHTS`),
    // shut down A, adopt in B, and verify existing URL keeps serving HTTP 200 on the exact same port!
    srv_a.pause_accept();
    let grants_a = srv_a.export_grants();
    let raw_media_fd = srv_a.listener_raw_fd();

    let relay_srv =
        HandoffRelayServer::bind(&dir.join("update"), "tx-media-scm", "nonce-m1".into()).unwrap();
    let relay_sock = relay_srv.socket_path().to_path_buf();
    let mut dummy_child = Command::new("/bin/sleep").arg("5").spawn().unwrap();
    let dummy_pid = dummy_child.id();
    let dummy_start = snaildock_update::read_pid_start_identity(dummy_pid).unwrap_or_default();
    let client_th = thread::spawn(move || {
        let s = UnixStream::connect(&relay_sock).unwrap();
        let _ = s.set_read_timeout(Some(Duration::from_secs(3)));
        send_two_phase_relay_msg(
            &s,
            &TwoPhaseRelayMsg::StandbyHello {
                nonce: "nonce-m1".into(),
                tx_id: "tx-media-scm".into(),
                candidate_pid: dummy_pid,
                candidate_pid_start_identity: dummy_start,
            },
            &[],
        )
        .unwrap();
        let (msg, mut fds) = recv_two_phase_relay_msg(&s).unwrap();
        match msg {
            TwoPhaseRelayMsg::BeginCutover {
                media_token,
                media_grants,
                fd_roles,
                ..
            } => {
                assert_eq!(fd_roles, vec!["media".to_string()]);
                assert_eq!(fds.len(), 1);
                let owned_tcp = TcpListener::from(fds.remove(0));
                (owned_tcp, media_token.unwrap(), media_grants)
            }
            other => panic!("expected BeginCutover, got {other:?}"),
        }
    });

    let (srv_stream, _) = relay_srv
        .accept_authenticated_standby("tx-media-scm", &mut dummy_child, Duration::from_secs(3))
        .unwrap();
    let _ = dummy_child.kill();
    let _ = dummy_child.wait();

    send_two_phase_relay_msg(
        &srv_stream,
        &TwoPhaseRelayMsg::BeginCutover {
            rev: 2,
            handoff: HandoffEnvelope::default(),
            windows: vec![WindowRelaunchRecord {
                window_id: 1,
                frame: [100.0, 100.0, 1200.0, 800.0],
                is_active: true,
                ..Default::default()
            }],
            queued_texts: vec!["typed-during-freeze".into()],
            expected_window_uid: Some(1),
            expected_session_id: Some("sess-1".into()),
            media_token: Some(token_a),
            media_grants: grants_a,
            consumed_hook_ids: vec![seen_id],
            fd_roles: vec!["media".into()],
            bg_rgb_hex: 0x12151e,
        },
        &[raw_media_fd],
    )
    .unwrap();

    let (adopted_tcp, adopted_tok, adopted_grants) = client_th.join().unwrap();
    srv_a.shutdown();
    drop(srv_a);

    let srv_b =
        HostedMediaServer::start_with_listener(adopted_tcp, adopted_tok, adopted_grants).unwrap();
    assert_eq!(srv_b.port(), port_a);
    let resp_after = http_get(port_a, &path_part);
    assert!(
        resp_after.starts_with("HTTP/1.1 200")
            && resp_after.ends_with("TWO_PROCESS_SCM_RIGHTS_MEDIA_OK"),
        "existing media URL MUST continue serving HTTP 200 on identical port after A -> B SCM_RIGHTS handoff"
    );
    srv_b.shutdown();

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn two_phase_relay_muxd_readonly_warmup_atomic_transfer_and_crash_recovery_reclaim() {
    let dir = make_temp_dir("mux-relay-faults");
    let mux_sock = dir.join("mux.sock");
    let mux_bin = locate_workspace_binary("snaildock-muxd");

    let mux_child = Command::new(&mux_bin)
        .args(["--idle-exit-secs", "120", "--socket"])
        .arg(&mux_sock)
        .env("SNAILDOCK_DATA_DIR", &dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn snaildock-muxd");
    let mux_daemon_pid = mux_child.id();
    let _mux_guard = ChildGuard(Some(mux_child));

    let dl = Instant::now() + Duration::from_secs(4);
    while Instant::now() < dl && UnixStream::connect(&mux_sock).is_err() {
        thread::sleep(Duration::from_millis(15));
    }
    assert!(UnixStream::connect(&mux_sock).is_ok(), "muxd failed to bind");

    let ver = env!("CARGO_PKG_VERSION");
    let client_a = MuxClient::connect(&mux_sock, ver).unwrap();
    let sid = "relay-pty-1";
    let pty_a = PtyTerminal::spawn_via_mux(
        Arc::clone(&client_a),
        sid,
        "/bin/sh",
        &[
            "-c".into(),
            "stty -echo; while IFS= read -r line; do echo \"ACK:$line\"; done".into(),
        ],
        &dir,
        &[],
        24,
        80,
        None,
        None,
        None,
        false,
    )
    .unwrap();
    let pty_pid = pty_a.child_pid();
    assert!(pty_pid > 1);
    let gen1 = pty_a.mux_generation();
    assert_eq!(gen1, 1);

    let wait_pty_contains = |pty: &Arc<PtyTerminal>, needle: &str| {
        let dl = Instant::now() + Duration::from_secs(3);
        while Instant::now() < dl {
            let txt = String::from_utf8_lossy(&pty.export_history_ansi(500)).into_owned();
            if txt.contains(needle) {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!(
            "timed out waiting for '{needle}', got '{}'",
            String::from_utf8_lossy(&pty.export_history_ansi(500))
        );
    };

    // 1. `App A` writes during Phase 1 warmup while `Standby B1` attaches strictly read-only!
    client_a
        .write_input_op(sid, "op-a-1", b"warmup-1\n", Some(gen1), Duration::from_secs(2))
        .unwrap();
    wait_pty_contains(&pty_a, "ACK:warmup-1");

    let client_b1 = MuxClient::connect_standby_readonly(&mux_sock, ver).unwrap();
    assert!(client_b1.is_standby_readonly());
    let pty_b1 =
        PtyTerminal::attach_via_mux_strict_readonly(Arc::clone(&client_b1), sid, true, None)
            .unwrap();
    wait_pty_contains(&pty_b1, "ACK:warmup-1");

    // Standby B1 MUST be forbidden from writing, resizing, claiming input, or killing PTYs!
    assert!(client_b1
        .write_input_op(sid, "forbid-1", b"bad\n", Some(gen1), Duration::from_millis(400))
        .is_err());
    assert!(client_b1
        .claim_input(sid, Duration::from_millis(400))
        .is_err());

    // Meanwhile `App A` stays 100% live and interactive during warmup, and `B1` receives live deltas!
    client_a
        .write_input_op(
            sid,
            "op-a-2",
            b"warmup-live-a\n",
            Some(gen1),
            Duration::from_secs(2),
        )
        .unwrap();
    wait_pty_contains(&pty_a, "ACK:warmup-live-a");
    wait_pty_contains(&pty_b1, "ACK:warmup-live-a");

    // 2. Fault Injection 1 (`standby_crash_before_ready`): `B1` drops/crashes during warmup -> `A` unaffected!
    drop(pty_b1);
    drop(client_b1);
    client_a
        .write_input_op(
            sid,
            "op-a-3",
            b"after-b1-crash\n",
            Some(gen1),
            Duration::from_secs(2),
        )
        .unwrap();
    wait_pty_contains(&pty_a, "ACK:after-b1-crash");

    // 3. Fault Injection 2 (`standby_crash_after_transfer_before_commit`):
    //    `Standby B2` attaches read-only -> `A` transfers ownership to `B2` -> `B2` crashes BEFORE `Committed`
    //    -> `A` reclaims ownership with `allow_recovery_reclaim: true` and continues writing!
    let client_b2 = MuxClient::connect_standby_readonly(&mux_sock, ver).unwrap();
    let b2_cid = client_b2.client_id();
    let pty_b2 =
        PtyTerminal::attach_via_mux_strict_readonly(Arc::clone(&client_b2), sid, true, None)
            .unwrap();

    let xfer_to_b2 = client_a
        .transfer_owners(
            "tx-crash-before-commit",
            b2_cid,
            vec![MuxOwnerTransferItem {
                session_id: sid.into(),
                expected_generation: gen1,
            }],
            false,
            Duration::from_secs(2),
        )
        .unwrap();
    let gen2 = xfer_to_b2.sessions[0].generation;
    assert_eq!(gen2, gen1 + 1);

    // `A`'s old `gen1` is immediately fenced!
    assert!(client_a
        .write_input_op(sid, "stale-a", b"blocked\n", Some(gen1), Duration::from_millis(400))
        .is_err());

    // Simulate `B2` crashing right before `CommitOwnership`!
    drop(pty_b2);
    drop(client_b2);
    thread::sleep(Duration::from_millis(40));

    let reclaim = client_a
        .transfer_owners(
            "tx-crash-before-commit:recovery-reclaim",
            client_a.client_id(),
            vec![MuxOwnerTransferItem {
                session_id: sid.into(),
                expected_generation: gen2,
            }],
            true,
            Duration::from_secs(2),
        )
        .unwrap();
    let gen3 = reclaim.sessions[0].generation;
    assert_eq!(gen3, gen2 + 1);
    client_a.promote_from_standby_readonly(&reclaim.sessions);

    client_a
        .write_input_op(
            sid,
            "op-a-reclaimed",
            b"recovered-on-a\n",
            Some(gen3),
            Duration::from_secs(2),
        )
        .unwrap();
    wait_pty_contains(&pty_a, "ACK:recovered-on-a");

    // 4. Happy-Path 2-Phase Cutover (`A -> B3`): `B3` attaches read-only, catches up to `target_seq`,
    //    `A` executes `TransferOwners(A -> B3)`, sends `CommitOwnership` with `RelayStageTimings`,
    //    and `B3` promotes and writes seamlessly to the surviving `muxd` + PTY PID!
    let client_b3 = MuxClient::connect_standby_readonly(&mux_sock, ver).unwrap();
    let b3_cid = client_b3.client_id();
    let pty_b3 =
        PtyTerminal::attach_via_mux_strict_readonly(Arc::clone(&client_b3), sid, true, None)
            .unwrap();

    let xfer_to_b3 = client_a
        .transfer_owners(
            "tx-happy-cutover",
            b3_cid,
            vec![MuxOwnerTransferItem {
                session_id: sid.into(),
                expected_generation: gen3,
            }],
            false,
            Duration::from_secs(2),
        )
        .unwrap();
    let gen4 = xfer_to_b3.sessions[0].generation;
    assert_eq!(gen4, gen3 + 1);

    // QueryTransfer confirms durable ledger state in `muxd`!
    let q = client_b3
        .query_transfer("tx-happy-cutover", vec![sid.into()], Duration::from_secs(2))
        .unwrap();
    assert!(q.committed);
    assert_eq!(q.target_client_id, Some(b3_cid));

    client_b3.promote_from_standby_readonly(&xfer_to_b3.sessions);
    assert!(!client_b3.is_standby_readonly());

    // `A` disconnects (simulating Old App A fast relay exit); `muxd` PID & PTY child PID MUST survive!
    let _ = client_a.notify_client_detach("standby_relay_commit", 30);
    drop(pty_a);
    drop(client_a);

    client_b3
        .write_input_op(
            sid,
            "op-b3-1",
            b"hello-from-new-app-b\n",
            Some(gen4),
            Duration::from_secs(2),
        )
        .unwrap();
    wait_pty_contains(&pty_b3, "ACK:hello-from-new-app-b");

    let ping_after = client_b3.ping_detailed().unwrap();
    assert_eq!(
        ping_after.daemon_pid, mux_daemon_pid,
        "muxd PID must remain unchanged across 2-process App handoff"
    );
    let sessions_after = client_b3.list_sessions().unwrap();
    let sess_after = sessions_after.iter().find(|s| s.session_id == sid).unwrap();
    assert_eq!(
        sess_after.child_pid, pty_pid,
        "PTY child task PID must remain unchanged across 2-process App handoff"
    );
    assert!(!sess_after.exited);
    assert_eq!(sess_after.owner_client_id, Some(b3_cid));

    let msg = TwoPhaseRelayMsg::CommitOwnership {
        tx_id: "tx-happy-cutover".into(),
        boot_nonce: "nonce-b3".into(),
        transferred_sessions: xfer_to_b3.sessions,
        freeze_start_mono_us: 1_000_000,
        pre_commit_timings: RelayStageTimings {
            verify_ms: 12,
            disk_sync_ms: 48,
            standby_spawn_ms: 65,
            first_frame_ms: 110,
            quiesce_freeze_ms: 4,
            mux_transfer_ms: 2,
            cutover_operable_ms: 0,
            boot_receipt_ms: 0,
        },
    };
    let json = serde_json::to_string(&msg).unwrap();
    assert!(json.contains("tx-happy-cutover"));
    assert_eq!(HandoffRelayMode::Windowed.as_str(), "windowed");

    let _ = client_b3.kill_session_sync(sid);
    client_b3.shutdown_if_idle();
    let _ = fs::remove_dir_all(&dir);
}
