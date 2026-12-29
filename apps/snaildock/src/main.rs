use snaildock::{
    execute_startup_recovery, exit_code_for_command_snapshot,
    format_shell_control_response_json, resolve_trust_root_for_data_dir,
    run_standby_relay_candidate, run_unified_app_host, send_shell_control_request,
    send_shell_control_request_classified, wait_for_tx_terminal, CliUpdateCommandKind,
    ShellControlError,
};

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
    CTL_PROTOCOL_VERSION, HANDOFF_ENVELOPE_SCHEMA_VERSION,
};
use snaildock_sys::{app_data_dir, shell_control_socket_path};
use snaildock_terminal::MUX_PROTOCOL_VERSION;
use snaildock_update::{
    compute_bundle_tree_seal, encode_hex_lower, execute_install_request, generate_ed25519_keypair,
    has_verified_boot_receipt, init_or_load_dev_trust_profile, init_or_load_local_trust_profile,
    parse_release_envelope, read_bundle_plist_meta, sha256_file_hex, sign_release_payload,
    AppleSignaturePolicy, ArchiveSpec, AttemptRow, AttemptStatus, BundleSpec, Cancellation,
    ComponentId, ComponentSpec, ErrorStage, GitHubReleaseSource, InstallRequest, LocalFileSource,
    MacOsBundleAdapter, ProtocolRange, ReleaseChannel, ReleasePayload, ReqwestTransport,
    TokenProvider, TrustRoot, UpdateEngine, UpdateError, UpdateErrorCode, UpdateProxy,
    ENVELOPE_FORMAT_V2, PRODUCT_NAME, UPDATE_ENGINE_SCHEMA_V2,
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

fn validate_subcommand_args(
    cmd_label: &str,
    usage: &str,
    raw_args: &[String],
    bool_flags: &[&str],
    val_flags: &[&str],
    min_pos: usize,
    max_pos: usize,
) -> Vec<String> {
    let mut pos = Vec::new();
    let mut i = 0usize;
    while i < raw_args.len() {
        let tok = raw_args[i].as_str();
        if tok == "--help" || tok == "-h" {
            println!("usage: {usage}");
            std::process::exit(0);
        }
        if tok.starts_with('-') {
            if bool_flags.contains(&tok) {
                i += 1;
                continue;
            }
            if val_flags.contains(&tok) {
                let Some(val) = raw_args.get(i + 1) else {
                    eprintln!("error: option '{tok}' requires a value for '{cmd_label}'\nusage: {usage}");
                    std::process::exit(1);
                };
                if val.trim().is_empty() || val.starts_with("--") {
                    eprintln!("error: option '{tok}' requires a valid value for '{cmd_label}'\nusage: {usage}");
                    std::process::exit(1);
                }
                i += 2;
                continue;
            }
            eprintln!("error: unknown option '{tok}' for '{cmd_label}'\nusage: {usage}");
            std::process::exit(1);
        }
        pos.push(raw_args[i].clone());
        i += 1;
    }
    if pos.len() < min_pos || pos.len() > max_pos {
        eprintln!(
            "error: invalid positional arguments for '{cmd_label}' (got {}, expected {}..={})\nusage: {usage}",
            pos.len(),
            min_pos,
            max_pos
        );
        std::process::exit(1);
    }
    pos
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

fn exit_code_for_snapshot(snap: &UpdateSnapshotDto, cmd: CliUpdateCommandKind) -> i32 {
    exit_code_for_command_snapshot(snap, cmd)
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
    cmd: CliUpdateCommandKind,
) -> ! {
    match send_shell_control_request_classified(sock, req, Duration::from_secs(timeout_secs)) {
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
            let exit_code = if matches!(e, ShellControlError::Timeout(_)) {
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
    wait_for_tx_terminal(sock, initial, timeout, stage_only)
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

struct OfflineGitHubTokenProvider {
    allow_gh_cli: bool,
}

impl TokenProvider for OfflineGitHubTokenProvider {
    fn github_token(&self) -> Option<String> {
        for key in ["SNAILDOCK_GITHUB_TOKEN", "GH_TOKEN", "GITHUB_TOKEN"] {
            if let Ok(v) = std::env::var(key) {
                let t = v.trim();
                if !t.is_empty() {
                    return Some(t.to_string());
                }
            }
        }
        if !self.allow_gh_cli {
            return None;
        }
        Command::new("gh")
            .args(["auth", "token"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }
}

fn build_offline_remote_source(trust: &TrustRoot) -> Result<GitHubReleaseSource, UpdateError> {
    let api_override = std::env::var("SNAILDOCK_RELEASE_API_BASE")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let allow_loopback = api_override.as_deref().is_some_and(|u| {
        u.starts_with("http://127.0.0.1:") || u.starts_with("http://localhost:")
    });
    let transport = Arc::new(
        ReqwestTransport::new(UpdateProxy::System).with_loopback_http_for_tests(allow_loopback),
    );
    let tokens = Arc::new(OfflineGitHubTokenProvider {
        allow_gh_cli: !allow_loopback,
    });
    let mut gh = GitHubReleaseSource::new(trust.github_repo.clone(), transport, tokens)?;
    if let Some(api) = api_override {
        gh = gh.with_api_base_for_tests(api);
    }
    Ok(gh)
}

fn open_offline_locked_engine(
    data_dir: &Path,
) -> (UpdateEngine, snaildock_update::EngineOwnerLock) {
    let trust = match resolve_trust_root_for_data_dir(data_dir) {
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
    if let Some(reason) = execute_startup_recovery(&engine) {
        eprintln!("startup recovery requires manual attention: {reason}");
        std::process::exit(1);
    }
    (engine, owner_lock)
}

fn run_offline_remote_check(data_dir: &Path, as_json: bool) -> ! {
    let (engine, _owner_lock) = open_offline_locked_engine(data_dir);
    let source = match build_offline_remote_source(engine.trust()) {
        Ok(s) => s,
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
                eprintln!("update check source error: {e}");
            }
            std::process::exit(1);
        }
    };
    let tx_id = format!("chk-{}", uuid::Uuid::new_v4());
    let cancel = Cancellation::new();
    let cand = match engine.discover(&source, &cancel) {
        Ok(c) => c,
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
                eprintln!("update check failed: {e}");
            }
            std::process::exit(1);
        }
    };
    let now = chrono::Utc::now().timestamp();
    let _ = engine.journal().save_attempt(&AttemptRow {
        tx_id: tx_id.clone(),
        target_release_id: cand.as_ref().map(|c| c.release_id),
        source_runtime_set_id: None,
        operation: UpdateOperation::Check,
        phase: UpdatePhase::Idle,
        status: AttemptStatus::Completed,
        retry_after: None,
        created_at: now,
        updated_at: now,
        error_code: None,
        error_context: None,
        cleanup_pending: false,
    });
    let mut snap = engine
        .snapshot_from_journal(0, false)
        .unwrap_or_else(|_| UpdateSnapshotDto::default());
    snap.schema_version = UPDATE_ENGINE_SCHEMA_V2;
    snap.live_probed = false;
    snap.tx_id = Some(tx_id);
    snap.operation = Some(UpdateOperation::Check);
    if let Some(c) = cand {
        let sum = ReleaseSummaryDto {
            release_id: c.release_id.to_hex(),
            channel: c.payload().channel.as_str().to_string(),
            version: c.payload().version.clone(),
            build: c.payload().build,
            release_tag: c.payload().release_tag.clone(),
            published_at: Some(c.payload().published_at.clone()),
            archive_size: Some(c.payload().archive.size),
        };
        snap.available_release = Some(sum.clone());
        if engine.open_verified(c.release_id).is_ok() {
            snap.staged_release = Some(sum);
            snap.phase = UpdatePhase::Ready;
            snap.result = "ready".into();
        } else {
            snap.phase = UpdatePhase::Idle;
            snap.result = "available".into();
        }
    } else {
        snap.phase = UpdatePhase::Idle;
        snap.result = "already_latest".into();
    }
    print_snapshot(&snap, as_json);
    std::process::exit(0);
}

fn run_offline_remote_prepare(data_dir: &Path, as_json: bool) -> ! {
    let (engine, _owner_lock) = open_offline_locked_engine(data_dir);
    let source = match build_offline_remote_source(engine.trust()) {
        Ok(s) => s,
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
                eprintln!("update prepare source error: {e}");
            }
            std::process::exit(1);
        }
    };
    let tx_id = format!("prep-{}", uuid::Uuid::new_v4());
    let cancel = Cancellation::new();
    let Some(cand) = (match engine.discover(&source, &cancel) {
        Ok(c) => c,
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
                eprintln!("update prepare discovery failed: {e}");
            }
            std::process::exit(1);
        }
    }) else {
        let mut snap = engine
            .snapshot_from_journal(0, false)
            .unwrap_or_else(|_| UpdateSnapshotDto::default());
        snap.schema_version = UPDATE_ENGINE_SCHEMA_V2;
        snap.live_probed = false;
        snap.tx_id = Some(tx_id);
        snap.operation = Some(UpdateOperation::Prepare);
        snap.phase = UpdatePhase::Idle;
        snap.result = "already_latest".into();
        print_snapshot(&snap, as_json);
        std::process::exit(0);
    };
    let verified = match engine.prepare(&source, &cand, &tx_id, &cancel, |_| {}) {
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
                eprintln!("update prepare failed: {e}");
            }
            std::process::exit(1);
        }
    };
    if let Ok(mut dep) = engine.journal().load_deployment() {
        dep.desired_release_id = Some(verified.id());
        let _ = engine.journal().save_deployment(&dep);
    }
    let now = chrono::Utc::now().timestamp();
    let _ = engine.journal().save_attempt(&AttemptRow {
        tx_id: tx_id.clone(),
        target_release_id: Some(verified.id()),
        source_runtime_set_id: None,
        operation: UpdateOperation::Prepare,
        phase: UpdatePhase::Ready,
        status: AttemptStatus::Completed,
        retry_after: None,
        created_at: now,
        updated_at: now,
        error_code: None,
        error_context: None,
        cleanup_pending: false,
    });
    let sum = ReleaseSummaryDto {
        release_id: verified.id().to_hex(),
        channel: verified.payload().channel.as_str().to_string(),
        version: verified.payload().version.clone(),
        build: verified.payload().build,
        release_tag: verified.payload().release_tag.clone(),
        published_at: Some(verified.payload().published_at.clone()),
        archive_size: Some(verified.payload().archive.size),
    };
    let mut snap = engine
        .snapshot_from_journal(0, false)
        .unwrap_or_else(|_| UpdateSnapshotDto::default());
    snap.schema_version = UPDATE_ENGINE_SCHEMA_V2;
    snap.live_probed = false;
    snap.tx_id = Some(tx_id);
    snap.operation = Some(UpdateOperation::Prepare);
    snap.phase = UpdatePhase::Ready;
    snap.result = "ready".into();
    snap.available_release = Some(sum.clone());
    snap.staged_release = Some(sum.clone());
    snap.desired_release = Some(sum);
    print_snapshot(&snap, as_json);
    std::process::exit(0);
}

fn run_offline_apply(
    data_dir: &Path,
    sock: &Path,
    tx_id_opt: Option<&str>,
    no_launch: bool,
    wait: bool,
    wait_timeout_secs: u64,
    as_json: bool,
) -> ! {
    let (engine, owner_lock) = open_offline_locked_engine(data_dir);
    let target_rid = if let Some(explicit_tx) = tx_id_opt.map(str::trim).filter(|s| !s.is_empty())
    {
        match engine.journal().load_attempt(explicit_tx) {
            Ok(Some(row)) => match row.target_release_id {
                Some(rid) => rid,
                None => {
                    eprintln!("error: tx_id '{explicit_tx}' has no bound target release");
                    std::process::exit(1);
                }
            },
            Ok(None) => {
                eprintln!("error: unknown tx_id '{explicit_tx}'");
                std::process::exit(1);
            }
            Err(e) => {
                eprintln!("error loading tx_id '{explicit_tx}': {e}");
                std::process::exit(1);
            }
        }
    } else {
        match engine
            .journal()
            .load_deployment()
            .ok()
            .and_then(|d| d.desired_release_id)
        {
            Some(rid) => rid,
            None => {
                let err = UpdateError::new(
                    ErrorStage::Plan,
                    UpdateErrorCode::NotFound,
                    "no verified staged release available to apply",
                );
                if as_json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "ok": false,
                            "error": error_to_dto(&err)
                        }))
                        .unwrap_or_default()
                    );
                } else {
                    eprintln!("{err}");
                }
                std::process::exit(1);
            }
        }
    };
    let verified = match engine.open_verified(target_rid) {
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
                eprintln!("failed to open verified target release: {e}");
            }
            std::process::exit(1);
        }
    };
    let target_app = resolve_trusted_bootstrap_target_app(
        data_dir,
        engine.trust(),
        &verified.payload().bundle.name,
    );
    if let Some(parent) = target_app.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let existing_tree = target_app
        .is_dir()
        .then(|| compute_bundle_tree_seal(&target_app).ok().map(|s| s.tree_sha256))
        .flatten();
    let tx_id = tx_id_opt
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("apply-{}", uuid::Uuid::new_v4()));
    let now = chrono::Utc::now().timestamp();
    let boot_nonce = uuid::Uuid::new_v4().to_string();
    let req = InstallRequest {
        tx_id: tx_id.clone(),
        nonce: boot_nonce.clone(),
        verified_release_id: verified.id(),
        expected_target_tree_sha256: existing_tree,
        expected_new_tree_sha256: Some(verified.payload().bundle.tree_sha256.clone()),
        recorded_target_path: target_app.clone(),
        channel: engine.trust().channel,
        await_boot_receipt: true,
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
                eprintln!("offline apply install failed: {e}");
            }
            std::process::exit(1);
        }
    };
    if let Ok(mut dep) = engine.journal().load_deployment() {
        dep.desired_release_id = Some(verified.id());
        let _ = engine.journal().save_deployment(&dep);
    }
    drop(owner_lock);

    let rel_summary = ReleaseSummaryDto {
        release_id: verified.id().to_hex(),
        channel: verified.payload().channel.as_str().to_string(),
        version: verified.payload().version.clone(),
        build: verified.payload().build,
        release_tag: verified.payload().release_tag.clone(),
        published_at: Some(verified.payload().published_at.clone()),
        archive_size: Some(verified.payload().archive.size),
    };
    if no_launch {
        let mut snap = engine
            .snapshot_from_journal(0, false)
            .unwrap_or_else(|_| UpdateSnapshotDto::default());
        snap.schema_version = UPDATE_ENGINE_SCHEMA_V2;
        snap.live_probed = false;
        snap.tx_id = Some(tx_id);
        snap.operation = Some(UpdateOperation::Apply);
        snap.phase = UpdatePhase::AwaitingShellRestart;
        snap.result = "installed_awaiting_relaunch".into();
        snap.shell_restart_required = true;
        snap.installed_release = Some(rel_summary.clone());
        snap.desired_release = Some(rel_summary);
        snap.next_action = "relaunch_app".into();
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
                let mut out = send_shell_control_request(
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
                out.operation = Some(UpdateOperation::Apply);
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
    snap.schema_version = UPDATE_ENGINE_SCHEMA_V2;
    snap.live_probed = false;
    snap.tx_id = Some(tx_id);
    snap.operation = Some(UpdateOperation::Apply);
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
    let trust = match resolve_trust_root_for_data_dir(data_dir) {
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
    if let Some(reason) = execute_startup_recovery(&engine) {
        eprintln!("startup recovery requires manual attention: {reason}");
        std::process::exit(1);
    }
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
        snap.schema_version = UPDATE_ENGINE_SCHEMA_V2;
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
    let existing_tree = target_app
        .is_dir()
        .then(|| compute_bundle_tree_seal(&target_app).ok().map(|s| s.tree_sha256))
        .flatten();
    let now = chrono::Utc::now().timestamp();
    let boot_nonce = uuid::Uuid::new_v4().to_string();
    let req = InstallRequest {
        tx_id: tx_id.clone(),
        nonce: boot_nonce.clone(),
        verified_release_id: verified.id(),
        expected_target_tree_sha256: existing_tree,
        expected_new_tree_sha256: Some(verified.payload().bundle.tree_sha256.clone()),
        recorded_target_path: target_app.clone(),
        channel: engine.trust().channel,
        await_boot_receipt: true,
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
    drop(owner_lock);

    if no_launch {
        let mut snap = engine
            .snapshot_from_journal(0, false)
            .unwrap_or_else(|_| UpdateSnapshotDto::default());
        snap.schema_version = UPDATE_ENGINE_SCHEMA_V2;
        snap.live_probed = false;
        snap.tx_id = Some(tx_id);
        snap.operation = Some(UpdateOperation::ImportLocal);
        snap.phase = UpdatePhase::AwaitingShellRestart;
        snap.result = "installed_awaiting_relaunch".into();
        snap.shell_restart_required = true;
        snap.installed_release = Some(rel_summary.clone());
        snap.desired_release = Some(rel_summary);
        snap.next_action = "relaunch_app".into();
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
                let mut out = send_shell_control_request(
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
    snap.schema_version = UPDATE_ENGINE_SCHEMA_V2;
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
    const COMMON_VAL_FLAGS: &[&str] = &["--data-dir", "--shell-ctl-socket", "--wait-timeout-secs"];
    let Some(sub) = args.first().map(String::as_str) else {
        eprintln!(
            "usage: snaildock update <check|prepare|import-local|apply|status|retry|cancel|relaunch-app|rollback|doctor|verify-local> [options]"
        );
        std::process::exit(1);
    };
    let tail = &args[1..];
    let as_json = has_flag(tail, "--json");
    let wait = has_flag(tail, "--wait");
    let wait_timeout_secs = match flag_val(tail, "--wait-timeout-secs") {
        Some(s) => match s.parse::<u64>() {
            Ok(n) if n > 0 => n,
            _ => {
                eprintln!("error: invalid --wait-timeout-secs '{s}' (expected positive integer)");
                std::process::exit(1);
            }
        },
        None => 120,
    };
    let sock = control_socket_from_args(tail);
    let data_dir = data_dir_from_args(tail);

    match sub {
        "check" => {
            validate_subcommand_args(
                "update check",
                "snaildock update check [--json]",
                tail,
                &["--json"],
                &["--data-dir", "--shell-ctl-socket"],
                0,
                0,
            );
            match send_shell_control_request_classified(
                &sock,
                &ShellControlRequest::UpdateCheck,
                Duration::from_secs(30),
            ) {
                Ok(ShellControlResponse::Snapshot { snapshot }) => {
                    print_snapshot(&snapshot, as_json);
                    std::process::exit(exit_code_for_snapshot(&snapshot, CliUpdateCommandKind::Check));
                }
                Ok(other) => {
                    println!("{}", format_shell_control_response_json(&other));
                    std::process::exit(1);
                }
                Err(ShellControlError::NoOnlineOwner(_)) => {
                    run_offline_remote_check(&data_dir, as_json);
                }
                Err(e) => {
                    let exit_code = if matches!(e, ShellControlError::Timeout(_)) { 2 } else { 1 };
                    eprintln!("update check control socket error ({}): {e}", sock.display());
                    std::process::exit(exit_code);
                }
            }
        }
        "prepare" => {
            validate_subcommand_args(
                "update prepare",
                "snaildock update prepare [--wait] [--wait-timeout-secs <N>] [--json]",
                tail,
                &["--json", "--wait"],
                COMMON_VAL_FLAGS,
                0,
                0,
            );
            match send_shell_control_request_classified(
                &sock,
                &ShellControlRequest::UpdatePrepare,
                Duration::from_secs(if wait { wait_timeout_secs } else { 60 }),
            ) {
                Ok(ShellControlResponse::Snapshot { snapshot }) => {
                    let final_snap = if wait && snapshot.phase.is_busy() {
                        wait_for_shell_terminal(
                            &sock,
                            snapshot,
                            Duration::from_secs(wait_timeout_secs),
                            true,
                        )
                    } else {
                        snapshot
                    };
                    print_snapshot(&final_snap, as_json);
                    std::process::exit(exit_code_for_snapshot(
                        &final_snap,
                        CliUpdateCommandKind::Prepare,
                    ));
                }
                Ok(other) => {
                    println!("{}", format_shell_control_response_json(&other));
                    std::process::exit(1);
                }
                Err(ShellControlError::NoOnlineOwner(_)) => {
                    run_offline_remote_prepare(&data_dir, as_json);
                }
                Err(e) => {
                    let exit_code = if matches!(e, ShellControlError::Timeout(_)) { 2 } else { 1 };
                    eprintln!("update prepare control socket error ({}): {e}", sock.display());
                    std::process::exit(exit_code);
                }
            }
        }
        "import-local" => {
            let pos = validate_subcommand_args(
                "update import-local",
                "snaildock update import-local <dmg> <release-envelope> [--stage-only] [--relaunch-app] [--no-launch] [--wait] [--wait-timeout-secs <N>] [--json]",
                tail,
                &["--stage-only", "--relaunch-app", "--no-launch", "--wait", "--json"],
                COMMON_VAL_FLAGS,
                2,
                2,
            );
            let dmg = fs::canonicalize(&pos[0]).unwrap_or_else(|_| PathBuf::from(&pos[0]));
            let env_path = fs::canonicalize(&pos[1]).unwrap_or_else(|_| PathBuf::from(&pos[1]));
            let stage_only = has_flag(tail, "--stage-only");
            let no_launch = has_flag(tail, "--no-launch");
            let explicit_shell_restart = has_flag(tail, "--relaunch-app");

            let req = ShellControlRequest::UpdateImportLocal {
                dmg_path: dmg.to_string_lossy().into_owned(),
                envelope_path: env_path.to_string_lossy().into_owned(),
                stage_only,
                explicit_shell_restart,
            };
            match send_shell_control_request_classified(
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
                        CliUpdateCommandKind::ImportLocal { stage_only },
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
                Err(ShellControlError::NoOnlineOwner(_)) => {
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
                Err(ShellControlError::Timeout(msg)) => {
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
                        eprintln!(
                            "control socket timed out waiting for App (background task may still be running): {msg}"
                        );
                    }
                    std::process::exit(2);
                }
                Err(err) => {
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
                        eprintln!(
                            "import-local control socket error (refusing offline bootstrap): {err}"
                        );
                    }
                    std::process::exit(1);
                }
            }
        }
        "apply" => {
            validate_subcommand_args(
                "update apply",
                "snaildock update apply [--tx-id <tx-id>] [--relaunch-app] [--no-launch] [--wait] [--wait-timeout-secs <N>] [--json]",
                tail,
                &["--relaunch-app", "--no-launch", "--wait", "--json"],
                &["--tx-id", "--data-dir", "--shell-ctl-socket", "--wait-timeout-secs"],
                0,
                0,
            );
            let explicit_shell_restart = has_flag(tail, "--relaunch-app");
            let no_launch = has_flag(tail, "--no-launch");
            let tx_id = flag_val(tail, "--tx-id");
            let req = ShellControlRequest::UpdateApply {
                tx_id: tx_id.clone(),
                explicit_shell_restart,
            };
            match send_shell_control_request_classified(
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
                        CliUpdateCommandKind::Apply,
                    ));
                }
                Ok(other) => {
                    println!("{}", format_shell_control_response_json(&other));
                    std::process::exit(1);
                }
                Err(ShellControlError::NoOnlineOwner(_)) => {
                    run_offline_apply(
                        &data_dir,
                        &sock,
                        tx_id.as_deref(),
                        no_launch,
                        wait,
                        wait_timeout_secs,
                        as_json,
                    );
                }
                Err(e) => {
                    let exit_code = if matches!(e, ShellControlError::Timeout(_)) {
                        2
                    } else {
                        1
                    };
                    eprintln!(
                        "update apply failed (App control error at {}): {e}",
                        sock.display()
                    );
                    std::process::exit(exit_code);
                }
            }
        }
        "status" => {
            validate_subcommand_args(
                "update status",
                "snaildock update status [--json]",
                tail,
                &["--json"],
                &["--data-dir", "--shell-ctl-socket"],
                0,
                0,
            );
            if let Ok(ShellControlResponse::Snapshot { snapshot }) = send_shell_control_request(
                &sock,
                &ShellControlRequest::Status,
                Duration::from_secs(5),
            ) {
                print_snapshot(&snapshot, as_json);
                std::process::exit(0);
            }
            let trust = match resolve_trust_root_for_data_dir(&data_dir) {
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
        "retry" => {
            let pos = validate_subcommand_args(
                "update retry",
                "snaildock update retry <tx-id> [--wait] [--wait-timeout-secs <N>] [--json]",
                tail,
                &["--wait", "--json"],
                COMMON_VAL_FLAGS,
                1,
                1,
            );
            let tx_id = pos[0].clone();
            let req = ShellControlRequest::UpdateRetry { tx_id };
            match send_shell_control_request_classified(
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
                        CliUpdateCommandKind::Retry,
                    ));
                }
                Ok(other) => {
                    println!("{}", format_shell_control_response_json(&other));
                    std::process::exit(1);
                }
                Err(e) => {
                    let exit_code = if matches!(e, ShellControlError::Timeout(_)) {
                        2
                    } else {
                        1
                    };
                    eprintln!("update retry failed: {e}");
                    std::process::exit(exit_code);
                }
            }
        }
        "cancel" => {
            let pos = validate_subcommand_args(
                "update cancel",
                "snaildock update cancel [<tx-id>] [--json]",
                tail,
                &["--json"],
                &["--data-dir", "--shell-ctl-socket"],
                0,
                1,
            );
            let tx_id = pos.into_iter().next();
            send_ctl_or_print(
                &sock,
                &ShellControlRequest::UpdateCancel { tx_id },
                15,
                as_json,
                CliUpdateCommandKind::Cancel,
            );
        }
        "relaunch-app" => {
            validate_subcommand_args(
                "update relaunch-app",
                "snaildock update relaunch-app [--silent] [--wait] [--wait-timeout-secs <N>] [--json]",
                tail,
                &["--silent", "--wait", "--json"],
                COMMON_VAL_FLAGS,
                0,
                0,
            );
            let silent = has_flag(tail, "--silent");
            match send_shell_control_request_classified(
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
                        CliUpdateCommandKind::RelaunchApp,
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
                    let exit_code = if matches!(e, ShellControlError::Timeout(_)) {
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
                        eprintln!("app control request failed ({}): {e}", sock.display());
                    }
                    std::process::exit(exit_code);
                }
            }
        }
        "doctor" => {
            validate_subcommand_args(
                "update doctor",
                "snaildock update doctor [--json]",
                tail,
                &["--json"],
                &["--data-dir", "--shell-ctl-socket"],
                0,
                0,
            );
            if let Ok(ShellControlResponse::Doctor { report }) = send_shell_control_request(
                &sock,
                &ShellControlRequest::UpdateDoctor,
                Duration::from_secs(10),
            ) {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).unwrap_or_else(|_| report.to_string())
                );
                std::process::exit(0);
            }
            let trust = match resolve_trust_root_for_data_dir(&data_dir) {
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
        "verify-local" => {
            let pos = validate_subcommand_args(
                "update verify-local",
                "snaildock update verify-local <dmg> <release-envelope> [--data-dir <dir>] [--json]",
                tail,
                &["--json"],
                &["--data-dir"],
                2,
                2,
            );
            let dmg = Path::new(&pos[0]);
            let env_path = Path::new(&pos[1]);
            let trust = match resolve_trust_root_for_data_dir(&data_dir) {
                Ok(t) => t,
                Err(e) => {
                    eprintln!("failed to resolve trust root: {e:#}");
                    std::process::exit(1);
                }
            };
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
        "rollback" => {
            validate_subcommand_args(
                "update rollback",
                "snaildock update rollback [--tx-id <tx_id>] [--reason <msg>] [--json]",
                tail,
                &["--json"],
                &["--tx-id", "--reason", "--data-dir", "--shell-ctl-socket"],
                0,
                0,
            );
            match send_shell_control_request_classified(
                &sock,
                &ShellControlRequest::Status,
                Duration::from_secs(2),
            ) {
                Ok(_) => {
                    eprintln!("refusing offline rollback while live SnailDock App owner is running on {}", sock.display());
                    std::process::exit(1);
                }
                Err(ShellControlError::NoOnlineOwner(_)) => {}
                Err(e) => {
                    eprintln!("refusing offline rollback due to ambiguous control socket state ({}): {e}", sock.display());
                    std::process::exit(1);
                }
            }
            let (engine, _owner_lock) = open_offline_locked_engine(&data_dir);
            let reason = flag_val(tail, "--reason")
                .unwrap_or_else(|| "manual or boot-failure LKG rollback".into());
            let resolved_tx = match flag_val(tail, "--tx-id") {
                Some(t) if !t.trim().is_empty() => t,
                _ => {
                    let dep = engine.journal().load_deployment().unwrap_or_default();
                    let Some(raw) = dep.pending_install_json else {
                        eprintln!("no pending unconfirmed install available to roll back");
                        std::process::exit(1);
                    };
                    match serde_json::from_str::<snaildock_update::DurableInstallIntent>(&raw) {
                        Ok(intent) => intent.tx_id,
                        Err(e) => {
                            eprintln!("corrupted pending_install_json: {e}");
                            std::process::exit(1);
                        }
                    }
                }
            };
            match snaildock_update::attempt_bounded_rollback_to_backup(
                engine.journal(),
                engine.adapter().as_ref(),
                engine.trust(),
                &resolved_tx,
                &reason,
            ) {
                Ok(restored_path) => {
                    let dep = engine.journal().load_deployment().unwrap_or_default();
                    if as_json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "ok": true,
                                "tx_id": resolved_tx,
                                "rolled_back_to_lkg": true,
                                "restored_path": restored_path,
                                "installed_bundle_identity": dep.installed_bundle_identity,
                            }))
                            .unwrap_or_default()
                        );
                    } else {
                        println!(
                            "ROLLED BACK tx {} -> {}",
                            resolved_tx,
                            restored_path.display()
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
                                "tx_id": resolved_tx,
                                "error": error_to_dto(&e),
                            }))
                            .unwrap_or_default()
                        );
                    } else {
                        eprintln!("rollback failed for tx {}: {e}", resolved_tx);
                    }
                    std::process::exit(1);
                }
            }
        }
        other => {
            eprintln!(
                "error: unknown update subcommand '{other}'\n\
                 usage: snaildock update <check|prepare|import-local|apply|status|retry|cancel|relaunch-app|rollback|doctor|verify-local> [options]"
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

            let mut components = Vec::with_capacity(ComponentId::ALL.len());
            for cid in ComponentId::ALL {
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
                }
                match cid {
                    ComponentId::App => {
                        protocols
                            .entry("control".into())
                            .or_insert(ProtocolRange(1, 1));
                        protocols
                            .entry("mux".into())
                            .or_insert(ProtocolRange(MUX_PROTOCOL_VERSION, MUX_PROTOCOL_VERSION));
                        protocols
                            .entry("hook".into())
                            .or_insert(ProtocolRange(1, 1));
                        protocols
                            .entry("ctl".into())
                            .or_insert(ProtocolRange(CTL_PROTOCOL_VERSION, CTL_PROTOCOL_VERSION));
                    }
                    ComponentId::Muxd => {
                        protocols
                            .entry("mux".into())
                            .or_insert(ProtocolRange(MUX_PROTOCOL_VERSION, MUX_PROTOCOL_VERSION));
                    }
                    ComponentId::Hook => {
                        protocols
                            .entry("hook".into())
                            .or_insert(ProtocolRange(1, 1));
                        protocols
                            .entry("ctl".into())
                            .or_insert(ProtocolRange(CTL_PROTOCOL_VERSION, CTL_PROTOCOL_VERSION));
                    }
                }
                let (handoff_read, handoff_write) = match cid {
                    ComponentId::App => (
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
                    ComponentId::Hook => (None, None),
                };

                components.push(ComponentSpec {
                    id: cid,
                    path: rel.to_string(),
                    sha256: sha,
                    size: meta.len(),
                    code_id: cid.expected_code_id(&bundle_id),
                    build_id: build_id.clone(),
                    protocols,
                    handoff_read,
                    handoff_write,
                });
            }

            let payload = ReleasePayload {
                schema: UPDATE_ENGINE_SCHEMA_V2,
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
                min_update_engine_schema: UPDATE_ENGINE_SCHEMA_V2,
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
                    "format": ENVELOPE_FORMAT_V2,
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

/// Deterministic App functional source fingerprint marker embedded into the `snaildock` Mach-O
/// binary so `plan_activation` distinguishes genuine App code/UI/GPUI/asset changes from
/// build-number/signature-only rebuilds (`B5`).
#[used]
pub static APP_CODE_FP_MARKER: &str =
    concat!("@@SNAILDOCK_APP_CODE_FP_V2:", env!("SNAILDOCK_APP_CODE_FP"), "@@");

fn main() {
    let _ = std::hint::black_box(APP_CODE_FP_MARKER);
    // Strip macOS LaunchServices `-psn_*` argument if launched from Finder/Dock.
    let args: Vec<String> = std::env::args()
        .skip(1)
        .filter(|a| !a.starts_with("-psn_"))
        .collect();

    if args.is_empty() {
        if let Err(e) = run_unified_app_host() {
            eprintln!("[snaildock] unified GPUI app host failed ({e:#})");
            std::process::exit(1);
        }
        return;
    }

    match args[0].as_str() {
        "--version" | "-V" if args.len() == 1 => {
            println!("SnailDock {}", snaildock_domain::effective_release_version());
        }
        "--help" | "-h" if args.len() == 1 => {
            println!(
                "SnailDock {} — Dock Every AI. Own Your Shell.\n\
                 \n\
                 Update Commands:\n\
                 \x20 snaildock update check [--json]\n\
                 \x20 snaildock update prepare [--wait] [--wait-timeout-secs <N>] [--json]\n\
                 \x20 snaildock update import-local <dmg> <release-envelope> [--stage-only] [--relaunch-app] [--wait] [--wait-timeout-secs <N>] [--json]\n\
                 \x20 snaildock update apply [--tx-id <tx-id>] [--relaunch-app] [--wait] [--wait-timeout-secs <N>] [--json]\n\
                 \x20 snaildock update status [--json]            (reports live-not-probed when App is offline)\n\
                 \x20 snaildock update retry <tx-id> [--wait] [--wait-timeout-secs <N>] [--json]\n\
                 \x20 snaildock update cancel [<tx-id>] [--json]\n\
                 \x20 snaildock update relaunch-app [--silent] [--wait] [--wait-timeout-secs <N>] [--json]\n\
                 \x20 snaildock update doctor [--json]            (read-only, credentials/nonces redacted)\n\
                 \x20 snaildock update verify-local <dmg> <release-envelope> [--json]\n\
                 \n\
                 Exit Codes (update):\n\
                 \x20 0  Requested scope verified complete (FullyApplied, or Ready with --stage-only)\n\
                 \x20 2  Accepted / safely pending (WaitingSafe, Installing, or --wait timeout; preserves tx_id)\n\
                 \x20 1  Failed, rejected, unknown argument, transport error without ACK, or RecoveryRequired\n\
                 \n\
                 Release Packaging Helpers:\n\
                 \x20 snaildock release keygen\n\
                 \x20 snaildock release init-local-trust --data-dir <DIR> [--team-id <TEAM>] [--target-app <APP>] [--notarize]\n\
                 \x20 snaildock release init-dev-trust --data-dir <DIR> [--bundle-id <ID>] [--team-id <TEAM>] [--allow-adhoc-dev]\n\
                 \x20 snaildock release pack-envelope --dmg <DMG> --app <APP> --out <JSON> ...\n\
                 \n\
                 Diagnostics:\n\
                 \x20 snaildock --release-info",
                env!("CARGO_PKG_VERSION")
            );
        }
        "--release-info" if args.len() == 1 => {
            let mut info = build_component_release_info(
                "app",
                &[
                    ("control", (1, 1)),
                    ("mux", (MUX_PROTOCOL_VERSION, MUX_PROTOCOL_VERSION)),
                    ("hook", (1, 1)),
                    ("ctl", (CTL_PROTOCOL_VERSION, CTL_PROTOCOL_VERSION)),
                ],
                None,
                Some((1, 1)),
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
            println!(
                "{}",
                serde_json::to_string(&info).unwrap_or_else(|_| "{}".into())
            );
        }
        "--standby-relay" if args.len() == 1 => {
            if let Err(e) = run_standby_relay_candidate() {
                eprintln!("[snaildock] standby relay candidate failed ({e:#})");
                std::process::exit(1);
            }
        }
        "update" => {
            run_update_subcommand(&args[1..]);
        }
        "release" => {
            run_release_subcommand(&args[1..]);
        }
        unknown => {
            eprintln!(
                "error: unknown command or argument '{unknown}' (run 'snaildock --help' for usage)"
            );
            std::process::exit(1);
        }
    }
}
