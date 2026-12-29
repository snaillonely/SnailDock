//! P1-08 End-to-End Sequenced PTY Output Continuity, Full-Cutover Coverage & Fault-Detection Suite
//! (`docs/updates.md`).

mod support;

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{BufReader, Write};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use snaildock_domain::{
    build_component_release_info, ComponentReleaseInfo, ReadyToPresentToken, RemoteCursorStyle,
    RemoteDisplayInfo, RemoteWindowAction, RemoteWindowDescriptor, ShellToWorker, UpdatePhase,
    WorkerActivityReport, WorkerToShell, HOST_SURFACE_PROTOCOL_VERSION, SHELL_ACTIVATION_EPOCH,
    SHELL_DEFAULT_CAPS,
};
use snaildock_shell::{
    OrchestratorConfig, ShellOrchestrator, ShellPresenter, UpgradeCoordinator,
};
use snaildock_sys::{
    monotonic_ms, read_surface_frame, recv_fds_with_payload, write_surface_frame,
    SharedPixelSurface,
};
use snaildock_terminal::mux_protocol::{
    b64_decode, decode_sequenced_session_bytes, read_frame_into, write_frame_no_flush, MuxEvent,
    MuxEventEnvelope, MuxRequest, MuxRequestEnvelope, CAP_SEQUENCED_OUTPUT, FRAME_TAG_EVENT_JSON,
    FRAME_TAG_PTY_OUTPUT_SEQ, FRAME_TAG_REQUEST_JSON, MUX_PROTOCOL_VERSION,
};
use snaildock_terminal::{MuxClient, PtyTerminal};
use snaildock_update::{
    compute_bundle_tree_seal, generate_ed25519_keypair, sha256_file_hex, sign_release_payload,
    AppleSignaturePolicy, ArchiveSpec, BundleAdapter, BundleSpec, BundleVerificationReport,
    ComponentId, ComponentSpec, ErrorStage, InstalledBundleCheck, ProtocolRange, ReleaseChannel,
    ReleasePayload, TrustRoot, TrustedPublicKey, UpdateEngine, UpdateError, UpdateErrorCode,
    UpdatePolicy, UpdateProxy, UpdateResult, PRODUCT_NAME, STABLE_BUNDLE_ID,
    UPDATE_ENGINE_SCHEMA_V1,
};
use support::{
    catch_up_from_ordered_snapshot, evaluate_sequenced_records, expected_canonical_line,
    expected_stream_digest, normalize_pty_bytes_to_lines, parse_sequenced_line, PtyEmissionMode,
    PtySequencedRecord, SequencedPtyStreamHarness,
};

fn workspace_bin(name: &str) -> PathBuf {
    snaildock_sys::locate_workspace_binary(name)
}

fn make_temp_dir(tag: &str) -> PathBuf {
    static SEQ: AtomicUsize = AtomicUsize::new(1);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = PathBuf::from(format!("/tmp/sd-p108-{tag}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

struct ChildGuard(Option<Child>);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> UpdateResult<()> {
    fs::create_dir_all(dst).map_err(|e| {
        UpdateError::with_source(ErrorStage::Stage, UpdateErrorCode::DiskInstallFailed, "mkdir", e)
    })?;
    for ent in fs::read_dir(src).map_err(|e| {
        UpdateError::with_source(ErrorStage::Stage, UpdateErrorCode::DiskInstallFailed, "rd", e)
    })? {
        let ent = ent.unwrap();
        let sp = ent.path();
        let dp = dst.join(ent.file_name());
        let meta = fs::symlink_metadata(&sp).unwrap();
        if meta.file_type().is_symlink() {
            symlink(fs::read_link(&sp).unwrap(), &dp).unwrap();
        } else if meta.is_dir() {
            copy_dir_recursive(&sp, &dp)?;
        } else {
            fs::copy(&sp, &dp).unwrap();
            let _ = fs::set_permissions(&dp, meta.permissions());
        }
    }
    Ok(())
}

struct P108BundleAdapter {
    dmg_to_app: Mutex<BTreeMap<String, PathBuf>>,
}

impl P108BundleAdapter {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            dmg_to_app: Mutex::new(BTreeMap::new()),
        })
    }
}

impl BundleAdapter for P108BundleAdapter {
    fn extract_app_from_dmg(
        &self,
        verified_dmg: &Path,
        _expected_app_name: &str,
        dest_app_dir: &Path,
    ) -> UpdateResult<()> {
        let sha = sha256_file_hex(verified_dmg)?;
        let src = self
            .dmg_to_app
            .lock()
            .get(&sha)
            .cloned()
            .ok_or_else(|| UpdateError::new(ErrorStage::Extract, UpdateErrorCode::ArchiveInvalid, "unregistered dmg"))?;
        copy_dir_recursive(&src, dest_app_dir)
    }

    fn verify_staged_bundle(
        &self,
        app_bundle: &Path,
        payload: &ReleasePayload,
        trust: &TrustRoot,
    ) -> UpdateResult<BundleVerificationReport> {
        let seal = compute_bundle_tree_seal(app_bundle)?;
        if seal.tree_sha256 != payload.bundle.tree_sha256 {
            return Err(UpdateError::new(
                ErrorStage::Verify,
                UpdateErrorCode::HashMismatch,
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
            notarization_status: "verified".into(),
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

struct P108Presenter {
    win: RemoteWindowDescriptor,
    latest_stamp: Mutex<Option<u32>>,
}

impl P108Presenter {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            win: RemoteWindowDescriptor {
                window_id: 1,
                kind: "main".into(),
                title: "P1-08 Window".into(),
                x: 40.0,
                y: 40.0,
                logical_width: 800.0,
                logical_height: 600.0,
                scale_factor: 1.0,
                is_fullscreen: false,
                is_borderless_fullscreen: false,
                is_active: true,
                is_minimized: false,
                is_dark_mode: true,
                display_id: 1,
            },
            latest_stamp: Mutex::new(None),
        })
    }
}

impl ShellPresenter for P108Presenter {
    fn displays(&self) -> Vec<RemoteDisplayInfo> {
        vec![RemoteDisplayInfo {
            display_id: 1,
            uuid: "P108-DISP".into(),
            x: 0.0,
            y: 0.0,
            width: 1920.0,
            height: 1080.0,
            scale_factor: 1.0,
            is_primary: true,
        }]
    }
    fn windows(&self) -> Vec<RemoteWindowDescriptor> {
        vec![self.win.clone()]
    }
    fn present_surface(
        &self,
        _window_id: u64,
        _worker_id: u64,
        surface: Arc<SharedPixelSurface>,
        _logical_width: f32,
        _logical_height: f32,
        _scale_factor: f32,
        _frame_seq: u64,
        _resize_token: u64,
    ) {
        if let Ok(px) = surface.read_bgra_prefix(4) {
            if px.len() == 4 {
                *self.latest_stamp.lock() = Some(u32::from_le_bytes([px[0], px[1], px[2], px[3]]));
            }
        }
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
    ) -> anyhow::Result<RemoteWindowDescriptor> {
        Ok(self.win.clone())
    }
    fn close_window(&self, _: u64) {}
    fn window_action(&self, _: u64, _: RemoteWindowAction) {}
    fn sync_webview(&self, _: u64, _: bool, _: f32, _: f32, _: f32, _: f32, _: Option<&str>, _: bool) {}
    fn clipboard_write(&self, _: &str) {}
    fn haptic_feedback(&self) {}
    fn open_external_url(&self, _: &str) {}
    fn reveal_in_finder(&self, _: &str) {}
    fn request_quit(&self) {}
}

fn stamp_release_slot(bin_path: &Path, ver: &str, build: u64, commit: &str) {
    const PREFIX: &[u8] = b"@@SNAILDOCK_EMBEDDED_RELEASE_STAMP_V1:";
    const SLOT_LEN: usize = 160;
    let mut bytes = fs::read(bin_path).unwrap();
    let mut slot = [b' '; SLOT_LEN];
    slot[..PREFIX.len()].copy_from_slice(PREFIX);
    slot[SLOT_LEN - 2..].copy_from_slice(b"@@");
    let payload = format!("{ver}|{build}|{commit}");
    slot[PREFIX.len()..PREFIX.len() + payload.len()].copy_from_slice(payload.as_bytes());
    let mut needle = [b' '; SLOT_LEN];
    needle[..PREFIX.len()].copy_from_slice(PREFIX);
    needle[SLOT_LEN - 2..].copy_from_slice(b"@@");
    if let Some(pos) = bytes.windows(SLOT_LEN).position(|w| w == needle) {
        bytes[pos..pos + SLOT_LEN].copy_from_slice(&slot);
        fs::write(bin_path, bytes).unwrap();
        let _ = fs::set_permissions(bin_path, fs::Permissions::from_mode(0o755));
        let _ = Command::new("/usr/bin/codesign")
            .args(["--force", "--sign", "-", bin_path.to_str().unwrap()])
            .output();
    }
}

fn create_p108_worker_script(path: &Path, ver: &str, stamp: u32) {
    let test_exe = std::env::current_exe().unwrap();
    let info = build_component_release_info(
        "ui_worker",
        &[
            ("surface", (HOST_SURFACE_PROTOCOL_VERSION, HOST_SURFACE_PROTOCOL_VERSION)),
            ("mux", (1, 1)),
            ("cored", (1, 1)),
        ],
        None,
        Some((1, 1)),
        Some(1),
        None,
        None,
    );
    let info_json = serde_json::to_string(&info).unwrap();
    let script = format!(
        "#!/bin/sh\n\
         if [ \"$1\" = \"--version\" ] || [ \"$1\" = \"-V\" ]; then echo \"snaildock-ui-worker {ver}\"; exit 0; fi\n\
         if [ \"$1\" = \"--release-info\" ]; then cat <<'EOF'\n{info_json}\nEOF\nexit 0; fi\n\
         export P108_WORKER_VER=\"{ver}\"\n\
         export P108_WORKER_STAMP=\"{stamp}\"\n\
         exec \"{}\" --exact p108_mock_worker_entrypoint --ignored --nocapture --quiet\n",
        test_exe.display()
    );
    fs::write(path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn build_p108_candidate(
    dir: &Path,
    adapter: &P108BundleAdapter,
    priv_k: &[u8],
    ver: &str,
    build: u64,
    stamp: u32,
    mux_src: &Path,
    cored_src: &Path,
    hook_src: &Path,
) -> (PathBuf, PathBuf, PathBuf) {
    let sub = dir.join(format!("cand-b{build}"));
    let _ = fs::remove_dir_all(&sub);
    fs::create_dir_all(&sub).unwrap();
    let app = sub.join("SnailDock.app");
    for cid in ComponentId::ALL {
        let dst = app.join(cid.bundle_rel_path());
        fs::create_dir_all(dst.parent().unwrap()).unwrap();
        match cid {
            ComponentId::Shell => {
                // Keep Shell binary identical ("shell-b1") across hot upgrades so hot cutover
                // upgrades muxd (execv) + cored (blue-green) + UI Worker in-place!
                fs::write(&dst, b"#!/bin/sh\necho shell-b1\n").unwrap();
                fs::set_permissions(&dst, fs::Permissions::from_mode(0o755)).unwrap();
            }
            ComponentId::UiWorker => create_p108_worker_script(&dst, ver, stamp),
            ComponentId::Muxd => {
                fs::copy(mux_src, &dst).unwrap();
                stamp_release_slot(&dst, ver, build, &format!("c{build}"));
            }
            ComponentId::Cored => {
                fs::copy(cored_src, &dst).unwrap();
                stamp_release_slot(&dst, ver, build, &format!("c{build}"));
            }
            ComponentId::Hook => {
                fs::copy(hook_src, &dst).unwrap();
                stamp_release_slot(&dst, ver, build, &format!("c{build}"));
            }
        }
    }
    let seal = compute_bundle_tree_seal(&app).unwrap();
    let dmg = sub.join(format!("SnailDock-{ver}-{build}.dmg"));
    fs::write(&dmg, format!("DMG-{ver}-{build}-{}", seal.tree_sha256)).unwrap();
    let dmg_sha = sha256_file_hex(&dmg).unwrap();
    adapter.dmg_to_app.lock().insert(dmg_sha.clone(), app.clone());

    let mut comps = Vec::new();
    for cid in ComponentId::ALL {
        let p = app.join(cid.bundle_rel_path());
        let sha = sha256_file_hex(&p).unwrap();
        let sz = fs::metadata(&p).unwrap().len();
        let mut protos = BTreeMap::new();
        match cid {
            ComponentId::Shell => {
                protos.insert("surface".into(), ProtocolRange(1, 1));
                protos.insert("control".into(), ProtocolRange(1, 1));
            }
            ComponentId::UiWorker => {
                protos.insert("surface".into(), ProtocolRange(1, 1));
                protos.insert("mux".into(), ProtocolRange(1, 1));
                protos.insert("cored".into(), ProtocolRange(1, 1));
            }
            ComponentId::Muxd => {
                protos.insert("mux".into(), ProtocolRange(1, 1));
            }
            ComponentId::Cored | ComponentId::Hook => {
                protos.insert("cored".into(), ProtocolRange(1, 1));
            }
        }
        comps.push(ComponentSpec {
            id: cid,
            path: cid.bundle_rel_path().into(),
            sha256: sha,
            size: sz,
            code_id: cid.expected_code_id(STABLE_BUNDLE_ID),
            build_id: if cid == ComponentId::Shell {
                "shell-b1".into()
            } else {
                format!("{}-{ver}-b{build}", cid.as_str())
            },
            protocols: protos,
            activation_epoch: (cid == ComponentId::Shell).then_some(SHELL_ACTIVATION_EPOCH),
            handoff_read: (!matches!(cid, ComponentId::Shell | ComponentId::Hook))
                .then_some(ProtocolRange(1, 1)),
            handoff_write: (!matches!(cid, ComponentId::Shell | ComponentId::Hook)).then_some(1),
            db_read: matches!(cid, ComponentId::Muxd | ComponentId::Cored)
                .then_some(ProtocolRange(1, 1)),
            db_write: matches!(cid, ComponentId::Muxd | ComponentId::Cored).then_some(1),
        });
    }

    let payload = ReleasePayload {
        schema: UPDATE_ENGINE_SCHEMA_V1,
        product: PRODUCT_NAME.into(),
        bundle_id: STABLE_BUNDLE_ID.into(),
        channel: ReleaseChannel::Stable,
        platform: "macos".into(),
        arch: "arm64".into(),
        version: ver.into(),
        build,
        release_tag: format!("v{ver}"),
        commit: format!("c{build}"),
        published_at: "2026-12-27T00:00:00Z".into(),
        key_id: "p108-key-1".into(),
        min_macos: "13.0".into(),
        min_update_engine_schema: UPDATE_ENGINE_SCHEMA_V1,
        apple_team_id: "TESTTEAM01".into(),
        archive: ArchiveSpec {
            format: "dmg".into(),
            asset_name: dmg.file_name().unwrap().to_string_lossy().into_owned(),
            size: fs::metadata(&dmg).unwrap().len(),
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
    let (_, raw_env) = sign_release_payload(priv_k, "p108-key-1", &payload).unwrap();
    let env_path = sub.join("snaildock-release.json");
    fs::write(&env_path, raw_env).unwrap();
    (app, dmg, env_path)
}

fn spawn_isolated_daemons(dir: &Path) -> (PathBuf, PathBuf, ChildGuard, ChildGuard) {
    let mux_sock = dir.join("mux.sock");
    let cored_sock = dir.join("cored.sock");
    let hook_sock = dir.join("hook.sock");
    let ctl_sock = dir.join("ctl.sock");
    let mux_child = Command::new(workspace_bin("snaildock-muxd"))
        .args([
            "--socket",
            mux_sock.to_str().unwrap(),
            "--idle-exit-secs",
            "120",
        ])
        .env("SNAILDOCK_DATA_DIR", dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let cored_child = Command::new(workspace_bin("snaildock-cored"))
        .args([
            "--data-dir",
            dir.to_str().unwrap(),
            "--socket",
            cored_sock.to_str().unwrap(),
            "--hook-socket",
            hook_sock.to_str().unwrap(),
            "--ctl-socket",
            ctl_sock.to_str().unwrap(),
        ])
        .env("SNAILDOCK_DATA_DIR", dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let dl = Instant::now() + Duration::from_secs(4);
    while Instant::now() < dl {
        if UnixStream::connect(&mux_sock).is_ok() && UnixStream::connect(&cored_sock).is_ok() {
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }
    (
        mux_sock,
        cored_sock,
        ChildGuard(Some(mux_child)),
        ChildGuard(Some(cored_child)),
    )
}

#[test]
fn p1_08_fault_injection_detects_drop_one_duplicate_one_out_of_order_and_disconnect_reconnect() {
    let tag = "p108-faults";

    // 1. Verify documented CR/LF (`\r\n` -> `\n`) + ANSI CSI/OSC normalization rule!
    let mut raw_terminal_stream = Vec::new();
    for seq in 1..=150u64 {
        let line = expected_canonical_line(tag, seq);
        raw_terminal_stream.extend_from_slice(format!("\x1b[0m{line}\x1b[K\r\n").as_bytes());
    }
    let (norm_lines, rem) = normalize_pty_bytes_to_lines(&raw_terminal_stream, false);
    assert!(rem.is_empty());
    let clean_recs: Vec<PtySequencedRecord> = norm_lines
        .iter()
        .filter_map(|l| parse_sequenced_line(l, tag))
        .collect();
    let baseline = evaluate_sequenced_records("baseline", tag, 150, &clean_recs, 0, false, vec![]);
    assert!(baseline.is_exact_zero_loss());
    assert_eq!(baseline.observed_count, 150);
    assert_eq!(baseline.observed_sha256, expected_stream_digest(tag, 150));

    // 2. Fault A: Drop 1 line (#73) -> MUST fail exact check, report `missing_seqs == [73]`, and mismatch digest!
    let dropped_73: Vec<PtySequencedRecord> = clean_recs
        .iter()
        .filter(|r| r.seq != 73)
        .cloned()
        .collect();
    let rep_drop = evaluate_sequenced_records("drop_73", tag, 150, &dropped_73, 0, false, vec![]);
    assert!(!rep_drop.is_exact_zero_loss());
    assert_eq!(rep_drop.observed_count, 149);
    assert_eq!(rep_drop.missing_seqs, vec![73]);
    assert!(!rep_drop.digest_matches);

    // 3. Fault B: Duplicate 1 line (#42) -> MUST fail exact check, report `duplicate_seqs == [42]`, and mismatch digest!
    let mut dup_42 = Vec::with_capacity(151);
    for r in &clean_recs {
        dup_42.push(r.clone());
        if r.seq == 42 {
            dup_42.push(r.clone());
        }
    }
    let rep_dup = evaluate_sequenced_records("dup_42", tag, 150, &dup_42, 0, false, vec![]);
    assert!(!rep_dup.is_exact_zero_loss());
    assert_eq!(rep_dup.observed_count, 151);
    assert_eq!(rep_dup.duplicate_seqs, vec![42]);
    assert!(!rep_dup.digest_matches);

    // 4. Fault C: Out-of-order swap (#88 and #89 swapped) -> MUST fail exact check, report `out_of_order_pairs == [(89, 88)]`, and mismatch digest!
    let mut swapped = clean_recs.clone();
    swapped.swap(87, 88); // 0-indexed positions for seq 88 and seq 89
    let rep_swap = evaluate_sequenced_records("swap_88_89", tag, 150, &swapped, 0, false, vec![]);
    assert!(!rep_swap.is_exact_zero_loss());
    assert_eq!(rep_swap.observed_count, 150);
    assert!(rep_swap.missing_seqs.is_empty());
    assert!(rep_swap.duplicate_seqs.is_empty());
    assert_eq!(rep_swap.out_of_order_pairs, vec![(89, 88)]);
    assert!(!rep_swap.digest_matches);

    // 5. Fault D: Payload token character corruption on #19 -> MUST report `corrupted_token_seqs == [19]` and mismatch digest!
    let mut bad_tok = parse_sequenced_line("SD_PTY_SEQ:000019:p108-faults:0000000000000000", tag).unwrap();
    assert!(!bad_tok.token_valid);
    let mut corrupted = clean_recs.clone();
    std::mem::swap(&mut corrupted[18], &mut bad_tok);
    let rep_corrupt =
        evaluate_sequenced_records("corrupt_19", tag, 150, &corrupted, 0, false, vec![]);
    assert!(!rep_corrupt.is_exact_zero_loss());
    assert_eq!(rep_corrupt.corrupted_token_seqs, vec![19]);
    assert!(!rep_corrupt.digest_matches);

    // 6. Fault E1 & E2: Live disconnect + reconnect catch-up against real `snaildock-muxd`,
    //    AND reconnect gap detection when pre-disconnect anchor was evicted!
    let mut pre_disconnect = clean_recs[..25].to_vec();
    let evicted_snapshot = clean_recs[60..120].to_vec(); // lines 26..=60 missing from snapshot!
    assert!(
        catch_up_from_ordered_snapshot(&mut pre_disconnect, &evicted_snapshot).is_err(),
        "must detect reconnect gap when anchor seq=25 is missing and snapshot jumped to seq=61"
    );
    let rep_gap =
        evaluate_sequenced_records("reconnect_gap", tag, 150, &pre_disconnect, 1, true, vec![]);
    assert!(!rep_gap.is_exact_zero_loss());
    assert!(rep_gap.reconnect_gap_detected);

    // Live disconnect + reconnect catch-up on a real `snaildock-muxd` session emitting 150 lines:
    let dir = make_temp_dir("reconn");
    let mux_sock = dir.join("mux.sock");
    let mux_child = ChildGuard(Some(
        Command::new(workspace_bin("snaildock-muxd"))
            .args(["--socket", mux_sock.to_str().unwrap(), "--idle-exit-secs", "60"])
            .env("SNAILDOCK_DATA_DIR", &dir)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    ));
    let dl = Instant::now() + Duration::from_secs(3);
    while Instant::now() < dl && UnixStream::connect(&mux_sock).is_err() {
        thread::sleep(Duration::from_millis(15));
    }
    let mux_c = MuxClient::connect(&mux_sock, "0.1.6").unwrap();
    let live_tag = "p108-reconn150";
    let py = r#"
import hashlib, sys, time
tag = sys.argv[1]
for seq in range(1, 151):
    tok = hashlib.sha256(f"{tag}:{seq}".encode()).hexdigest()[:16]
    sys.stdout.write(f"SD_PTY_SEQ:{seq:06d}:{tag}:{tok}\n")
    sys.stdout.flush()
    time.sleep(0.008)
sys.stdout.write(f"SD_PTY_END:{tag}:150\n")
sys.stdout.flush()
time.sleep(3)
"#;
    let _pty = PtyTerminal::spawn_via_mux(
        Arc::clone(&mux_c),
        "reconn-sid",
        "python3",
        &["-u".into(), "-c".into(), py.into(), live_tag.into()],
        &dir,
        &[],
        32,
        160,
        None,
        None,
        None,
        false,
    )
    .unwrap();

    // Connect raw wire subscriber #1, read until seq >= 40, then intentionally DROP the connection
    // for 250ms while the child keeps streaming lines ~41..=75, then reconnect & catch up to 150!
    let mut records: Vec<PtySequencedRecord> = Vec::new();
    let mut last_chunk_seq = 0u64;
    let mut partial = Vec::new();
    let mut saw_end = false;
    for phase in 0..2 {
        let mut s = UnixStream::connect(&mux_sock).unwrap();
        let _ = s.set_read_timeout(Some(Duration::from_secs(3)));
        let hello = serde_json::to_vec(&MuxRequestEnvelope {
            req_id: 1,
            req: MuxRequest::Hello {
                protocol_version: MUX_PROTOCOL_VERSION,
                client_version: "0.1.6".into(),
                client_pid: std::process::id(),
                capabilities: vec![CAP_SEQUENCED_OUTPUT.into()],
                standby_readonly: false,
            },
        })
        .unwrap();
        write_frame_no_flush(&mut s, FRAME_TAG_REQUEST_JSON, &hello).unwrap();
        let att = serde_json::to_vec(&MuxRequestEnvelope {
            req_id: 2,
            req: MuxRequest::Attach {
                session_id: "reconn-sid".into(),
                claim_input: false,
                prefer_checkpoint: false,
                strict_readonly: false,
            },
        })
        .unwrap();
        write_frame_no_flush(&mut s, FRAME_TAG_REQUEST_JSON, &att).unwrap();
        s.flush().unwrap();

        let mut rdr = BufReader::new(s);
        let mut pay = Vec::new();
        while let Ok(Some(ftag)) = read_frame_into(&mut rdr, &mut pay) {
            match ftag {
                FRAME_TAG_EVENT_JSON => {
                    if let Ok(env) = serde_json::from_slice::<MuxEventEnvelope>(&pay) {
                        if let MuxEvent::Attached {
                            seq: attach_seq,
                            replay_b64,
                            ..
                        } = env.event
                        {
                            if attach_seq > last_chunk_seq {
                                partial.clear();
                                let raw = b64_decode(&replay_b64);
                                let (lines, _) = normalize_pty_bytes_to_lines(&raw, true);
                                if lines.iter().any(|l| l.starts_with(&format!("SD_PTY_END:{live_tag}:150"))) {
                                    saw_end = true;
                                }
                                let snap_recs: Vec<PtySequencedRecord> = lines
                                    .iter()
                                    .filter_map(|l| parse_sequenced_line(l, live_tag))
                                    .collect();
                                catch_up_from_ordered_snapshot(&mut records, &snap_recs).unwrap();
                                last_chunk_seq = attach_seq;
                                if phase == 1 && (saw_end || records.len() >= 150) {
                                    break;
                                }
                            }
                        }
                    }
                }
                FRAME_TAG_PTY_OUTPUT_SEQ => {
                    if let Some((sid, cseq, bytes)) = decode_sequenced_session_bytes(&pay) {
                        if sid == "reconn-sid" && cseq > last_chunk_seq {
                            last_chunk_seq = cseq;
                            partial.extend_from_slice(bytes);
                            let (lines, rem) = normalize_pty_bytes_to_lines(&partial, false);
                            partial = rem;
                            for l in &lines {
                                if l.starts_with(&format!("SD_PTY_END:{live_tag}:150")) {
                                    saw_end = true;
                                }
                                if let Some(r) = parse_sequenced_line(l, live_tag) {
                                    records.push(r);
                                }
                            }
                            if phase == 0 && records.len() >= 40 {
                                break; // Intentionally disconnect mid-stream!
                            }
                            if phase == 1 && (saw_end || records.len() >= 150) {
                                break;
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if phase == 0 {
            thread::sleep(Duration::from_millis(240));
        }
    }

    let reconn_rep =
        evaluate_sequenced_records("live_reconnect", live_tag, 150, &records, 1, false, vec![]);
    assert!(
        reconn_rep.is_exact_zero_loss(),
        "live disconnect + reconnect catch-up must recover exact 150/150: {reconn_rep:?}"
    );
    drop(mux_child);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn p1_08_fixed_150_lines_across_live_multi_tier_upgrades_exact_150_of_150_and_4stage_digest() {
    let dir = make_temp_dir("fixed150");
    let (mux_sock, cored_sock, _mux_g, _cored_g) = spawn_isolated_daemons(&dir);
    let mux_c = MuxClient::connect(&mux_sock, "0.1.6").unwrap();
    let mux_pid_before = mux_c.status().daemon_pid;

    let mut pty_harness = SequencedPtyStreamHarness::spawn(
        &dir,
        &mux_sock,
        Arc::clone(&mux_c),
        "p108-fixed-150",
        "fixed150",
        PtyEmissionMode::FixedCount {
            count: 150,
            interval_ms: 18,
            hold_secs: 25,
        },
    );
    let child_pid_before = pty_harness.child_pid();
    assert!(pty_harness.wait_for_live_seq(5, Duration::from_secs(3)));

    let pres = P108Presenter::new();
    let (priv_k, pub_k) = generate_ed25519_keypair().unwrap();
    let trust = TrustRoot::custom_for_channel(
        ReleaseChannel::Stable,
        STABLE_BUNDLE_ID,
        vec![TrustedPublicKey::from_bytes("p108-key-1", pub_k)],
        Some("TESTTEAM01".into()),
        AppleSignaturePolicy::DeveloperIdNotarized,
        "owner/repo",
    )
    .unwrap();
    let adapter = P108BundleAdapter::new();
    let data_dir = dir.join("shell-data");
    let target_app = dir.join("SnailDock.app");
    let engine = Arc::new(UpdateEngine::open(&data_dir, trust, adapter.clone()).unwrap());
    let cfg = OrchestratorConfig {
        data_dir: data_dir.clone(),
        shell_version: "0.1.6".into(),
        shell_build: 1,
        cored_socket: Some(cored_sock.clone()),
        muxd_socket: Some(mux_sock.clone()),
        prefer_iosurface: false,
        probation_duration: Duration::from_millis(60),
        quiescence_idle_window: Duration::from_millis(15),
        target_app_bundle_override: Some(target_app.clone()),
        ..Default::default()
    };
    let orch = ShellOrchestrator::new(cfg, Arc::clone(&pres) as Arc<dyn ShellPresenter>);
    let coord = UpgradeCoordinator::new(
        engine,
        orch.clone(),
        UpdatePolicy {
            auto_check: false,
            auto_install: false,
            allow_background_shell_restart: false,
            check_interval_secs: 3600,
            keep_recent_healthy_releases: 2,
        },
        UpdateProxy::Off,
    );
    orch.attach_coordinator(coord.clone());

    let mux_bin = workspace_bin("snaildock-muxd");
    let cored_bin = workspace_bin("snaildock-cored");
    let hook_bin = workspace_bin("snaildock-hook");
    let (seed_app, _, _) = build_p108_candidate(
        &dir, &adapter, &priv_k, "0.1.6", 1, 0xFF_01_00_01, &mux_bin, &cored_bin, &hook_bin,
    );
    copy_dir_recursive(&seed_app, &target_app).unwrap();
    let w_init = dir.join("w-init");
    create_p108_worker_script(&w_init, "0.1.6", 0xFF_01_00_01);
    orch.start_initial_worker(&w_init, "0.1.6").unwrap();

    // Execute 3 full 3-tier hot upgrades (`muxd` in-place `execv` + `cored` blue-green + Worker swap)
    // WHILE the 150 lines are actively streaming!
    for round in 1..=3u64 {
        let build = round + 1;
        let ver = format!("0.2.{round}");
        let stamp = 0xFF_30_00_00 | (round as u32);
        let (_, dmg, env) = build_p108_candidate(
            &dir, &adapter, &priv_k, &ver, build, stamp, &mux_bin, &cored_bin, &hook_bin,
        );
        let snap = coord.import_local_sync(&dmg, &env, false, false).unwrap();
        assert!(
            matches!(
                snap.phase,
                UpdatePhase::FullyApplied | UpdatePhase::AwaitingShellRestart
            ),
            "round {round} failed: {snap:?}"
        );
        pty_harness.notify_cutover_and_record(format!("fixed150-round-{round}"), true);
    }

    let report = pty_harness.finish_and_verify(Duration::from_secs(8));
    report.assert_all_stages_exact_zero_loss();
    assert_eq!(report.source_expected_count, 150);
    assert_eq!(report.muxd_stage.observed_count, 150);
    assert_eq!(report.ipc_client_stage.observed_count, 150);
    assert_eq!(report.worker_consumer_stage.observed_count, 150);
    assert!(
        report.muxd_last_exec_generation >= 3,
        "muxd must have executed >=3 in-place execv upgrades during the 150-line stream, got {}",
        report.muxd_last_exec_generation
    );
    assert!(
        report.ipc_client_stage.reconnect_count >= 3,
        "IPC subscriber must have reconnected across >=3 muxd execv upgrades, got {}",
        report.ipc_client_stage.reconnect_count
    );
    assert!(
        report.worker_consumer_stage.reconnect_count >= 3,
        "Worker consumer must have reattached across >=3 Worker swaps, got {}",
        report.worker_consumer_stage.reconnect_count
    );

    let mux_after = MuxClient::connect(&mux_sock, "0.2.3").unwrap();
    assert_eq!(mux_after.status().daemon_pid, mux_pid_before);
    assert_eq!(pty_harness.child_pid(), child_pid_before);

    orch.shutdown_all();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn p1_08_continuous_sentinel_stream_covers_every_cutover_and_single_owner_crash_honestly_records_loss() {
    // --- Part 1: Continuous sentinel stream covering EVERY cutover until after final upgrade ---
    let dir = make_temp_dir("continuous");
    let (mux_sock, cored_sock, _mux_g, _cored_g) = spawn_isolated_daemons(&dir);
    let mux_c = MuxClient::connect(&mux_sock, "0.1.6").unwrap();
    let stop_file = dir.join("pty_stop.sentinel");

    let mut pty_harness = SequencedPtyStreamHarness::spawn(
        &dir,
        &mux_sock,
        Arc::clone(&mux_c),
        "p108-cont-1",
        "cont6",
        PtyEmissionMode::UntilStopSentinel {
            stop_file: stop_file.clone(),
            min_lines: 60,
            interval_ms: 12,
            hold_secs: 5,
        },
    );
    assert!(pty_harness.wait_for_live_seq(3, Duration::from_secs(3)));

    let pres = P108Presenter::new();
    let (priv_k, pub_k) = generate_ed25519_keypair().unwrap();
    let trust = TrustRoot::custom_for_channel(
        ReleaseChannel::Stable,
        STABLE_BUNDLE_ID,
        vec![TrustedPublicKey::from_bytes("p108-key-1", pub_k)],
        Some("TESTTEAM01".into()),
        AppleSignaturePolicy::DeveloperIdNotarized,
        "owner/repo",
    )
    .unwrap();
    let adapter = P108BundleAdapter::new();
    let data_dir = dir.join("shell-data");
    let target_app = dir.join("SnailDock.app");
    let engine = Arc::new(UpdateEngine::open(&data_dir, trust, adapter.clone()).unwrap());
    let cfg = OrchestratorConfig {
        data_dir: data_dir.clone(),
        shell_version: "0.1.6".into(),
        shell_build: 1,
        cored_socket: Some(cored_sock),
        muxd_socket: Some(mux_sock.clone()),
        prefer_iosurface: false,
        probation_duration: Duration::from_millis(45),
        quiescence_idle_window: Duration::from_millis(12),
        target_app_bundle_override: Some(target_app.clone()),
        ..Default::default()
    };
    let orch = ShellOrchestrator::new(cfg, Arc::clone(&pres) as Arc<dyn ShellPresenter>);
    let coord = UpgradeCoordinator::new(
        engine,
        orch.clone(),
        UpdatePolicy {
            auto_check: false,
            auto_install: false,
            allow_background_shell_restart: false,
            check_interval_secs: 3600,
            keep_recent_healthy_releases: 2,
        },
        UpdateProxy::Off,
    );
    orch.attach_coordinator(coord.clone());

    let mux_bin = workspace_bin("snaildock-muxd");
    let cored_bin = workspace_bin("snaildock-cored");
    let hook_bin = workspace_bin("snaildock-hook");
    let (seed_app, _, _) = build_p108_candidate(
        &dir, &adapter, &priv_k, "0.1.6", 1, 0xFF_01_00_01, &mux_bin, &cored_bin, &hook_bin,
    );
    copy_dir_recursive(&seed_app, &target_app).unwrap();
    let w_init = dir.join("w-init");
    create_p108_worker_script(&w_init, "0.1.6", 0xFF_01_00_01);
    orch.start_initial_worker(&w_init, "0.1.6").unwrap();

    for round in 1..=6u64 {
        assert!(
            !stop_file.exists(),
            "stop sentinel must NEVER be touched before final cutover completes"
        );
        let build = round + 1;
        let ver = format!("0.3.{round}");
        let stamp = 0xFF_40_00_00 | (round as u32);
        let (_, dmg, env) = build_p108_candidate(
            &dir, &adapter, &priv_k, &ver, build, stamp, &mux_bin, &cored_bin, &hook_bin,
        );
        let snap = coord.import_local_sync(&dmg, &env, false, false).unwrap();
        assert!(matches!(
            snap.phase,
            UpdatePhase::FullyApplied | UpdatePhase::AwaitingShellRestart
        ));
        pty_harness.notify_cutover_and_record(format!("cont-round-{round}"), true);
    }

    // Touch sentinel ONLY inside `finish_and_verify` after all 6 cutovers completed!
    let report = pty_harness.finish_and_verify(Duration::from_secs(6));
    report.assert_all_stages_exact_zero_loss();
    assert_eq!(report.cutover_points.len(), 6);
    let mut prev = 0u64;
    for pt in &report.cutover_points {
        assert!(
            pt.ipc_highest_line_seq > prev,
            "every cutover must observe advancing live PTY output: prev={prev} cur={} ({})",
            pt.ipc_highest_line_seq,
            pt.label
        );
        prev = pt.ipc_highest_line_seq;
    }
    assert!(
        report.source_expected_count >= prev as usize,
        "stream must continue through final cutover"
    );
    orch.shutdown_all();
    let _ = fs::remove_dir_all(&dir);

    // --- Part 2 (Doc 07 §9.3): Single-owner `muxd` crash mid-stream MUST honestly record loss ---
    let crash_dir = make_temp_dir("owner-crash");
    let crash_mux_sock = crash_dir.join("mux.sock");
    let mut crash_mux = Command::new(workspace_bin("snaildock-muxd"))
        .args([
            "--socket",
            crash_mux_sock.to_str().unwrap(),
            "--idle-exit-secs",
            "60",
        ])
        .env("SNAILDOCK_DATA_DIR", &crash_dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let dl = Instant::now() + Duration::from_secs(3);
    while Instant::now() < dl && UnixStream::connect(&crash_mux_sock).is_err() {
        thread::sleep(Duration::from_millis(15));
    }
    let crash_mux_c = MuxClient::connect(&crash_mux_sock, "0.1.6").unwrap();
    let mut crash_harness = SequencedPtyStreamHarness::spawn(
        &crash_dir,
        &crash_mux_sock,
        crash_mux_c,
        "crash-sid",
        "owner-crash",
        PtyEmissionMode::FixedCount {
            count: 120,
            interval_ms: 25,
            hold_secs: 1,
        },
    );
    assert!(crash_harness.wait_for_live_seq(10, Duration::from_secs(3)));
    // Kill single-owner `muxd` mid-stream (around line ~12..25 of 120)!
    let _ = crash_mux.kill();
    let _ = crash_mux.wait();

    let crash_rep = crash_harness.finish_and_verify(Duration::from_millis(900));
    assert!(
        !crash_rep.ipc_client_stage.is_exact_zero_loss(),
        "single-owner muxd crash MUST NOT falsely report zero loss!"
    );
    assert!(
        crash_rep.ipc_client_stage.observed_count < 120
            && !crash_rep.ipc_client_stage.missing_seqs.is_empty()
            && !crash_rep.ipc_client_stage.digest_matches,
        "single-owner muxd crash must honestly record truncated count & missing sequences: {:?}",
        crash_rep.ipc_client_stage
    );
    let _ = fs::remove_dir_all(&crash_dir);
}

#[test]
#[ignore = "subprocess entrypoint invoked by P1-08 headless worker scripts"]
fn p108_mock_worker_entrypoint() {
    const MAX_HSP_FRAME_BYTES: usize = 32 * 1024 * 1024;
    let sock = PathBuf::from(std::env::var("SNAILDOCK_SURFACE_SOCK").unwrap());
    let ver = std::env::var("P108_WORKER_VER").unwrap_or_else(|_| "0.1.6".into());
    let pixel_stamp: u32 = std::env::var("P108_WORKER_STAMP")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0xFF_11_22_33);

    let mut stream = UnixStream::connect(&sock).unwrap();
    write_surface_frame(
        &mut stream,
        &WorkerToShell::Hello {
            worker_version: ver,
            build_id: format!("p108-{}:caps={SHELL_DEFAULT_CAPS}", std::process::id()),
            protocol_version: HOST_SURFACE_PROTOCOL_VERSION,
            worker_pid: std::process::id(),
        },
    )
    .unwrap();
    let ack: ShellToWorker = read_surface_frame(&mut stream, MAX_HSP_FRAME_BYTES)
        .unwrap()
        .unwrap();
    let ShellToWorker::HelloAck {
        generation_id,
        windows,
        ..
    } = ack
    else {
        panic!("expected HelloAck");
    };
    struct Win {
        desc: RemoteWindowDescriptor,
        surfaces: Vec<SharedPixelSurface>,
        frame_seq: u64,
        resize_token: u64,
        surface_gen: u64,
    }
    let mut wins: HashMap<u64, Win> = windows
        .into_iter()
        .map(|d| {
            (
                d.window_id,
                Win {
                    desc: d,
                    surfaces: Vec::new(),
                    frame_seq: 0,
                    resize_token: 0,
                    surface_gen: 1,
                },
            )
        })
        .collect();
    for _ in 0..wins.len() {
        let msg: ShellToWorker = read_surface_frame(&mut stream, MAX_HSP_FRAME_BYTES)
            .unwrap()
            .unwrap();
        let ShellToWorker::SurfaceAllocated {
            window_id,
            resize_token,
            surface_generation,
            slots,
            ..
        } = msg
        else {
            panic!("expected SurfaceAllocated");
        };
        let (_p, fds) = recv_fds_with_payload(&stream, 64).unwrap();
        let surfs = slots
            .iter()
            .zip(fds.into_iter())
            .map(|(sl, fd)| {
                SharedPixelSurface::map_shm_fd(fd, sl.bucket_width, sl.bucket_height).unwrap()
            })
            .collect();
        if let Some(w) = wins.get_mut(&window_id) {
            w.surfaces = surfs;
            w.resize_token = resize_token;
            w.surface_gen = surface_generation.max(1);
        }
    }
    let tx = Arc::new(Mutex::new(stream.try_clone().unwrap()));
    let total_frames = Arc::new(AtomicU64::new(0));
    let cur_gen = Arc::new(AtomicU64::new(generation_id));
    let stop = Arc::new(AtomicBool::new(false));
    let tx_hb = Arc::clone(&tx);
    let tf_hb = Arc::clone(&total_frames);
    let cg_hb = Arc::clone(&cur_gen);
    let st_hb = Arc::clone(&stop);
    thread::spawn(move || {
        while !st_hb.load(Ordering::Acquire) {
            let _ = write_surface_frame(
                &mut *tx_hb.lock(),
                &WorkerToShell::Heartbeat {
                    mono_ms: monotonic_ms(),
                    frame_count: tf_hb.load(Ordering::Relaxed),
                    generation_id: cg_hb.load(Ordering::Acquire),
                },
            );
            thread::sleep(Duration::from_millis(45));
        }
    });

    let render = |w: &mut Win, is_first: bool, ready_ctx: Option<(&str, u64, u64)>| {
        w.frame_seq += 1;
        let idx = ((w.frame_seq as usize) % w.surfaces.len()) as u8;
        let _ = w.surfaces[idx as usize].write_bgra_pixels(&pixel_stamp.to_le_bytes());
        total_frames.fetch_add(1, Ordering::AcqRel);
        let mut s = tx.lock();
        let _ = write_surface_frame(
            &mut *s,
            &WorkerToShell::FrameReady {
                window_id: w.desc.window_id,
                slot_index: idx,
                frame_seq: w.frame_seq,
                resize_token: w.resize_token,
                logical_width: w.desc.logical_width,
                logical_height: w.desc.logical_height,
                is_first_frame: is_first,
            },
        );
        if let Some((tx_id, rev, topo)) = ready_ctx {
            let _ = write_surface_frame(
                &mut *s,
                &WorkerToShell::ReadyToPresent(ReadyToPresentToken {
                    tx_id: tx_id.to_string(),
                    handoff_revision: rev,
                    window_id: w.desc.window_id,
                    topology_epoch: topo,
                    resize_token: w.resize_token,
                    surface_generation: w.surface_gen,
                    frame_seq: w.frame_seq,
                    slot_index: idx,
                    handoff_consumed: true,
                }),
            );
        }
    };

    for w in wins.values_mut() {
        render(w, true, None);
    }

    let mut act_rev = 1u64;
    while let Ok(Some(msg)) = read_surface_frame::<_, ShellToWorker>(&mut stream, MAX_HSP_FRAME_BYTES)
    {
        match msg {
            ShellToWorker::QueryActivityState { request_id } => {
                act_rev += 1;
                let _ = write_surface_frame(
                    &mut *tx.lock(),
                    &WorkerToShell::ActivityState {
                        request_id: Some(request_id),
                        report: WorkerActivityReport {
                            active_modal: false,
                            dirty_unsaved_draft: false,
                            in_flight_document_save: false,
                            ime_marked_text: false,
                            window_ids: wins.keys().copied().collect(),
                            report_revision: act_rev,
                            captured_at_mono_ms: monotonic_ms(),
                        },
                    },
                );
            }
            ShellToWorker::FreezeAndExportHandoff {
                tx_id,
                handoff_revision,
                last_input_seq,
                ..
            } => {
                let _ = write_surface_frame(
                    &mut *tx.lock(),
                    &WorkerToShell::HandoffExported {
                        tx_id,
                        handoff_revision,
                        last_input_seq,
                        applied_seq_by_window: Default::default(),
                        last_received_input_seq: last_input_seq,
                        coherent: true,
                        incoherence_reason: None,
                        op_acks: vec![],
                        envelope: Default::default(),
                    },
                );
            }
            ShellToWorker::PrepareShadowHandoff {
                tx_id,
                handoff_revision,
                topology_epoch,
                ..
            } => {
                for w in wins.values_mut() {
                    render(w, false, Some((&tx_id, handoff_revision, topology_epoch)));
                }
            }
            ShellToWorker::PromoteToActive {
                tx_id,
                handoff_revision,
                topology_epoch,
                generation_id: g,
                ..
            } => {
                cur_gen.store(g, Ordering::Release);
                let _ = write_surface_frame(
                    &mut *tx.lock(),
                    &WorkerToShell::AuthorityAck {
                        tx_id: tx_id.clone(),
                        generation_id: g,
                        ok: true,
                        detail: None,
                    },
                );
                for w in wins.values_mut() {
                    render(w, false, Some((&tx_id, handoff_revision, topology_epoch)));
                }
            }
            ShellToWorker::ProbeMainThread { probe_id } => {
                let _ = write_surface_frame(
                    &mut *tx.lock(),
                    &WorkerToShell::MainThreadPong {
                        probe_id,
                        frame_count: total_frames.load(Ordering::Relaxed),
                        last_applied_input_seq: 0,
                        applied_seq_by_window: Default::default(),
                    },
                );
            }
            ShellToWorker::Shutdown => break,
            _ => {}
        }
    }
    stop.store(true, Ordering::Release);
}
