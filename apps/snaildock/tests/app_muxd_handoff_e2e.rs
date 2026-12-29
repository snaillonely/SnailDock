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
use snaildock::relay::{
    recv_two_phase_relay_msg, send_two_phase_relay_msg, HandoffRelayMode, HandoffRelayServer,
    RelayStageTimings, TwoPhaseRelayMsg,
};
use snaildock::resolve_trust_root_for_data_dir;
use snaildock_storage::SnailDockStorage;
use snaildock_sys::{
    drain_offline_hook_envelopes, locate_workspace_binary, offline_hook_queue_dir,
    offline_hook_queue_path, send_ctl_request,
};
use snaildock_terminal::{MuxClient, MuxOwnerTransferItem, PtyTerminal, MUX_PROTOCOL_VERSION};
use snaildock_update::{
    compute_bundle_tree_seal, current_pid_start_identity, init_or_load_dev_trust_profile,
    parse_release_envelope, sha256_file_hex, ActivationPlan, ActivityInventory,
    AppleSignaturePolicy, ComponentId, DiskInventory, LiveComponentInventory, LocalFileSource,
    MacOsBundleAdapter, MuxdProbeState, PlanOptions, ProtocolRange, ReleasePayload,
    RuntimeInventory, UpdateEngine, DEV_BUNDLE_ID, UPDATE_ENGINE_SCHEMA_V2,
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

fn write_macho_fresh_inode(dst: &Path, bytes: &[u8]) {
    // Always write Mach-O bytes into a brand-new inode and atomically rename over `dst`
    // (removing any prior destination inode first) so macOS Apple Silicon's Unified Buffer Cache
    // never retains stale `CS_VALID`/`CS_INVALID` page hashes on an overwritten vnode (`P04`).
    let parent = dst.parent().unwrap();
    fs::create_dir_all(parent).unwrap();
    let tmp = parent.join(format!(
        ".{}.fresh-{}",
        dst.file_name().unwrap().to_string_lossy(),
        std::process::id()
    ));
    let _ = fs::remove_file(&tmp);
    fs::write(&tmp, bytes).unwrap();
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755)).unwrap();
    let _ = fs::remove_file(dst);
    fs::rename(&tmp, dst).unwrap();
}

fn stamp_app_code_fp_if_present(bin_path: &Path, new_fp64: &str) {
    assert_eq!(new_fp64.len(), 64);
    const PREFIX: &[u8] = b"@@SNAILDOCK_APP_CODE_FP_V2:";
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
        "expected @@SNAILDOCK_APP_CODE_FP_V2:<64hex>@@ marker in {}",
        bin_path.display()
    );
    write_macho_fresh_inode(bin_path, &bytes);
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
        (ComponentId::App, &snaildock_bin),
        (ComponentId::Muxd, &muxd_bin),
        (ComponentId::Hook, &hook_bin),
    ] {
        let dst = app_dir.join(cid.bundle_rel_path());
        let src_bytes = fs::read(src).unwrap();
        write_macho_fresh_inode(&dst, &src_bytes);
        // Strip DWARF debug sections (`-S`) into a fresh output file (`-o`) and rename into place
        // so Mach-O vnodes are never mutated in-place before ad-hoc signing (`P04`).
        let stripped_tmp = dst.with_extension("stripped-tmp");
        let _ = fs::remove_file(&stripped_tmp);
        if Command::new("/usr/bin/strip")
            .args([
                "-S",
                "-o",
                stripped_tmp.to_str().unwrap(),
                dst.to_str().unwrap(),
            ])
            .status()
            .is_ok_and(|st| st.success())
            && stripped_tmp.is_file()
        {
            fs::set_permissions(&stripped_tmp, fs::Permissions::from_mode(0o755)).unwrap();
            let _ = fs::remove_file(&dst);
            fs::rename(&stripped_tmp, &dst).unwrap();
        } else {
            let _ = fs::remove_file(&stripped_tmp);
        }
    }
    if let Some(fp) = override_code_fp {
        stamp_app_code_fp_if_present(&app_dir.join(ComponentId::App.bundle_rel_path()), fp);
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
            "UDRO",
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
        ComponentId::ALL.to_vec(),
        "2-process envelope MUST contain strictly [App, Muxd, Hook]"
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
    let trust = resolve_trust_root_for_data_dir(&data_dir).unwrap();
    let engine = UpdateEngine::open(&data_dir, trust, Arc::new(MacOsBundleAdapter::new())).unwrap();
    let cancel = snaildock_update::Cancellation::new();

    let src102 = LocalFileSource::new(&dmg102, &env102);
    let cand102 = engine.discover(&src102, &cancel).unwrap().unwrap();
    let ver102 = engine
        .prepare(&src102, &cand102, "tx-102", &cancel, |_| {})
        .unwrap();

    let app101_exe = app101.join(ComponentId::App.bundle_rel_path());
    let app101_fp = snaildock_update::extract_app_code_fingerprint(&app101_exe).unwrap();
    let mux101_exe = app101.join(ComponentId::Muxd.bundle_rel_path());
    let mux101_fp = snaildock_update::extract_muxd_code_fingerprint(&mux101_exe);
    let tree101 = compute_bundle_tree_seal(&app101).unwrap().tree_sha256;

    let inv101 = RuntimeInventory {
        host_os_version: "14.5".into(),
        host_arch: "arm64".into(),
        engine_schema: UPDATE_ENGINE_SCHEMA_V2,
        app: LiveComponentInventory {
            id: ComponentId::App,
            release_id: None,
            bootstrap_id: Some("boot-101".into()),
            version: ver.into(),
            build: 101,
            build_id: "app-b101".into(),
            component_hash: sha256_file_hex(&app101_exe).unwrap(),
            code_fingerprint: Some(app101_fp),
            pid: Some(std::process::id()),
            pid_start_identity: Some(current_pid_start_identity()),
            exec_generation: 0,
            writer_epoch: 1,
            protocols: BTreeMap::from([
                ("control".into(), ProtocolRange(1, 1)),
                ("mux".into(), ProtocolRange(MUX_PROTOCOL_VERSION, MUX_PROTOCOL_VERSION)),
                ("hook".into(), ProtocolRange(1, 1)),
                ("ctl".into(), ProtocolRange(1, 1)),
            ]),
            handoff_read: Some(ProtocolRange(1, 1)),
            handoff_write: Some(1),
            reachable: true,
            health_detail: Some("healthy".into()),
        },
        muxd: MuxdProbeState::Healthy {
            live: LiveComponentInventory {
                id: ComponentId::Muxd,
                release_id: None,
                bootstrap_id: Some("boot-101".into()),
                version: ver.into(),
                build: 101,
                build_id: "muxd-b101".into(),
                component_hash: sha256_file_hex(&mux101_exe).unwrap(),
                code_fingerprint: mux101_fp,
                pid: Some(std::process::id()),
                pid_start_identity: Some(current_pid_start_identity()),
                exec_generation: 0,
                writer_epoch: 0,
                protocols: BTreeMap::from([(
                    "mux".into(),
                    ProtocolRange(MUX_PROTOCOL_VERSION, MUX_PROTOCOL_VERSION),
                )]),
                handoff_read: Some(ProtocolRange(1, 1)),
                handoff_write: Some(1),
                reachable: true,
                health_detail: Some("healthy".into()),
            },
            live_pty_count: 2,
        },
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
        pending_install_unconfirmed: false,
    };

    // Case A: Build/signature-only delta (`b101 -> b102`, identical App code FP) WITHOUT `--relaunch-app`:
    // MUST return `ActivationPlan::InstallOnly`!
    let plan102_default = engine.plan(
        &ver102,
        &inv101,
        PlanOptions {
            explicit_relaunch_app: false,
            automatic: false,
        },
    );
    assert!(
        matches!(plan102_default, ActivationPlan::InstallOnly { .. }),
        "expected InstallOnly, got {plan102_default:?}"
    );

    // Case B: Build/signature-only delta WITH `--relaunch-app` (`explicit_relaunch_app: true`):
    // MUST plan explicit App standby relay (`ActivationPlan::Relay`)!
    let plan102_relaunch = engine.plan(
        &ver102,
        &inv101,
        PlanOptions {
            explicit_relaunch_app: true,
            automatic: false,
        },
    );
    assert!(
        matches!(plan102_relaunch, ActivationPlan::Relay { .. }),
        "expected Relay for explicit --relaunch-app verification, got {plan102_relaunch:?}"
    );

    // Case C: Genuine App code FP change (`b101 -> b103`) WITHOUT `--relaunch-app`:
    // MUST automatically plan 2-phase Standby Relay (`ActivationPlan::Relay`)!
    let src103 = LocalFileSource::new(&dmg103, &env103);
    let cand103 = engine.discover(&src103, &cancel).unwrap().unwrap();
    let ver103 = engine
        .prepare(&src103, &cand103, "tx-103", &cancel, |_| {})
        .unwrap();
    let plan103_auto_relay = engine.plan(
        &ver103,
        &inv101,
        PlanOptions {
            explicit_relaunch_app: false,
            automatic: false,
        },
    );
    assert!(
        matches!(plan103_auto_relay, ActivationPlan::Relay { .. }),
        "genuine App code delta must automatically trigger 2-phase Standby Relay, got {plan103_auto_relay:?}"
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

#[test]
fn two_process_status_doctor_parity_four_versions_convergence_and_codesign_guard() {
    use snaildock::relay::spawn_standby_relay_candidate_app;
    use snaildock_domain::{UpdateOperation, UpdatePhase};
    use snaildock_update::{
        AttemptRow, AttemptStatus, Cancellation, ComponentInstanceRow, InstalledBundleIdentity,
        RuntimeSetRecord, UpdateProxy,
    };

    let dir = make_temp_dir("p01-p04");
    let data_dir = dir.join("data");
    let target_app = dir.join("Target/SnailDock Dev.app");
    fs::create_dir_all(target_app.parent().unwrap()).unwrap();
    let (prof, _) = init_or_load_dev_trust_profile(
        &data_dir,
        Some(DEV_BUNDLE_ID),
        None,
        AppleSignaturePolicy::IsolatedDevAdHoc,
    )
    .unwrap();
    let trust = resolve_trust_root_for_data_dir(&data_dir).unwrap();
    let key_id = prof.key_id.clone();
    let priv_key = data_dir.join("dev-trust/dev-ed25519.pkcs8");

    let fp_a = "33".repeat(32);
    let fp_c = "44".repeat(32);

    // Build 21 (initial running baseline), Build 22 (running App & muxd), Build 23 (same code FP as 22),
    // and Build 24 (real code FP change).
    let (_b21_app, b21_dmg, b21_env) = assemble_3comp_dev_app_and_dmg(
        &dir.join("b21"),
        "0.1.10",
        21,
        Some(&fp_a),
        &key_id,
        &priv_key,
    );
    let (b22_app, b22_dmg, b22_env) = assemble_3comp_dev_app_and_dmg(
        &dir.join("b22"),
        "0.1.10",
        22,
        Some(&fp_a),
        &key_id,
        &priv_key,
    );
    let (b23_app, b23_dmg, b23_env) = assemble_3comp_dev_app_and_dmg(
        &dir.join("b23"),
        "0.1.10",
        23,
        Some(&fp_a),
        &key_id,
        &priv_key,
    );
    let (b24_app, b24_dmg, b24_env) = assemble_3comp_dev_app_and_dmg(
        &dir.join("b24"),
        "0.1.10",
        24,
        Some(&fp_c),
        &key_id,
        &priv_key,
    );

    assert!(Command::new("/usr/bin/ditto")
        .args([
            b23_app.to_str().unwrap(),
            target_app.to_str().unwrap(),
        ])
        .status()
        .unwrap()
        .success());

    let adapter = Arc::new(MacOsBundleAdapter::new());
    let engine = UpdateEngine::open(&data_dir, trust, adapter).unwrap();
    let cancel = Cancellation::new();

    let stage_rel = |dmg: &Path, env: &Path, tx: &str| {
        let src = LocalFileSource::new(dmg, env);
        let cand = engine.discover(&src, &cancel).unwrap().unwrap();
        engine.prepare(&src, &cand, tx, &cancel, |_| {}).unwrap()
    };
    let ver21 = stage_rel(&b21_dmg, &b21_env, "prep-21");
    let ver22 = stage_rel(&b22_dmg, &b22_env, "prep-22");
    let ver23 = stage_rel(&b23_dmg, &b23_env, "prep-23");

    let now = chrono::Utc::now().timestamp();
    let b22_app_hash = sha256_file_hex(&b22_app.join(ComponentId::App.bundle_rel_path())).unwrap();
    let b21_mux_hash = ver21
        .payload()
        .component(ComponentId::Muxd)
        .unwrap()
        .sha256
        .clone();

    engine
        .journal()
        .upsert_component_instance(&ComponentInstanceRow {
            role: ComponentId::App,
            release_id: Some(ver22.id()),
            bootstrap_id: None,
            component_hash: b22_app_hash,
            build_id: "app-0.1.10-b22".into(),
            pid: std::process::id(),
            pid_start_identity: current_pid_start_identity(),
            exec_generation: 0,
            protocol_json: "{\"control\":[1,1],\"mux\":[1,1]}".into(),
            writer_epoch: 1,
            health: "healthy".into(),
            tx_id: None,
            updated_at: now,
        })
        .unwrap();
    engine
        .journal()
        .upsert_component_instance(&ComponentInstanceRow {
            role: ComponentId::Muxd,
            release_id: Some(ver21.id()),
            bootstrap_id: None,
            component_hash: b21_mux_hash,
            build_id: "muxd-0.1.10-b21".into(),
            pid: std::process::id(),
            pid_start_identity: current_pid_start_identity(),
            exec_generation: 0,
            protocol_json: format!("{{\"mux\":[{MUX_PROTOCOL_VERSION},{MUX_PROTOCOL_VERSION}]}}"),
            writer_epoch: 0,
            health: "healthy".into(),
            tx_id: None,
            updated_at: now,
        })
        .unwrap();

    // Seed P02 scenario:
    // - `apply-legacy-21` stuck at `awaiting_shell_restart / committed` for Build 21
    // - `local-old-22` stuck at `waiting_safe / waiting` for Build 22
    // - `local-wait-23` stuck at `waiting_safe / waiting` for Build 23 (mouse drag)
    // - `apply-win-23` completes Build 23 (`installed_next_launch`, same code FP as Build 22)
    // - `chk-periodic` runs later (`UpdateOperation::Check`) and MUST NOT break parity!
    for att in [
        AttemptRow {
            tx_id: "apply-legacy-21".into(),
            target_release_id: Some(ver21.id()),
            source_runtime_set_id: None,
            operation: UpdateOperation::Apply,
            phase: UpdatePhase::AwaitingShellRestart,
            status: AttemptStatus::Committed,
            retry_after: None,
            created_at: now - 50,
            updated_at: now - 50,
            error_code: None,
            error_context: None,
            cleanup_pending: false,
        },
        AttemptRow {
            tx_id: "local-old-22".into(),
            target_release_id: Some(ver22.id()),
            source_runtime_set_id: None,
            operation: UpdateOperation::ImportLocal,
            phase: UpdatePhase::WaitingSafe,
            status: AttemptStatus::Waiting,
            retry_after: None,
            created_at: now - 30,
            updated_at: now - 30,
            error_code: None,
            error_context: Some("active modal".into()),
            cleanup_pending: false,
        },
        AttemptRow {
            tx_id: "local-wait-23".into(),
            target_release_id: Some(ver23.id()),
            source_runtime_set_id: None,
            operation: UpdateOperation::ImportLocal,
            phase: UpdatePhase::WaitingSafe,
            status: AttemptStatus::Waiting,
            retry_after: None,
            created_at: now - 4,
            updated_at: now - 4,
            error_code: None,
            error_context: Some("mouse drag gesture in progress".into()),
            cleanup_pending: false,
        },
    ] {
        engine.journal().save_attempt(&att).unwrap();
    }

    // `find_resumable_waiting_attempt` MUST find `local-wait-23` for Build 23!
    let resumable = engine
        .journal()
        .find_resumable_waiting_attempt(ver23.id())
        .unwrap()
        .expect("must find waiting attempt for Build 23");
    assert_eq!(resumable.tx_id, "local-wait-23");

    // Simulate `apply-win-23` finishing Build 23 in-place (`App` stays on Build 22, `muxd` on Build 21,
    // disk installed = Build 23, code_compatible = Build 23, desired = Build 23).
    let note = "已安装 v0.1.10 (build 23)，当前运行代码一致，下次启动生效";
    engine
        .journal()
        .save_attempt(&AttemptRow {
            tx_id: "apply-win-23".into(),
            target_release_id: Some(ver23.id()),
            source_runtime_set_id: None,
            operation: UpdateOperation::Apply,
            phase: UpdatePhase::FullyApplied,
            status: AttemptStatus::Completed,
            retry_after: None,
            created_at: now,
            updated_at: now,
            error_code: None,
            error_context: Some(note.into()),
            cleanup_pending: false,
        })
        .unwrap();

    let mut dep = engine.journal().load_deployment().unwrap();
    let rt_set = RuntimeSetRecord {
        set_id: format!("set-{}", ver22.id().to_hex()),
        app_release: Some(ver22.id().to_hex()),
        muxd_release: Some(ver21.id().to_hex()),
        hook_release: Some(ver22.id().to_hex()),
        verified_healthy_at: Some(now),
    };
    dep.current_runtime_set = Some(rt_set.clone());
    dep.last_known_good_set = Some(rt_set);
    dep.desired_release_id = Some(ver23.id());
    dep.pending_app_release_id = None;
    dep.status_meta.has_managed_disk_bundle = true;
    dep.status_meta.app_code_matched_release_id = Some(ver23.id());
    dep.installed_bundle_identity = Some(InstalledBundleIdentity {
        path: target_app.to_string_lossy().into_owned(),
        bundle_id: DEV_BUNDLE_ID.into(),
        version: "0.1.10".into(),
        build: 23,
        tree_sha256: ver23.payload().bundle.tree_sha256.clone(),
        release_id: Some(ver23.id()),
        bootstrap_id: None,
        verified_at: now,
    });
    engine.journal().save_deployment(&dep).unwrap();
    engine.journal().mark_release_healthy(ver22.id(), now).unwrap();

    let converged = engine
        .journal()
        .converge_open_attempts_for_applied_release(ver23.id(), Some("apply-win-23"), Some(note))
        .unwrap();
    assert!(converged >= 3, "expected all 3 residual open attempts to converge, got {converged}");
    assert!(
        engine.journal().list_open_attempts().unwrap().is_empty(),
        "P02: zero open/waiting attempts may remain after target release applies"
    );
    let wait23_after = engine.journal().load_attempt("local-wait-23").unwrap().unwrap();
    assert_eq!(wait23_after.phase, UpdatePhase::FullyApplied);
    assert_eq!(wait23_after.status, AttemptStatus::Completed);
    let old22_after = engine.journal().load_attempt("local-old-22").unwrap().unwrap();
    assert_eq!(old22_after.status, AttemptStatus::Cancelled);
    let leg21_after = engine.journal().load_attempt("apply-legacy-21").unwrap().unwrap();
    assert_eq!(leg21_after.status, AttemptStatus::Completed);

    // Append a periodic background `Check` attempt (even a failed offline check!) and assert
    // `status` (`snapshot_from_journal_with_target`) and `doctor` (`doctor_report`) STILL agree 100%!
    engine
        .journal()
        .save_attempt(&AttemptRow {
            tx_id: "chk-offline-poll".into(),
            target_release_id: None,
            source_runtime_set_id: None,
            operation: UpdateOperation::Check,
            phase: UpdatePhase::Idle,
            status: AttemptStatus::RetryableFailed,
            retry_after: Some(now + 60),
            created_at: now + 5,
            updated_at: now + 5,
            error_code: Some("network_unreachable".into()),
            error_context: Some("offline check".into()),
            cleanup_pending: false,
        })
        .unwrap();

    let snap = engine
        .snapshot_from_journal_with_target(1, true, Some(&target_app))
        .unwrap();
    let doc = engine
        .doctor_report(Some(&target_app), &UpdateProxy::System, true)
        .unwrap();

    // P01: `status` == `doctor` parity!
    assert_eq!(snap.phase, UpdatePhase::FullyApplied);
    assert_eq!(snap.result, "installed_next_launch");
    assert_eq!(snap.next_action, "none");
    assert_eq!(doc["evaluated_status"]["phase"], "fully_applied");
    assert_eq!(doc["evaluated_status"]["result"], "installed_next_launch");
    assert_eq!(doc["evaluated_status"]["next_action"], "none");
    assert_eq!(doc["open_attempts"].as_array().unwrap().len(), 0);

    // P03: All 4 version identities strictly separated + protected from GC!
    assert_eq!(snap.runtime_components.len(), 2, "must contain only 2-process roles");
    let app_rt = snap
        .runtime_components
        .iter()
        .find(|c| c.role == "app")
        .unwrap();
    let mux_rt = snap
        .runtime_components
        .iter()
        .find(|c| c.role == "muxd")
        .unwrap();
    assert_eq!(app_rt.build, 22);
    assert_eq!(app_rt.release_id.as_deref(), Some(ver22.id().to_hex().as_str()));
    assert_eq!(mux_rt.build, 21);
    assert_eq!(mux_rt.release_id.as_deref(), Some(ver21.id().to_hex().as_str()));
    assert_eq!(snap.installed_release.as_ref().unwrap().build, 23);
    assert_eq!(
        snap.installed_release.as_ref().unwrap().release_id,
        ver23.id().to_hex()
    );
    assert_eq!(snap.code_compatible_release.as_ref().unwrap().build, 23);
    assert_eq!(snap.desired_release.as_ref().unwrap().build, 23);
    assert_eq!(doc["version_identities"]["disk_installed"]["build"], 23);
    assert_eq!(doc["version_identities"]["code_compatible"]["build"], 23);
    assert_eq!(doc["version_identities"]["target_desired"]["build"], 23);

    // Run GC (`keep_recent_healthy = 1`) and verify ALL referenced versions (21, 22, 23) survive!
    let _gc = engine.store().gc_unreferenced(engine.journal(), 1).unwrap();
    assert!(engine.store().release_dir(ver21.id()).is_dir(), "GC must keep running muxd Build 21");
    assert!(engine.store().release_dir(ver22.id()).is_dir(), "GC must keep running App Build 22");
    assert!(engine.store().release_dir(ver23.id()).is_dir(), "GC must keep disk/compatible Build 23");

    // Now simulate Build 24 real code-change relay completing (`App` = Build 24, `muxd` = Build 21)!
    let ver24 = stage_rel(&b24_dmg, &b24_env, "prep-24");
    assert!(Command::new("/usr/bin/ditto")
        .args([
            b24_app.to_str().unwrap(),
            target_app.to_str().unwrap(),
        ])
        .status()
        .unwrap()
        .success());
    let b24_app_hash = sha256_file_hex(&b24_app.join(ComponentId::App.bundle_rel_path())).unwrap();
    engine
        .journal()
        .upsert_component_instance(&ComponentInstanceRow {
            role: ComponentId::App,
            release_id: Some(ver24.id()),
            bootstrap_id: None,
            component_hash: b24_app_hash,
            build_id: "app-0.1.10-b24".into(),
            pid: std::process::id(),
            pid_start_identity: current_pid_start_identity(),
            exec_generation: 0,
            protocol_json: "{\"control\":[1,1],\"mux\":[1,1]}".into(),
            writer_epoch: 1,
            health: "healthy".into(),
            tx_id: Some("relay-24".into()),
            updated_at: now + 10,
        })
        .unwrap();
    let mut dep24 = engine.journal().load_deployment().unwrap();
    dep24.desired_release_id = Some(ver24.id());
    dep24.status_meta.app_code_matched_release_id = Some(ver24.id());
    dep24.current_runtime_set = Some(RuntimeSetRecord {
        set_id: format!("set-{}", ver24.id().to_hex()),
        app_release: Some(ver24.id().to_hex()),
        muxd_release: Some(ver21.id().to_hex()),
        hook_release: Some(ver24.id().to_hex()),
        verified_healthy_at: Some(now + 10),
    });
    dep24.installed_bundle_identity = Some(InstalledBundleIdentity {
        path: target_app.to_string_lossy().into_owned(),
        bundle_id: DEV_BUNDLE_ID.into(),
        version: "0.1.10".into(),
        build: 24,
        tree_sha256: ver24.payload().bundle.tree_sha256.clone(),
        release_id: Some(ver24.id()),
        bootstrap_id: None,
        verified_at: now + 10,
    });
    engine.journal().save_deployment(&dep24).unwrap();
    let snap24 = engine
        .snapshot_from_journal_with_target(2, true, Some(&target_app))
        .unwrap();
    let doc24 = engine
        .doctor_report(Some(&target_app), &UpdateProxy::System, true)
        .unwrap();
    assert_eq!(snap24.phase, UpdatePhase::FullyApplied);
    assert_eq!(snap24.result, "fully_applied");
    assert_eq!(doc24["evaluated_status"]["phase"], "fully_applied");
    assert_eq!(doc24["evaluated_status"]["result"], "fully_applied");

    // P04: Corrupt 1 byte inside an un-resigned copy of `SnailDock Dev.app/Contents/MacOS/snaildock`
    // and assert `spawn_standby_relay_candidate_app` rejects it cleanly BEFORE `execve` (zero SIGKILL crash!).
    let corrupt_app = dir.join("Corrupt/SnailDock Dev.app");
    fs::create_dir_all(corrupt_app.parent().unwrap()).unwrap();
    assert!(Command::new("/usr/bin/ditto")
        .args([
            b24_app.to_str().unwrap(),
            corrupt_app.to_str().unwrap(),
        ])
        .status()
        .unwrap()
        .success());
    let corrupt_exe = corrupt_app.join(ComponentId::App.bundle_rel_path());
    let mut bad_bytes = fs::read(&corrupt_exe).unwrap();
    // Mutate the embedded code-FP marker without re-signing so Mach-O code signature becomes invalid.
    const MARK: &[u8] = b"@@SNAILDOCK_APP_CODE_FP_V2:";
    let pos = bad_bytes
        .windows(MARK.len())
        .position(|w| w == MARK)
        .expect("marker present");
    bad_bytes[pos + MARK.len()] ^= 0x01;
    write_macho_fresh_inode(&corrupt_exe, &bad_bytes);

    let spawn_err = spawn_standby_relay_candidate_app(
        &corrupt_app,
        &dir.join("unused-relay.sock"),
        "tx-bad-codesign",
        "nonce-bad",
        HandoffRelayMode::Windowed,
        true,
    )
    .expect_err("must refuse to exec standby candidate with invalid Mach-O code signature");
    let err_msg = format!("{spawn_err:#}");
    assert!(
        err_msg.contains("invalid macOS code signature"),
        "unexpected error message: {err_msg}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn stage01_02_unified_manager_tx_isolation_policy_readonly_and_cli_guards() {
    use parking_lot::Mutex;
    use snaildock::{
        wait_for_tx_terminal, AppUpdatePolicy, BootRunningIdentity, PausableShellCtlServer,
        TestUpdateManagerOptions, UnifiedAppUpdateManager,
    };
    use snaildock_domain::{
        ComponentReleaseInfo, ShellControlRequest, ShellControlResponse, UpdatePhase,
        UpdatePolicyDto, WorkerUpdateAction,
    };
    use snaildock_update::{
        encode_hex_lower, generate_ed25519_keypair, sign_release_payload, ArchiveSpec,
        AttemptStatus, BundleAdapter, BundleSpec, BundleVerificationReport, Cancellation,
        ComponentSpec, DownloadProgress, ErrorStage, InstalledBundleCheck, ReleaseCandidate,
        ReleaseChannel, ReleaseSource, TrustRoot, TrustedPublicKey, UpdateError, UpdateErrorCode,
        UpdateProxy, UpdateResult, ENVELOPE_FORMAT_V2, PRODUCT_NAME,
    };
    use std::sync::atomic::AtomicBool;

    struct FastBundleAdapter {
        sources: Mutex<BTreeMap<String, PathBuf>>,
    }

    impl FastBundleAdapter {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                sources: Mutex::new(BTreeMap::new()),
            })
        }

        fn register(&self, dmg_sha: &str, app_dir: PathBuf) {
            self.sources.lock().insert(dmg_sha.to_string(), app_dir);
        }
    }

    fn copy_tree(src: &Path, dst: &Path) -> UpdateResult<()> {
        fs::create_dir_all(dst).map_err(|e| {
            UpdateError::with_source(ErrorStage::Stage, UpdateErrorCode::DiskInstallFailed, "mkdir", e)
        })?;
        for ent in fs::read_dir(src).unwrap() {
            let ent = ent.unwrap();
            let sp = ent.path();
            let dp = dst.join(ent.file_name());
            if sp.is_dir() {
                copy_tree(&sp, &dp)?;
            } else {
                fs::copy(&sp, &dp).unwrap();
                let _ = fs::set_permissions(&dp, fs::metadata(&sp).unwrap().permissions());
            }
        }
        Ok(())
    }

    impl BundleAdapter for FastBundleAdapter {
        fn extract_app_from_dmg(
            &self,
            verified_dmg: &Path,
            _expected_app_name: &str,
            dest_app_dir: &Path,
        ) -> UpdateResult<()> {
            let sha = sha256_file_hex(verified_dmg)?;
            let src = self.sources.lock().get(&sha).cloned().ok_or_else(|| {
                UpdateError::new(
                    ErrorStage::Extract,
                    UpdateErrorCode::ArchiveInvalid,
                    format!("unregistered test DMG {sha}"),
                )
            })?;
            copy_tree(&src, dest_app_dir)
        }

        fn verify_staged_bundle(
            &self,
            app_bundle: &Path,
            payload: &ReleasePayload,
            trust: &TrustRoot,
        ) -> UpdateResult<BundleVerificationReport> {
            snaildock_update::verify_bundle_structure_and_components(app_bundle, payload)?;
            let tree_seal = compute_bundle_tree_seal(app_bundle)?;
            if tree_seal.tree_sha256 != payload.bundle.tree_sha256 {
                return Err(UpdateError::new(
                    ErrorStage::Verify,
                    UpdateErrorCode::BundleTreeMismatch,
                    "tree seal mismatch",
                ));
            }
            Ok(BundleVerificationReport {
                verified_at_epoch: chrono::Utc::now().timestamp(),
                bundle_id: payload.bundle_id.clone(),
                version: payload.version.clone(),
                build: payload.build,
                team_id: trust.apple_team_id.clone(),
                signature_policy: trust.apple_signature_policy,
                notarization_status: "isolated_dev_adhoc".into(),
                tree_seal,
            })
        }

        fn inspect_installed_bundle(
            &self,
            app_bundle: &Path,
            trust: &TrustRoot,
        ) -> UpdateResult<InstalledBundleCheck> {
            let plist = snaildock_update::read_bundle_plist_meta(app_bundle)?;
            let tree_seal = compute_bundle_tree_seal(app_bundle)?;
            Ok(InstalledBundleCheck {
                bundle_id: plist.bundle_id,
                version: plist.short_version,
                build: plist.build_number,
                team_id: trust.apple_team_id.clone(),
                tree_seal,
            })
        }

        fn copy_verified_bundle(&self, src_app: &Path, dst_app: &Path) -> UpdateResult<()> {
            if dst_app.exists() {
                let _ = fs::remove_dir_all(dst_app);
            }
            copy_tree(src_app, dst_app)
        }

        fn probe_component_release_info(
            &self,
            _binary_path: &Path,
            _isolated_data_dir: &Path,
        ) -> UpdateResult<ComponentReleaseInfo> {
            Ok(snaildock_domain::build_component_release_info(
                "app",
                &[
                    ("control", (1, 1)),
                    ("mux", (1, 1)),
                    ("hook", (1, 1)),
                    ("ctl", (1, 1)),
                ],
                None,
                Some((1, 1)),
                Some(1),
                None,
                None,
            ))
        }
    }

    fn make_fast_3comp_fixture(
        work_dir: &Path,
        adapter: &FastBundleAdapter,
        ver: &str,
        build: u64,
        code_fp: &str,
        key_id: &str,
        pkcs8: &[u8],
    ) -> (PathBuf, PathBuf, PathBuf) {
        fs::create_dir_all(work_dir).unwrap();
        let app_dir = work_dir.join("SnailDock Dev.app");
        write_plist(&app_dir, DEV_BUNDLE_ID, "snaildock", ver, build, false);
        write_plist(
            &app_dir.join("Contents/Helpers/SnailDockMuxd.app"),
            &format!("{DEV_BUNDLE_ID}.muxd"),
            "snaildock-muxd",
            ver,
            build,
            true,
        );
        let app_bytes = format!(
            "#!/bin/sh\n# build={build}\n# @@SNAILDOCK_APP_CODE_FP_V2:{code_fp}@@\n"
        );
        let mux_bytes = format!(
            "#!/bin/sh\n# muxd-b{build}\n# @@SNAILDOCK_MUXD_CODE_FP_V2:{}@@\n",
            "55".repeat(32)
        );
        let hook_bytes = format!("#!/bin/sh\n# hook-b{build}\n");
        for (cid, body) in [
            (ComponentId::App, app_bytes.as_bytes()),
            (ComponentId::Muxd, mux_bytes.as_bytes()),
            (ComponentId::Hook, hook_bytes.as_bytes()),
        ] {
            write_macho_fresh_inode(&app_dir.join(cid.bundle_rel_path()), body);
        }
        let seal = compute_bundle_tree_seal(&app_dir).unwrap();
        let dmg_path = work_dir.join(format!("SnailDock-Dev-{ver}-{build}-macos-arm64.dmg"));
        fs::write(&dmg_path, format!("fixture-dmg-{ver}-b{build}-{}", seal.tree_sha256)).unwrap();
        let dmg_sha = sha256_file_hex(&dmg_path).unwrap();
        let dmg_size = fs::metadata(&dmg_path).unwrap().len();
        adapter.register(&dmg_sha, app_dir.clone());

        let mut components = Vec::new();
        for cid in ComponentId::ALL {
            let rel = cid.bundle_rel_path();
            let abs = app_dir.join(rel);
            let sha = sha256_file_hex(&abs).unwrap();
            let sz = fs::metadata(&abs).unwrap().len();
            let mut protocols = BTreeMap::new();
            match cid {
                ComponentId::App => {
                    protocols.insert("control".into(), ProtocolRange(1, 1));
                    protocols.insert("mux".into(), ProtocolRange(1, 1));
                    protocols.insert("hook".into(), ProtocolRange(1, 1));
                    protocols.insert("ctl".into(), ProtocolRange(1, 1));
                }
                ComponentId::Muxd => {
                    protocols.insert("mux".into(), ProtocolRange(1, 1));
                }
                ComponentId::Hook => {
                    protocols.insert("hook".into(), ProtocolRange(1, 1));
                    protocols.insert("ctl".into(), ProtocolRange(1, 1));
                }
            }
            components.push(ComponentSpec {
                id: cid,
                path: rel.to_string(),
                sha256: sha,
                size: sz,
                code_id: cid.expected_code_id(DEV_BUNDLE_ID),
                build_id: format!("fast-b{build}"),
                protocols,
                handoff_read: matches!(cid, ComponentId::App | ComponentId::Muxd)
                    .then_some(ProtocolRange(1, 1)),
                handoff_write: matches!(cid, ComponentId::App | ComponentId::Muxd).then_some(1),
            });
        }
        let payload = ReleasePayload {
            schema: UPDATE_ENGINE_SCHEMA_V2,
            product: PRODUCT_NAME.into(),
            bundle_id: DEV_BUNDLE_ID.into(),
            channel: ReleaseChannel::Dev,
            platform: "macos".into(),
            arch: "arm64".into(),
            version: ver.into(),
            build,
            release_tag: format!("dev-{ver}-b{build}"),
            commit: "0123456789abcdef0123456789abcdef01234567".into(),
            published_at: "2026-12-29T00:00:00Z".into(),
            key_id: key_id.into(),
            min_macos: "13.0".into(),
            min_update_engine_schema: UPDATE_ENGINE_SCHEMA_V2,
            apple_team_id: String::new(),
            archive: ArchiveSpec {
                format: "dmg".into(),
                asset_name: dmg_path.file_name().unwrap().to_string_lossy().into_owned(),
                size: dmg_size,
                sha256: dmg_sha,
            },
            bundle: BundleSpec {
                name: "SnailDock Dev.app".into(),
                tree_sha256: seal.tree_sha256,
                entry_count: seal.entry_count,
                total_file_bytes: seal.total_file_bytes,
                components,
            },
        };
        let (_env, raw_env) = sign_release_payload(pkcs8, key_id, &payload).unwrap();
        assert_eq!(_env.format, ENVELOPE_FORMAT_V2);
        let env_path = work_dir.join(format!("snaildock-release-b{build}.json"));
        fs::write(&env_path, raw_env).unwrap();
        (app_dir, dmg_path, env_path)
    }

    struct GatedLocalSource {
        inner: LocalFileSource,
        entered_fetch: Arc<AtomicBool>,
        release_gate: Arc<AtomicBool>,
    }

    impl ReleaseSource for GatedLocalSource {
        fn label(&self) -> &str {
            "gated-local-test-source"
        }

        fn discover(
            &self,
            trust: &TrustRoot,
            cancel: &Cancellation,
        ) -> UpdateResult<Option<ReleaseCandidate>> {
            self.inner.discover(trust, cancel)
        }

        fn fetch_archive(
            &self,
            candidate: &ReleaseCandidate,
            downloads_dir: &Path,
            packages_dir: &Path,
            cancel: &Cancellation,
            on_progress: &mut dyn FnMut(DownloadProgress),
        ) -> UpdateResult<PathBuf> {
            self.entered_fetch.store(true, Ordering::Release);
            let dl = Instant::now() + Duration::from_secs(10);
            while !self.release_gate.load(Ordering::Acquire) {
                if cancel.is_cancelled() {
                    return Err(UpdateError::new(
                        ErrorStage::Download,
                        UpdateErrorCode::Cancelled,
                        "download cancelled",
                    ));
                }
                assert!(Instant::now() < dl, "timed out waiting on test download gate");
                thread::sleep(Duration::from_millis(5));
            }
            if cancel.is_cancelled() {
                return Err(UpdateError::new(
                    ErrorStage::Download,
                    UpdateErrorCode::Cancelled,
                    "download cancelled",
                ));
            }
            self.inner
                .fetch_archive(candidate, downloads_dir, packages_dir, cancel, on_progress)
        }
    }

    // 1. Strict CLI argument & deleted command rejection (never launches GUI or upgrades!)
    let snaildock_bin = locate_workspace_binary("snaildock");
    for bad_argv in [
        &["reload-ui"][..],
        &["--direct"][..],
        &["--unknown-flag"][..],
        &["bogus-subcmd"][..],
        &["update", "restart-shell"][..],
        &["update", "apply", "--restart-shell"][..],
        &["update", "import-local", "/tmp/a.dmg", "/tmp/b.json", "--restart-shell"][..],
        &["update", "status", "--bogus-opt"][..],
    ] {
        let out = Command::new(&snaildock_bin)
            .args(bad_argv)
            .env("SNAILDOCK_DATA_DIR", "/tmp/sd-cli-guard-never-touch")
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(1),
            "expected exit code 1 for bad argv {bad_argv:?}, stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // 2. Build isolated 3-component packages:
    let dir = make_temp_dir("s01-s02-mgr");
    let data_dir = dir.join("data");
    let target_app = dir.join("Target/SnailDock Dev.app");
    let ctl_sock = dir.join("shell-ctl.sock");
    let mux_sock = dir.join("mux.sock");
    fs::create_dir_all(target_app.parent().unwrap()).unwrap();

    let (pkcs8, pub_bytes) = generate_ed25519_keypair().unwrap();
    let key_id = "dev-test-2026".to_string();
    let trust = TrustRoot {
        channel: ReleaseChannel::Dev,
        bundle_id: DEV_BUNDLE_ID.into(),
        github_repo: "snaildock/test".into(),
        trusted_keys: vec![TrustedPublicKey {
            key_id: key_id.clone(),
            public_key_hex: encode_hex_lower(&pub_bytes),
            public_key_bytes: pub_bytes,
        }],
        apple_team_id: None,
        apple_signature_policy: AppleSignaturePolicy::IsolatedDevAdHoc,
    };
    let _ = encode_hex_lower(&pub_bytes);

    let fp_a = "aa".repeat(32);
    let fp_b1 = "b1".repeat(32);
    let fp_b2 = "b2".repeat(32);
    let fp_b3 = "b3".repeat(32);

    let fast_adapter = FastBundleAdapter::new();
    let (b30_app, _b30_dmg, _b30_env) = make_fast_3comp_fixture(
        &dir.join("b30"),
        &fast_adapter,
        "0.1.11",
        30,
        &fp_a,
        &key_id,
        &pkcs8,
    );
    let (_b31_app, b31_dmg, b31_env) = make_fast_3comp_fixture(
        &dir.join("b31"),
        &fast_adapter,
        "0.1.11",
        31,
        &fp_b1,
        &key_id,
        &pkcs8,
    );
    let (b32_app, b32_dmg, b32_env) = make_fast_3comp_fixture(
        &dir.join("b32"),
        &fast_adapter,
        "0.1.11",
        32,
        &fp_b2,
        &key_id,
        &pkcs8,
    );
    let (_b33_app, b33_dmg, b33_env) = make_fast_3comp_fixture(
        &dir.join("b33"),
        &fast_adapter,
        "0.1.11",
        33,
        &fp_b3,
        &key_id,
        &pkcs8,
    );

    copy_tree(&b30_app, &target_app).unwrap();
    let b30_exe_hash =
        sha256_file_hex(&b30_app.join(ComponentId::App.bundle_rel_path())).unwrap();
    let b32_exe_hash =
        sha256_file_hex(&b32_app.join(ComponentId::App.bundle_rel_path())).unwrap();

    let adapter: Arc<dyn BundleAdapter> = fast_adapter;
    let engine = Arc::new(UpdateEngine::open(&data_dir, trust, adapter).unwrap());
    let owner_lock = engine.try_acquire_owner_lock().unwrap();
    engine.import_bootstrap_anchor(&target_app).unwrap();
    let engine_owner_lock = Arc::new(Mutex::new(Some(owner_lock)));

    let app_active_flag = Arc::new(AtomicBool::new(true));
    let mouse_drag_flag = Arc::new(AtomicBool::new(false));
    let ime_flag = Arc::new(AtomicBool::new(false));
    let relay_calls: Arc<Mutex<Vec<(String, u64, bool)>>> = Arc::new(Mutex::new(Vec::new()));

    let act_active = Arc::clone(&app_active_flag);
    let act_drag = Arc::clone(&mouse_drag_flag);
    let act_ime = Arc::clone(&ime_flag);
    let relay_calls_hook = Arc::clone(&relay_calls);
    let engine_for_hook = Arc::clone(&engine);
    let b32_app_for_hook = b32_app.clone();
    let target_app_for_hook = target_app.clone();

    let mgr = UnifiedAppUpdateManager::new_for_tests(
        Arc::clone(&engine),
        Arc::clone(&engine_owner_lock),
        TestUpdateManagerOptions {
            policy: AppUpdatePolicy::default(),
            proxy: UpdateProxy::Off,
            mux_sock: mux_sock.clone(),
            app_bundle: Some(target_app.clone()),
            boot_identity: BootRunningIdentity {
                version: "0.1.11".into(),
                build: 30,
                exe_hash: b30_exe_hash,
                code_fp: Some(fp_a),
            },
            recovery_blocked: None,
            release_source: None,
            activity_probe: Some(Arc::new(move || {
                (
                    ActivityInventory {
                        app_active: act_active.load(Ordering::Acquire),
                        mouse_drag_active: act_drag.load(Ordering::Acquire),
                        ime_marked_text: act_ime.load(Ordering::Acquire),
                        ..Default::default()
                    },
                    None,
                    Vec::new(),
                )
            })),
            standby_relay_hook: Some(Arc::new(move |tx_id, verified_opt, silent| {
                let bld = verified_opt.map(|v| v.build()).unwrap_or(0);
                relay_calls_hook
                    .lock()
                    .push((tx_id.to_string(), bld, silent));
                if let Some(v) = verified_opt {
                    let now = chrono::Utc::now().timestamp();
                    if v.build() == 32 {
                        let _ = fs::remove_dir_all(&target_app_for_hook);
                        copy_tree(&b32_app_for_hook, &target_app_for_hook).unwrap();
                    }
                    if let Ok(mut dep) = engine_for_hook.journal().load_deployment() {
                        dep.desired_release_id = Some(v.id());
                        dep.pending_app_release_id = None;
                        dep.pending_install_json = None;
                        dep.status_meta.waiting_safe_reason = None;
                        dep.status_meta.deferred_components.clear();
                        let _ = engine_for_hook.journal().save_deployment(&dep);
                    }
                    let _ = engine_for_hook.journal().save_attempt(&snaildock_update::AttemptRow {
                        tx_id: tx_id.to_string(),
                        target_release_id: Some(v.id()),
                        source_runtime_set_id: None,
                        operation: snaildock_domain::UpdateOperation::Apply,
                        phase: UpdatePhase::FullyApplied,
                        status: AttemptStatus::Completed,
                        retry_after: None,
                        created_at: now,
                        updated_at: now,
                        error_code: None,
                        error_context: Some("simulated standby relay cutover".into()),
                        cleanup_pending: false,
                    });
                    let _ = engine_for_hook
                        .journal()
                        .converge_open_attempts_for_applied_release(
                            v.id(),
                            Some(tx_id),
                            Some("simulated standby relay cutover"),
                        );
                }
                let mut snap = snaildock_domain::UpdateSnapshotDto::default();
                snap.tx_id = Some(tx_id.to_string());
                snap.phase = UpdatePhase::FullyApplied;
                snap.result = "fully_applied".into();
                Ok(snap)
            })),
        },
    );
    mgr.sync_boot_runtime_to_journal();

    let mgr_ctl = Arc::clone(&mgr);
    let ctl_srv = Arc::new(
        PausableShellCtlServer::start(
            ctl_sock.clone(),
            None,
            false,
            Arc::new(move |req| mgr_ctl.handle_control_request(req)),
        )
        .unwrap(),
    );
    mgr.attach_shell_ctl(Arc::clone(&ctl_srv));

    // 3. B6: Verify consecutive `Status` and `UpdateDoctor` queries perform ZERO SQLite writes!
    let db_path = engine.journal().db_path().to_path_buf();
    let wal_path = db_path.with_extension("db-wal");
    let read_db_sig = || -> (Vec<u8>, Vec<u8>) {
        (
            fs::read(&db_path).unwrap_or_default(),
            fs::read(&wal_path).unwrap_or_default(),
        )
    };
    let before_queries = read_db_sig();
    for _ in 0..8 {
        match mgr.handle_control_request(ShellControlRequest::Status) {
            ShellControlResponse::Snapshot { snapshot } => {
                assert!(snapshot.live_probed);
                assert_eq!(snapshot.runtime_components[0].build, 30);
            }
            other => panic!("unexpected Status response: {other:?}"),
        }
        match mgr.handle_control_request(ShellControlRequest::UpdateDoctor) {
            ShellControlResponse::Doctor { report } => {
                assert!(report["evaluated_status"].is_object());
            }
            other => panic!("unexpected Doctor response: {other:?}"),
        }
    }
    assert_eq!(
        before_queries,
        read_db_sig(),
        "B6: consecutive Status and UpdateDoctor queries must not mutate state.db or state.db-wal"
    );

    // 4. Stage & defer Build 31 FIRST (`high_water_build = 31`) while `mouse_drag_active = true` -> parks `tx_31` at `WaitingSafe`.
    mouse_drag_flag.store(true, Ordering::Release);
    let tx_31 = match mgr.handle_control_request(ShellControlRequest::UpdateImportLocal {
        dmg_path: b31_dmg.to_string_lossy().into_owned(),
        envelope_path: b31_env.to_string_lossy().into_owned(),
        stage_only: false,
        explicit_shell_restart: false,
    }) {
        ShellControlResponse::Snapshot { snapshot } => {
            assert_eq!(snapshot.phase, UpdatePhase::WaitingSafe);
            snapshot.tx_id.expect("tx_31")
        }
        other => panic!("expected WaitingSafe for Build 31 during drag, got {other:?}"),
    };
    mouse_drag_flag.store(false, Ordering::Release);

    // 5. A1: Wrong-tx `cancel` during Build 32 (`B`) download MUST leave `B` running, and `--wait`
    //    timeout via `StatusForTx` returns `pending_timeout` preserving `B`'s `tx_id`!
    let entered_b = Arc::new(AtomicBool::new(false));
    let gate_b = Arc::new(AtomicBool::new(false));
    mgr.set_release_source_for_tests(Some(Arc::new(GatedLocalSource {
        inner: LocalFileSource::new(&b32_dmg, &b32_env),
        entered_fetch: Arc::clone(&entered_b),
        release_gate: Arc::clone(&gate_b),
    })));

    let mgr_prep = Arc::clone(&mgr);
    let prep_handle =
        thread::spawn(move || mgr_prep.handle_control_request(ShellControlRequest::UpdatePrepare));
    let wait_enter_dl = Instant::now() + Duration::from_secs(15);
    while !entered_b.load(Ordering::Acquire) {
        if prep_handle.is_finished() {
            let early = prep_handle.join().unwrap();
            panic!("UpdatePrepare exited before entering fetch_archive: {early:?}");
        }
        assert!(
            Instant::now() < wait_enter_dl,
            "timed out waiting for UpdatePrepare to enter fetch_archive"
        );
        thread::sleep(Duration::from_millis(5));
    }
    let active_snap = mgr.snapshot();
    let tx_b = active_snap.tx_id.clone().expect("active prepare tx_id");
    assert_eq!(active_snap.phase, UpdatePhase::Downloading);
    assert!(active_snap.can_cancel);

    match mgr.handle_control_request(ShellControlRequest::UpdateCancel {
        tx_id: Some(tx_31.clone()),
    }) {
        ShellControlResponse::Error { code, .. } => assert_eq!(code, "not_found"),
        other => panic!("expected NotFound on wrong-tx CLI cancel, got {other:?}"),
    }
    let ui_cancel_err = mgr
        .handle_ui_action_sync(WorkerUpdateAction::Cancel {
            tx_id: Some("tx-wrong-A".into()),
        })
        .expect_err("UI wrong-tx cancel must fail");
    assert_eq!(ui_cancel_err.code, UpdateErrorCode::NotFound);

    let timed_out = wait_for_tx_terminal(
        &ctl_sock,
        active_snap,
        Duration::from_millis(60),
        true,
    );
    assert_eq!(timed_out.tx_id.as_deref(), Some(tx_b.as_str()));
    assert_eq!(timed_out.result, "pending_timeout");

    gate_b.store(true, Ordering::Release);
    match prep_handle.join().unwrap() {
        ShellControlResponse::Snapshot { snapshot } => {
            assert_eq!(snapshot.phase, UpdatePhase::Ready);
            assert_eq!(snapshot.staged_release.as_ref().unwrap().build, 32);
        }
        other => panic!("expected Ready snapshot after releasing gate, got {other:?}"),
    }

    // 5b. A1: Target-locked `retry` — Build 32 is now staged/desired, superseding `tx_31` (Build 31)!
    match mgr.handle_control_request(ShellControlRequest::UpdateRetry {
        tx_id: tx_31.clone(),
    }) {
        ShellControlResponse::Error { code, .. } => assert_eq!(code, "target_identity_changed"),
        other => {
            panic!("expected target_identity_changed retrying superseded tx_31, got {other:?}")
        }
    }
    let ui_retry_err = mgr
        .handle_ui_action_sync(WorkerUpdateAction::Retry {
            tx_id: Some(tx_31.clone()),
        })
        .expect_err("UI retry of superseded tx_31 must fail");
    assert_eq!(ui_retry_err.code, UpdateErrorCode::TargetIdentityChanged);
    assert!(
        relay_calls.lock().is_empty(),
        "A1: retrying superseded tx_31 must NEVER trigger relay for Build 32!"
    );

    // Verify UserExplicit `apply` deferred by IME resumes with the EXACT SAME `tx_id` once IME clears!
    ime_flag.store(true, Ordering::Release);
    let tx_32_wait = match mgr.handle_control_request(ShellControlRequest::UpdateApply {
        tx_id: None,
        explicit_shell_restart: false,
    }) {
        ShellControlResponse::Snapshot { snapshot } => {
            assert_eq!(snapshot.phase, UpdatePhase::WaitingSafe);
            snapshot.tx_id.expect("tx_32_wait")
        }
        other => panic!("expected WaitingSafe during IME composition, got {other:?}"),
    };
    ime_flag.store(false, Ordering::Release);
    let resumed = mgr
        .scheduler_tick_once()
        .unwrap()
        .expect("UserExplicit WaitingSafe must resume once IME clears");
    assert_eq!(resumed.tx_id.as_deref(), Some(tx_32_wait.as_str()));
    assert_eq!(resumed.phase, UpdatePhase::FullyApplied);
    assert_eq!(
        relay_calls.lock().as_slice(),
        &[(tx_32_wait.clone(), 32, false)]
    );
    relay_calls.lock().clear();

    // 6. B1 & B2: Automatic scheduler policy (`auto_check=true, auto_apply=false` vs `auto_apply=true`)!
    let entered_33 = Arc::new(AtomicBool::new(false));
    let gate_33 = Arc::new(AtomicBool::new(true));
    app_active_flag.store(false, Ordering::Release);
    let mgr_auto = UnifiedAppUpdateManager::new_for_tests(
        Arc::clone(&engine),
        Arc::clone(&engine_owner_lock),
        TestUpdateManagerOptions {
            policy: AppUpdatePolicy {
                auto_check: true,
                auto_apply: false,
                check_interval_secs: 60,
            },
            proxy: UpdateProxy::Off,
            mux_sock: mux_sock.clone(),
            app_bundle: Some(target_app.clone()),
            boot_identity: BootRunningIdentity {
                version: "0.1.11".into(),
                build: 32,
                exe_hash: b32_exe_hash.clone(),
                code_fp: Some(fp_b2.clone()),
            },
            recovery_blocked: None,
            release_source: Some(Arc::new(GatedLocalSource {
                inner: LocalFileSource::new(&b33_dmg, &b33_env),
                entered_fetch: Arc::clone(&entered_33),
                release_gate: Arc::clone(&gate_33),
            })),
            activity_probe: Some({
                let act_active2 = Arc::clone(&app_active_flag);
                Arc::new(move || {
                    (
                        ActivityInventory {
                            app_active: act_active2.load(Ordering::Acquire),
                            ..Default::default()
                        },
                        None,
                        Vec::new(),
                    )
                })
            }),
            standby_relay_hook: Some({
                let rc = Arc::clone(&relay_calls);
                Arc::new(move |tx_id, verified_opt, silent| {
                    let bld = verified_opt.map(|v| v.build()).unwrap_or(0);
                    rc.lock().push((tx_id.to_string(), bld, silent));
                    let mut snap = snaildock_domain::UpdateSnapshotDto::default();
                    snap.tx_id = Some(tx_id.to_string());
                    snap.phase = UpdatePhase::FullyApplied;
                    snap.result = "fully_applied".into();
                    Ok(snap)
                })
            }),
        },
    );
    mgr_auto.sync_boot_runtime_to_journal();
    let tick_no_apply = mgr_auto.scheduler_tick_once().unwrap().unwrap();
    assert_eq!(tick_no_apply.result, "available");
    assert!(
        !entered_33.load(Ordering::Acquire),
        "auto_apply=false must not auto-download/apply"
    );
    assert!(
        relay_calls.lock().is_empty(),
        "auto_apply=false must never relay even in background"
    );

    // Enable `auto_apply = true` while app is in FOREGROUND (`app_active = true`):
    // scheduler downloads & stages Build 33 without stealing focus, and parks at `WaitingSafe`!
    app_active_flag.store(true, Ordering::Release);
    let mgr_auto_on = UnifiedAppUpdateManager::new_for_tests(
        Arc::clone(&engine),
        Arc::clone(&engine_owner_lock),
        TestUpdateManagerOptions {
            policy: AppUpdatePolicy {
                auto_check: true,
                auto_apply: true,
                check_interval_secs: 60,
            },
            proxy: UpdateProxy::Off,
            mux_sock,
            app_bundle: Some(target_app),
            boot_identity: BootRunningIdentity {
                version: "0.1.11".into(),
                build: 32,
                exe_hash: b32_exe_hash,
                code_fp: Some(fp_b2),
            },
            recovery_blocked: None,
            release_source: Some(Arc::new(GatedLocalSource {
                inner: LocalFileSource::new(&b33_dmg, &b33_env),
                entered_fetch: Arc::clone(&entered_33),
                release_gate: Arc::clone(&gate_33),
            })),
            activity_probe: Some({
                let act_active3 = Arc::clone(&app_active_flag);
                Arc::new(move || {
                    (
                        ActivityInventory {
                            app_active: act_active3.load(Ordering::Acquire),
                            ..Default::default()
                        },
                        None,
                        Vec::new(),
                    )
                })
            }),
            standby_relay_hook: Some({
                let rc = Arc::clone(&relay_calls);
                Arc::new(move |tx_id, verified_opt, silent| {
                    let bld = verified_opt.map(|v| v.build()).unwrap_or(0);
                    rc.lock().push((tx_id.to_string(), bld, silent));
                    let mut snap = snaildock_domain::UpdateSnapshotDto::default();
                    snap.tx_id = Some(tx_id.to_string());
                    snap.phase = UpdatePhase::FullyApplied;
                    snap.result = "fully_applied".into();
                    Ok(snap)
                })
            }),
        },
    );
    mgr_auto_on.sync_boot_runtime_to_journal();
    let fg_tick = mgr_auto_on.scheduler_tick_once().unwrap().unwrap();
    assert!(
        entered_33.load(Ordering::Acquire),
        "auto_apply=true may download & stage in foreground"
    );
    assert_eq!(fg_tick.phase, UpdatePhase::WaitingSafe);
    assert!(
        relay_calls.lock().is_empty(),
        "auto_apply=true MUST NOT relay while app is active in foreground"
    );

    // Turning OFF `auto_apply` before switching to background MUST prevent background relay!
    mgr_auto_on
        .handle_ui_action_sync(WorkerUpdateAction::SyncPolicy(UpdatePolicyDto {
            auto_check: true,
            auto_install: false,
            check_interval_secs: 60,
            proxy_mode: "off".into(),
            proxy_custom_url: String::new(),
        }))
        .unwrap();
    app_active_flag.store(false, Ordering::Release);
    assert!(mgr_auto_on.scheduler_tick_once().unwrap().is_none());
    assert!(relay_calls.lock().is_empty());

    // Turn `auto_apply` back ON while in background -> relays silently (`silent == true`) immediately!
    mgr_auto_on
        .handle_ui_action_sync(WorkerUpdateAction::SyncPolicy(UpdatePolicyDto {
            auto_check: true,
            auto_install: true,
            check_interval_secs: 60,
            proxy_mode: "off".into(),
            proxy_custom_url: String::new(),
        }))
        .unwrap();
    let bg_tick = mgr_auto_on.scheduler_tick_once().unwrap().unwrap();
    assert_eq!(bg_tick.phase, UpdatePhase::FullyApplied);
    assert_eq!(relay_calls.lock().len(), 1);
    assert_eq!(relay_calls.lock()[0].1, 33);
    assert!(
        relay_calls.lock()[0].2,
        "background auto-apply relay must pass silent=true"
    );

    drop(ctl_srv);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn stage04_a4_a3_checkpoint_persistence_verified_reclaim_readonly_fence_and_muxd_probe_e2e() {
    use parking_lot::Mutex;
    use snaildock::{
        confirm_relaunch_checkpoint_restored, inspect_relaunch_state_and_checkpoint,
        save_relaunch_handoff_checkpoint, save_relaunch_state, AppUpdatePolicy,
        BootRunningIdentity, RelaunchStateInspection, TestUpdateManagerOptions,
        UnifiedAppUpdateManager,
    };
    use snaildock_domain::{
        ComponentReleaseInfo, ShellControlRequest, ShellControlResponse, ShellRelaunchState,
        UpdatePhase,
    };
    use snaildock_update::{
        encode_hex_lower, generate_ed25519_keypair, sign_release_payload, ArchiveSpec,
        BundleAdapter, BundleSpec, BundleVerificationReport, ComponentSpec, ErrorStage,
        InstalledBundleCheck, ReleaseChannel, TrustRoot, TrustedPublicKey, UpdateError,
        UpdateErrorCode, UpdateProxy, UpdateResult, PRODUCT_NAME,
    };

    let dir = make_temp_dir("stage04-a4-a3");

    // ── Part 1 (`A4`): Checkpoint persistence & integrity guard BEFORE TransferOwners ──
    let update_root = dir.join("update-v2");
    fs::create_dir_all(&update_root).unwrap();
    assert!(matches!(
        inspect_relaunch_state_and_checkpoint(&update_root, 300),
        RelaunchStateInspection::NotDeclared
    ));

    let mut env = HandoffEnvelope::default();
    env.schema_version = 1;
    let (ck_path, ck_sha) =
        save_relaunch_handoff_checkpoint(&update_root, "tx-a4-ck", &env).unwrap();
    assert_eq!(
        fs::metadata(&ck_path).unwrap().permissions().mode() & 0o777,
        0o600
    );

    // Symlinked `shell_relaunch_state.json` MUST fail closed BEFORE TransferOwners!
    let state_file = update_root.join("shell_relaunch_state.json");
    let evil_target = dir.join("outside-relaunch.json");
    fs::write(&evil_target, "{}").unwrap();
    symlink(&evil_target, &state_file).unwrap();
    let sample_state = ShellRelaunchState {
        tx_id: Some("tx-a4-ck".into()),
        linked_install_tx_id: None,
        boot_nonce: Some("nonce-a4".into()),
        silent: false,
        target_version: Some("0.1.12".into()),
        target_build: Some(40),
        created_at_epoch: chrono::Utc::now().timestamp(),
        frame: Some([0.0, 0.0, 1280.0, 800.0]),
        display_uuid: None,
        was_fullscreen: false,
        was_borderless_fullscreen: false,
        was_minimized: false,
        windows: Vec::new(),
        focused_window_id: Some(1),
        handoff_checkpoint_path: Some(ck_path.to_string_lossy().into_owned()),
        handoff_checkpoint_sha256: Some(ck_sha.clone()),
    };
    assert!(
        save_relaunch_state(&update_root, &sample_state).is_err(),
        "A4: symlinked shell_relaunch_state.json must fail closed before TransferOwners"
    );
    fs::remove_file(&state_file).unwrap();

    // Valid durable write + round-trip verification + cleanup after BootReady:
    save_relaunch_state(&update_root, &sample_state).unwrap();
    match inspect_relaunch_state_and_checkpoint(&update_root, 300) {
        RelaunchStateInspection::Ready { state, checkpoint } => {
            assert_eq!(state.tx_id.as_deref(), Some("tx-a4-ck"));
            assert!(checkpoint.is_some());
        }
        other => panic!("expected Ready inspection, got {other:?}"),
    }
    confirm_relaunch_checkpoint_restored(&update_root, &sample_state);
    assert!(!ck_path.exists() && !state_file.exists());

    // ── Part 2 (`A4`): Real `muxd` single-writer transfer, verified generation reclaim, and
    //                   read-only fencing when ownership cannot be unambiguously reclaimed ──
    let mux_sock = dir.join("mux-a4.sock");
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
    let _mux_guard = ChildGuard(Some(mux_child));
    let dl = Instant::now() + Duration::from_secs(4);
    while Instant::now() < dl && UnixStream::connect(&mux_sock).is_err() {
        thread::sleep(Duration::from_millis(15));
    }

    let ver = env!("CARGO_PKG_VERSION");
    let client_a = MuxClient::connect(&mux_sock, ver).unwrap();
    snaildock_runtime::set_active_mux_client_for_tests(Some(Arc::clone(&client_a)));

    let sid = "a4-single-writer-pty";
    let _pty_a = PtyTerminal::spawn_via_mux(
        Arc::clone(&client_a),
        sid,
        "/bin/sh",
        &[
            "-c".into(),
            "stty -echo; while IFS= read -r line; do echo \"A4:$line\"; done".into(),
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

    let client_b = MuxClient::connect_standby_readonly(&mux_sock, ver).unwrap();
    let b_cid = client_b.client_id();
    let _pty_b =
        PtyTerminal::attach_via_mux_strict_readonly(Arc::clone(&client_b), sid, true, None)
            .unwrap();

    let (_, owned_items, _) = snaildock_runtime::snapshot_active_mux_owned_sessions();
    assert_eq!(owned_items.len(), 1);
    let transferred = snaildock_runtime::transfer_mux_owners_from_active(
        "tx-a4-commit-fail",
        b_cid,
        &owned_items,
        Duration::from_secs(2),
    )
    .unwrap();
    assert_eq!(transferred[0].generation, 2);

    // Immediately after `transfer_mux_owners_from_active`, App A's `MuxClient` MUST be fenced read-only!
    assert!(
        client_a.is_standby_readonly(),
        "A4: App A MuxClient must be fenced read-only the instant TransferOwners succeeds"
    );
    assert!(
        client_a
            .write_input_op(
                sid,
                "blocked-while-b-owns",
                b"nope\n",
                Some(2),
                Duration::from_millis(300)
            )
            .is_err(),
        "A4: fenced App A must never be able to write while App B holds ownership"
    );

    // Simulate commit persistence failure -> App A kills/drops B, queries real generation on `muxd`,
    // reclaims ownership at generation 3, verifies via `query_transfer`, and unfences!
    drop(_pty_b);
    drop(client_b);
    snaildock_runtime::query_and_reclaim_mux_owners_verified(
        "tx-a4-commit-fail",
        &[sid.to_string()],
        Duration::from_secs(2),
    )
    .unwrap();
    assert!(
        !client_a.is_standby_readonly(),
        "A4: App A must unfence only after verified query_transfer confirms sole ownership"
    );
    let write_after_reclaim = client_a
        .write_input_op(
            sid,
            "op-after-verified-reclaim",
            b"ok\n",
            Some(3),
            Duration::from_secs(2),
        )
        .unwrap();
    assert!(write_after_reclaim.accepted);

    // Now test ambiguous ownership (`fence_runtime_readonly_on_ambiguous_ownership`):
    // Both SQLite/JSON storage AND `MuxClient` remain strictly read-only (`0` writers, never `2`!).
    snaildock_runtime::fence_runtime_readonly_on_ambiguous_ownership();
    assert!(snaildock_storage::is_storage_standby_readonly());
    assert!(client_a.is_standby_readonly());
    assert!(client_a
        .write_input_op(
            sid,
            "blocked-ambiguous",
            b"nope\n",
            Some(3),
            Duration::from_millis(300)
        )
        .is_err());

    // Clean up test runtime globals.
    snaildock_storage::set_storage_standby_readonly(false);
    client_a.promote_from_standby_readonly(&[]);
    let _ = client_a.kill_session_sync(sid);
    client_a.shutdown_if_idle();
    snaildock_runtime::set_active_mux_client_for_tests(None);

    // ── Part 3 (`A3`): Live `UnifiedAppUpdateManager` probing an active broken/hung `muxd` socket
    //                   MUST report `WaitingSafe` (`MuxdProbeState::ProbeFailed`), NEVER `0` sessions! ──
    struct Stage04FastAdapter {
        sources: Mutex<BTreeMap<String, PathBuf>>,
    }
    impl BundleAdapter for Stage04FastAdapter {
        fn extract_app_from_dmg(
            &self,
            verified_dmg: &Path,
            _expected_app_name: &str,
            dest_app_dir: &Path,
        ) -> UpdateResult<()> {
            let sha = sha256_file_hex(verified_dmg)?;
            let src = self.sources.lock().get(&sha).cloned().unwrap();
            fn cp_dir(s: &Path, d: &Path) {
                fs::create_dir_all(d).unwrap();
                for e in fs::read_dir(s).unwrap() {
                    let e = e.unwrap();
                    let sp = e.path();
                    let dp = d.join(e.file_name());
                    if sp.is_dir() {
                        cp_dir(&sp, &dp);
                    } else {
                        fs::copy(&sp, &dp).unwrap();
                        let _ = fs::set_permissions(&dp, fs::metadata(&sp).unwrap().permissions());
                    }
                }
            }
            cp_dir(&src, dest_app_dir);
            Ok(())
        }
        fn verify_staged_bundle(
            &self,
            app_bundle: &Path,
            payload: &ReleasePayload,
            trust: &TrustRoot,
        ) -> UpdateResult<BundleVerificationReport> {
            snaildock_update::verify_bundle_structure_and_components(app_bundle, payload)?;
            let tree_seal = compute_bundle_tree_seal(app_bundle)?;
            if tree_seal.tree_sha256 != payload.bundle.tree_sha256 {
                return Err(UpdateError::new(
                    ErrorStage::Verify,
                    UpdateErrorCode::BundleTreeMismatch,
                    "mismatch",
                ));
            }
            Ok(BundleVerificationReport {
                verified_at_epoch: chrono::Utc::now().timestamp(),
                bundle_id: payload.bundle_id.clone(),
                version: payload.version.clone(),
                build: payload.build,
                team_id: trust.apple_team_id.clone(),
                signature_policy: trust.apple_signature_policy,
                notarization_status: "isolated_dev_adhoc".into(),
                tree_seal,
            })
        }
        fn inspect_installed_bundle(
            &self,
            app_bundle: &Path,
            trust: &TrustRoot,
        ) -> UpdateResult<InstalledBundleCheck> {
            let plist = snaildock_update::read_bundle_plist_meta(app_bundle)?;
            let tree_seal = compute_bundle_tree_seal(app_bundle)?;
            Ok(InstalledBundleCheck {
                bundle_id: plist.bundle_id,
                version: plist.short_version,
                build: plist.build_number,
                team_id: trust.apple_team_id.clone(),
                tree_seal,
            })
        }
        fn copy_verified_bundle(&self, src_app: &Path, dst_app: &Path) -> UpdateResult<()> {
            let _ = fs::remove_dir_all(dst_app);
            self.extract_app_from_dmg(src_app, "", dst_app)
        }
        fn probe_component_release_info(
            &self,
            _binary_path: &Path,
            _isolated_data_dir: &Path,
        ) -> UpdateResult<ComponentReleaseInfo> {
            Ok(snaildock_domain::build_component_release_info(
                "app",
                &[("control", (1, 1)), ("mux", (1, 1))],
                None,
                Some((1, 1)),
                Some(1),
                None,
                None,
            ))
        }
    }

    let broken_mux_sock = dir.join("broken-mux.sock");
    let broken_listener = UnixListener::bind(&broken_mux_sock).unwrap();
    let broken_srv = thread::spawn(move || {
        while let Ok((s, _)) = broken_listener.accept() {
            // Immediately close connection on handshake so `UnixStream::connect` succeeds (daemon
            // IS running!), while `MuxClient::connect` fails!
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
    });

    let data_a3 = dir.join("data-a3");
    let app_a3 = dir.join("AppA3/SnailDock Dev.app");
    write_plist(&app_a3, DEV_BUNDLE_ID, "snaildock", "0.1.12", 50, false);
    write_plist(
        &app_a3.join("Contents/Helpers/SnailDockMuxd.app"),
        &format!("{DEV_BUNDLE_ID}.muxd"),
        "snaildock-muxd",
        "0.1.12",
        50,
        true,
    );
    let fp_same = "77".repeat(32);
    for (cid, body) in [
        (
            ComponentId::App,
            format!("#!/bin/sh\n# @@SNAILDOCK_APP_CODE_FP_V2:{fp_same}@@\n"),
        ),
        (
            ComponentId::Muxd,
            format!("#!/bin/sh\n# @@SNAILDOCK_MUXD_CODE_FP_V2:{fp_same}@@\n"),
        ),
        (ComponentId::Hook, "#!/bin/sh\n".to_string()),
    ] {
        write_macho_fresh_inode(&app_a3.join(cid.bundle_rel_path()), body.as_bytes());
    }

    let (pkcs8, pub_bytes) = generate_ed25519_keypair().unwrap();
    let key_id = "dev-a3-2026";
    let trust = TrustRoot {
        channel: ReleaseChannel::Dev,
        bundle_id: DEV_BUNDLE_ID.into(),
        github_repo: "snaildock/test".into(),
        trusted_keys: vec![TrustedPublicKey {
            key_id: key_id.into(),
            public_key_hex: encode_hex_lower(&pub_bytes),
            public_key_bytes: pub_bytes,
        }],
        apple_team_id: None,
        apple_signature_policy: AppleSignaturePolicy::IsolatedDevAdHoc,
    };

    let cand_app = dir.join("Cand51/SnailDock Dev.app");
    write_plist(&cand_app, DEV_BUNDLE_ID, "snaildock", "0.1.12", 51, false);
    write_plist(
        &cand_app.join("Contents/Helpers/SnailDockMuxd.app"),
        &format!("{DEV_BUNDLE_ID}.muxd"),
        "snaildock-muxd",
        "0.1.12",
        51,
        true,
    );
    for (cid, body) in [
        (
            ComponentId::App,
            format!("#!/bin/sh\n# b51\n# @@SNAILDOCK_APP_CODE_FP_V2:{fp_same}@@\n"),
        ),
        (
            ComponentId::Muxd,
            format!("#!/bin/sh\n# b51\n# @@SNAILDOCK_MUXD_CODE_FP_V2:{fp_same}@@\n"),
        ),
        (ComponentId::Hook, "#!/bin/sh\n# b51\n".to_string()),
    ] {
        write_macho_fresh_inode(&cand_app.join(cid.bundle_rel_path()), body.as_bytes());
    }

    let seal51 = compute_bundle_tree_seal(&cand_app).unwrap();
    let dmg51 = dir.join("SnailDock-Dev-0.1.12-51.dmg");
    fs::write(&dmg51, format!("fixture-dmg-b51-{}", seal51.tree_sha256)).unwrap();
    let dmg_sha = sha256_file_hex(&dmg51).unwrap();
    let dmg_sz = fs::metadata(&dmg51).unwrap().len();
    let a3_adapter = Arc::new(Stage04FastAdapter {
        sources: Mutex::new(BTreeMap::from([(dmg_sha.clone(), cand_app.clone())])),
    });

    let mut comps = Vec::new();
    for cid in ComponentId::ALL {
        let rel = cid.bundle_rel_path();
        let abs = cand_app.join(rel);
        let mut protocols = BTreeMap::new();
        match cid {
            ComponentId::App => {
                protocols.insert("control".into(), ProtocolRange(1, 1));
                protocols.insert("mux".into(), ProtocolRange(1, 1));
                protocols.insert("hook".into(), ProtocolRange(1, 1));
                protocols.insert("ctl".into(), ProtocolRange(1, 1));
            }
            ComponentId::Muxd => {
                protocols.insert("mux".into(), ProtocolRange(1, 1));
            }
            ComponentId::Hook => {
                protocols.insert("hook".into(), ProtocolRange(1, 1));
                protocols.insert("ctl".into(), ProtocolRange(1, 1));
            }
        }
        comps.push(ComponentSpec {
            id: cid,
            path: rel.to_string(),
            sha256: sha256_file_hex(&abs).unwrap(),
            size: fs::metadata(&abs).unwrap().len(),
            code_id: cid.expected_code_id(DEV_BUNDLE_ID),
            build_id: "b51".into(),
            protocols,
            handoff_read: matches!(cid, ComponentId::App | ComponentId::Muxd)
                .then_some(ProtocolRange(1, 1)),
            handoff_write: matches!(cid, ComponentId::App | ComponentId::Muxd).then_some(1),
        });
    }
    let payload51 = ReleasePayload {
        schema: UPDATE_ENGINE_SCHEMA_V2,
        product: PRODUCT_NAME.into(),
        bundle_id: DEV_BUNDLE_ID.into(),
        channel: ReleaseChannel::Dev,
        platform: "macos".into(),
        arch: "arm64".into(),
        version: "0.1.12".into(),
        build: 51,
        release_tag: "dev-0.1.12-b51".into(),
        commit: "0123456789abcdef0123456789abcdef01234567".into(),
        published_at: "2026-12-29T00:00:00Z".into(),
        key_id: key_id.into(),
        min_macos: "13.0".into(),
        min_update_engine_schema: UPDATE_ENGINE_SCHEMA_V2,
        apple_team_id: String::new(),
        archive: ArchiveSpec {
            format: "dmg".into(),
            asset_name: "SnailDock-Dev-0.1.12-51.dmg".into(),
            size: dmg_sz,
            sha256: dmg_sha,
        },
        bundle: BundleSpec {
            name: "SnailDock Dev.app".into(),
            tree_sha256: seal51.tree_sha256,
            entry_count: seal51.entry_count,
            total_file_bytes: seal51.total_file_bytes,
            components: comps,
        },
    };
    let (_, raw_env51) = sign_release_payload(&pkcs8, key_id, &payload51).unwrap();
    let env51 = dir.join("env51.json");
    fs::write(&env51, raw_env51).unwrap();

    let eng_a3 = Arc::new(UpdateEngine::open(&data_a3, trust, a3_adapter).unwrap());
    let lock_a3 = Arc::new(Mutex::new(Some(eng_a3.try_acquire_owner_lock().unwrap())));
    let exe50_hash = sha256_file_hex(&app_a3.join(ComponentId::App.bundle_rel_path())).unwrap();
    let tree50_before = compute_bundle_tree_seal(&app_a3).unwrap().tree_sha256;
    let mgr_a3 = UnifiedAppUpdateManager::new_for_tests(
        Arc::clone(&eng_a3),
        lock_a3,
        TestUpdateManagerOptions {
            policy: AppUpdatePolicy::default(),
            proxy: UpdateProxy::Off,
            mux_sock: broken_mux_sock.clone(),
            app_bundle: Some(app_a3.clone()),
            boot_identity: BootRunningIdentity {
                version: "0.1.12".into(),
                build: 50,
                exe_hash: exe50_hash,
                code_fp: Some(fp_same),
            },
            recovery_blocked: None,
            release_source: None,
            activity_probe: Some(Arc::new(|| {
                (
                    ActivityInventory {
                        app_active: true,
                        ..Default::default()
                    },
                    None,
                    Vec::new(),
                )
            })),
            standby_relay_hook: None,
        },
    );
    match mgr_a3.handle_control_request(ShellControlRequest::UpdateImportLocal {
        dmg_path: dmg51.to_string_lossy().into_owned(),
        envelope_path: env51.to_string_lossy().into_owned(),
        stage_only: false,
        explicit_shell_restart: false,
    }) {
        ShellControlResponse::Snapshot { snapshot } => {
            assert_eq!(
                snapshot.phase,
                UpdatePhase::WaitingSafe,
                "A3: broken live muxd probe MUST defer to WaitingSafe instead of collapsing to 0 sessions"
            );
        }
        other => panic!("expected WaitingSafe snapshot, got {other:?}"),
    }
    assert_eq!(
        compute_bundle_tree_seal(&app_a3).unwrap().tree_sha256,
        tree50_before,
        "A3: disk .app bundle must remain untouched when muxd probe fails"
    );

    let _ = fs::remove_file(&broken_mux_sock);
    let _ = broken_srv;
    let _ = fs::remove_dir_all(&dir);
}
