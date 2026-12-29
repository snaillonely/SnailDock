mod unified_host;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use base64::Engine as _;
use snaildock_domain::{
    build_component_release_info, ComponentReleaseInfo, ReleaseSummaryDto, ShellControlRequest,
    ShellControlResponse, UpdateErrorDto, UpdateOperation, UpdatePhase, UpdateSnapshotDto,
    CORED_HANDOFF_SCHEMA_VERSION, HANDOFF_ENVELOPE_SCHEMA_VERSION, HOST_SURFACE_PROTOCOL_VERSION,
    SHELL_ABI_VERSION, SHELL_ACTIVATION_EPOCH,
};
use snaildock_sys::{app_data_dir, shell_control_socket_path};
use snaildock_update::{
    compute_bundle_tree_seal, encode_hex_lower, execute_install_request, generate_ed25519_keypair,
    has_verified_boot_receipt, init_or_load_dev_trust_profile, init_or_load_local_trust_profile,
    parse_release_envelope, read_bundle_plist_meta, sha256_file_hex, sign_release_payload,
    AppleSignaturePolicy, ArchiveSpec, BundleSpec, Cancellation, ComponentId, ComponentSpec,
    InstallMode, InstallRequest, LocalFileSource, MacOsBundleAdapter, ProtocolRange,
    ReleaseChannel, ReleasePayload, TrustRoot, UpdateEngine, UpdateError, UpdateProxy,
    ENVELOPE_FORMAT_V1, PRODUCT_NAME, STABLE_BUNDLE_ID, UPDATE_ENGINE_SCHEMA_V1,
};

fn flag_val(args: &[String], flag: &str) -> Option<String> {
    args.windows(2)
        .find(|w| w[0] == flag)
        .map(|w| w[1].clone())
        .filter(|s| !s.trim().is_empty())
}

fn has_flag(args: &[String], flag: &str) -> bool {
    args.iter().any(|a| a == flag)
}

fn control_socket_from_args(args: &[String]) -> PathBuf {
    flag_val(args, "--shell-ctl-socket")
        .map(PathBuf::from)
        .unwrap_or_else(shell_control_socket_path)
}

fn data_dir_from_args(args: &[String]) -> PathBuf {
    flag_val(args, "--data-dir")
        .map(PathBuf::from)
        .unwrap_or_else(app_data_dir)
}

fn error_to_dto(e: &UpdateError) -> UpdateErrorDto {
    UpdateErrorDto {
        code: e.code.as_str().to_string(),
        stage: e.stage.as_str().to_string(),
        retryable: e.is_retryable(),
        display_message: e.message.clone(),
    }
}

fn exit_code_for_snapshot(
    snap: &UpdateSnapshotDto,
    cmd: snaildock_shell::CliUpdateCommandKind,
) -> i32 {
    snaildock_shell::exit_code_for_command_snapshot(snap, cmd)
}

fn print_snapshot(snap: &UpdateSnapshotDto, as_json: bool) {
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(snap).unwrap_or_else(|_| format!("{snap:?}"))
        );
        return;
    }
    println!(
        "phase={:?} result={} next_action={} live_probed={}{} tx_id={}",
        snap.phase,
        snap.result,
        if snap.next_action.is_empty() {
            "-"
        } else {
            &snap.next_action
        },
        snap.live_probed,
        if snap.live_probed {
            ""
        } else {
            " (live-not-probed)"
        },
        snap.tx_id.as_deref().unwrap_or("-")
    );
    if let Some(app_comp) = snap
        .runtime_components
        .iter()
        .find(|c| c.role == "app" || c.role == "shell")
    {
        println!(
            "running:   v{} (build {}, pid={:?})",
            app_comp.version, app_comp.build, app_comp.pid
        );
        if let Some(ref inst) = snap.installed_release {
            if (inst.version != app_comp.version || inst.build != app_comp.build)
                && !snap.shell_restart_required
            {
                println!("status_note: 已安装，下次启动生效");
            }
        }
    }
    if let Some(ref r) = snap.installed_release {
        println!(
            "installed: {} v{} (build {}, channel={}, id={})",
            r.release_tag, r.version, r.build, r.channel, r.release_id
        );
    }
    if let Some(ref r) = snap.code_compatible_release {
        println!(
            "compat:    {} v{} (build {}, channel={}, id={})",
            r.release_tag, r.version, r.build, r.channel, r.release_id
        );
    }
    if let Some(ref r) = snap.desired_release {
        println!(
            "desired:   {} v{} (build {}, channel={}, id={})",
            r.release_tag, r.version, r.build, r.channel, r.release_id
        );
    }
    if let Some(ref r) = snap.available_release {
        println!(
            "available: {} v{} (build {}, channel={}, id={})",
            r.release_tag, r.version, r.build, r.channel, r.release_id
        );
    }
    if let Some(ref r) = snap.staged_release {
        println!(
            "staged:    {} v{} (build {}, channel={}, id={})",
            r.release_tag, r.version, r.build, r.channel, r.release_id
        );
    }
    if !snap.runtime_components.is_empty() {
        println!("runtime_components:");
        for c in &snap.runtime_components {
            let origin = c
                .release_id
                .as_deref()
                .map(|r| format!("rel:{}", &r[..r.len().min(12)]))
                .or_else(|| c.bootstrap_id.clone())
                .unwrap_or_else(|| "unverified".into());
            println!(
                "  - {:9} v{} (build {}, {}) pid={:?} start={} gen={} epoch={} health={} {}",
                c.role,
                c.version,
                c.build,
                origin,
                c.pid,
                c.pid_start_identity.as_deref().unwrap_or("-"),
                c.exec_generation,
                c.writer_epoch,
                c.health,
                c.protocol_summary
            );
        }
    }
    if snap.partial_compatible || !snap.deferred_components.is_empty() {
        println!("partial_compatible: true (run missing steps via `snaildock update apply`)");
        for d in &snap.deferred_components {
            println!("  - deferred {:9}: {}", d.role, d.reason);
        }
    }
    if snap.bundle_sync_pending {
        println!("action_required: disk bundle sync pending (`snaildock update retry <tx-id>`)");
    }
    if snap.shell_restart_required {
        println!("action_required: relaunch app (`snaildock update relaunch-app`)");
    }
    if let Some(ref reason) = snap.deferred_reason {
        println!("deferred_reason: {reason}");
    }
    if let Some(ref err) = snap.error {
        println!(
            "error: [{} @ {} retryable={}] {}",
            err.code, err.stage, err.retryable, err.display_message
        );
    }
}

fn send_ctl_or_print(
    sock: &Path,
    req: &ShellControlRequest,
    timeout_secs: u64,
    as_json: bool,
    cmd: snaildock_shell::CliUpdateCommandKind,
) -> ! {
    match snaildock_shell::send_shell_control_request_classified(
        sock,
        req,
        Duration::from_secs(timeout_secs),
    ) {
        Ok(ShellControlResponse::Snapshot { snapshot }) => {
            print_snapshot(&snapshot, as_json);
            std::process::exit(exit_code_for_snapshot(&snapshot, cmd));
        }
        Ok(ShellControlResponse::Doctor { report }) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&report).unwrap_or_else(|_| report.to_string())
            );
            std::process::exit(0);
        }
        Ok(ShellControlResponse::Error {
            code,
            stage,
            retryable,
            message,
        }) => {
            if as_json {
                let obj = serde_json::json!({
                    "ok": false,
                    "error": {
                        "code": code,
                        "stage": stage,
                        "retryable": retryable,
                        "display_message": message,
                    }
                });
                println!("{}", serde_json::to_string_pretty(&obj).unwrap_or_default());
            } else {
                eprintln!("error [{code} @ {stage} retryable={retryable}]: {message}");
            }
            std::process::exit(1);
        }
        Err(e) => {
            let exit_code = if matches!(e, snaildock_shell::ShellControlError::Timeout(_)) {
                2
            } else {
                1
            };
            if as_json {
                let obj = serde_json::json!({
                    "ok": false,
                    "error": {
                        "code": e.code(),
                        "stage": "cli",
                        "retryable": e.is_retryable(),
                        "display_message": e.to_string(),
                    }
                });
                println!("{}", serde_json::to_string_pretty(&obj).unwrap_or_default());
            } else {
                eprintln!("shell control request failed ({}): {e}", sock.display());
            }
            std::process::exit(exit_code);
        }
    }
}

fn wait_for_shell_terminal(
    sock: &Path,
    initial: UpdateSnapshotDto,
    timeout: Duration,
    stage_only: bool,
) -> UpdateSnapshotDto {
    snaildock_shell::wait_for_tx_terminal(sock, initial, timeout, stage_only)
}

fn resolve_trusted_bootstrap_target_app(
    data_dir: &Path,
    trust: &TrustRoot,
    bundle_name: &str,
) -> PathBuf {
    if trust.channel == ReleaseChannel::Dev {
        let prof_path = data_dir.join("dev-trust/profile.json");
        if let Ok(raw) = fs::read_to_string(&prof_path) {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
                if let Some(p) = v.get("target_app").and_then(|x| x.as_str()) {
                    let pb = PathBuf::from(p);
                    if pb.extension().and_then(|e| e.to_str()) == Some("app") {
                        return pb;
                    }
                }
            }
        }
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("/tmp"));
        return home.join("Applications").join(bundle_name);
    }
    let local_prof_path = data_dir.join("local-trust/profile.json");
    if let Ok(raw) = fs::read_to_string(&local_prof_path) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
            if let Some(p) = v.get("target_app").and_then(|x| x.as_str()) {
                let pb = PathBuf::from(p);
                if pb.extension().and_then(|e| e.to_str()) == Some("app") {
                    return pb;
                }
            }
        }
    }
    PathBuf::from("/Applications").join("SnailDock.app")
}

#[allow(clippy::too_many_arguments)]
fn run_offline_local_import_bootstrap(
    dmg_path: &Path,
    envelope_path: &Path,
    data_dir: &Path,
    sock: &Path,
    stage_only: bool,
    no_launch: bool,
    wait: bool,
    wait_timeout_secs: u64,
    as_json: bool,
) -> ! {
    let trust = match snaildock_shell::resolve_trust_root_for_data_dir(data_dir) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("failed to resolve trust root: {e:#}");
            std::process::exit(1);
        }
    };
    let adapter = Arc::new(MacOsBundleAdapter::new());
    let engine = match UpdateEngine::open(data_dir, trust, adapter) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("failed to open UpdateEngine: {e}");
            std::process::exit(1);
        }
    };
    let owner_lock = match engine.try_acquire_owner_lock() {
        Ok(l) => l,
        Err(e) => {
            eprintln!("failed to acquire UpdateEngine owner lock: {e}");
            std::process::exit(1);
        }
    };
    let tx_id = format!("bootstrap-{}", uuid::Uuid::new_v4());
    let source = LocalFileSource::new(dmg_path, envelope_path);
    let cancel = Cancellation::new();
    let candidate = match engine.discover(&source, &cancel) {
        Ok(Some(c)) => c,
        Ok(None) => {
            eprintln!("no release candidate found in {}", envelope_path.display());
            std::process::exit(1);
        }
        Err(e) => {
            if as_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "ok": false,
                        "error": error_to_dto(&e)
                    }))
                    .unwrap_or_default()
                );
            } else {
                eprintln!("local import discovery failed: {e}");
            }
            std::process::exit(1);
        }
    };
    let verified = match engine.prepare(&source, &candidate, &tx_id, &cancel, |_| {}) {
        Ok(v) => v,
        Err(e) => {
            if as_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "ok": false,
                        "error": error_to_dto(&e)
                    }))
                    .unwrap_or_default()
                );
            } else {
                eprintln!("local import verification failed: {e}");
            }
            std::process::exit(1);
        }
    };

    let rel_summary = ReleaseSummaryDto {
        release_id: verified.id().to_hex(),
        channel: verified.payload().channel.as_str().to_string(),
        version: verified.payload().version.clone(),
        build: verified.payload().build,
        release_tag: verified.payload().release_tag.clone(),
        published_at: Some(verified.payload().published_at.clone()),
        archive_size: Some(verified.payload().archive.size),
    };

    if stage_only {
        let now = chrono::Utc::now().timestamp();
        let _ = engine.journal().save_attempt(&snaildock_update::AttemptRow {
            tx_id: tx_id.clone(),
            target_release_id: Some(verified.id()),
            source_runtime_set_id: None,
            operation: UpdateOperation::ImportLocal,
            phase: UpdatePhase::Ready,
            status: snaildock_update::AttemptStatus::Completed,
            retry_after: None,
            created_at: now,
            updated_at: now,
            error_code: None,
            error_context: Some("stage_only verified".into()),
            cleanup_pending: false,
        });
        let mut snap = engine
            .snapshot_from_journal(0, false)
            .unwrap_or_else(|_| UpdateSnapshotDto::default());
        snap.schema_version = UPDATE_ENGINE_SCHEMA_V1;
        snap.live_probed = false;
        snap.tx_id = Some(tx_id);
        snap.operation = Some(UpdateOperation::ImportLocal);
        snap.phase = UpdatePhase::Ready;
        snap.result = "staged".into();
        snap.staged_release = Some(rel_summary.clone());
        snap.desired_release = Some(rel_summary);
        print_snapshot(&snap, as_json);
        std::process::exit(0);
    }

    let target_app = resolve_trusted_bootstrap_target_app(
        data_dir,
        engine.trust(),
        &verified.payload().bundle.name,
    );
    if let Some(parent) = target_app.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let now = chrono::Utc::now().timestamp();
    let boot_nonce = uuid::Uuid::new_v4().to_string();
    let req = InstallRequest {
        tx_id: tx_id.clone(),
        nonce: boot_nonce.clone(),
        verified_release_id: verified.id(),
        expected_target_tree_sha256: None,
        expected_new_tree_sha256: Some(verified.payload().bundle.tree_sha256.clone()),
        recorded_target_path: target_app.clone(),
        channel: engine.trust().channel,
        mode: InstallMode::SyncWhileShellAlive,
        expected_shell_pid: None,
        expected_shell_pid_start_identity: None,
        expected_helper_sha256: None,
        ready_ack_socket: None,
        silent_relaunch: false,
        created_at_epoch: now,
        expires_at_epoch: Some(now.saturating_add(300)),
    };
    let outcome = match execute_install_request(
        &req,
        &verified,
        engine.trust(),
        engine.adapter().as_ref(),
        engine.journal(),
        None,
    ) {
        Ok(o) => o,
        Err(e) => {
            if as_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "ok": false,
                        "tx_id": tx_id,
                        "error": error_to_dto(&e)
                    }))
                    .unwrap_or_default()
                );
            } else {
                eprintln!("bootstrap install failed: {e}");
            }
            std::process::exit(1);
        }
    };

    if let Ok(mut dep) = engine.journal().load_deployment() {
        dep.desired_release_id = Some(verified.id());
        let _ = engine.journal().save_deployment(&dep);
    }
    // Release lock BEFORE launching the newly installed Shell so it can claim ownership cleanly!
    drop(owner_lock);

    if no_launch {
        let mut snap = engine
            .snapshot_from_journal(0, false)
            .unwrap_or_else(|_| UpdateSnapshotDto::default());
        snap.schema_version = UPDATE_ENGINE_SCHEMA_V1;
        snap.live_probed = false;
        snap.tx_id = Some(tx_id);
        snap.operation = Some(UpdateOperation::ImportLocal);
        snap.phase = UpdatePhase::AwaitingShellRestart;
        snap.result = "installed_awaiting_shell_restart".into();
        snap.shell_restart_required = true;
        snap.installed_release = Some(rel_summary.clone());
        snap.desired_release = Some(rel_summary);
        snap.next_action = "restart_shell".into();
        print_snapshot(&snap, as_json);
        std::process::exit(2);
    }

    if let Err(e) = snaildock_platform::spawn_detached_app_relaunch_after_pid_with_options(
        &outcome.target_path,
        0,
        false,
    ) {
        eprintln!(
            "installed {} successfully, but launching failed: {e}",
            outcome.target_path.display()
        );
        std::process::exit(1);
    }

    if wait {
        let dl = Instant::now() + Duration::from_secs(wait_timeout_secs.max(10));
        while Instant::now() < dl {
            let receipt_ready = has_verified_boot_receipt(
                engine.journal(),
                &tx_id,
                &boot_nonce,
                verified.id(),
                &verified.payload().bundle.tree_sha256,
                &outcome.target_path,
            )
            .unwrap_or(false);
            if receipt_ready {
                let mut out = snaildock_shell::send_shell_control_request(
                    sock,
                    &ShellControlRequest::Status,
                    Duration::from_secs(2),
                )
                .ok()
                .and_then(|resp| match resp {
                    ShellControlResponse::Snapshot { snapshot } => Some(snapshot),
                    _ => None,
                })
                .unwrap_or_else(|| {
                    engine
                        .snapshot_from_journal(0, false)
                        .unwrap_or_else(|_| UpdateSnapshotDto::default())
                });
                out.tx_id = Some(tx_id);
                out.operation = Some(UpdateOperation::ImportLocal);
                out.phase = UpdatePhase::FullyApplied;
                out.result = "ok".into();
                print_snapshot(&out, as_json);
                std::process::exit(0);
            }
            thread::sleep(Duration::from_millis(250));
        }
    }

    let mut snap = engine
        .snapshot_from_journal(0, false)
        .unwrap_or_else(|_| UpdateSnapshotDto::default());
    snap.schema_version = UPDATE_ENGINE_SCHEMA_V1;
    snap.live_probed = false;
    snap.tx_id = Some(tx_id);
    snap.operation = Some(UpdateOperation::ImportLocal);
    snap.phase = UpdatePhase::Installing;
    snap.result = if wait {
        "boot_pending".into()
    } else {
        "installed_awaiting_boot_ready".into()
    };
    snap.installed_release = Some(rel_summary.clone());
    snap.desired_release = Some(rel_summary);
    print_snapshot(&snap, as_json);
    std::process::exit(2);
}

fn run_update_subcommand(args: &[String]) -> ! {
    let as_json = has_flag(args, "--json");
    let wait = has_flag(args, "--wait");
    let wait_timeout_secs = flag_val(args, "--wait-timeout-secs")
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(120);
    let sock = control_socket_from_args(args);
    let data_dir = data_dir_from_args(args);

    match args.first().map(String::as_str) {
        Some("check") => {
            send_ctl_or_print(
                &sock,
                &ShellControlRequest::UpdateCheck,
                30,
                as_json,
                snaildock_shell::CliUpdateCommandKind::Check,
            );
        }
        Some("prepare") => {
            send_ctl_or_print(
                &sock,
                &ShellControlRequest::UpdatePrepare,
                if wait { wait_timeout_secs } else { 60 },
                as_json,
                snaildock_shell::CliUpdateCommandKind::Prepare,
            );
        }
        Some("import-local") => {
            let pos: Vec<&String> = args[1..]
                .iter()
                .filter(|a| !a.starts_with("--"))
                .collect();
            if pos.len() < 2 {
                eprintln!(
                    "usage: snaildock update import-local <dmg> <release-envelope> [--stage-only] [--relaunch-app|--restart-shell] [--wait] [--json]"
                );
                std::process::exit(1);
            }
            let dmg = fs::canonicalize(pos[0]).unwrap_or_else(|_| PathBuf::from(pos[0]));
            let env_path = fs::canonicalize(pos[1]).unwrap_or_else(|_| PathBuf::from(pos[1]));
            let stage_only = has_flag(args, "--stage-only");
            let no_launch = has_flag(args, "--no-launch");
            let explicit_shell_restart =
                has_flag(args, "--relaunch-app") || has_flag(args, "--restart-shell");

            let req = ShellControlRequest::UpdateImportLocal {
                dmg_path: dmg.to_string_lossy().into_owned(),
                envelope_path: env_path.to_string_lossy().into_owned(),
                stage_only,
                explicit_shell_restart,
            };
            match snaildock_shell::send_shell_control_request_classified(
                &sock,
                &req,
                Duration::from_secs(if wait { wait_timeout_secs } else { 60 }),
            ) {
                Ok(ShellControlResponse::Snapshot { snapshot }) => {
                    let final_snap = if wait && snapshot.phase.is_busy() {
                        wait_for_shell_terminal(
                            &sock,
                            snapshot,
                            Duration::from_secs(wait_timeout_secs),
                            stage_only,
                        )
                    } else {
                        snapshot
                    };
                    print_snapshot(&final_snap, as_json);
                    std::process::exit(exit_code_for_snapshot(
                        &final_snap,
                        snaildock_shell::CliUpdateCommandKind::ImportLocal { stage_only },
                    ));
                }
                Ok(ShellControlResponse::Error {
                    code,
                    stage,
                    retryable,
                    message,
                }) => {
                    if as_json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "ok": false,
                                "error": {
                                    "code": code,
                                    "stage": stage,
                                    "retryable": retryable,
                                    "display_message": message
                                }
                            }))
                            .unwrap_or_default()
                        );
                    } else {
                        eprintln!("error [{code} @ {stage}]: {message}");
                    }
                    std::process::exit(1);
                }
                Ok(ShellControlResponse::Doctor { .. }) => std::process::exit(1),
                Err(snaildock_shell::ShellControlError::NoOnlineOwner(_)) => {
                    // ONLY fall back to offline bootstrap when no Shell owns the control socket
                    // (ENOENT / ECONNREFUSED); offline bootstrap STILL acquires `engine.lock`!
                    run_offline_local_import_bootstrap(
                        &dmg,
                        &env_path,
                        &data_dir,
                        &sock,
                        stage_only,
                        no_launch,
                        wait,
                        wait_timeout_secs,
                        as_json,
                    );
                }
                Err(snaildock_shell::ShellControlError::Timeout(msg)) => {
                    if as_json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "ok": false,
                                "result": "pending_timeout",
                                "error": {
                                    "code": "timeout",
                                    "stage": "cli",
                                    "retryable": true,
                                    "display_message": msg,
                                }
                            }))
                            .unwrap_or_default()
                        );
                    } else {
                        eprintln!("control socket timed out waiting for Shell (background task may still be running): {msg}");
                    }
                    std::process::exit(2);
                }
                Err(err) => {
                    // Permission denied, peer closed/EOF without ACK, or malformed JSON MUST NOT
                    // silently launch an offline bootstrap while an online Shell may own the data dir!
                    if as_json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "ok": false,
                                "error": {
                                    "code": err.code(),
                                    "stage": "cli",
                                    "retryable": err.is_retryable(),
                                    "display_message": err.to_string(),
                                }
                            }))
                            .unwrap_or_default()
                        );
                    } else {
                        eprintln!("import-local control socket error (refusing offline bootstrap): {err}");
                    }
                    std::process::exit(1);
                }
            }
        }
        Some("apply") => {
            let explicit_shell_restart =
                has_flag(args, "--relaunch-app") || has_flag(args, "--restart-shell");
            let req = ShellControlRequest::UpdateApply {
                tx_id: flag_val(args, "--tx-id"),
                explicit_shell_restart,
            };
            match snaildock_shell::send_shell_control_request_classified(
                &sock,
                &req,
                Duration::from_secs(if wait { wait_timeout_secs } else { 60 }),
            ) {
                Ok(ShellControlResponse::Snapshot { snapshot }) => {
                    let final_snap = if wait && snapshot.phase.is_busy() {
                        wait_for_shell_terminal(
                            &sock,
                            snapshot,
                            Duration::from_secs(wait_timeout_secs),
                            false,
                        )
                    } else {
                        snapshot
                    };
                    print_snapshot(&final_snap, as_json);
                    std::process::exit(exit_code_for_snapshot(
                        &final_snap,
                        snaildock_shell::CliUpdateCommandKind::Apply,
                    ));
                }
                Ok(other) => {
                    println!(
                        "{}",
                        snaildock_shell::format_shell_control_response_json(&other)
                    );
                    std::process::exit(1);
                }
                Err(e) => {
                    let exit_code = if matches!(e, snaildock_shell::ShellControlError::Timeout(_)) {
                        2
                    } else {
                        1
                    };
                    eprintln!(
                        "update apply failed (Shell control error at {}): {e}",
                        sock.display()
                    );
                    std::process::exit(exit_code);
                }
            }
        }
        Some("status") => {
            if let Ok(ShellControlResponse::Snapshot { snapshot }) =
                snaildock_shell::send_shell_control_request(
                    &sock,
                    &ShellControlRequest::Status,
                    Duration::from_secs(5),
                )
            {
                print_snapshot(&snapshot, as_json);
                std::process::exit(0);
            }
            // Shell offline: read-only journal snapshot with `live_probed: false` (Doc 07 §12.2).
            let trust = match snaildock_shell::resolve_trust_root_for_data_dir(&data_dir) {
                Ok(t) => t,
                Err(e) => {
                    eprintln!("failed to resolve trust root: {e:#}");
                    std::process::exit(1);
                }
            };
            let adapter = Arc::new(MacOsBundleAdapter::new());
            match UpdateEngine::open(&data_dir, trust, adapter)
                .and_then(|e| e.snapshot_from_journal(0, false))
            {
                Ok(mut snap) => {
                    snap.live_probed = false;
                    print_snapshot(&snap, as_json);
                    std::process::exit(0);
                }
                Err(e) => {
                    eprintln!("failed to read offline update journal: {e}");
                    std::process::exit(1);
                }
            }
        }
        Some("retry") => {
            let Some(tx_id) = args.get(1).filter(|a| !a.starts_with("--")).cloned() else {
                eprintln!("usage: snaildock update retry <tx-id> [--wait] [--json]");
                std::process::exit(1);
            };
            let req = ShellControlRequest::UpdateRetry { tx_id };
            match snaildock_shell::send_shell_control_request_classified(
                &sock,
                &req,
                Duration::from_secs(if wait { wait_timeout_secs } else { 60 }),
            ) {
                Ok(ShellControlResponse::Snapshot { snapshot }) => {
                    let final_snap = if wait && snapshot.phase.is_busy() {
                        wait_for_shell_terminal(
                            &sock,
                            snapshot,
                            Duration::from_secs(wait_timeout_secs),
                            false,
                        )
                    } else {
                        snapshot
                    };
                    print_snapshot(&final_snap, as_json);
                    std::process::exit(exit_code_for_snapshot(
                        &final_snap,
                        snaildock_shell::CliUpdateCommandKind::Retry,
                    ));
                }
                Ok(other) => {
                    println!(
                        "{}",
                        snaildock_shell::format_shell_control_response_json(&other)
                    );
                    std::process::exit(1);
                }
                Err(e) => {
                    let exit_code = if matches!(e, snaildock_shell::ShellControlError::Timeout(_)) {
                        2
                    } else {
                        1
                    };
                    eprintln!("update retry failed: {e}");
                    std::process::exit(exit_code);
                }
            }
        }
        Some("cancel") => {
            let tx_id = args.get(1).filter(|a| !a.starts_with("--")).cloned();
            send_ctl_or_print(
                &sock,
                &ShellControlRequest::UpdateCancel { tx_id },
                15,
                as_json,
                snaildock_shell::CliUpdateCommandKind::Cancel,
            );
        }
        Some("relaunch-app" | "restart-shell") => {
            let silent = has_flag(args, "--silent");
            match snaildock_shell::send_shell_control_request_classified(
                &sock,
                &ShellControlRequest::UpdateRestartShell { silent },
                Duration::from_secs(if wait { wait_timeout_secs } else { 20 }),
            ) {
                Ok(ShellControlResponse::Snapshot { snapshot }) => {
                    let final_snap = if wait && snapshot.phase.is_busy() {
                        wait_for_shell_terminal(
                            &sock,
                            snapshot,
                            Duration::from_secs(wait_timeout_secs),
                            false,
                        )
                    } else {
                        snapshot
                    };
                    print_snapshot(&final_snap, as_json);
                    std::process::exit(exit_code_for_snapshot(
                        &final_snap,
                        snaildock_shell::CliUpdateCommandKind::RestartShell,
                    ));
                }
                Ok(ShellControlResponse::Error {
                    code,
                    stage,
                    retryable,
                    message,
                }) => {
                    if as_json {
                        let obj = serde_json::json!({
                            "ok": false,
                            "error": {
                                "code": code,
                                "stage": stage,
                                "retryable": retryable,
                                "display_message": message,
                            }
                        });
                        println!("{}", serde_json::to_string_pretty(&obj).unwrap_or_default());
                    } else {
                        eprintln!("error [{code} @ {stage} retryable={retryable}]: {message}");
                    }
                    std::process::exit(1);
                }
                Ok(ShellControlResponse::Doctor { .. }) => std::process::exit(1),
                Err(e) => {
                    let exit_code =
                        if matches!(e, snaildock_shell::ShellControlError::Timeout(_)) {
                            2
                        } else {
                            1
                        };
                    if as_json {
                        let obj = serde_json::json!({
                            "ok": false,
                            "error": {
                                "code": e.code(),
                                "stage": "cli",
                                "retryable": e.is_retryable(),
                                "display_message": e.to_string(),
                            }
                        });
                        println!("{}", serde_json::to_string_pretty(&obj).unwrap_or_default());
                    } else {
                        eprintln!("shell control request failed ({}): {e}", sock.display());
                    }
                    std::process::exit(exit_code);
                }
            }
        }
        Some("doctor") => {
            if let Ok(ShellControlResponse::Doctor { report }) =
                snaildock_shell::send_shell_control_request(
                    &sock,
                    &ShellControlRequest::UpdateDoctor,
                    Duration::from_secs(10),
                )
            {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).unwrap_or_else(|_| report.to_string())
                );
                std::process::exit(0);
            }
            // Read-only offline doctor report (mutates zero state).
            let trust = match snaildock_shell::resolve_trust_root_for_data_dir(&data_dir) {
                Ok(t) => t,
                Err(e) => {
                    eprintln!("failed to resolve trust root: {e:#}");
                    std::process::exit(1);
                }
            };
            let target_app = resolve_trusted_bootstrap_target_app(
                &data_dir,
                &trust,
                if trust.channel == ReleaseChannel::Dev {
                    "SnailDock Dev.app"
                } else {
                    "SnailDock.app"
                },
            );
            let adapter = Arc::new(MacOsBundleAdapter::new());
            match UpdateEngine::open(&data_dir, trust, adapter)
                .and_then(|e| e.doctor_report(Some(&target_app), &UpdateProxy::System, false))
            {
                Ok(report) => {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&report)
                            .unwrap_or_else(|_| report.to_string())
                    );
                    std::process::exit(0);
                }
                Err(e) => {
                    eprintln!("doctor failed opening update journal: {e}");
                    std::process::exit(1);
                }
            }
        }
        Some("verify-local") => {
            let pos: Vec<&String> = args[1..]
                .iter()
                .filter(|a| !a.starts_with("--"))
                .collect();
            if pos.len() < 2 {
                eprintln!(
                    "usage: snaildock update verify-local <dmg> <release-envelope> [--data-dir <dir>] [--json]"
                );
                std::process::exit(1);
            }
            let dmg = Path::new(pos[0]);
            let env_path = Path::new(pos[1]);
            let trust = match snaildock_shell::resolve_trust_root_for_data_dir(&data_dir) {
                Ok(t) => t,
                Err(e) => {
                    eprintln!("failed to resolve trust root: {e:#}");
                    std::process::exit(1);
                }
            };
            // Verify into an isolated ephemeral sandbox dir so `verify-local` NEVER mutates live state!
            let scratch =
                std::env::temp_dir().join(format!("snaildock-verify-{}", uuid::Uuid::new_v4()));
            let _ = fs::create_dir_all(&scratch);
            let adapter = Arc::new(MacOsBundleAdapter::new());
            let res = UpdateEngine::open(&scratch, trust, adapter)
                .and_then(|engine| engine.verify_local_pair(dmg, env_path));
            let _ = fs::remove_dir_all(&scratch);
            match res {
                Ok(report) => {
                    let out = serde_json::json!({
                        "ok": true,
                        "bundle_id": report.bundle_id,
                        "version": report.version,
                        "build": report.build,
                        "team_id": report.team_id,
                        "signature_policy": report.signature_policy,
                        "notarization_status": report.notarization_status,
                        "tree_sha256": report.tree_seal.tree_sha256,
                        "entry_count": report.tree_seal.entry_count,
                        "total_file_bytes": report.tree_seal.total_file_bytes,
                    });
                    if as_json {
                        println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
                    } else {
                        println!(
                            "VERIFIED {} v{} (build {}, notarization={}, tree={})",
                            report.bundle_id,
                            report.version,
                            report.build,
                            report.notarization_status,
                            report.tree_seal.tree_sha256
                        );
                    }
                    std::process::exit(0);
                }
                Err(e) => {
                    if as_json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "ok": false,
                                "error": error_to_dto(&e)
                            }))
                            .unwrap_or_default()
                        );
                    } else {
                        eprintln!("verification failed: {e}");
                    }
                    std::process::exit(1);
                }
            }
        }
        Some("_install-tx") => {
            let Some(tx_id) = flag_val(args, "--tx-id") else {
                eprintln!("_install-tx requires --tx-id");
                std::process::exit(1);
            };
            let Some(nonce) = flag_val(args, "--nonce") else {
                eprintln!("_install-tx requires --nonce");
                std::process::exit(1);
            };
            let Some(dir) = flag_val(args, "--data-dir") else {
                eprintln!("_install-tx requires --data-dir");
                std::process::exit(1);
            };
            if let Err(e) =
                snaildock_shell::run_restricted_installer(&tx_id, &nonce, Path::new(&dir))
            {
                eprintln!("restricted installer failed: {e:#}");
                std::process::exit(1);
            }
            std::process::exit(0);
        }
        Some("_isolated-shell-host") => {
            let req_path = |flag: &str| -> PathBuf {
                flag_val(args, flag).map(PathBuf::from).unwrap_or_else(|| {
                    eprintln!("_isolated-shell-host requires {flag}");
                    std::process::exit(1);
                })
            };
            let opts = snaildock_shell::IsolatedShellHostOptions {
                isolation_root: req_path("--isolation-root"),
                app_bundle: req_path("--app-bundle"),
                data_dir: req_path("--data-dir"),
                shell_ctl_socket: req_path("--shell-ctl-socket"),
                mux_socket: req_path("--mux-socket"),
                cored_socket: req_path("--cored-socket"),
                release_api_base: flag_val(args, "--release-api-base"),
                handoff_state_file: flag_val(args, "--handoff-state-file").map(PathBuf::from),
                pid_file: flag_val(args, "--pid-file").map(PathBuf::from),
                stop_file: flag_val(args, "--stop-file").map(PathBuf::from),
                inject_fail_boot_build: flag_val(args, "--inject-fail-boot-build")
                    .and_then(|s| s.parse::<u64>().ok()),
                probation_ms: flag_val(args, "--probation-ms")
                    .and_then(|s| s.parse::<u64>().ok()),
                drive_live_input_20hz: has_flag(args, "--drive-live-input-20hz"),
            };
            if let Err(e) = snaildock_shell::run_isolated_shell_host(opts) {
                eprintln!("isolated shell host exited with error: {e:#}");
                std::process::exit(1);
            }
            std::process::exit(0);
        }
        Some("_isolated-boot-failure-rollback") => {
            let req_path = |flag: &str| -> PathBuf {
                flag_val(args, flag).map(PathBuf::from).unwrap_or_else(|| {
                    eprintln!("_isolated-boot-failure-rollback requires {flag}");
                    std::process::exit(1);
                })
            };
            let iso = req_path("--isolation-root");
            let data = req_path("--data-dir");
            let app = req_path("--app-bundle");
            if let Err(e) =
                snaildock_shell::run_isolated_boot_failure_rollback(&iso, &data, &app)
            {
                eprintln!("isolated boot-failure rollback failed: {e:#}");
                std::process::exit(1);
            }
            std::process::exit(0);
        }
        _ => {
            eprintln!(
                "usage: snaildock update <check|prepare|import-local|apply|status|retry|cancel|relaunch-app|restart-shell|doctor|verify-local> [options]"
            );
            std::process::exit(1);
        }
    }
}

fn probe_component_binary_release_info(binary: &Path) -> Option<ComponentReleaseInfo> {
    let probe_dir = std::env::temp_dir().join(format!(
        "snaildock-ri-probe-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let _ = fs::create_dir_all(&probe_dir);
    let out = Command::new(binary)
        .arg("--release-info")
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("TMPDIR", std::env::temp_dir())
        .env("SNAILDOCK_DATA_DIR", &probe_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output();
    let _ = fs::remove_dir_all(&probe_dir);
    let out = out.ok()?;
    if !out.status.success() {
        return None;
    }
    serde_json::from_slice(&out.stdout).ok()
}

fn run_release_subcommand(args: &[String]) -> ! {
    match args.first().map(String::as_str) {
        Some("keygen") => match generate_ed25519_keypair() {
            Ok((pkcs8, pub_bytes)) => {
                let b64 = base64::engine::general_purpose::STANDARD.encode(&pkcs8);
                let hex = encode_hex_lower(&pub_bytes);
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "private_key_pkcs8_b64": b64,
                        "public_key_hex": hex
                    }))
                    .unwrap_or_default()
                );
                std::process::exit(0);
            }
            Err(e) => {
                eprintln!("keygen failed: {e}");
                std::process::exit(1);
            }
        },
        Some("init-dev-trust") => {
            let data_dir = data_dir_from_args(args);
            let bundle_id = flag_val(args, "--bundle-id");
            let team_id = flag_val(args, "--team-id").filter(|s| !s.is_empty());
            let allow_adhoc = has_flag(args, "--allow-adhoc-dev");
            let require_notarize = has_flag(args, "--notarize");
            let target_app = flag_val(args, "--target-app");
            let policy = if require_notarize {
                AppleSignaturePolicy::DeveloperIdNotarized
            } else if allow_adhoc {
                AppleSignaturePolicy::IsolatedDevAdHoc
            } else {
                AppleSignaturePolicy::DeveloperIdLocal
            };
            match init_or_load_dev_trust_profile(&data_dir, bundle_id.as_deref(), team_id, policy) {
                Ok((prof, _priv)) => {
                    let prof_path = data_dir.join("dev-trust/profile.json");
                    let mut effective_target_app = target_app.clone();
                    if let Some(ref target) = target_app {
                        if let Ok(mut v) = fs::read_to_string(&prof_path)
                            .ok()
                            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
                            .ok_or(())
                        {
                            if let Some(existing_target) =
                                v.get("target_app").and_then(|x| x.as_str())
                            {
                                if existing_target != target {
                                    eprintln!(
                                        "init-dev-trust refused: pre-established target_app '{existing_target}' cannot be overwritten with '{target}'"
                                    );
                                    std::process::exit(1);
                                }
                                effective_target_app = Some(existing_target.to_string());
                            } else if let Some(obj) = v.as_object_mut() {
                                obj.insert(
                                    "target_app".into(),
                                    serde_json::Value::String(target.clone()),
                                );
                                if let Ok(bytes) = serde_json::to_vec_pretty(&v) {
                                    let _ =
                                        snaildock_sys::write_atomic_durable(&prof_path, &bytes);
                                }
                            }
                        }
                    }
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "ok": true,
                            "bundle_id": prof.bundle_id,
                            "key_id": prof.key_id,
                            "public_key_hex": prof.public_key_hex,
                            "apple_team_id": prof.apple_team_id,
                            "apple_signature_policy": prof.apple_signature_policy,
                            "private_key_path": data_dir.join("dev-trust/dev-ed25519.pkcs8"),
                            "profile_path": prof_path,
                            "target_app": effective_target_app,
                        }))
                        .unwrap_or_default()
                    );
                    std::process::exit(0);
                }
                Err(e) => {
                    eprintln!("init-dev-trust failed: {e}");
                    std::process::exit(1);
                }
            }
        }
        Some("init-local-trust") => {
            let data_dir = data_dir_from_args(args);
            let team_id = flag_val(args, "--team-id").filter(|s| !s.is_empty());
            let require_notarize = has_flag(args, "--notarize");
            let target_app = flag_val(args, "--target-app");
            let policy = if require_notarize {
                AppleSignaturePolicy::DeveloperIdNotarized
            } else {
                AppleSignaturePolicy::DeveloperIdLocal
            };
            match init_or_load_local_trust_profile(&data_dir, team_id, policy) {
                Ok((prof, _priv)) => {
                    let prof_path = data_dir.join("local-trust/profile.json");
                    let mut effective_target_app = target_app.clone();
                    if let Some(ref target) = target_app {
                        if let Ok(mut v) = fs::read_to_string(&prof_path)
                            .ok()
                            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
                            .ok_or(())
                        {
                            if let Some(existing_target) =
                                v.get("target_app").and_then(|x| x.as_str())
                            {
                                if existing_target != target {
                                    eprintln!(
                                        "init-local-trust refused: pre-established target_app '{existing_target}' cannot be overwritten with '{target}'"
                                    );
                                    std::process::exit(1);
                                }
                                effective_target_app = Some(existing_target.to_string());
                            } else if let Some(obj) = v.as_object_mut() {
                                obj.insert(
                                    "target_app".into(),
                                    serde_json::Value::String(target.clone()),
                                );
                                if let Ok(bytes) = serde_json::to_vec_pretty(&v) {
                                    let _ =
                                        snaildock_sys::write_atomic_durable(&prof_path, &bytes);
                                }
                            }
                        }
                    }
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "ok": true,
                            "bundle_id": prof.bundle_id,
                            "key_id": prof.key_id,
                            "public_key_hex": prof.public_key_hex,
                            "apple_team_id": prof.apple_team_id,
                            "apple_signature_policy": prof.apple_signature_policy,
                            "private_key_path": data_dir.join("local-trust/local-ed25519.pkcs8"),
                            "profile_path": prof_path,
                            "target_app": effective_target_app,
                        }))
                        .unwrap_or_default()
                    );
                    std::process::exit(0);
                }
                Err(e) => {
                    eprintln!("init-local-trust failed: {e}");
                    std::process::exit(1);
                }
            }
        }
        Some("pack-envelope") => {
            let req_flag = |k: &str| -> String {
                flag_val(args, k).unwrap_or_else(|| {
                    eprintln!("pack-envelope requires {k}");
                    std::process::exit(1);
                })
            };
            let dmg_path = PathBuf::from(req_flag("--dmg"));
            let app_path = PathBuf::from(req_flag("--app"));
            let unsigned_payload_out = flag_val(args, "--unsigned-payload-out").map(PathBuf::from);
            let out_path = if unsigned_payload_out.is_none() {
                Some(PathBuf::from(req_flag("--out")))
            } else {
                if flag_val(args, "--out").is_some() {
                    eprintln!("pack-envelope: --unsigned-payload-out and --out are mutually exclusive");
                    std::process::exit(1);
                }
                None
            };
            let channel_str = req_flag("--channel");
            let channel = ReleaseChannel::parse(&channel_str).unwrap_or_else(|| {
                eprintln!("invalid --channel '{channel_str}' (expected stable|dev)");
                std::process::exit(1);
            });
            let version = req_flag("--version");
            let build: u64 = req_flag("--build").parse().unwrap_or_else(|e| {
                eprintln!("invalid --build: {e}");
                std::process::exit(1);
            });
            let release_tag = req_flag("--release-tag");
            let bundle_id = req_flag("--bundle-id");
            let bundle_name = flag_val(args, "--bundle-name").unwrap_or_else(|| {
                app_path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("SnailDock.app")
                    .to_string()
            });
            let apple_team_id = flag_val(args, "--team-id").unwrap_or_default();
            let min_macos = flag_val(args, "--min-macos").unwrap_or_else(|| "13.0".to_string());
            let commit = req_flag("--commit");
            let build_id = req_flag("--build-id");
            let key_id = req_flag("--key-id");

            let pkcs8_bytes = if unsigned_payload_out.is_some() {
                if flag_val(args, "--private-key-file").is_some()
                    || flag_val(args, "--private-key-env").is_some()
                {
                    eprintln!(
                        "pack-envelope --unsigned-payload-out forbids --private-key-file and --private-key-env"
                    );
                    std::process::exit(1);
                }
                None
            } else if let Some(key_file) = flag_val(args, "--private-key-file") {
                Some(fs::read(&key_file).unwrap_or_else(|e| {
                    eprintln!("failed to read --private-key-file: {e}");
                    std::process::exit(1);
                }))
            } else if let Some(env_var) = flag_val(args, "--private-key-env") {
                let raw = std::env::var(&env_var).unwrap_or_else(|_| {
                    eprintln!("env var {env_var} not set for --private-key-env");
                    std::process::exit(1);
                });
                // Immediately scrub the private key from process environment so no child process
                // can ever inherit it (S01).
                unsafe {
                    std::env::remove_var(&env_var);
                }
                Some(
                    base64::engine::general_purpose::STANDARD
                        .decode(raw.trim())
                        .unwrap_or_else(|e| {
                            eprintln!("invalid base64 in {env_var}: {e}");
                            std::process::exit(1);
                        }),
                )
            } else {
                eprintln!(
                    "pack-envelope requires --unsigned-payload-out <path>, --private-key-file <path>, or --private-key-env <VAR>"
                );
                std::process::exit(1);
            };

            // Verify plist metadata inside `.app` matches release context strictly.
            let plist = read_bundle_plist_meta(&app_path).unwrap_or_else(|e| {
                eprintln!("failed to read Info.plist of {}: {e}", app_path.display());
                std::process::exit(1);
            });
            if plist.bundle_id != bundle_id
                || plist.short_version != version
                || plist.build_number != build
            {
                eprintln!(
                    "Info.plist mismatch in {}: got ({}, {}, {}), expected ({bundle_id}, {version}, {build})",
                    app_path.display(),
                    plist.bundle_id,
                    plist.short_version,
                    plist.build_number
                );
                std::process::exit(1);
            }

            let dmg_meta = fs::metadata(&dmg_path).unwrap_or_else(|e| {
                eprintln!("stat dmg {}: {e}", dmg_path.display());
                std::process::exit(1);
            });
            let dmg_sha256 = sha256_file_hex(&dmg_path).unwrap_or_else(|e| {
                eprintln!("hash dmg {}: {e}", dmg_path.display());
                std::process::exit(1);
            });
            let asset_name = dmg_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or_else(|| {
                    eprintln!("invalid dmg filename: {}", dmg_path.display());
                    std::process::exit(1);
                })
                .to_string();

            let seal = compute_bundle_tree_seal(&app_path).unwrap_or_else(|e| {
                eprintln!(
                    "compute_bundle_tree_seal failed for {}: {e}",
                    app_path.display()
                );
                std::process::exit(1);
            });

            let has_legacy_helpers = app_path
                .join(ComponentId::UiWorker.bundle_rel_path())
                .is_file()
                && app_path
                    .join(ComponentId::Cored.bundle_rel_path())
                    .is_file();
            let pack_cids: &[ComponentId] = if has_legacy_helpers {
                &ComponentId::ALL
            } else {
                &ComponentId::REQUIRED_TWO_PROCESS
            };
            let mut components = Vec::with_capacity(pack_cids.len());
            for &cid in pack_cids {
                let rel = cid.bundle_rel_path();
                let abs = app_path.join(rel);
                let meta = fs::metadata(&abs).unwrap_or_else(|e| {
                    eprintln!("missing required component {}: {e}", abs.display());
                    std::process::exit(1);
                });
                let sha = sha256_file_hex(&abs).unwrap_or_else(|e| {
                    eprintln!("hash component {}: {e}", abs.display());
                    std::process::exit(1);
                });
                let info = probe_component_binary_release_info(&abs);
                let mut protocols = BTreeMap::new();
                if let Some(ref ri) = info {
                    for (k, (lo, hi)) in &ri.protocols {
                        protocols.insert(k.clone(), ProtocolRange(*lo, *hi));
                    }
                } else {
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
                }
                let activation_epoch = match cid {
                    ComponentId::Shell => Some(
                        info.as_ref()
                            .and_then(|i| i.activation_epoch)
                            .unwrap_or(SHELL_ACTIVATION_EPOCH),
                    ),
                    _ => None,
                };
                let (handoff_read, handoff_write) = match cid {
                    ComponentId::UiWorker => (
                        info.as_ref()
                            .and_then(|i| i.handoff_read)
                            .map(|(a, b)| ProtocolRange(a, b))
                            .or(Some(ProtocolRange(1, 1))),
                        info.as_ref()
                            .and_then(|i| i.handoff_write)
                            .or(Some(HANDOFF_ENVELOPE_SCHEMA_VERSION)),
                    ),
                    ComponentId::Muxd => (
                        info.as_ref()
                            .and_then(|i| i.handoff_read)
                            .map(|(a, b)| ProtocolRange(a, b))
                            .or(Some(ProtocolRange(1, 1))),
                        info.as_ref().and_then(|i| i.handoff_write).or(Some(1)),
                    ),
                    ComponentId::Cored => (
                        info.as_ref()
                            .and_then(|i| i.handoff_read)
                            .map(|(a, b)| ProtocolRange(a, b))
                            .or(Some(ProtocolRange(1, 1))),
                        info.as_ref()
                            .and_then(|i| i.handoff_write)
                            .or(Some(CORED_HANDOFF_SCHEMA_VERSION)),
                    ),
                    _ => (None, None),
                };
                let (db_read, db_write) = match cid {
                    ComponentId::Muxd => (
                        info.as_ref()
                            .and_then(|i| i.handoff_read)
                            .map(|(a, b)| ProtocolRange(a, b))
                            .or(Some(ProtocolRange(1, 1))),
                        info.as_ref().and_then(|i| i.handoff_write).or(Some(1)),
                    ),
                    ComponentId::Cored => (
                        info.as_ref()
                            .and_then(|i| i.db_read)
                            .map(|(a, b)| ProtocolRange(a, b))
                            .or(Some(ProtocolRange(1, 1))),
                        info.as_ref().and_then(|i| i.db_write).or(Some(1)),
                    ),
                    _ => (None, None),
                };

                components.push(ComponentSpec {
                    id: cid,
                    path: rel.to_string(),
                    sha256: sha,
                    size: meta.len(),
                    code_id: cid.expected_code_id(&bundle_id),
                    build_id: build_id.clone(),
                    protocols,
                    activation_epoch,
                    handoff_read,
                    handoff_write,
                    db_read,
                    db_write,
                });
            }

            let payload = ReleasePayload {
                schema: UPDATE_ENGINE_SCHEMA_V1,
                product: PRODUCT_NAME.to_string(),
                bundle_id,
                channel,
                platform: "macos".to_string(),
                arch: "arm64".to_string(),
                version,
                build,
                release_tag,
                commit,
                published_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                key_id: key_id.clone(),
                min_macos,
                min_update_engine_schema: UPDATE_ENGINE_SCHEMA_V1,
                apple_team_id,
                archive: ArchiveSpec {
                    format: "dmg".to_string(),
                    asset_name,
                    size: dmg_meta.len(),
                    sha256: dmg_sha256,
                },
                bundle: BundleSpec {
                    name: bundle_name,
                    tree_sha256: seal.tree_sha256,
                    entry_count: seal.entry_count,
                    total_file_bytes: seal.total_file_bytes,
                    components,
                },
            };

            if let Some(unsigned_path) = unsigned_payload_out {
                payload.validate().unwrap_or_else(|e| {
                    eprintln!("validate unsigned release payload failed: {e}");
                    std::process::exit(1);
                });
                let raw_payload = serde_json::to_vec_pretty(&payload).unwrap_or_else(|e| {
                    eprintln!("serialize unsigned release payload failed: {e}");
                    std::process::exit(1);
                });
                snaildock_sys::write_atomic_durable(&unsigned_path, &raw_payload).unwrap_or_else(
                    |e| {
                        eprintln!("write unsigned payload {}: {e}", unsigned_path.display());
                        std::process::exit(1);
                    },
                );
                let release_id = snaildock_update::ReleaseId::from_payload_bytes(&raw_payload);
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "ok": true,
                        "unsigned_payload_path": unsigned_path,
                        "release_id": release_id.to_hex(),
                        "version": payload.version,
                        "build": payload.build,
                        "archive_sha256": payload.archive.sha256,
                        "archive_size": payload.archive.size,
                        "tree_sha256": payload.bundle.tree_sha256,
                    }))
                    .unwrap_or_default()
                );
                std::process::exit(0);
            }

            let pkcs8_bytes = pkcs8_bytes.expect("checked private key bytes");
            let out_path = out_path.expect("checked --out path");
            let (_env, raw_env) =
                sign_release_payload(&pkcs8_bytes, &key_id, &payload).unwrap_or_else(|e| {
                    eprintln!("sign_release_payload failed: {e}");
                    std::process::exit(1);
                });
            // Self-parse check before writing.
            let (_, parsed_payload_bytes) = parse_release_envelope(&raw_env).unwrap_or_else(|e| {
                eprintln!("envelope self-parse failed: {e}");
                std::process::exit(1);
            });
            snaildock_sys::write_atomic_durable(&out_path, &raw_env).unwrap_or_else(|e| {
                eprintln!("write envelope {}: {e}", out_path.display());
                std::process::exit(1);
            });
            let release_id = snaildock_update::ReleaseId::from_payload_bytes(&parsed_payload_bytes);
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "ok": true,
                    "format": ENVELOPE_FORMAT_V1,
                    "envelope_path": out_path,
                    "release_id": release_id.to_hex(),
                    "version": payload.version,
                    "build": payload.build,
                    "archive_sha256": payload.archive.sha256,
                    "archive_size": payload.archive.size,
                    "tree_sha256": payload.bundle.tree_sha256,
                }))
                .unwrap_or_default()
            );
            std::process::exit(0);
        }
        _ => {
            eprintln!(
                "usage: snaildock release <keygen|init-local-trust|init-dev-trust|pack-envelope> [options]"
            );
            std::process::exit(1);
        }
    }
}

/// Deterministic Shell source fingerprint marker embedded into the Tier 1 Shell binary so the
/// update planner can distinguish genuine Shell code changes from UI/Worker/build/codesign churn
/// without altering the signed `ReleasePayload` JSON schema.
#[used]
pub static SHELL_CODE_FP_MARKER: &str =
    concat!("@@SNAILDOCK_SHELL_CODE_FP_V1:", env!("SNAILDOCK_SHELL_CODE_FP"), "@@");

fn main() {
    let _ = std::hint::black_box(SHELL_CODE_FP_MARKER);
    let argv0 = std::env::args().next().unwrap_or_default();
    let invoked_as_ui_worker = Path::new(&argv0)
        .file_name()
        .and_then(|n| n.to_str())
        == Some("snaildock-ui-worker");
    let args: Vec<String> = std::env::args().skip(1).collect();
    if !invoked_as_ui_worker
        && std::env::var("SNAILDOCK_ISOLATED_HEADLESS_WORKER").as_deref() == Ok("1")
        && (has_flag(&args, "--surface-socket") || std::env::var_os("SNAILDOCK_SURFACE_SOCK").is_some())
    {
        let sock = flag_val(&args, "--surface-socket")
            .or_else(|| std::env::var("SNAILDOCK_SURFACE_SOCK").ok())
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                eprintln!("missing --surface-socket or SNAILDOCK_SURFACE_SOCK");
                std::process::exit(2);
            });
        let ver = flag_val(&args, "--version")
            .unwrap_or_else(|| snaildock_domain::effective_release_version().to_string());
        if let Err(e) = snaildock_shell::run_isolated_headless_worker_from_env(&sock, &ver) {
            eprintln!("isolated headless ui_worker failed: {e:#}");
            std::process::exit(1);
        }
        return;
    }
    if invoked_as_ui_worker {
        match args.first().map(String::as_str) {
            Some("--version" | "-V") => {
                println!(
                    "snaildock-ui-worker {}",
                    snaildock_domain::effective_release_version()
                );
                return;
            }
            Some("--release-info") => {
                let mut info = build_component_release_info(
                    "ui_worker",
                    &[
                        (
                            "surface",
                            (HOST_SURFACE_PROTOCOL_VERSION, HOST_SURFACE_PROTOCOL_VERSION),
                        ),
                        ("mux", (1, 1)),
                        ("cored", (snaildock_domain::CORED_PROTOCOL_VERSION, snaildock_domain::CORED_PROTOCOL_VERSION)),
                    ],
                    None,
                    Some((HANDOFF_ENVELOPE_SCHEMA_VERSION, HANDOFF_ENVELOPE_SCHEMA_VERSION)),
                    Some(HANDOFF_ENVELOPE_SCHEMA_VERSION),
                    None,
                    None,
                );
                if let Some(app_bundle) = snaildock_platform::current_app_bundle_path() {
                    if let Some(v) = snaildock_sys::read_app_bundle_version(&app_bundle) {
                        info.version = v;
                    }
                    if let Some(b) = snaildock_sys::read_app_bundle_build(&app_bundle) {
                        info.build = b;
                    }
                }
                println!("{}", serde_json::to_string(&info).unwrap_or_default());
                return;
            }
            _ => {
                if std::env::var("SNAILDOCK_ISOLATED_HEADLESS_WORKER").as_deref() == Ok("1") {
                    let sock = flag_val(&args, "--surface-socket")
                        .or_else(|| std::env::var("SNAILDOCK_SURFACE_SOCK").ok())
                        .map(PathBuf::from)
                        .unwrap_or_else(|| {
                            eprintln!("missing --surface-socket or SNAILDOCK_SURFACE_SOCK");
                            std::process::exit(2);
                        });
                    let ver = flag_val(&args, "--version").unwrap_or_else(|| {
                        snaildock_domain::effective_release_version().to_string()
                    });
                    if let Err(e) =
                        snaildock_shell::run_isolated_headless_worker_from_env(&sock, &ver)
                    {
                        eprintln!("isolated headless ui_worker failed: {e:#}");
                        std::process::exit(1);
                    }
                    return;
                }
            }
        }
    }
    match args.first().map(String::as_str) {
        Some("--version" | "-V") => {
            return println!("SnailDock {}", snaildock_domain::effective_release_version())
        }
        Some("--help" | "-h") => {
            return println!(
                "SnailDock {} — Dock Every AI. Own Your Shell.\n\
                 \n\
                 Update Commands:\n\
                 \x20 snaildock update check [--json]\n\
                 \x20 snaildock update prepare [--json]\n\
                 \x20 snaildock update import-local <dmg> <release-envelope> [--stage-only] [--relaunch-app] [--wait] [--wait-timeout-secs <N>] [--json]\n\
                 \x20 snaildock update apply [--tx-id <tx-id>] [--relaunch-app] [--wait] [--wait-timeout-secs <N>] [--json]\n\
                 \x20 snaildock update status [--json]            (reports live-not-probed when App is offline)\n\
                 \x20 snaildock update retry <tx-id> [--wait] [--wait-timeout-secs <N>] [--json]\n\
                 \x20 snaildock update cancel [<tx-id>] [--json]\n\
                 \x20 snaildock update relaunch-app [--silent] [--wait] [--wait-timeout-secs <N>] [--json]\n\
                 \x20 snaildock update doctor [--json]            (read-only, credentials/nonces redacted)\n\
                 \x20 snaildock update verify-local <dmg> <release-envelope> [--json]\n\
                 \x20 snaildock reload-ui [--tx-id <tx-id>] [--wait] [--wait-timeout-secs <N>] [--json]\n\
                 \n\
                 Exit Codes (update / reload-ui):\n\
                 \x20 0  Requested scope verified complete (FullyApplied, or Ready with --stage-only)\n\
                 \x20 2  Accepted / safely pending (WaitingSafe, RuntimeCommitted, PartialCompatible, AwaitingShellRestart, or --wait timeout; preserves tx_id)\n\
                 \x20 1  Failed, rejected, transport error without ACK, or RecoveryRequired\n\
                 \n\
                 Release Packaging Helpers:\n\
                 \x20 snaildock release keygen\n\
                 \x20 snaildock release init-local-trust --data-dir <DIR> [--team-id <TEAM>] [--target-app <APP>] [--notarize]\n\
                 \x20 snaildock release init-dev-trust --data-dir <DIR> [--bundle-id <ID>] [--team-id <TEAM>] [--allow-adhoc-dev]\n\
                 \x20 snaildock release pack-envelope --dmg <DMG> --app <APP> --out <JSON> ...\n\
                 \n\
                 Diagnostics:\n\
                 \x20 snaildock --release-info\n\
                 \x20 snaildock --direct                     Run unified single-process GPUI mode",
                env!("CARGO_PKG_VERSION")
            )
        }
        Some("--release-info") => {
            let mut info = build_component_release_info(
                "shell",
                &[
                    (
                        "surface",
                        (HOST_SURFACE_PROTOCOL_VERSION, HOST_SURFACE_PROTOCOL_VERSION),
                    ),
                    ("control", (1, 1)),
                ],
                Some(SHELL_ACTIVATION_EPOCH),
                None,
                None,
                None,
                None,
            );
            if let Some(app_bundle) = snaildock_platform::current_app_bundle_path() {
                if let Some(v) = snaildock_sys::read_app_bundle_version(&app_bundle) {
                    info.version = v;
                }
                if let Some(b) = snaildock_sys::read_app_bundle_build(&app_bundle) {
                    info.build = b;
                }
            }
            println!(
                "{}",
                serde_json::to_string(&info).unwrap_or_else(|_| "{}".into())
            );
            return;
        }
        Some("--shell-self-check") => {
            return println!(
                "{{\"ok\":true,\"shell_version\":\"{}\",\"shell_abi_version\":{},\"shell_activation_epoch\":{},\"protocol_version\":{},\"bundle_id\":\"{}\"}}",
                env!("CARGO_PKG_VERSION"),
                SHELL_ABI_VERSION,
                SHELL_ACTIVATION_EPOCH,
                HOST_SURFACE_PROTOCOL_VERSION,
                STABLE_BUNDLE_ID
            );
        }
        Some("update") => {
            run_update_subcommand(&args[1..]);
        }
        Some("reload-ui") => {
            let as_json = has_flag(&args, "--json");
            let wait = has_flag(&args, "--wait");
            let timeout = flag_val(&args, "--wait-timeout-secs")
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(if wait { 60 } else { 30 });
            let sock = control_socket_from_args(&args);
            send_ctl_or_print(
                &sock,
                &ShellControlRequest::ReloadUi {
                    tx_id: flag_val(&args, "--tx-id"),
                },
                timeout,
                as_json,
                snaildock_shell::CliUpdateCommandKind::ReloadUi,
            );
        }
        Some("release") => {
            run_release_subcommand(&args[1..]);
        }
        _ => {}
    }

    if args.iter().any(|a| a == "--standby-relay") {
        if let Err(e) = unified_host::run_standby_relay_candidate() {
            eprintln!("[snaildock] standby relay candidate failed ({e:#})");
            std::process::exit(1);
        }
        return;
    }

    if let Err(e) = unified_host::run_unified_app_host() {
        eprintln!("[snaildock] unified GPUI app host failed ({e:#})");
        std::process::exit(1);
    }
}
