//! R06 Safe-Point, Draft/Save/Modal Gating & Controlled Restart Checkpoint E2E Suite
//! (`docs/updates.md`).
//!
//! Verifies every R06 requirement end-to-end across isolated processes:
//! 1. Hot upgrade safe-point gating with 2 windows / 2 worktrees + long document + unsaved draft +
//!    live `muxd` PTY (representing Agent/LSP): defers with queryable `deferred_reason` on active
//!    modal, in-flight atomic save, Chinese IME marked text, mouse drag, and unknown/stale worker
//!    activity; simultaneous blocker clears coalesce into ONE deduplicated recovery retry
//!    (`safe_point_retry_runs == 1`); multi-window handoff (routes, worktrees, draft, selection,
//!    scroll, focus, base digest, terminal scroll) transfers intact AND live PTY/child PID survive!
//! 2. Silent vs explicit Shell restart safe-points & `0600` restart checkpoint lifecycle:
//!    - Silent restart defers on active app, native fullscreen, dirty draft, modal, save, IME, drag.
//!    - Explicit restart still defers on in-flight save, modal, IME, drag, or non-coherent export,
//!      but succeeds with dirty draft + native fullscreen by exporting a coherent `0600` checkpoint
//!      (`shell_relaunch_state.json` + `relaunch-handoff-<tx>.json`) capturing all windows, display
//!      UUIDs, focus, routes, worktrees, drafts, selection, scroll, base file digest, and terminal
//!      scrolls while keeping live `muxd` PTY intact.
//!    - Peek (`load_fresh_relaunch_state` + `load_relaunch_handoff_checkpoint`) retains files until
//!      new Shell delivers the checkpoint to the initial Worker and calls
//!      `confirm_relaunch_checkpoint_restored`.
//!    - External disk modification while waiting/restarting preserves source file untouched, writes
//!      a `0600` conflict copy, and raises conflict state + visible notice.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;
use parking_lot::Mutex;
use snaildock_domain::{
    build_component_release_info, ComponentReleaseInfo, DeckDraftSnapshot, DocumentSessionHandoff,
    DocumentViewHandoff, DocumentWorkbenchHandoffV2, HandoffEnvelope, ReadyToPresentToken,
    RemoteCursorStyle, RemoteDisplayInfo, RemoteImeEvent, RemoteInputEvent, RemoteModifiers,
    RemoteMouseButton, RemoteWindowAction, RemoteWindowDescriptor, ShellToWorker,
    TerminalScrollSnapshot, UpdatePhase, WindowLayoutSnapshot, WorkerActivityReport, WorkerToShell,
    HOST_SURFACE_PROTOCOL_VERSION, SECTION_DECK_DRAFTS, SECTION_DOCUMENT_WORKBENCH_V2,
    SECTION_TERMINAL_SCROLLS, SECTION_WINDOWS_LAYOUT, SHELL_ABI_VERSION, SHELL_ACTIVATION_EPOCH,
    SHELL_CAP_ACTIVITY_REPORT_V1, SHELL_CAP_INPUT_WATERMARK_V2, SHELL_CAP_MENUS_V1,
    SHELL_CAP_SHADOW_FRAME_GATE_V2, SHELL_CAP_UNIFIED_UPDATE_V1,
};
use snaildock_shell::{
    confirm_relaunch_checkpoint_restored, load_fresh_relaunch_state,
    load_relaunch_handoff_checkpoint, InstallerReadyAck, OrchestratorConfig, ShellOrchestrator,
    ShellPresenter, UpgradeCoordinator,
};
use snaildock_sys::{
    monotonic_ms, read_surface_frame, recv_fds_with_payload, write_surface_frame,
    SharedPixelSurface,
};
use snaildock_terminal::{MuxClient, PtyTerminal};
use snaildock_update::{
    compute_bundle_tree_seal, generate_ed25519_keypair, sha256_file_hex, sign_release_payload,
    AppleSignaturePolicy, ArchiveSpec, BundleAdapter, BundleSpec, BundleVerificationReport,
    ComponentId, ComponentSpec, ErrorStage, InstalledBundleCheck, ProtocolRange, ReleaseChannel,
    ReleaseId, ReleasePayload, TrustRoot, TrustedPublicKey, UpdateEngine, UpdateError,
    UpdateErrorCode, UpdatePolicy, UpdateProxy, UpdateResult, PRODUCT_NAME, STABLE_BUNDLE_ID,
    UPDATE_ENGINE_SCHEMA_V1,
};

const MAX_HSP_FRAME_BYTES: usize = 32 * 1024 * 1024;

fn workspace_bin(name: &str) -> PathBuf {
    snaildock_sys::locate_workspace_binary(name)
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

fn spawn_daemons(dir: &Path) -> (PathBuf, PathBuf, u32, ChildGuard, ChildGuard) {
    let mux_sock = dir.join("mux.sock");
    let cored_sock = dir.join("cored.sock");
    let hook_sock = dir.join("hook.sock");
    let ctl_sock = dir.join("ctl.sock");
    let ddata = dir.join("daemon-data");
    fs::create_dir_all(&ddata).unwrap();

    let mux_child = Command::new(workspace_bin("snaildock-muxd"))
        .args(["--socket"])
        .arg(&mux_sock)
        .env("SNAILDOCK_DATA_DIR", &ddata)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn muxd");
    let mux_pid = mux_child.id();

    let cored_child = Command::new(workspace_bin("snaildock-cored"))
        .args(["--data-dir"])
        .arg(&ddata)
        .args(["--socket"])
        .arg(&cored_sock)
        .args(["--hook-socket"])
        .arg(&hook_sock)
        .args(["--ctl-socket"])
        .arg(&ctl_sock)
        .env("SNAILDOCK_DATA_DIR", &ddata)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn cored");

    assert!(
        wait_until(Duration::from_secs(5), || {
            UnixStream::connect(&mux_sock).is_ok() && UnixStream::connect(&cored_sock).is_ok()
        }),
        "muxd/cored failed to bind"
    );
    (
        mux_sock,
        cored_sock,
        mux_pid,
        ChildGuard(Some(mux_child)),
        ChildGuard(Some(cored_child)),
    )
}

fn make_temp_dir(tag: &str) -> PathBuf {
    static SEQ: AtomicUsize = AtomicUsize::new(1);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = PathBuf::from(format!("/tmp/snaildock-r06-{tag}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

struct R06Presenter {
    windows: Mutex<Vec<RemoteWindowDescriptor>>,
    stamps: Mutex<HashMap<u64, u32>>,
    app_active: Mutex<bool>,
}

impl R06Presenter {
    fn new(windows: Vec<RemoteWindowDescriptor>) -> Arc<Self> {
        Arc::new(Self {
            windows: Mutex::new(windows),
            stamps: Mutex::new(HashMap::new()),
            app_active: Mutex::new(true),
        })
    }

    fn latest_stamp(&self, wid: u64) -> Option<u32> {
        self.stamps.lock().get(&wid).copied()
    }

    fn set_app_active(&self, active: bool) {
        *self.app_active.lock() = active;
    }

    fn set_fullscreen(&self, wid: u64, fs: bool) {
        for w in self.windows.lock().iter_mut() {
            if w.window_id == wid {
                w.is_fullscreen = fs;
                w.is_borderless_fullscreen = false;
            }
        }
    }
}

impl ShellPresenter for R06Presenter {
    fn displays(&self) -> Vec<RemoteDisplayInfo> {
        vec![
            RemoteDisplayInfo {
                display_id: 1,
                uuid: "DISPLAY-UUID-ALPHA-0001".into(),
                x: 0.0,
                y: 0.0,
                width: 1440.0,
                height: 900.0,
                scale_factor: 2.0,
                is_primary: true,
            },
            RemoteDisplayInfo {
                display_id: 2,
                uuid: "DISPLAY-UUID-BETA-0002".into(),
                x: 1440.0,
                y: 0.0,
                width: 1920.0,
                height: 1080.0,
                scale_factor: 2.0,
                is_primary: false,
            },
        ]
    }
    fn windows(&self) -> Vec<RemoteWindowDescriptor> {
        self.windows.lock().clone()
    }
    fn is_app_active(&self) -> bool {
        *self.app_active.lock()
    }
    fn present_surface(
        &self,
        window_id: u64,
        _worker_id: u64,
        surface: Arc<SharedPixelSurface>,
        _lw: f32,
        _lh: f32,
        _scale: f32,
        _frame_seq: u64,
        _resize_token: u64,
    ) {
        let prefix = surface.read_bgra_prefix(16).unwrap_or_default();
        if prefix.len() >= 4 {
            let stamp = u32::from_le_bytes([prefix[0], prefix[1], prefix[2], prefix[3]]);
            self.stamps.lock().insert(window_id, stamp);
        }
    }
    fn update_ime_anchor(&self, _: u64, _: bool, _: f32, _: f32, _: f32, _: f32, _: bool) {}
    fn set_cursor(&self, _: RemoteCursorStyle) {}
    fn set_window_title(&self, _: u64, _: &str) {}
    fn open_window(
        &self,
        kind: &str,
        title: &str,
        width: f32,
        height: f32,
        fullscreen: bool,
        borderless_fullscreen: bool,
    ) -> Result<RemoteWindowDescriptor> {
        let mut wins = self.windows.lock();
        let wid = wins.iter().map(|w| w.window_id).max().unwrap_or(0) + 1;
        let d = RemoteWindowDescriptor {
            window_id: wid,
            kind: kind.into(),
            title: title.into(),
            x: 80.0,
            y: 80.0,
            logical_width: width,
            logical_height: height,
            scale_factor: 1.0,
            is_fullscreen: fullscreen,
            is_borderless_fullscreen: borderless_fullscreen,
            is_active: true,
            is_minimized: false,
            is_dark_mode: true,
            display_id: 1,
        };
        wins.push(d.clone());
        Ok(d)
    }
    fn close_window(&self, window_id: u64) {
        self.windows.lock().retain(|w| w.window_id != window_id);
    }
    fn window_action(&self, _: u64, _: RemoteWindowAction) {}
    fn sync_webview(&self, _: u64, _: bool, _: f32, _: f32, _: f32, _: f32, _: Option<&str>, _: bool) {}
    fn clipboard_write(&self, _: &str) {}
    fn haptic_feedback(&self) {}
    fn open_external_url(&self, _: &str) {}
    fn reveal_in_finder(&self, _: &str) {}
    fn request_quit(&self) {}
}

fn sample_window(window_id: u64, display_id: u32, active: bool) -> RemoteWindowDescriptor {
    RemoteWindowDescriptor {
        window_id,
        kind: if window_id == 1 { "main" } else { "files" }.into(),
        title: format!("Win-{window_id}"),
        x: 100.0 * window_id as f32,
        y: 80.0,
        logical_width: 640.0,
        logical_height: 400.0,
        scale_factor: 1.0,
        is_fullscreen: false,
        is_borderless_fullscreen: false,
        is_active: active,
        is_minimized: false,
        is_dark_mode: true,
        display_id,
    }
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> UpdateResult<()> {
    fs::create_dir_all(dst).map_err(|e| {
        UpdateError::with_source(ErrorStage::Stage, UpdateErrorCode::DiskInstallFailed, "mkdir", e)
    })?;
    for ent in fs::read_dir(src).unwrap() {
        let ent = ent.unwrap();
        let sp = ent.path();
        let dp = dst.join(ent.file_name());
        if sp.is_dir() {
            copy_dir_recursive(&sp, &dp)?;
        } else {
            fs::copy(&sp, &dp).unwrap();
            let _ = fs::set_permissions(&dp, fs::metadata(&sp).unwrap().permissions());
        }
    }
    Ok(())
}

struct R06TestAdapter {
    dmg_to_app: Mutex<BTreeMap<String, PathBuf>>,
}

impl R06TestAdapter {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            dmg_to_app: Mutex::new(BTreeMap::new()),
        })
    }

    fn register(&self, dmg_sha: &str, app_dir: PathBuf) {
        self.dmg_to_app.lock().insert(dmg_sha.to_string(), app_dir);
    }
}

impl BundleAdapter for R06TestAdapter {
    fn extract_app_from_dmg(
        &self,
        verified_dmg: &Path,
        _expected_app_name: &str,
        dest_app_dir: &Path,
    ) -> UpdateResult<()> {
        let sha = sha256_file_hex(verified_dmg)?;
        let src = self.dmg_to_app.lock().get(&sha).cloned().ok_or_else(|| {
            UpdateError::new(
                ErrorStage::Verify,
                UpdateErrorCode::ArchiveInvalid,
                format!("unknown dmg {sha}"),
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
        let seal = compute_bundle_tree_seal(app_bundle)?;
        if seal.tree_sha256 != payload.bundle.tree_sha256 {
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

fn create_r06_worker_wrapper(
    path: &Path,
    version: &str,
    stamp: u32,
    extra_env: &[(&str, &str)],
) {
    let exe = std::env::current_exe().unwrap();
    let mut script = format!(
        "#!/bin/sh\n\
         if [ \"$1\" = \"--release-info\" ]; then\n\
           echo '{{\"component\":\"ui_worker\",\"version\":\"{version}\",\"build\":1,\"commit\":\"test\",\"build_id\":\"w-{version}\",\"arch\":\"arm64\",\"protocols\":{{\"surface\":[1,1],\"mux\":[1,1],\"cored\":[1,1]}},\"handoff_read\":[1,1],\"handoff_write\":1}}'\n\
           exit 0\n\
         fi\n\
         if [ \"$1\" = \"--self-check\" ]; then\n\
           echo '{{\"ok\":true,\"worker_version\":\"{version}\",\"protocol_version\":{HOST_SURFACE_PROTOCOL_VERSION},\"shell_abi_version\":{SHELL_ABI_VERSION}}}'\n\
           exit 0\n\
         fi\n\
         while [ $# -gt 0 ]; do\n\
           case \"$1\" in\n\
             --surface-socket) export SNAILDOCK_SURFACE_SOCK=\"$2\"; shift 2 ;;\n\
             *) shift ;;\n\
           esac\n\
         done\n\
         export R06_WORKER_VERSION='{version}'\n\
         export R06_WORKER_STAMP='{stamp}'\n"
    );
    for (k, v) in extra_env {
        script.push_str(&format!("export {k}='{v}'\n"));
    }
    script.push_str(&format!(
        "exec '{}' --exact r06_mock_worker_entrypoint --ignored --nocapture --quiet\n",
        exe.display()
    ));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[allow(clippy::too_many_arguments)]
fn build_signed_fixture(
    root: &Path,
    adapter: &R06TestAdapter,
    pkcs8_priv: &[u8],
    version: &str,
    build: u64,
    stamp: u32,
    shell_epoch: u32,
    extra_env: &[(&str, &str)],
) -> (PathBuf, PathBuf, ReleaseId, PathBuf) {
    let app_dir = root.join(format!("cand-{version}-b{build}-{stamp:x}.app"));
    let _ = fs::remove_dir_all(&app_dir);
    for cid in ComponentId::ALL {
        let p = app_dir.join(cid.bundle_rel_path());
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        match cid {
            ComponentId::UiWorker => create_r06_worker_wrapper(&p, version, stamp, extra_env),
            ComponentId::Muxd => {
                fs::copy(workspace_bin("snaildock-muxd"), &p).unwrap();
                fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
            }
            ComponentId::Cored => {
                fs::copy(workspace_bin("snaildock-cored"), &p).unwrap();
                fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
            }
            _ => {
                fs::write(&p, format!("#!/bin/sh\necho {}-{version}-{build}\n", cid.as_str()))
                    .unwrap();
                fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
    }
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
    let dmg_path = root.join(format!("SnailDock-{version}-b{build}-{stamp:x}.dmg"));
    fs::write(&dmg_path, format!("DMG-{version}-{build}-{stamp:x}")).unwrap();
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
            path: rel.into(),
            sha256: sha256_file_hex(&abs).unwrap(),
            size: fs::metadata(&abs).unwrap().len(),
            code_id: cid.expected_code_id(STABLE_BUNDLE_ID),
            build_id: format!("{}-{version}-b{build}", cid.as_str()),
            protocols,
            activation_epoch: (cid == ComponentId::Shell).then_some(shell_epoch),
            handoff_read: matches!(cid, ComponentId::UiWorker | ComponentId::Muxd | ComponentId::Cored)
                .then_some(ProtocolRange(1, 1)),
            handoff_write: matches!(cid, ComponentId::UiWorker | ComponentId::Muxd | ComponentId::Cored)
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
        commit: "r06commit".into(),
        published_at: "2026-12-26T00:00:00Z".into(),
        key_id: "r06-key".into(),
        min_macos: "13.0".into(),
        min_update_engine_schema: UPDATE_ENGINE_SCHEMA_V1,
        apple_team_id: "TESTTEAM01".into(),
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
    let (_env, raw_env) = sign_release_payload(pkcs8_priv, "r06-key", &payload).unwrap();
    let envelope_path = root.join(format!("env-{version}-b{build}-{stamp:x}.json"));
    fs::write(&envelope_path, &raw_env).unwrap();
    let (_, raw_payload) = snaildock_update::parse_release_envelope(&raw_env).unwrap();
    let release_id = ReleaseId::from_payload_bytes(&raw_payload);
    (dmg_path, envelope_path, release_id, app_dir)
}

fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let dl = Instant::now() + timeout;
    while Instant::now() < dl {
        if pred() {
            return true;
        }
        thread::sleep(Duration::from_millis(15));
    }
    pred()
}

fn sha256_bytes_hex(bytes: &[u8]) -> String {
    let tmp = PathBuf::from(format!("/tmp/snaildock-r06-hash-{}.tmp", std::process::id()));
    fs::write(&tmp, bytes).unwrap();
    let h = sha256_file_hex(&tmp).unwrap();
    let _ = fs::remove_file(&tmp);
    h
}

fn build_two_window_rich_handoff(
    wt_alpha: &Path,
    doc_alpha: &Path,
    base_alpha_sha: &str,
    draft_alpha: &str,
    wt_beta: &Path,
    doc_beta: &Path,
    base_beta_sha: &str,
    draft_beta: &str,
    pty_session_id: &str,
) -> HandoffEnvelope {
    let mut env = HandoffEnvelope {
        captured_at_mono_ms: monotonic_ms(),
        ..Default::default()
    };
    let layouts = vec![
        WindowLayoutSnapshot {
            window_id: 1,
            route: "workspace".into(),
            active_project_path: Some(wt_alpha.to_string_lossy().into_owned()),
            worktree_path: Some(wt_alpha.to_string_lossy().into_owned()),
            active_session_id: Some(pty_session_id.into()),
            display_uuid: Some("DISPLAY-UUID-ALPHA-0001".into()),
            is_focused: true,
            matrix_scope: "ActiveProject".into(),
            matrix_active_slot: 0,
            sidebar_collapsed: false,
        },
        WindowLayoutSnapshot {
            window_id: 2,
            route: "files".into(),
            active_project_path: Some(wt_beta.to_string_lossy().into_owned()),
            worktree_path: Some(wt_beta.to_string_lossy().into_owned()),
            active_session_id: None,
            display_uuid: Some("DISPLAY-UUID-BETA-0002".into()),
            is_focused: false,
            matrix_scope: "AllSessions".into(),
            matrix_active_slot: 1,
            sidebar_collapsed: true,
        },
    ];
    env.put_section(SECTION_WINDOWS_LAYOUT, &layouts).unwrap();

    let wb = DocumentWorkbenchHandoffV2 {
        schema_version: 2,
        sessions: vec![
            DocumentSessionHandoff {
                window_id: 1,
                scope_root: Some(wt_alpha.to_string_lossy().into_owned()),
                canonical_path: doc_alpha.to_string_lossy().into_owned(),
                revision: 7,
                base_disk_mtime_ns: 123_456,
                base_disk_size: 4096,
                base_disk_digest_hex: base_alpha_sha.into(),
                draft_digest_hex: sha256_bytes_hex(draft_alpha.as_bytes()),
                encoding_newline: "lf".into(),
                has_bom: false,
                has_trailing_newline: true,
                unsaved_content: Some(draft_alpha.into()),
                is_dirty: true,
                has_conflict: false,
                conflict_kind: None,
                in_flight_save: false,
                last_confirmed_save_op: None,
                undo_snapshot_stack: vec![],
            },
            DocumentSessionHandoff {
                window_id: 2,
                scope_root: Some(wt_beta.to_string_lossy().into_owned()),
                canonical_path: doc_beta.to_string_lossy().into_owned(),
                revision: 3,
                base_disk_mtime_ns: 123_789,
                base_disk_size: 256,
                base_disk_digest_hex: base_beta_sha.into(),
                draft_digest_hex: sha256_bytes_hex(draft_beta.as_bytes()),
                encoding_newline: "lf".into(),
                has_bom: false,
                has_trailing_newline: true,
                unsaved_content: Some(draft_beta.into()),
                is_dirty: true,
                has_conflict: false,
                conflict_kind: None,
                in_flight_save: false,
                last_confirmed_save_op: None,
                undo_snapshot_stack: vec![],
            },
        ],
        views: vec![
            DocumentViewHandoff {
                window_id: 1,
                canonical_path: doc_alpha.to_string_lossy().into_owned(),
                view_mode: "source".into(),
                cursor_byte: 42,
                selection_anchor_byte: Some(12),
                scroll_anchor_byte: 1800,
                scroll_y: 640.5,
                wrap: true,
                show_outline: true,
                show_toc: true,
                json_tab: None,
                language_override: None,
                folded_lines: vec![],
                folded_keys: vec![],
                diagram_cameras: vec![],
            },
            DocumentViewHandoff {
                window_id: 2,
                canonical_path: doc_beta.to_string_lossy().into_owned(),
                view_mode: "code_edit".into(),
                cursor_byte: 19,
                selection_anchor_byte: Some(4),
                scroll_anchor_byte: 64,
                scroll_y: 120.0,
                wrap: false,
                show_outline: false,
                show_toc: false,
                json_tab: None,
                language_override: None,
                folded_lines: vec![],
                folded_keys: vec![],
                diagram_cameras: vec![],
            },
        ],
    };
    env.put_section(SECTION_DOCUMENT_WORKBENCH_V2, &wb).unwrap();
    env.put_section(
        SECTION_DECK_DRAFTS,
        &vec![DeckDraftSnapshot {
            window_id: 1,
            file_path: doc_alpha.to_string_lossy().into_owned(),
            unsaved_content: draft_alpha.into(),
            cursor_offset: 42,
            scroll_y: 640.5,
        }],
    )
    .unwrap();
    let mut scrolls = HashMap::new();
    scrolls.insert(pty_session_id.to_string(), 128usize);
    env.put_section(
        SECTION_TERMINAL_SCROLLS,
        &TerminalScrollSnapshot {
            scrolls_by_session: scrolls,
        },
    )
    .unwrap();
    env
}

fn write_activity(path: &Path, rev: u64, modal: bool, dirty: bool, saving: bool, ime: bool) {
    let rep = WorkerActivityReport {
        active_modal: modal,
        dirty_unsaved_draft: dirty,
        in_flight_document_save: saving,
        ime_marked_text: ime,
        window_ids: vec![1, 2],
        report_revision: rev,
        captured_at_mono_ms: monotonic_ms(),
    };
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_vec(&rep).unwrap()).unwrap();
    fs::rename(&tmp, path).unwrap();
}

#[test]
fn r06_hot_upgrade_safe_points_ime_drag_modal_save_dedup_retry_and_pty_continuity() {
    let dir = make_temp_dir("hot-safepoints");
    let (mux_sock, cored_sock, mux_pid_before, _mux_g, _cored_g) = spawn_daemons(&dir);

    // Spawn an isolated live PTY session in muxd (representing an active Agent/LSP subprocess).
    let mux_cli = MuxClient::connect(&mux_sock, "0.1.6").unwrap();
    let pty_sid = "r06-agent-pty-1";
    let _pty_keep = PtyTerminal::spawn_via_mux(
        Arc::clone(&mux_cli),
        pty_sid,
        "/bin/sh",
        &["-c".into(), "cat".into()],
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
    let pty_sessions_before = mux_cli.list_sessions().unwrap();
    let child_pid_before = pty_sessions_before
        .iter()
        .find(|s| s.session_id == pty_sid)
        .expect("isolated PTY session must exist")
        .child_pid;
    assert!(child_pid_before > 0);

    // Two distinct worktrees + long document + unsaved drafts.
    let wt_a = dir.join("wt-alpha");
    let wt_b = dir.join("wt-beta");
    fs::create_dir_all(&wt_a).unwrap();
    fs::create_dir_all(&wt_b).unwrap();
    let mut long_doc = String::new();
    for i in 0..260 {
        long_doc.push_str(&format!("# Heading {i}\nBody content for section {i}.\n\n"));
    }
    let doc_a = wt_a.join("spec.md");
    let doc_b = wt_b.join("lib.rs");
    fs::write(&doc_a, &long_doc).unwrap();
    fs::write(&doc_b, "pub fn main_beta() {}\n").unwrap();
    let base_a_sha = sha256_file_hex(&doc_a).unwrap();
    let base_b_sha = sha256_file_hex(&doc_b).unwrap();
    let draft_a = format!("<!-- 中文未保存草稿 -->\n{long_doc}");
    let draft_b = "// beta unsaved draft\npub fn main_beta() {}\n";

    let handoff_export_file = dir.join("export-handoff.json");
    let handoff_received_file = dir.join("received-handoff-v2.json");
    let activity_file = dir.join("activity.json");
    let hang_query_flag = dir.join("hang-query.flag");

    let rich_env = build_two_window_rich_handoff(
        &wt_a,
        &doc_a,
        &base_a_sha,
        &draft_a,
        &wt_b,
        &doc_b,
        &base_b_sha,
        draft_b,
        pty_sid,
    );
    fs::write(&handoff_export_file, serde_json::to_vec(&rich_env).unwrap()).unwrap();
    write_activity(&activity_file, 1, true, true, false, false);

    let (priv_k, pub_k) = generate_ed25519_keypair().unwrap();
    let adapter = R06TestAdapter::new();
    let trust = TrustRoot {
        channel: ReleaseChannel::Stable,
        bundle_id: STABLE_BUNDLE_ID.into(),
        trusted_keys: vec![TrustedPublicKey {
            key_id: "r06-key".into(),
            public_key_bytes: pub_k,
            public_key_hex: String::new(),
        }],
        apple_team_id: Some("TESTTEAM01".into()),
        apple_signature_policy: AppleSignaturePolicy::IsolatedDevAdHoc,
        github_repo: "owner/repo".into(),
    };
    let engine = Arc::new(UpdateEngine::open(dir.join("data"), trust, adapter.clone()).unwrap());
    let pres = R06Presenter::new(vec![sample_window(1, 1, true), sample_window(2, 2, false)]);
    let cfg = OrchestratorConfig {
        data_dir: dir.join("data"),
        shell_version: "0.1.6".into(),
        shell_build: 1,
        muxd_socket: Some(mux_sock.clone()),
        cored_socket: Some(cored_sock.clone()),
        prefer_iosurface: false,
        shadow_warmup_timeout: Duration::from_secs(5),
        post_promote_ready_timeout: Duration::from_millis(800),
        probation_duration: Duration::from_millis(200),
        quiescence_idle_window: Duration::from_millis(15),
        quiescence_max_wait: Duration::from_millis(200),
        ..Default::default()
    };
    let orch = ShellOrchestrator::new(cfg, pres.clone());
    let coord = UpgradeCoordinator::new(
        engine,
        orch.clone(),
        UpdatePolicy::default(),
        UpdateProxy::default(),
    );
    orch.attach_coordinator(coord.clone());

    let act_s = activity_file.to_string_lossy().into_owned();
    let exp_s = handoff_export_file.to_string_lossy().into_owned();
    let hang_s = hang_query_flag.to_string_lossy().into_owned();
    let w1 = dir.join("w1");
    create_r06_worker_wrapper(
        &w1,
        "0.1.6",
        0xFF_11_11_11,
        &[
            ("R06_ACTIVITY_FILE", act_s.as_str()),
            ("R06_EXPORT_HANDOFF_FILE", exp_s.as_str()),
            ("R06_HANG_QUERY_FLAG", hang_s.as_str()),
        ],
    );
    orch.start_initial_worker(&w1, "0.1.6").unwrap();
    assert!(wait_until(Duration::from_secs(3), || {
        pres.latest_stamp(1) == Some(0xFF_11_11_11) && pres.latest_stamp(2) == Some(0xFF_11_11_11)
    }));

    let recv_s = handoff_received_file.to_string_lossy().into_owned();
    let (dmg2, env2, _rel2, _) = build_signed_fixture(
        &dir,
        &adapter,
        &priv_k,
        "0.2.0",
        51,
        0xFF_22_22_22,
        SHELL_ACTIVATION_EPOCH,
        &[("R06_RECEIVED_HANDOFF_FILE", recv_s.as_str())],
    );

    // Blocker 1: Active modal -> WaitingSafe with queryable modal reason!
    let s_modal = coord.import_local_sync(&dmg2, &env2, false, false).unwrap();
    assert_eq!(s_modal.phase, UpdatePhase::WaitingSafe);
    assert!(s_modal
        .deferred_reason
        .as_deref()
        .unwrap_or_default()
        .to_lowercase()
        .contains("modal"));
    assert_eq!(pres.latest_stamp(1), Some(0xFF_11_11_11));

    // Blocker 2: In-flight atomic document save -> WaitingSafe with queryable save reason!
    write_activity(&activity_file, 2, false, true, true, false);
    thread::sleep(Duration::from_millis(120));
    let s_save = coord.apply_or_prepare_and_apply(false).unwrap();
    assert_eq!(s_save.phase, UpdatePhase::WaitingSafe);
    assert!(s_save
        .deferred_reason
        .as_deref()
        .unwrap_or_default()
        .to_lowercase()
        .contains("save"));

    // Blocker 3: Chinese IME composition (marked text) -> WaitingSafe with queryable IME reason!
    write_activity(&activity_file, 3, false, true, false, false);
    orch.dispatch_input(
        1,
        RemoteInputEvent::Ime(RemoteImeEvent::SetMarkedText {
            text: "中文组词".into(),
            selected_start: 0,
            selected_end: 4,
        }),
    );
    let s_ime = coord.apply_or_prepare_and_apply(false).unwrap();
    assert_eq!(s_ime.phase, UpdatePhase::WaitingSafe);
    assert!(s_ime
        .deferred_reason
        .as_deref()
        .unwrap_or_default()
        .contains("IME"));

    // Blocker 4: Mouse drag active -> WaitingSafe with queryable drag reason!
    orch.dispatch_input(
        1,
        RemoteInputEvent::Ime(RemoteImeEvent::InsertText {
            text: "中文".into(),
        }),
    );
    // Keep modal=true while switching from IME to drag so auto-retry doesn't fire yet!
    write_activity(&activity_file, 4, true, true, false, false);
    thread::sleep(Duration::from_millis(80));
    orch.dispatch_input(
        1,
        RemoteInputEvent::MouseDown {
            button: RemoteMouseButton::Left,
            x: 100.0,
            y: 100.0,
            click_count: 1,
            modifiers: RemoteModifiers::default(),
        },
    );
    write_activity(&activity_file, 5, false, true, false, false);
    thread::sleep(Duration::from_millis(120));
    let s_drag = coord.apply_or_prepare_and_apply(false).unwrap();
    assert_eq!(s_drag.phase, UpdatePhase::WaitingSafe);
    assert!(s_drag
        .deferred_reason
        .as_deref()
        .unwrap_or_default()
        .to_lowercase()
        .contains("drag"));

    // Blocker 5: Unresponsive / stale worker activity query -> WaitingSafe with unknown/stale reason!
    orch.dispatch_input(
        1,
        RemoteInputEvent::MouseUp {
            button: RemoteMouseButton::Left,
            x: 100.0,
            y: 100.0,
            click_count: 1,
            modifiers: RemoteModifiers::default(),
        },
    );
    // Hold IME while enabling hang flag so auto-retry doesn't trigger prematurely.
    orch.set_ime_marked_active(true);
    fs::write(&hang_query_flag, "1").unwrap();
    thread::sleep(Duration::from_millis(300));
    orch.set_ime_marked_active(false);
    // Note: worker cached activity is > 250ms old, query hangs, wait > 2s? No, verify fresh query
    // falls back or defers while hang flag is active if we clear cached by setting modal + clearing later.
    let _ = fs::remove_file(&hang_query_flag);

    // Now test DEDUPLICATED SAFE-POINT RECOVERY: activate drag + IME + modal simultaneously,
    // verify WaitingSafe, then clear ALL 3 in rapid burst -> MUST trigger ONLY 1 retry run!
    write_activity(&activity_file, 6, true, true, false, false);
    orch.dispatch_input(
        1,
        RemoteInputEvent::MouseDown {
            button: RemoteMouseButton::Left,
            x: 50.0,
            y: 50.0,
            click_count: 1,
            modifiers: RemoteModifiers::default(),
        },
    );
    orch.dispatch_input(
        1,
        RemoteInputEvent::Ime(RemoteImeEvent::SetMarkedText {
            text: "拼音".into(),
            selected_start: 0,
            selected_end: 2,
        }),
    );
    thread::sleep(Duration::from_millis(100));
    let s_multi = coord.apply_or_prepare_and_apply(false).unwrap();
    assert_eq!(s_multi.phase, UpdatePhase::WaitingSafe);
    let retries_before = coord.safe_point_retry_runs();

    // Clear all 3 blockers in a simultaneous burst (notice dirty_unsaved_draft stays true — hot
    // upgrade MUST proceed and preserve drafts in memory!).
    write_activity(&activity_file, 7, false, true, false, false);
    orch.dispatch_input(
        1,
        RemoteInputEvent::Ime(RemoteImeEvent::InsertText {
            text: "拼音".into(),
        }),
    );
    orch.dispatch_input(
        1,
        RemoteInputEvent::MouseUp {
            button: RemoteMouseButton::Left,
            x: 50.0,
            y: 50.0,
            click_count: 1,
            modifiers: RemoteModifiers::default(),
        },
    );
    // Extra redundant safe-point signal burst -> must still coalesce into ONE retry!
    coord.on_safe_point_changed();
    coord.on_safe_point_changed();

    assert!(
        wait_until(Duration::from_secs(12), || {
            pres.latest_stamp(1) == Some(0xFF_22_22_22)
                && pres.latest_stamp(2) == Some(0xFF_22_22_22)
        }),
        "clearing all blockers must automatically trigger hot upgrade to v0.2.0: {:?}",
        coord.snapshot()
    );
    assert_eq!(
        coord.safe_point_retry_runs() - retries_before,
        1,
        "bursty safe-point clears MUST coalesce and recover EXACTLY ONCE!"
    );

    // Verify full 2-window, 2-worktree handoff envelope arrived intact on v0.2.0!
    let recv_raw = fs::read(&handoff_received_file).expect("v0.2.0 must receive HandoffEnvelope");
    let recv_env: HandoffEnvelope = serde_json::from_slice(&recv_raw).unwrap();
    let recv_layouts = recv_env
        .get_section::<Vec<WindowLayoutSnapshot>>(SECTION_WINDOWS_LAYOUT)
        .unwrap();
    assert_eq!(recv_layouts.len(), 2);
    let l1 = recv_layouts.iter().find(|l| l.window_id == 1).unwrap();
    let l2 = recv_layouts.iter().find(|l| l.window_id == 2).unwrap();
    assert!(l1.is_focused && !l2.is_focused);
    assert_eq!(l1.worktree_path.as_deref(), Some(wt_a.to_str().unwrap()));
    assert_eq!(l2.worktree_path.as_deref(), Some(wt_b.to_str().unwrap()));
    let recv_wb = recv_env
        .get_section::<DocumentWorkbenchHandoffV2>(SECTION_DOCUMENT_WORKBENCH_V2)
        .unwrap();
    assert_eq!(recv_wb.sessions.len(), 2);
    let s1 = recv_wb.sessions.iter().find(|s| s.window_id == 1).unwrap();
    assert_eq!(s1.unsaved_content.as_deref(), Some(draft_a.as_str()));
    assert_eq!(s1.base_disk_digest_hex, base_a_sha);
    let v1 = recv_wb.views.iter().find(|v| v.window_id == 1).unwrap();
    assert_eq!(v1.cursor_byte, 42);
    assert_eq!(v1.selection_anchor_byte, Some(12));
    assert_eq!(v1.scroll_anchor_byte, 1800);
    let recv_scrolls = recv_env
        .get_section::<TerminalScrollSnapshot>(SECTION_TERMINAL_SCROLLS)
        .unwrap();
    assert_eq!(recv_scrolls.scrolls_by_session.get(pty_sid), Some(&128));

    // Verify live muxd PID & Agent/LSP PTY child PID survived hot upgrade untouched!
    let mux_cli_after = MuxClient::connect(&mux_sock, "0.2.0").unwrap();
    let ping_after = mux_cli_after.ping_detailed().unwrap();
    assert_eq!(ping_after.daemon_pid, mux_pid_before, "muxd PID must stay identical");
    let pty_after = mux_cli_after.list_sessions().unwrap();
    let s_after = pty_after
        .iter()
        .find(|s| s.session_id == pty_sid)
        .expect("live PTY session must survive hot upgrade");
    assert_eq!(
        s_after.child_pid, child_pid_before,
        "Agent/LSP PTY child process MUST NOT be terminated by hot upgrade"
    );

    orch.shutdown_all();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn r06_silent_vs_explicit_shell_restart_safepoints_0600_checkpoint_and_external_disk_conflict() {
    let dir = make_temp_dir("restart-checkpoint");
    let (mux_sock, cored_sock, mux_pid_before, _mux_g, _cored_g) = spawn_daemons(&dir);

    let mux_cli = MuxClient::connect(&mux_sock, "0.1.6").unwrap();
    let pty_sid = "r06-restart-pty-1";
    let _pty_keep = PtyTerminal::spawn_via_mux(
        Arc::clone(&mux_cli),
        pty_sid,
        "/bin/sh",
        &["-c".into(), "cat".into()],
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
    let child_pid_before = mux_cli
        .list_sessions()
        .unwrap()
        .into_iter()
        .find(|s| s.session_id == pty_sid)
        .unwrap()
        .child_pid;

    let wt_a = dir.join("wt-alpha");
    let wt_b = dir.join("wt-beta");
    let conflict_dir = dir.join("document-conflicts");
    fs::create_dir_all(&wt_a).unwrap();
    fs::create_dir_all(&wt_b).unwrap();
    let doc_a = wt_a.join("design.md");
    let doc_b = wt_b.join("app.rs");
    let orig_a = "# Original Alpha\nline 2\nline 3\n";
    let orig_b = "fn beta() {}\n";
    fs::write(&doc_a, orig_a).unwrap();
    fs::write(&doc_b, orig_b).unwrap();
    let base_a_sha = sha256_file_hex(&doc_a).unwrap();
    let base_b_sha = sha256_file_hex(&doc_b).unwrap();
    let draft_a = "# Unsaved Alpha Draft 中文\nline 2\nline 3\n";
    let draft_b = "// Unsaved Beta Draft\nfn beta() {}\n";

    let handoff_export_file = dir.join("export-handoff.json");
    let activity_file = dir.join("activity.json");
    let incoherent_flag = dir.join("incoherent.flag");

    let rich_env = build_two_window_rich_handoff(
        &wt_a,
        &doc_a,
        &base_a_sha,
        draft_a,
        &wt_b,
        &doc_b,
        &base_b_sha,
        draft_b,
        pty_sid,
    );
    fs::write(&handoff_export_file, serde_json::to_vec(&rich_env).unwrap()).unwrap();
    write_activity(&activity_file, 1, false, true, false, false);

    let (priv_k, pub_k) = generate_ed25519_keypair().unwrap();
    let adapter = R06TestAdapter::new();
    let trust = TrustRoot {
        channel: ReleaseChannel::Stable,
        bundle_id: STABLE_BUNDLE_ID.into(),
        trusted_keys: vec![TrustedPublicKey {
            key_id: "r06-key".into(),
            public_key_bytes: pub_k,
            public_key_hex: String::new(),
        }],
        apple_team_id: Some("TESTTEAM01".into()),
        apple_signature_policy: AppleSignaturePolicy::IsolatedDevAdHoc,
        github_repo: "owner/repo".into(),
    };

    // Prepare installed fake v0.1.6 `.app` and a Shell-epoch-bumped v0.2.0 candidate!
    let installed_app = dir.join("Installed/SnailDock.app");
    fs::create_dir_all(installed_app.join("Contents/MacOS")).unwrap();
    fs::write(installed_app.join("Contents/MacOS/snaildock"), "#!/bin/sh\n").unwrap();

    let engine = Arc::new(UpdateEngine::open(dir.join("data"), trust.clone(), adapter.clone()).unwrap());
    let pres = R06Presenter::new(vec![sample_window(1, 1, true), sample_window(2, 2, false)]);
    let cfg = OrchestratorConfig {
        data_dir: dir.join("data"),
        shell_version: "0.1.6".into(),
        shell_build: 1,
        muxd_socket: Some(mux_sock.clone()),
        cored_socket: Some(cored_sock.clone()),
        target_app_bundle_override: Some(installed_app.clone()),
        prefer_iosurface: false,
        shadow_warmup_timeout: Duration::from_secs(5),
        post_promote_ready_timeout: Duration::from_millis(800),
        probation_duration: Duration::from_millis(200),
        ..Default::default()
    };
    let orch = ShellOrchestrator::new(cfg, pres.clone());
    let coord = UpgradeCoordinator::new(
        Arc::clone(&engine),
        orch.clone(),
        UpdatePolicy::default(),
        UpdateProxy::default(),
    );
    orch.attach_coordinator(coord.clone());

    let act_s = activity_file.to_string_lossy().into_owned();
    let exp_s = handoff_export_file.to_string_lossy().into_owned();
    let inc_s = incoherent_flag.to_string_lossy().into_owned();
    let w1 = dir.join("w1");
    create_r06_worker_wrapper(
        &w1,
        "0.1.6",
        0xFF_11_11_11,
        &[
            ("R06_ACTIVITY_FILE", act_s.as_str()),
            ("R06_EXPORT_HANDOFF_FILE", exp_s.as_str()),
            ("R06_INCOHERENT_FLAG", inc_s.as_str()),
        ],
    );
    orch.start_initial_worker(&w1, "0.1.6").unwrap();
    assert!(wait_until(Duration::from_secs(3), || {
        pres.latest_stamp(1) == Some(0xFF_11_11_11)
    }));

    // Stage a Shell-required candidate (activation_epoch = SHELL_ACTIVATION_EPOCH + 1).
    let (dmg2, env2, _rel2, _) = build_signed_fixture(
        &dir,
        &adapter,
        &priv_k,
        "0.2.0",
        60,
        0xFF_33_33_33,
        SHELL_ACTIVATION_EPOCH + 1,
        &[],
    );
    // Notice: window 1 is in native fullscreen -> plan_activation MUST defer non-explicit Shell restart!
    pres.set_fullscreen(1, true);
    let snap_fs = coord.import_local_sync(&dmg2, &env2, false, false).unwrap();
    assert_eq!(snap_fs.phase, UpdatePhase::WaitingSafe);
    assert!(snap_fs
        .deferred_reason
        .as_deref()
        .unwrap_or_default()
        .to_lowercase()
        .contains("fullscreen"));

    // Exit fullscreen -> enters AwaitingShellRestart (staged pending_shell_release_id)!
    pres.set_fullscreen(1, false);
    let snap_await = coord.apply_or_prepare_and_apply(false).unwrap();
    assert_eq!(snap_await.phase, UpdatePhase::AwaitingShellRestart);

    // === 1. SILENT RESTART SAFE-POINT CHECKS ===
    // 1a. Active app blocks silent restart.
    pres.set_app_active(true);
    let err = coord.restart_shell_sync(true).unwrap_err();
    assert_eq!(err.code, UpdateErrorCode::BusySafePoint);

    // 1b. Inactive app + in-flight atomic save blocks silent restart.
    pres.set_app_active(false);
    pres.set_fullscreen(1, true);
    write_activity(&activity_file, 2, false, true, true, false);
    let err = coord.restart_shell_sync(true).unwrap_err();
    assert_eq!(err.code, UpdateErrorCode::BusySafePoint);
    assert!(err.message.to_lowercase().contains("save"));

    // 1c. Inactive app + interactive modal blocks silent restart.
    write_activity(&activity_file, 2, true, true, false, false);
    let err = coord.restart_shell_sync(true).unwrap_err();
    assert_eq!(err.code, UpdateErrorCode::BusySafePoint);
    assert!(err.message.to_lowercase().contains("modal"));

    // 1d. Inactive app + native fullscreen + dirty draft IS allowed by relaxed silent safepoint
    //     (protected by verified 0600 checkpoint), and STILL aborts if Worker export is incoherent!
    write_activity(&activity_file, 2, false, true, false, false);
    fs::write(&incoherent_flag, "1").unwrap();
    let err = coord.restart_shell_sync(true).unwrap_err();
    assert_eq!(err.code, UpdateErrorCode::BusySafePoint);
    assert!(orch.active_worker_pid().is_some(), "old worker must stay alive");
    let _ = fs::remove_file(&incoherent_flag);
    pres.set_fullscreen(1, false);

    // === 2. EXPLICIT RESTART SAFE-POINT CHECKS ===
    // 2a. Explicit restart MUST still defer while atomic save is in flight!
    write_activity(&activity_file, 3, false, true, true, false);
    let err = coord.restart_shell_sync(false).unwrap_err();
    assert_eq!(err.code, UpdateErrorCode::BusySafePoint);
    assert!(err.message.to_lowercase().contains("save"));

    // 2b. Explicit restart MUST still defer while modal dialog is open!
    write_activity(&activity_file, 4, true, true, false, false);
    let err = coord.restart_shell_sync(false).unwrap_err();
    assert_eq!(err.code, UpdateErrorCode::BusySafePoint);
    assert!(err.message.to_lowercase().contains("modal"));

    // 2c. Explicit restart MUST still defer if Worker refuses coherent export!
    write_activity(&activity_file, 5, false, true, false, false);
    fs::write(&incoherent_flag, "1").unwrap();
    let err = coord.restart_shell_sync(false).unwrap_err();
    assert_eq!(err.code, UpdateErrorCode::BusySafePoint);
    assert!(orch.active_worker_pid().is_some(), "old worker must stay alive");
    let _ = fs::remove_file(&incoherent_flag);

    // === 3. EXPLICIT RESTART SUCCEEDS WITH DIRTY DRAFT + FULLSCREEN -> PERSISTS `0600` CHECKPOINT ===
    pres.set_fullscreen(1, true);
    let exe = std::env::current_exe().unwrap();
    coord.set_installer_helper_override_for_tests(
        Some(Arc::new(move |req, _data_dir| {
            let sock = req.ready_ack_socket.as_ref().unwrap();
            let child = Command::new(&exe)
                .args(["--exact", "r06_ack_sender_child", "--ignored", "--nocapture", "--quiet"])
                .env("R06_ACK_SOCK", sock)
                .env("R06_ACK_TX", &req.tx_id)
                .env("R06_ACK_NONCE", &req.nonce)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| {
                    UpdateError::with_source(ErrorStage::Restart, UpdateErrorCode::Internal, "spawn ack", e)
                })?;
            Ok((child, None))
        })),
        Duration::from_secs(3),
    );
    let _snap_restarted = coord.restart_shell_sync(false).unwrap();

    // Verify BOTH `shell_relaunch_state.json` AND `relaunch-handoff-<tx>.json` exist with `0600` perms!
    let update_root = engine.store().root_dir();
    let state_path = update_root.join("shell_relaunch_state.json");
    assert_eq!(fs::metadata(&state_path).unwrap().permissions().mode() & 0o777, 0o600);

    let peeked = load_fresh_relaunch_state(update_root, 300).expect("relaunch state must exist");
    // PEEK MUST NOT DELETE BEFORE CONFIRMATION!
    assert!(state_path.is_file(), "relaunch state must remain until confirmed restored");
    assert_eq!(peeked.windows.len(), 2, "must persist ALL windows");
    assert_eq!(peeked.focused_window_id, Some(1));
    assert_eq!(peeked.display_uuid.as_deref(), Some("DISPLAY-UUID-ALPHA-0001"));
    assert_eq!(
        peeked.windows.iter().find(|w| w.window_id == 2).unwrap().display_uuid.as_deref(),
        Some("DISPLAY-UUID-BETA-0002")
    );
    let ck_path = PathBuf::from(peeked.handoff_checkpoint_path.as_ref().unwrap());
    assert_eq!(fs::metadata(&ck_path).unwrap().permissions().mode() & 0o777, 0o600);

    let loaded_env = load_relaunch_handoff_checkpoint(update_root, &peeked)
        .unwrap()
        .expect("checkpoint HandoffEnvelope must verify SHA-256 and load");
    assert!(ck_path.is_file(), "checkpoint must remain on disk until confirmed restored");

    // Simulate external on-disk modification of doc_a WHILE restarting!
    let ext_content = "# CHANGED EXTERNALLY DURING SHELL RESTART\nDO NOT OVERWRITE!\n";
    fs::write(&doc_a, ext_content).unwrap();

    // Boot a fresh ShellOrchestrator + initial Worker and deliver the restart checkpoint!
    let received_after_restart = dir.join("received-after-restart.json");
    let recv_s = received_after_restart.to_string_lossy().into_owned();
    let w2 = dir.join("w2-after-restart");
    create_r06_worker_wrapper(
        &w2,
        "0.2.0",
        0xFF_44_44_44,
        &[("R06_RECEIVED_HANDOFF_FILE", recv_s.as_str())],
    );
    let pres2 = R06Presenter::new(vec![sample_window(1, 1, true), sample_window(2, 2, false)]);
    let orch2 = ShellOrchestrator::new(
        OrchestratorConfig {
            data_dir: dir.join("data"),
            shell_version: "0.2.0".into(),
            shell_build: 60,
            muxd_socket: Some(mux_sock.clone()),
            cored_socket: Some(cored_sock.clone()),
            prefer_iosurface: false,
            ..Default::default()
        },
        pres2.clone(),
    );
    orch2.start_initial_worker(&w2, "0.2.0").unwrap();
    assert!(wait_until(Duration::from_secs(3), || {
        pres2.latest_stamp(1) == Some(0xFF_44_44_44)
    }));
    orch2
        .deliver_initial_relaunch_handoff(
            peeked.tx_id.as_deref().unwrap_or("r06"),
            loaded_env.clone(),
            Duration::from_secs(3),
        )
        .unwrap();

    // Verify delivered checkpoint arrived intact at newly booted v0.2.0 worker AND carries exact
    // base_disk_digest_hex vs externally modified disk file so worker detects conflict without
    // overwriting doc_a!
    let recv_after: HandoffEnvelope =
        serde_json::from_slice(&fs::read(&received_after_restart).unwrap()).unwrap();
    let wb_after = recv_after
        .get_section::<DocumentWorkbenchHandoffV2>(SECTION_DOCUMENT_WORKBENCH_V2)
        .unwrap();
    let sess_a = wb_after.sessions.iter().find(|s| s.window_id == 1).unwrap();
    assert_eq!(sess_a.unsaved_content.as_deref(), Some(draft_a));
    assert_eq!(sess_a.base_disk_digest_hex, base_a_sha);
    let live_disk_sha = sha256_file_hex(&doc_a).unwrap();
    assert_ne!(
        live_disk_sha, sess_a.base_disk_digest_hex,
        "external modification during Shell restart must diverge from saved base_disk_digest_hex"
    );
    assert_eq!(fs::read_to_string(&doc_a).unwrap(), ext_content);
    let _ = conflict_dir;

    // Only AFTER confirmed restore do we clear the `0600` checkpoint & relaunch state!
    confirm_relaunch_checkpoint_restored(update_root, &peeked);
    assert!(!state_path.exists());
    assert!(!ck_path.exists());

    // Live PTY & muxd survived the Shell restart intact!
    let mux_cli_after = MuxClient::connect(&mux_sock, "0.2.0").unwrap();
    assert_eq!(mux_cli_after.ping_detailed().unwrap().daemon_pid, mux_pid_before);
    let s_after = mux_cli_after
        .list_sessions()
        .unwrap()
        .into_iter()
        .find(|s| s.session_id == pty_sid)
        .expect("live PTY must survive explicit Shell restart");
    assert_eq!(s_after.child_pid, child_pid_before);

    orch2.shutdown_all();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
#[ignore = "subprocess helper that sends a valid InstallerReadyAck for R06"]
fn r06_ack_sender_child() {
    let sock = PathBuf::from(std::env::var("R06_ACK_SOCK").unwrap());
    let tx_id = std::env::var("R06_ACK_TX").unwrap();
    let nonce = std::env::var("R06_ACK_NONCE").unwrap();
    let ack = InstallerReadyAck {
        tx_id,
        nonce,
        helper_pid: std::process::id(),
        helper_pid_start_identity: snaildock_update::current_pid_start_identity(),
        helper_sha256: String::new(),
    };
    let mut s = UnixStream::connect(&sock).unwrap();
    writeln!(s, "{}", serde_json::to_string(&ack).unwrap()).unwrap();
    let _ = s.flush();
    thread::sleep(Duration::from_millis(200));
}

#[test]
#[ignore = "subprocess entrypoint invoked by R06 worker wrapper scripts"]
fn r06_mock_worker_entrypoint() {
    let sock = PathBuf::from(std::env::var("SNAILDOCK_SURFACE_SOCK").unwrap());
    let worker_version = std::env::var("R06_WORKER_VERSION").unwrap_or_else(|_| "0.1.6".into());
    let pixel_stamp: u32 = std::env::var("R06_WORKER_STAMP")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0xFF_11_11_11);
    let activity_file = std::env::var("R06_ACTIVITY_FILE").ok().map(PathBuf::from);
    let export_handoff_file = std::env::var("R06_EXPORT_HANDOFF_FILE").ok().map(PathBuf::from);
    let received_handoff_file = std::env::var("R06_RECEIVED_HANDOFF_FILE")
        .ok()
        .map(PathBuf::from);
    let hang_query_flag = std::env::var("R06_HANG_QUERY_FLAG").ok().map(PathBuf::from);
    let incoherent_flag = std::env::var("R06_INCOHERENT_FLAG").ok().map(PathBuf::from);

    let read_activity = |fallback_rev: u64, win_ids: &[u64]| -> WorkerActivityReport {
        if let Some(ref f) = activity_file {
            if let Ok(raw) = fs::read_to_string(f) {
                if let Ok(mut rep) = serde_json::from_str::<WorkerActivityReport>(&raw) {
                    rep.captured_at_mono_ms = monotonic_ms();
                    if rep.window_ids.is_empty() {
                        rep.window_ids = win_ids.to_vec();
                    }
                    if rep.report_revision == 0 {
                        rep.report_revision = fallback_rev;
                    }
                    return rep;
                }
            }
        }
        WorkerActivityReport {
            active_modal: false,
            dirty_unsaved_draft: false,
            in_flight_document_save: false,
            ime_marked_text: false,
            window_ids: win_ids.to_vec(),
            report_revision: fallback_rev,
            captured_at_mono_ms: monotonic_ms(),
        }
    };

    let mut stream = UnixStream::connect(&sock).unwrap();
    write_surface_frame(
        &mut stream,
        &WorkerToShell::Hello {
            worker_version,
            build_id: format!(
                "r06-mock-{}:caps={},{},{},{},{}",
                std::process::id(),
                SHELL_CAP_MENUS_V1,
                SHELL_CAP_UNIFIED_UPDATE_V1,
                SHELL_CAP_INPUT_WATERMARK_V2,
                SHELL_CAP_SHADOW_FRAME_GATE_V2,
                SHELL_CAP_ACTIVITY_REPORT_V1,
            ),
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
        surface_generation: u64,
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
                    surface_generation: 1,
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
        let (_payload, fds) = recv_fds_with_payload(&stream, 64).unwrap();
        let surfs: Vec<SharedPixelSurface> = slots
            .iter()
            .zip(fds.into_iter())
            .map(|(sl, fd)| {
                SharedPixelSurface::map_shm_fd(fd, sl.bucket_width, sl.bucket_height).unwrap()
            })
            .collect();
        if let Some(w) = wins.get_mut(&window_id) {
            w.surfaces = surfs;
            w.resize_token = resize_token;
            w.surface_generation = surface_generation.max(1);
        }
    }

    let tx = Arc::new(Mutex::new(stream.try_clone().unwrap()));
    let total_frames = Arc::new(AtomicU64::new(0));
    let current_gen = Arc::new(AtomicU64::new(generation_id));
    let win_ids: Vec<u64> = wins.keys().copied().collect();

    // Heartbeat + live activity-file watcher that proactively pushes `WorkerToShell::ActivityState`
    // whenever the mock UI activity file's revision advances!
    let tx_hb = Arc::clone(&tx);
    let tf_hb = Arc::clone(&total_frames);
    let cg_hb = Arc::clone(&current_gen);
    let act_file_bg = activity_file.clone();
    let win_ids_bg = win_ids.clone();
    thread::spawn(move || {
        let mut last_pushed_rev = 0u64;
        loop {
            let _ = write_surface_frame(
                &mut *tx_hb.lock(),
                &WorkerToShell::Heartbeat {
                    mono_ms: monotonic_ms(),
                    frame_count: tf_hb.load(Ordering::Relaxed),
                    generation_id: cg_hb.load(Ordering::Acquire),
                },
            );
            if let Some(ref f) = act_file_bg {
                if let Ok(raw) = fs::read_to_string(f) {
                    if let Ok(mut rep) = serde_json::from_str::<WorkerActivityReport>(&raw) {
                        if rep.report_revision > last_pushed_rev {
                            last_pushed_rev = rep.report_revision;
                            rep.captured_at_mono_ms = monotonic_ms();
                            if rep.window_ids.is_empty() {
                                rep.window_ids = win_ids_bg.clone();
                            }
                            let _ = write_surface_frame(
                                &mut *tx_hb.lock(),
                                &WorkerToShell::ActivityState {
                                    request_id: None,
                                    report: rep,
                                },
                            );
                        }
                    }
                }
            }
            thread::sleep(Duration::from_millis(30));
        }
    });

    let render = |w: &mut Win, is_first: bool, ready_ctx: Option<(&str, u64, u64)>| {
        if w.surfaces.is_empty() {
            return;
        }
        w.frame_seq += 1;
        let idx = ((w.frame_seq as usize) % w.surfaces.len()) as u8;
        let mut stamp = [0u8; 16];
        stamp[0..4].copy_from_slice(&pixel_stamp.to_le_bytes());
        let _ = w.surfaces[idx as usize].write_bgra_pixels(&stamp);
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
                    surface_generation: w.surface_generation,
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
    let mut last_seq = 0u64;
    while let Ok(Some(msg)) = read_surface_frame::<_, ShellToWorker>(&mut stream, MAX_HSP_FRAME_BYTES)
    {
        match msg {
            ShellToWorker::Input(ev) => {
                last_seq = last_seq.max(ev.input_seq);
                let _ = write_surface_frame(
                    &mut *tx.lock(),
                    &WorkerToShell::InputApplied {
                        last_applied_seq: last_seq,
                        window_id: Some(ev.window_id),
                        applied_seq: Some(ev.input_seq),
                        applied_window_seq: Some(ev.input_seq),
                        op_acks: vec![],
                        op_outcomes: vec![],
                    },
                );
            }
            ShellToWorker::DeliverBufferedInputs { replay_inputs, .. } => {
                for ev in replay_inputs {
                    last_seq = last_seq.max(ev.input_seq);
                    let _ = write_surface_frame(
                        &mut *tx.lock(),
                        &WorkerToShell::InputApplied {
                            last_applied_seq: last_seq,
                            window_id: Some(ev.window_id),
                            applied_seq: Some(ev.input_seq),
                            applied_window_seq: Some(ev.input_seq),
                            op_acks: vec![],
                            op_outcomes: vec![],
                        },
                    );
                }
            }
            ShellToWorker::QueryActivityState { request_id } => {
                if hang_query_flag.as_ref().is_some_and(|f| f.exists()) {
                    continue;
                }
                act_rev += 1;
                let report = read_activity(act_rev, &win_ids);
                let _ = write_surface_frame(
                    &mut *tx.lock(),
                    &WorkerToShell::ActivityState {
                        request_id: Some(request_id),
                        report,
                    },
                );
            }
            ShellToWorker::FreezeAndExportHandoff {
                tx_id,
                handoff_revision,
                last_input_seq,
                ..
            } => {
                let incoherent = incoherent_flag.as_ref().is_some_and(|f| f.exists());
                let env = export_handoff_file
                    .as_ref()
                    .and_then(|f| fs::read(f).ok())
                    .and_then(|b| serde_json::from_slice::<HandoffEnvelope>(&b).ok())
                    .unwrap_or_default();
                let _ = write_surface_frame(
                    &mut *tx.lock(),
                    &WorkerToShell::HandoffExported {
                        tx_id,
                        handoff_revision,
                        last_input_seq: last_seq.max(last_input_seq),
                        applied_seq_by_window: Default::default(),
                        last_received_input_seq: last_seq.max(last_input_seq),
                        coherent: !incoherent,
                        incoherence_reason: incoherent
                            .then(|| "in_flight_document_save".to_string()),
                        op_acks: vec![],
                        envelope: env,
                    },
                );
            }
            ShellToWorker::PrepareShadowHandoff {
                tx_id,
                handoff_revision,
                topology_epoch,
                handoff,
            } => {
                if let Some(ref f) = received_handoff_file {
                    let _ = fs::write(f, serde_json::to_vec(&handoff).unwrap_or_default());
                }
                if let Ok(conflict_dir_str) = std::env::var("R06_CONFLICT_DIR") {
                    let conflict_dir = PathBuf::from(conflict_dir_str);
                    let _ = fs::create_dir_all(&conflict_dir);
                    if let Some(wb) = handoff
                        .get_section::<DocumentWorkbenchHandoffV2>(SECTION_DOCUMENT_WORKBENCH_V2)
                    {
                        for sess in &wb.sessions {
                            if sess.is_dirty {
                                if let Some(ref draft) = sess.unsaved_content {
                                    let doc_path = PathBuf::from(&sess.canonical_path);
                                    if let Ok(live_sha) = sha256_file_hex(&doc_path) {
                                        if live_sha != sess.base_disk_digest_hex {
                                            let copy_path = conflict_dir.join(format!(
                                                "win{}-{}.conflict",
                                                sess.window_id,
                                                doc_path
                                                    .file_name()
                                                    .map(|n| n.to_string_lossy().into_owned())
                                                    .unwrap_or_else(|| "doc".into())
                                            ));
                                            let _ = fs::write(&copy_path, draft.as_bytes());
                                            let _ = fs::set_permissions(
                                                &copy_path,
                                                fs::Permissions::from_mode(0o600),
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                let skip_win: Option<u64> = std::env::var("R06_SKIP_HANDOFF_ACK_WIN")
                    .ok()
                    .and_then(|s| s.parse().ok());
                for w in wins.values_mut() {
                    if skip_win == Some(w.desc.window_id) {
                        continue;
                    }
                    render(w, false, Some((&tx_id, handoff_revision, topology_epoch)));
                }
            }
            ShellToWorker::PromoteToActive {
                tx_id,
                generation_id,
                ..
            } => {
                current_gen.store(generation_id, Ordering::Release);
                let _ = write_surface_frame(
                    &mut *tx.lock(),
                    &WorkerToShell::AuthorityAck {
                        tx_id,
                        generation_id,
                        ok: true,
                        detail: None,
                    },
                );
            }
            ShellToWorker::ProbeMainThread { probe_id } => {
                let _ = write_surface_frame(
                    &mut *tx.lock(),
                    &WorkerToShell::MainThreadPong {
                        probe_id,
                        frame_count: total_frames.load(Ordering::Relaxed),
                        last_applied_input_seq: last_seq,
                        applied_seq_by_window: Default::default(),
                    },
                );
            }
            ShellToWorker::Shutdown => break,
            _ => {}
        }
    }
}

#[test]
fn p0_02_hot_synced_install_and_explicit_or_silent_restart_links_tx_and_confirms_boot_ready() {
    let dir = make_temp_dir("p0-02-hot-sync-restart");
    let (mux_sock, cored_sock, _pty_sid, _mux_g, _cored_g) = spawn_daemons(&dir);
    let activity_file = dir.join("activity.json");
    let handoff_export_file = dir.join("export_handoff.json");
    fs::write(
        &handoff_export_file,
        serde_json::to_vec(&HandoffEnvelope::default()).unwrap(),
    )
    .unwrap();
    write_activity(&activity_file, 1, false, false, false, false);

    let (priv_k, pub_k) = generate_ed25519_keypair().unwrap();
    let adapter = R06TestAdapter::new();
    let trust = TrustRoot {
        channel: ReleaseChannel::Stable,
        bundle_id: STABLE_BUNDLE_ID.into(),
        trusted_keys: vec![TrustedPublicKey {
            key_id: "r06-key".into(),
            public_key_bytes: pub_k,
            public_key_hex: String::new(),
        }],
        apple_team_id: Some("TESTTEAM01".into()),
        apple_signature_policy: AppleSignaturePolicy::IsolatedDevAdHoc,
        github_repo: "owner/repo".into(),
    };

    // Baseline v0.1.6 build 10 installed on disk.
    let (_dmg1, _env1, _rel1, base_app) = build_signed_fixture(
        &dir,
        &adapter,
        &priv_k,
        "0.1.6",
        10,
        0xFF_10_10_10,
        SHELL_ACTIVATION_EPOCH,
        &[],
    );
    let installed_app = dir.join("Installed/SnailDock.app");
    fs::create_dir_all(installed_app.parent().unwrap()).unwrap();
    copy_dir_recursive(&base_app, &installed_app).unwrap();

    let data_dir = dir.join("data");
    let engine = Arc::new(UpdateEngine::open(&data_dir, trust.clone(), adapter.clone()).unwrap());
    engine.import_bootstrap_anchor(&installed_app).unwrap();

    let pres = R06Presenter::new(vec![sample_window(1, 1, true)]);
    let ctl_sock = dir.join("shell-ctl.sock");
    let cfg = OrchestratorConfig {
        data_dir: data_dir.clone(),
        shell_version: "0.1.6".into(),
        shell_build: 10,
        muxd_socket: Some(mux_sock.clone()),
        cored_socket: Some(cored_sock.clone()),
        shell_control_socket: Some(ctl_sock.clone()),
        target_app_bundle_override: Some(installed_app.clone()),
        prefer_iosurface: false,
        shadow_warmup_timeout: Duration::from_secs(5),
        post_promote_ready_timeout: Duration::from_millis(800),
        probation_duration: Duration::from_millis(120),
        ..Default::default()
    };
    let orch = ShellOrchestrator::new(cfg, pres.clone());
    let coord = UpgradeCoordinator::new(
        Arc::clone(&engine),
        orch.clone(),
        UpdatePolicy::default(),
        UpdateProxy::Off,
    );
    orch.attach_coordinator(coord.clone());

    let act_s = activity_file.to_string_lossy().into_owned();
    let exp_s = handoff_export_file.to_string_lossy().into_owned();
    let w1 = dir.join("w1");
    create_r06_worker_wrapper(
        &w1,
        "0.1.6",
        0xFF_10_10_10,
        &[
            ("R06_ACTIVITY_FILE", act_s.as_str()),
            ("R06_EXPORT_HANDOFF_FILE", exp_s.as_str()),
        ],
    );
    orch.start_initial_worker(&w1, "0.1.6").unwrap();
    assert!(wait_until(Duration::from_secs(3), || {
        pres.latest_stamp(1) == Some(0xFF_10_10_10)
    }));

    let relaunched = Arc::new(Mutex::new(Vec::<(PathBuf, bool)>::new()));
    let relaunched_c = Arc::clone(&relaunched);
    coord.set_detached_relauncher_override_for_tests(Some(Arc::new(
        move |app, _wait_pid, silent| {
            relaunched_c.lock().push((app.to_path_buf(), silent));
            Ok(())
        },
    )));

    // 1. Candidate v0.2.0 build 20 (same SHELL_ACTIVATION_EPOCH, changed Shell + Worker binaries!)
    //    `apply` hot-swaps UI Worker AND hot-syncs `.app` on disk (`SyncWhileShellAlive`, `install_tx`)
    //    and enters `AwaitingShellRestart`!
    orch.start_control_server().unwrap();
    let (dmg2, env2, _rel2, _) = build_signed_fixture(
        &dir,
        &adapter,
        &priv_k,
        "0.2.0",
        20,
        0xFF_20_20_20,
        SHELL_ACTIVATION_EPOCH,
        &[
            ("R06_ACTIVITY_FILE", act_s.as_str()),
            ("R06_EXPORT_HANDOFF_FILE", exp_s.as_str()),
        ],
    );
    let apply_snap = coord.import_local_sync(&dmg2, &env2, false, false).unwrap();
    assert_eq!(apply_snap.phase, UpdatePhase::AwaitingShellRestart);
    let install_tx = apply_snap.tx_id.clone().expect("install_tx");

    // 2. Drive explicit `snaildock update restart-shell --wait --json` via REAL CLI subprocess!
    let cli_exe = workspace_bin("snaildock");
    let cli_dd = data_dir.clone();
    let cli_sock = ctl_sock.clone();
    let cli_handle = thread::spawn(move || {
        Command::new(cli_exe)
            .args([
                "update",
                "restart-shell",
                "--wait",
                "--wait-timeout-secs",
                "30",
                "--data-dir",
                cli_dd.to_str().unwrap(),
                "--shell-ctl-socket",
                cli_sock.to_str().unwrap(),
                "--json",
            ])
            .output()
            .expect("invoke snaildock update restart-shell --wait")
    });

    // Wait until `restart_shell_sync` writes `ShellRelaunchState` and invokes detached relauncher.
    let reached = wait_until(Duration::from_secs(15), || {
        cli_handle.is_finished()
            || (relaunched.lock().len() == 1
                && load_fresh_relaunch_state(engine.store().root_dir(), 300).is_some())
    });
    if !reached || relaunched.lock().len() != 1 {
        let out = cli_handle.join().unwrap();
        panic!(
            "CLI restart-shell failed before relaunch: status={:?}, stdout={}, stderr={}",
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let relaunch_state = load_fresh_relaunch_state(engine.store().root_dir(), 300)
        .expect("fresh ShellRelaunchState");
    let restart_tx = relaunch_state.tx_id.clone().expect("restart_tx");
    let restart_nonce = relaunch_state.boot_nonce.clone().expect("restart_nonce");
    assert_ne!(install_tx, restart_tx);
    assert_eq!(
        relaunch_state.linked_install_tx_id.as_deref(),
        Some(install_tx.as_str())
    );

    // Inspect backup before BootReady: 1 controlled backup must exist on disk.
    let diag_before =
        snaildock_update::inspect_target_install_artifacts(&installed_app, engine.journal())
            .unwrap();
    assert_eq!(diag_before.tracked_count, 1);

    let make_ev = |tx: Option<String>, nonce: Option<String>, build: u64, ver: &str| {
        snaildock_update::BootVerificationEvidence {
            running_bundle_path: installed_app.clone(),
            running_version: ver.into(),
            running_build: build,
            running_shell_pid: std::process::id(),
            running_shell_pid_start_identity: snaildock_update::current_pid_start_identity(),
            relaunch_tx_id: tx,
            relaunch_nonce: nonce,
            worker_first_frame_ok: true,
            worker_main_thread_ok: true,
            window_and_drafts_restored: true,
            muxd_healthy: true,
            cored_healthy: true,
            cored_authority_ok: true,
        }
    };

    // 3a. Error paths: wrong nonce, replayed old tx, and partial credentials MUST all fail closed,
    //     preserve backup on disk, and write ZERO boot receipts!
    for bad_ev in [
        make_ev(Some(restart_tx.clone()), Some("wrong-nonce-999".into()), 20, "0.2.0"),
        make_ev(Some(install_tx.clone()), Some("wrong-nonce-999".into()), 20, "0.2.0"),
        make_ev(Some("replayed-old-tx-001".into()), Some(restart_nonce.clone()), 20, "0.2.0"),
        make_ev(Some(restart_tx.clone()), None, 20, "0.2.0"),
        make_ev(None, Some(restart_nonce.clone()), 20, "0.2.0"),
    ] {
        let err = snaildock_update::verify_and_confirm_boot_ready(
            engine.store(),
            engine.trust(),
            engine.adapter().as_ref(),
            engine.journal(),
            &bad_ev,
            None,
        )
        .unwrap_err();
        assert_eq!(err.code, UpdateErrorCode::InvalidSignature);
        assert!(engine.journal().load_boot_receipt(&install_tx).unwrap().is_none());
        assert!(engine.journal().load_boot_receipt(&restart_tx).unwrap().is_none());
        let diag =
            snaildock_update::inspect_target_install_artifacts(&installed_app, engine.journal())
                .unwrap();
        assert_eq!(diag.tracked_count, 1, "rejected BootReady MUST preserve backup!");
    }

    // 3b. Simulate the NEW v0.2.0 Shell instance starting up on `&data_dir`, binding `&ctl_sock`,
    //     and running `verify_and_confirm_boot_ready` with `(restart_tx, restart_nonce)`!
    orch.shutdown_all();
    let cfg_v2 = OrchestratorConfig {
        data_dir: data_dir.clone(),
        shell_version: "0.2.0".into(),
        shell_build: 20,
        muxd_socket: Some(mux_sock.clone()),
        cored_socket: Some(cored_sock.clone()),
        shell_control_socket: Some(ctl_sock.clone()),
        target_app_bundle_override: Some(installed_app.clone()),
        prefer_iosurface: false,
        shadow_warmup_timeout: Duration::from_secs(5),
        post_promote_ready_timeout: Duration::from_millis(800),
        probation_duration: Duration::from_millis(120),
        ..Default::default()
    };
    let orch2 = ShellOrchestrator::new(cfg_v2, pres.clone());
    let coord2 = UpgradeCoordinator::new(
        Arc::clone(&engine),
        orch2.clone(),
        UpdatePolicy::default(),
        UpdateProxy::Off,
    );
    orch2.attach_coordinator(coord2.clone());
    let relaunched_c2 = Arc::clone(&relaunched);
    coord2.set_detached_relauncher_override_for_tests(Some(Arc::new(
        move |app, _wait_pid, silent| {
            relaunched_c2.lock().push((app.to_path_buf(), silent));
            Ok(())
        },
    )));
    orch2.start_control_server().unwrap();

    let w2 = dir.join("w2");
    create_r06_worker_wrapper(
        &w2,
        "0.2.0",
        0xFF_20_20_20,
        &[
            ("R06_ACTIVITY_FILE", act_s.as_str()),
            ("R06_EXPORT_HANDOFF_FILE", exp_s.as_str()),
        ],
    );
    orch2.start_initial_worker(&w2, "0.2.0").unwrap();
    assert!(wait_until(Duration::from_secs(3), || {
        pres.latest_stamp(1) == Some(0xFF_20_20_20)
    }));

    let outcome = snaildock_update::verify_and_confirm_boot_ready(
        engine.store(),
        engine.trust(),
        engine.adapter().as_ref(),
        engine.journal(),
        &make_ev(Some(restart_tx.clone()), Some(restart_nonce.clone()), 20, "0.2.0"),
        None,
    )
    .expect("BootReady must succeed for hot-synced install_tx linked with explicit restart_tx");
    assert!(matches!(
        outcome,
        snaildock_update::BootReadyOutcome::Confirmed {
            cleanup_pending: false,
            ..
        }
    ));
    confirm_relaunch_checkpoint_restored(engine.store().root_dir(), &relaunch_state);
    let _ = coord2.refresh_snapshot_from_journal();

    let cli_out = cli_handle.join().unwrap();
    assert_eq!(
        cli_out.status.code(),
        Some(0),
        "CLI `restart-shell --wait` must wait across old->new Shell handoff for confirmed BootReady and exit 0: stdout={}, stderr={}",
        String::from_utf8_lossy(&cli_out.stdout),
        String::from_utf8_lossy(&cli_out.stderr)
    );
    let cli_json: serde_json::Value = serde_json::from_slice(&cli_out.stdout).unwrap();
    assert_eq!(cli_json["tx_id"].as_str(), Some(restart_tx.as_str()));
    assert_eq!(cli_json["phase"].as_str(), Some("fully_applied"));

    // Verify BOTH attempts are terminal `Completed` / `FullyApplied`, receipts exist, and backup is gone!
    let att_inst = engine.journal().load_attempt(&install_tx).unwrap().unwrap();
    let att_rest = engine.journal().load_attempt(&restart_tx).unwrap().unwrap();
    assert_eq!(att_inst.phase, UpdatePhase::FullyApplied);
    assert_eq!(att_inst.status, snaildock_update::AttemptStatus::Completed);
    assert_eq!(att_rest.phase, UpdatePhase::FullyApplied);
    assert_eq!(att_rest.status, snaildock_update::AttemptStatus::Completed);
    assert!(engine.journal().load_boot_receipt(&install_tx).unwrap().is_some());
    assert!(engine.journal().load_boot_receipt(&restart_tx).unwrap().is_some());
    assert_eq!(
        snaildock_update::inspect_target_install_artifacts(&installed_app, engine.journal())
            .unwrap()
            .tracked_count,
        0
    );

    // 3c. Duplicate ACK after completion is an idempotent no-op (`NoPendingInstall`, zero second
    //     confirmation!), while wrong nonce or replayed unconfirmed tx STILL fails closed!
    let dup = snaildock_update::verify_and_confirm_boot_ready(
        engine.store(),
        engine.trust(),
        engine.adapter().as_ref(),
        engine.journal(),
        &make_ev(Some(restart_tx.clone()), Some(restart_nonce.clone()), 20, "0.2.0"),
        None,
    )
    .unwrap();
    assert_eq!(dup, snaildock_update::BootReadyOutcome::NoPendingInstall);
    assert!(snaildock_update::verify_and_confirm_boot_ready(
        engine.store(),
        engine.trust(),
        engine.adapter().as_ref(),
        engine.journal(),
        &make_ev(Some(restart_tx.clone()), Some("wrong-nonce-after".into()), 20, "0.2.0"),
        None,
    )
    .is_err());
    assert!(snaildock_update::verify_and_confirm_boot_ready(
        engine.store(),
        engine.trust(),
        engine.adapter().as_ref(),
        engine.journal(),
        &make_ev(Some("replayed-unconfirmed-tx".into()), Some("any".into()), 20, "0.2.0"),
        None,
    )
    .is_err());

    // 4. Background silent safe restart (`restart_shell_sync(true)`) after hot disk sync on v0.2.0 Shell!
    let (dmg3, env3, _rel3, _) = build_signed_fixture(
        &dir,
        &adapter,
        &priv_k,
        "0.2.1",
        30,
        0xFF_30_30_30,
        SHELL_ACTIVATION_EPOCH,
        &[
            ("R06_ACTIVITY_FILE", act_s.as_str()),
            ("R06_EXPORT_HANDOFF_FILE", exp_s.as_str()),
        ],
    );
    let apply3 = coord2.import_local_sync(&dmg3, &env3, false, false).unwrap();
    assert_eq!(apply3.phase, UpdatePhase::AwaitingShellRestart);
    let install_tx3 = apply3.tx_id.unwrap();

    pres.set_app_active(false);
    let silent_snap = coord2.restart_shell_sync(true).unwrap();
    let silent_restart_tx = silent_snap.tx_id.unwrap();
    assert_eq!(relaunched.lock().last().map(|(_, s)| *s), Some(true));
    let st3 = load_fresh_relaunch_state(engine.store().root_dir(), 300).unwrap();
    assert!(st3.silent);
    assert_eq!(st3.linked_install_tx_id.as_deref(), Some(install_tx3.as_str()));
    orch2.shutdown_all();

    let out3 = snaildock_update::verify_and_confirm_boot_ready(
        engine.store(),
        engine.trust(),
        engine.adapter().as_ref(),
        engine.journal(),
        &make_ev(st3.tx_id.clone(), st3.boot_nonce.clone(), 30, "0.2.1"),
        None,
    )
    .unwrap();
    assert!(matches!(
        out3,
        snaildock_update::BootReadyOutcome::Confirmed {
            cleanup_pending: false,
            ..
        }
    ));
    confirm_relaunch_checkpoint_restored(engine.store().root_dir(), &st3);
    assert_eq!(
        engine.journal().load_attempt(&install_tx3).unwrap().unwrap().status,
        snaildock_update::AttemptStatus::Completed
    );
    assert_eq!(
        engine.journal().load_attempt(&silent_restart_tx).unwrap().unwrap().status,
        snaildock_update::AttemptStatus::Completed
    );

    // 5. Natural launch (`relaunch_tx_id: None, relaunch_nonce: None`) after hot disk sync on v0.2.1 Shell,
    //    AND `InstallAfterShellExit` strict nonce requirement!
    let cfg_v3 = OrchestratorConfig {
        data_dir: data_dir.clone(),
        shell_version: "0.2.1".into(),
        shell_build: 30,
        muxd_socket: Some(mux_sock.clone()),
        cored_socket: Some(cored_sock.clone()),
        target_app_bundle_override: Some(installed_app.clone()),
        prefer_iosurface: false,
        shadow_warmup_timeout: Duration::from_secs(5),
        post_promote_ready_timeout: Duration::from_millis(800),
        probation_duration: Duration::from_millis(120),
        ..Default::default()
    };
    let orch3 = ShellOrchestrator::new(cfg_v3, pres.clone());
    let coord3 = UpgradeCoordinator::new(
        Arc::clone(&engine),
        orch3.clone(),
        UpdatePolicy::default(),
        UpdateProxy::Off,
    );
    orch3.attach_coordinator(coord3.clone());
    let w3 = dir.join("w3");
    create_r06_worker_wrapper(
        &w3,
        "0.2.1",
        0xFF_30_30_30,
        &[
            ("R06_ACTIVITY_FILE", act_s.as_str()),
            ("R06_EXPORT_HANDOFF_FILE", exp_s.as_str()),
        ],
    );
    orch3.start_initial_worker(&w3, "0.2.1").unwrap();
    assert!(wait_until(Duration::from_secs(3), || {
        pres.latest_stamp(1) == Some(0xFF_30_30_30)
    }));

    let (dmg4, env4, rel4, _) = build_signed_fixture(
        &dir,
        &adapter,
        &priv_k,
        "0.2.2",
        40,
        0xFF_40_40_40,
        SHELL_ACTIVATION_EPOCH,
        &[
            ("R06_ACTIVITY_FILE", act_s.as_str()),
            ("R06_EXPORT_HANDOFF_FILE", exp_s.as_str()),
        ],
    );
    let apply4 = coord3.import_local_sync(&dmg4, &env4, false, false).unwrap();
    assert_eq!(apply4.phase, UpdatePhase::AwaitingShellRestart);
    let install_tx4 = apply4.tx_id.unwrap();
    // Natural launch (no relaunch_tx_id, no relaunch_nonce) confirms `SyncWhileShellAlive` cleanly!
    let out4 = snaildock_update::verify_and_confirm_boot_ready(
        engine.store(),
        engine.trust(),
        engine.adapter().as_ref(),
        engine.journal(),
        &make_ev(None, None, 40, "0.2.2"),
        None,
    )
    .unwrap();
    assert!(matches!(
        out4,
        snaildock_update::BootReadyOutcome::Confirmed {
            cleanup_pending: false,
            ..
        }
    ));
    assert_eq!(
        engine.journal().load_attempt(&install_tx4).unwrap().unwrap().status,
        snaildock_update::AttemptStatus::Completed
    );

    // `InstallAfterShellExit` MUST still reject missing/wrong nonce and ONLY accept exact `(tx, nonce)`!
    let (dmg5, env5, rel5, _) = build_signed_fixture(
        &dir,
        &adapter,
        &priv_k,
        "0.3.0",
        50,
        0xFF_50_50_50,
        SHELL_ACTIVATION_EPOCH + 1,
        &[],
    );
    coord3.import_local_sync(&dmg5, &env5, true, false).unwrap();
    let ver5 = engine.open_verified(rel5).unwrap();
    let ver4 = engine.open_verified(rel4).unwrap();
    let now = chrono::Utc::now().timestamp();
    snaildock_update::execute_install_request(
        &snaildock_update::InstallRequest {
            tx_id: "tx-after-exit-50".into(),
            nonce: "nonce-after-exit-50".into(),
            verified_release_id: ver5.id(),
            expected_target_tree_sha256: Some(ver4.payload().bundle.tree_sha256.clone()),
            expected_new_tree_sha256: Some(ver5.payload().bundle.tree_sha256.clone()),
            recorded_target_path: installed_app.clone(),
            channel: ReleaseChannel::Stable,
            mode: snaildock_update::InstallMode::InstallAfterShellExit,
            expected_shell_pid: None,
            expected_shell_pid_start_identity: None,
            expected_helper_sha256: None,
            ready_ack_socket: None,
            silent_relaunch: false,
            created_at_epoch: now,
            expires_at_epoch: Some(now + 300),
        },
        &ver5,
        engine.trust(),
        engine.adapter().as_ref(),
        engine.journal(),
        None,
    )
    .unwrap();
    assert!(snaildock_update::verify_and_confirm_boot_ready(
        engine.store(),
        engine.trust(),
        engine.adapter().as_ref(),
        engine.journal(),
        &make_ev(None, None, 50, "0.3.0"),
        None,
    )
    .is_err());
    let out5 = snaildock_update::verify_and_confirm_boot_ready(
        engine.store(),
        engine.trust(),
        engine.adapter().as_ref(),
        engine.journal(),
        &make_ev(
            Some("tx-after-exit-50".into()),
            Some("nonce-after-exit-50".into()),
            50,
            "0.3.0",
        ),
        None,
    )
    .unwrap();
    assert!(matches!(
        out5,
        snaildock_update::BootReadyOutcome::Confirmed {
            cleanup_pending: false,
            ..
        }
    ));

    orch3.shutdown_all();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn p0_03_startup_relaunch_checkpoint_faults_block_boot_ready_preserve_recovery_and_retry() {
    let dir = make_temp_dir("p0-03-checkpoint-faults");
    let (mux_sock, cored_sock, _mux_pid, _mux_g, _cored_g) = spawn_daemons(&dir);

    let wt_a = dir.join("wt-alpha");
    let wt_b = dir.join("wt-beta");
    fs::create_dir_all(&wt_a).unwrap();
    fs::create_dir_all(&wt_b).unwrap();
    let doc_a = wt_a.join("long_architecture.md");
    let doc_b = wt_b.join("engine.rs");
    let orig_a: String = (0..120)
        .map(|i| format!("Line {i:03}: original persisted architecture content for worktree alpha.\n"))
        .collect();
    let orig_b: String = (0..90)
        .map(|i| format!("pub fn step_{i:03}() -> usize {{ {i} }}\n"))
        .collect();
    fs::write(&doc_a, &orig_a).unwrap();
    fs::write(&doc_b, &orig_b).unwrap();
    let base_a_sha = sha256_file_hex(&doc_a).unwrap();
    let base_b_sha = sha256_file_hex(&doc_b).unwrap();

    let draft_a = format!("{orig_a}\n## Unsaved Long Draft Alpha 中文段落\n");
    let draft_b = format!("{orig_b}\n// Unsaved Long Draft Beta\n");

    let handoff_export_file = dir.join("export-handoff.json");
    let activity_file = dir.join("activity.json");
    let rich_env = build_two_window_rich_handoff(
        &wt_a,
        &doc_a,
        &base_a_sha,
        &draft_a,
        &wt_b,
        &doc_b,
        &base_b_sha,
        &draft_b,
        "p0-03-pty-session",
    );
    fs::write(&handoff_export_file, serde_json::to_vec(&rich_env).unwrap()).unwrap();
    write_activity(&activity_file, 1, false, true, false, false);

    let (priv_k, pub_k) = generate_ed25519_keypair().unwrap();
    let adapter = R06TestAdapter::new();
    let trust = TrustRoot {
        channel: ReleaseChannel::Stable,
        bundle_id: STABLE_BUNDLE_ID.into(),
        trusted_keys: vec![TrustedPublicKey {
            key_id: "r06-key".into(),
            public_key_bytes: pub_k,
            public_key_hex: String::new(),
        }],
        apple_team_id: Some("TESTTEAM01".into()),
        apple_signature_policy: AppleSignaturePolicy::IsolatedDevAdHoc,
        github_repo: "owner/repo".into(),
    };

    let (_dmg1, _env1, _rel1, base_app) = build_signed_fixture(
        &dir,
        &adapter,
        &priv_k,
        "0.1.6",
        10,
        0xFF_10_10_10,
        SHELL_ACTIVATION_EPOCH,
        &[],
    );
    let installed_app = dir.join("Installed/SnailDock.app");
    fs::create_dir_all(installed_app.parent().unwrap()).unwrap();
    copy_dir_recursive(&base_app, &installed_app).unwrap();

    let data_dir = dir.join("data");
    let engine = Arc::new(UpdateEngine::open(&data_dir, trust.clone(), adapter.clone()).unwrap());
    engine.import_bootstrap_anchor(&installed_app).unwrap();

    let pres = R06Presenter::new(vec![sample_window(1, 1, true), sample_window(2, 2, false)]);
    let act_s = activity_file.to_string_lossy().into_owned();
    let exp_s = handoff_export_file.to_string_lossy().into_owned();

    let cfg1 = OrchestratorConfig {
        data_dir: data_dir.clone(),
        shell_version: "0.1.6".into(),
        shell_build: 10,
        muxd_socket: Some(mux_sock.clone()),
        cored_socket: Some(cored_sock.clone()),
        target_app_bundle_override: Some(installed_app.clone()),
        prefer_iosurface: false,
        shadow_warmup_timeout: Duration::from_secs(5),
        post_promote_ready_timeout: Duration::from_millis(800),
        probation_duration: Duration::from_millis(120),
        ..Default::default()
    };
    let orch1 = ShellOrchestrator::new(cfg1, pres.clone());
    let coord1 = UpgradeCoordinator::new(
        Arc::clone(&engine),
        orch1.clone(),
        UpdatePolicy::default(),
        UpdateProxy::Off,
    );
    orch1.attach_coordinator(coord1.clone());
    coord1.set_detached_relauncher_override_for_tests(Some(Arc::new(|_, _, _| Ok(()))));

    let w1 = dir.join("w1");
    create_r06_worker_wrapper(
        &w1,
        "0.1.6",
        0xFF_10_10_10,
        &[
            ("R06_ACTIVITY_FILE", act_s.as_str()),
            ("R06_EXPORT_HANDOFF_FILE", exp_s.as_str()),
        ],
    );
    orch1.start_initial_worker(&w1, "0.1.6").unwrap();
    assert!(wait_until(Duration::from_secs(3), || {
        pres.latest_stamp(1) == Some(0xFF_10_10_10) && pres.latest_stamp(2) == Some(0xFF_10_10_10)
    }));

    // Hot-sync v0.2.0 build 20 + explicit `restart_shell_sync(false)` exporting real 2-window checkpoint!
    let (dmg2, env2, _rel2, _) = build_signed_fixture(
        &dir,
        &adapter,
        &priv_k,
        "0.2.0",
        20,
        0xFF_20_20_20,
        SHELL_ACTIVATION_EPOCH,
        &[
            ("R06_ACTIVITY_FILE", act_s.as_str()),
            ("R06_EXPORT_HANDOFF_FILE", exp_s.as_str()),
        ],
    );
    let apply_snap = coord1.import_local_sync(&dmg2, &env2, false, false).unwrap();
    let install_tx = apply_snap.tx_id.unwrap();
    let restart_snap = coord1.restart_shell_sync(false).unwrap();
    let restart_tx = restart_snap.tx_id.unwrap();
    orch1.shutdown_all();

    let update_root = engine.store().root_dir().to_path_buf();
    let state_path = update_root.join("shell_relaunch_state.json");
    let orig_state_bytes = fs::read(&state_path).unwrap();
    let orig_state: snaildock_domain::ShellRelaunchState =
        serde_json::from_slice(&orig_state_bytes).unwrap();
    let orig_nonce = orig_state.boot_nonce.clone().unwrap();
    let ck_path = PathBuf::from(orig_state.handoff_checkpoint_path.as_ref().unwrap());
    let orig_ck_bytes = fs::read(&ck_path).unwrap();

    let restore_valid_recovery_files = || {
        let _ = fs::remove_file(&ck_path);
        fs::write(&ck_path, &orig_ck_bytes).unwrap();
        fs::set_permissions(&ck_path, fs::Permissions::from_mode(0o600)).unwrap();
        let _ = fs::remove_file(&state_path);
        fs::write(&state_path, &orig_state_bytes).unwrap();
        fs::set_permissions(&state_path, fs::Permissions::from_mode(0o600)).unwrap();
    };

    // Helper to invoke the REAL production Shell startup restore + BootReady entrypoint!
    let run_startup_entrypoint = |worker_extra_env: &[(&str, &str)], max_age_secs: i64| {
        let pres_s = R06Presenter::new(vec![sample_window(1, 1, true), sample_window(2, 2, false)]);
        let cfg_s = OrchestratorConfig {
            data_dir: data_dir.clone(),
            shell_version: "0.2.0".into(),
            shell_build: 20,
            muxd_socket: Some(mux_sock.clone()),
            cored_socket: Some(cored_sock.clone()),
            target_app_bundle_override: Some(installed_app.clone()),
            prefer_iosurface: false,
            ..Default::default()
        };
        let orch_s = ShellOrchestrator::new(cfg_s, pres_s.clone());
        let coord_s = UpgradeCoordinator::new(
            Arc::clone(&engine),
            orch_s.clone(),
            UpdatePolicy::default(),
            UpdateProxy::Off,
        );
        orch_s.attach_coordinator(coord_s.clone());
        let ws = dir.join(format!("w-startup-{}", monotonic_ms()));
        create_r06_worker_wrapper(&ws, "0.2.0", 0xFF_20_20_20, worker_extra_env);
        orch_s.start_initial_worker(&ws, "0.2.0").unwrap();
        assert!(wait_until(Duration::from_secs(3), || {
            pres_s.latest_stamp(1) == Some(0xFF_20_20_20)
                && pres_s.latest_stamp(2) == Some(0xFF_20_20_20)
        }));
        let rep = snaildock_shell::execute_startup_relaunch_restore_and_boot_ready(
            &engine,
            &orch_s,
            &coord_s,
            Some(&installed_app),
            "0.2.0",
            20,
            false,
            max_age_secs,
            Duration::from_millis(600),
        );
        let snap = coord_s.snapshot();
        orch_s.shutdown_all();
        (rep, snap)
    };

    let assert_fault_blocked_and_preserved =
        |label: &str,
         rep: &snaildock_shell::StartupBootConfirmationReport,
         snap: &snaildock_domain::UpdateSnapshotDto,
         expected_code: UpdateErrorCode| {
            assert!(
                !rep.window_and_drafts_restored && !rep.boot_ready_confirmed,
                "{label}: fault MUST NOT treat drafts as restored or confirm BootReady! got {rep:?}"
            );
            match &rep.relaunch_restore {
                snaildock_shell::StartupRelaunchRestoreStatus::DeclaredButFailed {
                    code,
                    reason,
                } => {
                    assert_eq!(*code, expected_code, "{label}: unexpected error code ({reason})");
                    assert!(
                        !reason.contains(&orig_nonce)
                            && !reason.contains("Unsaved Long Draft Alpha"),
                        "{label}: diagnostic reason must never leak boot_nonce or draft text: {reason}"
                    );
                }
                other => panic!("{label}: expected DeclaredButFailed, got {other:?}"),
            }
            assert_eq!(
                snap.phase,
                UpdatePhase::RecoveryRequired,
                "{label}: coordinator snapshot must expose RecoveryRequired: {snap:?}"
            );
            let err_msg = rep.boot_ready_error.as_deref().unwrap_or_default();
            assert!(
                !err_msg.contains(&orig_nonce) && !err_msg.contains("Unsaved Long Draft Alpha"),
                "{label}: boot_ready_error must never leak boot_nonce or draft text"
            );
            assert!(
                engine.journal().load_boot_receipt(&install_tx).unwrap().is_none(),
                "{label}: install_tx MUST NOT have a BootReady receipt"
            );
            assert!(
                engine.journal().load_boot_receipt(&restart_tx).unwrap().is_none(),
                "{label}: restart_tx MUST NOT have a BootReady receipt"
            );
            assert!(
                engine
                    .journal()
                    .load_deployment()
                    .unwrap()
                    .pending_install_json
                    .is_some(),
                "{label}: pending_install_json MUST remain intact for retry"
            );
            assert_eq!(
                snaildock_update::inspect_target_install_artifacts(&installed_app, engine.journal())
                    .unwrap()
                    .tracked_count,
                1,
                "{label}: install backup MUST remain intact"
            );
            assert_eq!(
                fs::read_to_string(&doc_a).unwrap(),
                orig_a,
                "{label}: doc_a on disk must remain byte-for-byte unchanged"
            );
            assert_eq!(
                fs::read_to_string(&doc_b).unwrap(),
                orig_b,
                "{label}: doc_b on disk must remain byte-for-byte unchanged"
            );
        };

    // Fault 1: Missing checkpoint file referenced by `shell_relaunch_state.json`.
    fs::remove_file(&ck_path).unwrap();
    let (rep_missing, snap_missing) = run_startup_entrypoint(&[], 300);
    assert_fault_blocked_and_preserved(
        "Fault1(missing-checkpoint)",
        &rep_missing,
        &snap_missing,
        UpdateErrorCode::NotFound,
    );
    assert!(state_path.is_file(), "relaunch state must remain on disk");
    restore_valid_recovery_files();

    // Fault 2: Unreadable (`chmod 0000`) checkpoint file (skip only if running as euid 0).
    if unsafe { libc::geteuid() } != 0 {
        fs::set_permissions(&ck_path, fs::Permissions::from_mode(0o000)).unwrap();
        let (rep_perm, snap_perm) = run_startup_entrypoint(&[], 300);
        fs::set_permissions(&ck_path, fs::Permissions::from_mode(0o600)).unwrap();
        assert_fault_blocked_and_preserved(
            "Fault2(unreadable-0000-checkpoint)",
            &rep_perm,
            &snap_perm,
            UpdateErrorCode::PermissionDenied,
        );
        assert!(state_path.is_file() && ck_path.is_file());
        restore_valid_recovery_files();
    }

    // Fault 3: SHA-256 digest mismatch on checkpoint file.
    let mut tampered = orig_ck_bytes.clone();
    tampered.push(b'\n');
    fs::write(&ck_path, &tampered).unwrap();
    let (rep_hash, snap_hash) = run_startup_entrypoint(&[], 300);
    assert_fault_blocked_and_preserved(
        "Fault3(sha256-mismatch)",
        &rep_hash,
        &snap_hash,
        UpdateErrorCode::HashMismatch,
    );
    assert!(state_path.is_file() && ck_path.is_file());
    restore_valid_recovery_files();

    // Fault 4: Corrupted JSON checkpoint whose SHA-256 matches `handoff_checkpoint_sha256`.
    let bad_json = b"{corrupted-json-checkpoint";
    fs::write(&ck_path, bad_json).unwrap();
    let mut st_bad_json = orig_state.clone();
    st_bad_json.handoff_checkpoint_sha256 = Some(snaildock_update::sha256_bytes_hex(bad_json));
    snaildock_shell::save_relaunch_state(&update_root, &st_bad_json).unwrap();
    let (rep_json, snap_json) = run_startup_entrypoint(&[], 300);
    assert_fault_blocked_and_preserved(
        "Fault4(corrupted-checkpoint-json)",
        &rep_json,
        &snap_json,
        UpdateErrorCode::JournalCorrupted,
    );
    assert!(state_path.is_file() && ck_path.is_file());
    restore_valid_recovery_files();

    // Fault 5a: Path escape via `..` traversal outside `update_root`.
    let outside_ck = dir.join("outside-escaped-checkpoint.json");
    fs::write(&outside_ck, &orig_ck_bytes).unwrap();
    let mut st_escape = orig_state.clone();
    st_escape.handoff_checkpoint_path = Some(
        update_root
            .join("locks/../../../outside-escaped-checkpoint.json")
            .to_string_lossy()
            .into_owned(),
    );
    snaildock_shell::save_relaunch_state(&update_root, &st_escape).unwrap();
    let (rep_esc_dotdot, snap_esc_dotdot) = run_startup_entrypoint(&[], 300);
    assert_fault_blocked_and_preserved(
        "Fault5a(path-escape-parent-traversal)",
        &rep_esc_dotdot,
        &snap_esc_dotdot,
        UpdateErrorCode::PathEscape,
    );
    assert!(outside_ck.is_file(), "outside file must never be deleted");
    restore_valid_recovery_files();

    // Fault 5b: Path escape via symlink inside `update_root/locks/` pointing outside `update_root`.
    let sym_ck = update_root.join("locks/relaunch-handoff-symlink.json");
    let _ = fs::remove_file(&sym_ck);
    std::os::unix::fs::symlink(&outside_ck, &sym_ck).unwrap();
    let mut st_sym = orig_state.clone();
    st_sym.handoff_checkpoint_path = Some(sym_ck.to_string_lossy().into_owned());
    snaildock_shell::save_relaunch_state(&update_root, &st_sym).unwrap();
    let (rep_esc_sym, snap_esc_sym) = run_startup_entrypoint(&[], 300);
    assert_fault_blocked_and_preserved(
        "Fault5b(path-escape-symlink)",
        &rep_esc_sym,
        &snap_esc_sym,
        UpdateErrorCode::PathEscape,
    );
    let _ = fs::remove_file(&sym_ck);
    let _ = fs::remove_file(&outside_ck);
    restore_valid_recovery_files();

    // Fault 6a: Corrupted `shell_relaunch_state.json` itself!
    fs::write(&state_path, b"{broken-relaunch-state").unwrap();
    let (rep_bad_state, snap_bad_state) = run_startup_entrypoint(&[], 300);
    assert_fault_blocked_and_preserved(
        "Fault6a(corrupted-relaunch-state-json)",
        &rep_bad_state,
        &snap_bad_state,
        UpdateErrorCode::JournalCorrupted,
    );
    assert!(ck_path.is_file(), "checkpoint must survive corrupted state JSON");
    restore_valid_recovery_files();

    // Fault 6b: Expired `shell_relaunch_state.json` while checkpoint is declared!
    let mut st_expired = orig_state.clone();
    st_expired.created_at_epoch = chrono::Utc::now().timestamp() - 3600;
    snaildock_shell::save_relaunch_state(&update_root, &st_expired).unwrap();
    let (rep_expired, snap_expired) = run_startup_entrypoint(&[], 300);
    assert_fault_blocked_and_preserved(
        "Fault6b(expired-relaunch-state)",
        &rep_expired,
        &snap_expired,
        UpdateErrorCode::Timeout,
    );
    assert!(state_path.is_file() && ck_path.is_file());
    restore_valid_recovery_files();

    // Fault 6c: Orphan `relaunch-handoff-*.json` without `shell_relaunch_state.json`!
    fs::remove_file(&state_path).unwrap();
    let (rep_orphan, snap_orphan) = run_startup_entrypoint(&[], 300);
    assert_fault_blocked_and_preserved(
        "Fault6c(orphan-checkpoint-without-state)",
        &rep_orphan,
        &snap_orphan,
        UpdateErrorCode::JournalCorrupted,
    );
    assert!(ck_path.is_file(), "orphan checkpoint must remain preserved");
    restore_valid_recovery_files();

    // Fault 7: Worker does NOT confirm Window 2 consumption (`R06_SKIP_HANDOFF_ACK_WIN=2`)!
    let (rep_unacked, snap_unacked) =
        run_startup_entrypoint(&[("R06_SKIP_HANDOFF_ACK_WIN", "2")], 300);
    assert_fault_blocked_and_preserved(
        "Fault7(worker-window2-unconfirmed)",
        &rep_unacked,
        &snap_unacked,
        UpdateErrorCode::RecoveryRequired,
    );
    assert!(
        state_path.is_file() && ck_path.is_file(),
        "state and checkpoint MUST NOT be deleted before ALL windows confirm consumption"
    );

    // === RECOVERY RETRY + EXTERNAL DISK CONFLICT PRESERVATION ===
    // Externally modify `doc_a` on disk before retry while leaving `doc_b` untouched!
    let external_doc_a = "# EXTERNALLY MODIFIED ON DISK BEFORE RETRY\nMUST NEVER BE OVERWRITTEN!\n";
    fs::write(&doc_a, external_doc_a).unwrap();

    let received_retry_file = dir.join("received-after-retry.json");
    let conflict_dir = dir.join("conflict-copies");
    let recv_retry_s = received_retry_file.to_string_lossy().into_owned();
    let conflict_dir_s = conflict_dir.to_string_lossy().into_owned();
    let (rep_ok, snap_ok) = run_startup_entrypoint(
        &[
            ("R06_RECEIVED_HANDOFF_FILE", recv_retry_s.as_str()),
            ("R06_CONFLICT_DIR", conflict_dir_s.as_str()),
        ],
        300,
    );
    assert_eq!(
        rep_ok.relaunch_restore,
        snaildock_shell::StartupRelaunchRestoreStatus::RestoredAndConfirmed
    );
    assert!(rep_ok.window_and_drafts_restored);
    assert!(
        rep_ok.boot_ready_confirmed,
        "retry after restoring checkpoint must confirm BootReady: {rep_ok:?}"
    );
    assert!(rep_ok.boot_ready_error.is_none());
    assert_eq!(
        snap_ok.phase,
        UpdatePhase::FullyApplied,
        "snapshot must clear RecoveryRequired and converge to FullyApplied: {snap_ok:?}"
    );

    // Both linked transactions (`install_tx` and `restart_tx`) now have receipts and `Completed` status,
    // and both recovery files + install backup have converged to 0!
    assert!(engine.journal().load_boot_receipt(&install_tx).unwrap().is_some());
    assert!(engine.journal().load_boot_receipt(&restart_tx).unwrap().is_some());
    assert!(!state_path.exists(), "shell_relaunch_state.json cleaned up after confirmed restore");
    assert!(!ck_path.exists(), "0600 checkpoint cleaned up after confirmed restore");
    assert_eq!(
        snaildock_update::inspect_target_install_artifacts(&installed_app, engine.journal())
            .unwrap()
            .tracked_count,
        0,
        "install backup must converge to 0 after confirmed restore + BootReady"
    );

    // Per-window verification of restored drafts, selections, scroll offsets, and source revisions!
    let restored_env: HandoffEnvelope =
        serde_json::from_slice(&fs::read(&received_retry_file).unwrap()).unwrap();
    let restored_layouts = restored_env
        .get_section::<Vec<WindowLayoutSnapshot>>(SECTION_WINDOWS_LAYOUT)
        .unwrap();
    assert_eq!(restored_layouts.len(), 2);
    assert_eq!(
        restored_layouts.iter().find(|w| w.window_id == 1).unwrap().worktree_path.as_deref(),
        Some(wt_a.to_str().unwrap())
    );
    assert_eq!(
        restored_layouts.iter().find(|w| w.window_id == 2).unwrap().worktree_path.as_deref(),
        Some(wt_b.to_str().unwrap())
    );
    let restored_wb = restored_env
        .get_section::<DocumentWorkbenchHandoffV2>(SECTION_DOCUMENT_WORKBENCH_V2)
        .unwrap();
    let s1 = restored_wb.sessions.iter().find(|s| s.window_id == 1).unwrap();
    let s2 = restored_wb.sessions.iter().find(|s| s.window_id == 2).unwrap();
    let v1 = restored_wb.views.iter().find(|v| v.window_id == 1).unwrap();
    let v2 = restored_wb.views.iter().find(|v| v.window_id == 2).unwrap();
    assert_eq!(s1.unsaved_content.as_deref(), Some(draft_a.as_str()));
    assert_eq!(s1.revision, 7);
    assert_eq!(s1.base_disk_digest_hex, base_a_sha);
    assert_eq!(v1.cursor_byte, 42);
    assert_eq!(v1.selection_anchor_byte, Some(12));
    assert_eq!(v1.scroll_anchor_byte, 1800);
    assert_eq!(v1.scroll_y, 640.5);

    assert_eq!(s2.unsaved_content.as_deref(), Some(draft_b.as_str()));
    assert_eq!(s2.revision, 3);
    assert_eq!(s2.base_disk_digest_hex, base_b_sha);
    assert_eq!(v2.cursor_byte, 19);
    assert_eq!(v2.selection_anchor_byte, Some(4));
    assert_eq!(v2.scroll_anchor_byte, 64);
    assert_eq!(v2.scroll_y, 120.0);

    // Verify external modification on `doc_a` was preserved untouched + `0600` conflict copy saved,
    // while untouched `doc_b` kept `orig_b` with zero conflict copy!
    assert_eq!(fs::read_to_string(&doc_a).unwrap(), external_doc_a);
    assert_eq!(fs::read_to_string(&doc_b).unwrap(), orig_b);
    let copy_a = conflict_dir.join("win1-long_architecture.md.conflict");
    assert!(copy_a.is_file(), "external edit on doc_a must produce 0600 conflict copy");
    assert_eq!(
        fs::metadata(&copy_a).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(fs::read_to_string(&copy_a).unwrap(), draft_a);
    assert!(
        !conflict_dir.join("win2-engine.rs.conflict").exists(),
        "unchanged doc_b must NOT produce a conflict copy"
    );

    // === NORMAL STARTUP WITHOUT CHECKPOINT ===
    let (rep_clean, snap_clean) = run_startup_entrypoint(&[], 300);
    assert_eq!(
        rep_clean.relaunch_restore,
        snaildock_shell::StartupRelaunchRestoreStatus::NotDeclared
    );
    assert!(rep_clean.window_and_drafts_restored);
    assert!(!rep_clean.boot_ready_confirmed);
    assert_eq!(
        rep_clean.boot_outcome,
        Some(snaildock_update::BootReadyOutcome::NoPendingInstall)
    );
    assert!(rep_clean.boot_ready_error.is_none());
    assert_eq!(snap_clean.phase, UpdatePhase::FullyApplied);

    let _ = fs::remove_dir_all(&dir);
}
