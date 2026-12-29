pub mod coordinator;
pub mod host_macos;
pub mod orchestrator;
pub mod relay;
pub mod surface_pool;

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

#[cfg(not(target_os = "macos"))]
use anyhow::bail;
use anyhow::{Context, Result};
use snaildock_domain::{
    ShellControlRequest, ShellControlResponse, CORED_PROTOCOL_VERSION,
    HOST_SURFACE_PROTOCOL_VERSION,
};
use snaildock_runtime::CoredClient;
use snaildock_sys::{cored_socket_path, mux_socket_path, shell_control_socket_path};
use snaildock_terminal::{MuxClient, MUX_PROTOCOL_VERSION};
use snaildock_update::{
    attempt_bounded_rollback_to_backup, current_pid_start_identity, execute_install_request,
    has_verified_boot_receipt, load_dev_trust_root, read_pid_start_identity, sha256_file_hex,
    verify_and_confirm_boot_ready, wait_for_process_exit_by_identity, BootVerificationEvidence,
    BundleAdapter, ComponentId, ComponentInstanceRow, DurableInstallIntent, ErrorStage,
    InstallIntentState, InstallReconciliation, InstallRequest, LiveComponentInventory,
    MacOsBundleAdapter, ObservedStepProbe, ProtocolRange, ReleaseChannel, ReleaseId,
    RuntimeSetRecord, TrustRoot, UpdateEngine, UpdateError, UpdateErrorCode, UpdatePolicy,
    UpdateProxy, VerifiedRelease,
};

pub use coordinator::{
    confirm_relaunch_checkpoint_restored, inspect_relaunch_state_and_checkpoint,
    load_fresh_relaunch_state, load_relaunch_handoff_checkpoint, save_relaunch_handoff_checkpoint,
    save_relaunch_state, RelaunchStateInspection, UpgradeCoordinator,
};
pub use orchestrator::{
    CutoverTimingRecord, OrchestratorConfig, RollbackTimingRecord, ShellOrchestrator,
    ShellPresenter, StartupShellIdentity, WorkerSwapOutcome,
};
pub use snaildock_update::InstallerReadyAck;
pub use surface_pool::{WindowSwapchain, WorkerSurfacePool};

/// Explicit startup recovery outcome matched by Tier 1 Shell before activating or finalizing any
/// update (R03, Doc 07 §11.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartupReconciliation {
    Clean,
    PendingBootConfirmation {
        tx_id: String,
        release_id: ReleaseId,
    },
    RestoredToLkg {
        tx_id: String,
        reason: String,
    },
    RecoveryBlocked {
        reason: String,
    },
}

pub(crate) fn verify_unix_peer_same_uid(stream: &UnixStream) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        let mut euid: libc::uid_t = 0;
        let mut egid: libc::gid_t = 0;
        let rc = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut euid, &mut egid) };
        anyhow::ensure!(rc == 0, "getpeereid failed on installer IPC socket");
        let self_uid = unsafe { libc::geteuid() };
        anyhow::ensure!(
            euid == self_uid,
            "rejected installer IPC peer uid {euid} != self uid {self_uid}"
        );
    }
    #[cfg(not(target_os = "macos"))]
    let _ = stream;
    Ok(())
}

/// Send `InstallerReadyAck` to the waiting old Shell over the private `ready_ack_socket`.
pub fn send_installer_ready_ack(socket_path: &Path, ack: &InstallerReadyAck) -> Result<()> {
    let mut stream = UnixStream::connect(socket_path).with_context(|| {
        format!(
            "connect installer ready-ack socket {}",
            socket_path.display()
        )
    })?;
    verify_unix_peer_same_uid(&stream)?;
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let payload = serde_json::to_vec(ack)?;
    stream.write_all(&payload)?;
    stream.write_all(b"\n")?;
    stream.flush()?;
    Ok(())
}

pub(crate) fn await_installer_ready_ack(
    listener: &UnixListener,
    expected_tx_id: &str,
    expected_nonce: &str,
    expected_helper_pid: u32,
    expected_helper_sha256: Option<&str>,
    child: &mut std::process::Child,
    timeout: Duration,
) -> Result<InstallerReadyAck> {
    listener.set_nonblocking(true)?;
    let dl = Instant::now() + timeout;
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                let _ = stream.set_nonblocking(false);
                verify_unix_peer_same_uid(&stream)?;
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                let n = reader.read_line(&mut line)?;
                anyhow::ensure!(n > 0, "installer helper closed ready-ack socket without ACK");
                let ack: InstallerReadyAck =
                    serde_json::from_str(line.trim()).context("parse InstallerReadyAck JSON")?;
                anyhow::ensure!(
                    ack.tx_id == expected_tx_id && ack.nonce == expected_nonce,
                    "installer ReadyToInstall ACK tx_id/nonce mismatch"
                );
                anyhow::ensure!(
                    ack.helper_pid == expected_helper_pid,
                    "installer ReadyToInstall ACK pid {} != spawned helper pid {}",
                    ack.helper_pid,
                    expected_helper_pid
                );
                if let Some(actual_start) = read_pid_start_identity(expected_helper_pid) {
                    anyhow::ensure!(
                        ack.helper_pid_start_identity == actual_start,
                        "installer ReadyToInstall ACK start identity mismatch"
                    );
                }
                if let Some(exp_sha) = expected_helper_sha256 {
                    anyhow::ensure!(
                        ack.helper_sha256 == exp_sha,
                        "installer ReadyToInstall ACK binary sha256 mismatch"
                    );
                }
                return Ok(ack);
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if let Ok(Some(status)) = child.try_wait() {
                    anyhow::bail!(
                        "restricted installer helper exited prematurely ({status}) before sending ReadyToInstall ACK"
                    );
                }
                if Instant::now() >= dl {
                    anyhow::bail!(
                        "timed out after {:?} waiting for installer helper ReadyToInstall ACK",
                        timeout
                    );
                }
                thread::sleep(Duration::from_millis(15));
            }
            Err(e) => return Err(e.into()),
        }
    }
}

/// Read-only probe of currently surviving Tier 3 daemons (`muxd` and `cored`) for startup
/// ledger reconciliation BEFORE any Worker or fallback daemon is started (P1-05).
pub fn collect_startup_recovery_step_probes(
    mux_sock: Option<&Path>,
    cored_sock: Option<&Path>,
    shell_version: &str,
) -> Vec<ObservedStepProbe> {
    let mut out = Vec::new();
    if let Some(sock) = mux_sock {
        if let Ok(p) = MuxClient::connect(sock, shell_version).and_then(|c| c.ping_detailed()) {
            let hash = read_proc_exe_hash(p.daemon_pid);
            out.push(ObservedStepProbe {
                role: ComponentId::Muxd,
                pid: Some(p.daemon_pid),
                pid_start_identity: read_pid_start_identity(p.daemon_pid),
                component_hash: (!hash.is_empty()).then_some(hash),
                build_id: Some(p.daemon_build_id),
                exec_generation: Some(p.exec_generation),
                writer_epoch: None,
                last_tx_id: p.last_tx_id,
                healthy: true,
            });
        }
    }
    if let Some(sock) = cored_sock {
        if let Ok(p) = CoredClient::new(sock.to_path_buf()).ping_detailed() {
            let hash = read_proc_exe_hash(p.daemon_pid);
            out.push(ObservedStepProbe {
                role: ComponentId::Cored,
                pid: Some(p.daemon_pid),
                pid_start_identity: read_pid_start_identity(p.daemon_pid),
                component_hash: (!hash.is_empty()).then_some(hash),
                build_id: Some(format!("cored-pid-{}", p.daemon_pid)),
                exec_generation: None,
                writer_epoch: Some(p.active_generation),
                last_tx_id: p.last_tx_id,
                healthy: true,
            });
        }
    }
    out
}

/// Production Tier 1 Shell startup reconciliation entrypoint invoked immediately after acquiring
/// the single-writer `UpdateEngine` owner lock in `run_immortal_shell` (P1-05):
/// 1. Read-only probes any surviving `muxd`/`cored` daemon processes without starting Workers.
/// 2. Reconciles the SQLite update ledger against measured daemon identities/epochs/txs.
/// 3. Persists `recovery_required_reason` when `RecoveryBlocked` so diagnostics and lock-out stay grounded.
pub fn execute_production_startup_recovery(
    engine: &UpdateEngine,
    mux_sock: Option<&Path>,
    cored_sock: Option<&Path>,
    shell_version: &str,
) -> StartupReconciliation {
    let probes = collect_startup_recovery_step_probes(mux_sock, cored_sock, shell_version);
    let rec = reconcile_shell_startup(engine, &probes);
    if let StartupReconciliation::RecoveryBlocked { ref reason } = rec {
        if let Ok(mut dep) = engine.journal().load_deployment() {
            if dep.status_meta.recovery_required_reason.is_none() {
                dep.status_meta.recovery_required_reason = Some(reason.clone());
                let _ = engine.journal().save_deployment(&dep);
            }
        }
    }
    rec
}

/// Explicitly match EVERY branch of `UpdateEngine::recover_with_probes` on Shell startup (R03).
/// Undefined/corrupted/RecoveryRequired states NEVER clear pending, delete backups, or auto-upgrade.
pub fn reconcile_shell_startup(
    engine: &UpdateEngine,
    probes: &[ObservedStepProbe],
) -> StartupReconciliation {
    match engine.recover_with_probes(probes) {
        Err(err) => StartupReconciliation::RecoveryBlocked {
            reason: format!("startup update recovery error (manual recovery required): {err}"),
        },
        Ok(plan) => {
            if plan.needs_manual_recovery {
                return StartupReconciliation::RecoveryBlocked {
                    reason: plan.summary,
                };
            }
            match plan.install_reconciliation {
                InstallReconciliation::RecoveryRequired { tx_id, reason } => {
                    StartupReconciliation::RecoveryBlocked {
                        reason: format!("install tx {tx_id} requires manual recovery: {reason}"),
                    }
                }
                InstallReconciliation::ConfirmedInstalled { tx_id, release_id } => {
                    StartupReconciliation::PendingBootConfirmation { tx_id, release_id }
                }
                InstallReconciliation::RestoredOldBackup { tx_id, reason } => {
                    StartupReconciliation::RestoredToLkg { tx_id, reason }
                }
                InstallReconciliation::CleanedUnusedStaging { .. }
                | InstallReconciliation::NonePending => StartupReconciliation::Clean,
            }
        }
    }
}

/// Resolve helper binary inside `.app/Contents/Helpers/` or sibling `target/{debug,release}/`.
pub fn resolve_bundled_helper_binary(bin_name: &str, helper_app: Option<&str>) -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let exe_dir = exe.parent()?;
    if let Some(contents) = exe_dir.parent() {
        if let Some(app_name) = helper_app {
            let nested = contents
                .join("Helpers")
                .join(app_name)
                .join("Contents/MacOS")
                .join(bin_name);
            if nested.is_file() {
                return Some(nested);
            }
        }
        let helper_bin = contents.join("Helpers").join(bin_name);
        if helper_bin.is_file() {
            return Some(helper_bin);
        }
    }
    let sibling = exe_dir.join(bin_name);
    if sibling.is_file() {
        return Some(sibling);
    }
    None
}

/// Resolve the active `TrustRoot` for `data_dir` (Doc 07 §3.1, §4.2, R03):
/// - If `expected_channel == Some(ReleaseChannel::Stable)` OR the running `.app` is the production
///   stable bundle ID (`com.isnailbook.snaildock`), ALWAYS return `TrustRoot::production(...)`
///   (prevents a detached stable installer helper outside `.app` from ever picking dev trust!).
/// - Otherwise if `<data_dir>/dev-trust/profile.json` exists, load the isolated dev `TrustRoot`.
/// - Otherwise ALWAYS return `TrustRoot::production(...)` (fail-closed, zero env overrides!).
pub fn resolve_trust_root_for_data_dir(data_dir: &Path) -> Result<TrustRoot> {
    resolve_trust_root_for_data_dir_for_channel(data_dir, None)
}

pub fn resolve_trust_root_for_data_dir_for_channel(
    data_dir: &Path,
    expected_channel: Option<ReleaseChannel>,
) -> Result<TrustRoot> {
    let running_bundle = snaildock_platform::current_app_bundle_path();
    let running_bid = running_bundle
        .as_deref()
        .and_then(snaildock_sys::read_app_bundle_identifier);
    let is_stable_bundle = running_bid
        .as_deref()
        .is_some_and(|b| b == snaildock_update::STABLE_BUNDLE_ID);
    let force_stable = expected_channel == Some(ReleaseChannel::Stable) || is_stable_bundle;

    if !force_stable {
        if let Some(dev_root) = load_dev_trust_root(data_dir)? {
            return Ok(dev_root);
        }
    }
    let team_id = snaildock_platform::expected_publisher_team_identifier();
    let mut prod = TrustRoot::production(team_id)?;
    if let Some((local_key, local_prof)) = snaildock_update::load_local_trust_key(data_dir)? {
        if let (Some(ref prod_team), Some(ref prof_team)) =
            (&prod.apple_team_id, &local_prof.apple_team_id)
        {
            if prod_team != prof_team {
                anyhow::bail!(
                    "local-trust apple_team_id '{prof_team}' conflicts with production bundle Team ID '{prod_team}'"
                );
            }
        } else if prod.apple_team_id.is_none() && local_prof.apple_team_id.is_some() {
            prod.apple_team_id = local_prof.apple_team_id;
        }
        if !prod.trusted_keys.iter().any(|k| k.key_id == local_key.key_id) {
            prod.trusted_keys.push(local_key);
        }
    }
    Ok(prod)
}

/// Verified startup resolution for one component role (`UiWorker`, `Muxd`, or `Cored`) (R07).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedRoleBinary {
    pub role: ComponentId,
    pub path: PathBuf,
    pub version: String,
    pub build: u64,
    pub release_id: Option<ReleaseId>,
    pub bootstrap_id: Option<String>,
    pub component_hash: String,
    pub protocols: BTreeMap<String, ProtocolRange>,
    /// True when an already-running compatible daemon process was verified on its socket and
    /// should be reused rather than respawned.
    pub from_live_daemon: bool,
}

/// Complete verified startup runtime binary set supporting legal mixed-generation combinations
/// (e.g., `worker=v2, muxd=v1, cored=v2`), manual higher-build re-verification, LKG fallback,
/// and fail-closed `RecoveryRequired` (R07, Doc 07 §6 / §8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartupRuntimeResolution {
    pub worker: ResolvedRoleBinary,
    pub muxd: ResolvedRoleBinary,
    pub cored: ResolvedRoleBinary,
    pub used_fallback_lkg: bool,
    pub manual_higher_build_detected: bool,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct StartupBundledBinaries {
    pub app_bundle_path: Option<PathBuf>,
    pub shell_version: String,
    pub shell_build: u64,
    pub shell_protocols: BTreeMap<String, ProtocolRange>,
    pub worker_bin: Option<PathBuf>,
    pub muxd_bin: Option<PathBuf>,
    pub cored_bin: Option<PathBuf>,
}

#[derive(Debug, Clone, Default)]
pub struct StartupLiveDaemons {
    pub muxd: Option<LiveComponentInventory>,
    pub cored: Option<LiveComponentInventory>,
}

fn default_protocols_for_role(role: ComponentId) -> BTreeMap<String, ProtocolRange> {
    match role {
        ComponentId::Shell => BTreeMap::from([
            (
                "surface".into(),
                ProtocolRange(HOST_SURFACE_PROTOCOL_VERSION, HOST_SURFACE_PROTOCOL_VERSION),
            ),
            ("control".into(), ProtocolRange(1, 1)),
        ]),
        ComponentId::UiWorker => BTreeMap::from([
            (
                "surface".into(),
                ProtocolRange(HOST_SURFACE_PROTOCOL_VERSION, HOST_SURFACE_PROTOCOL_VERSION),
            ),
            ("mux".into(), ProtocolRange(MUX_PROTOCOL_VERSION, MUX_PROTOCOL_VERSION)),
            ("cored".into(), ProtocolRange(CORED_PROTOCOL_VERSION, CORED_PROTOCOL_VERSION)),
        ]),
        ComponentId::Muxd => BTreeMap::from([(
            "mux".into(),
            ProtocolRange(MUX_PROTOCOL_VERSION, MUX_PROTOCOL_VERSION),
        )]),
        ComponentId::Cored | ComponentId::Hook => BTreeMap::from([(
            "cored".into(),
            ProtocolRange(CORED_PROTOCOL_VERSION, CORED_PROTOCOL_VERSION),
        )]),
    }
}

fn proto_maps_overlap(
    a: &BTreeMap<String, ProtocolRange>,
    b: &BTreeMap<String, ProtocolRange>,
    proto: &str,
) -> bool {
    let (Some(ra), Some(rb)) = (a.get(proto), b.get(proto)) else {
        return false;
    };
    ra.highest_overlap(*rb).is_some()
}

fn resolve_bundled_role(
    role: ComponentId,
    bundled: &StartupBundledBinaries,
    anchor: Option<&snaildock_update::BootstrapAnchor>,
) -> std::result::Result<ResolvedRoleBinary, String> {
    let bin = match role {
        ComponentId::UiWorker => bundled.worker_bin.as_ref(),
        ComponentId::Muxd => bundled.muxd_bin.as_ref(),
        ComponentId::Cored => bundled.cored_bin.as_ref(),
        _ => None,
    }
    .ok_or_else(|| format!("missing bundled binary for {}", role.as_str()))?;
    if !bin.is_file() {
        return Err(format!(
            "bundled {} binary does not exist at {}",
            role.as_str(),
            bin.display()
        ));
    }
    let hash = sha256_file_hex(bin)
        .map_err(|e| format!("hash bundled {} binary: {e}", role.as_str()))?;
    let mut bootstrap_id = None;
    if let Some(a) = anchor {
        if let Some(expected) = a.component_hashes.get(role.as_str()) {
            if expected == &hash {
                bootstrap_id = Some(a.bootstrap_id.clone());
            }
        }
    }
    Ok(ResolvedRoleBinary {
        role,
        path: bin.clone(),
        version: if bundled.shell_version.is_empty() {
            env!("CARGO_PKG_VERSION").to_string()
        } else {
            bundled.shell_version.clone()
        },
        build: bundled.shell_build,
        release_id: None,
        bootstrap_id,
        component_hash: hash,
        protocols: default_protocols_for_role(role),
        from_live_daemon: false,
    })
}

fn resolve_single_role_from_ref(
    engine: &UpdateEngine,
    role: ComponentId,
    role_ref: Option<&str>,
    bundled: &StartupBundledBinaries,
    anchor: Option<&snaildock_update::BootstrapAnchor>,
    verified_cache: &mut HashMap<ReleaseId, VerifiedRelease>,
) -> std::result::Result<ResolvedRoleBinary, String> {
    let Some(r) = role_ref.filter(|s| !s.trim().is_empty()) else {
        return resolve_bundled_role(role, bundled, anchor);
    };
    if let Ok(rid) = ReleaseId::from_hex(r) {
        if !verified_cache.contains_key(&rid) {
            let v = engine.open_verified(rid).map_err(|e| {
                format!(
                    "role {} release {} failed verification: {e}",
                    role.as_str(),
                    rid.to_hex()
                )
            })?;
            verified_cache.insert(rid, v);
        }
        let verified = verified_cache.get(&rid).expect("inserted verified release");
        let path = verified.component_path(role);
        if !path.is_file() {
            return Err(format!(
                "verified release {} missing {} binary at {}",
                rid.to_hex(),
                role.as_str(),
                path.display()
            ));
        }
        let spec = verified
            .payload()
            .component(role)
            .ok_or_else(|| format!("verified release {} missing {} spec", rid.to_hex(), role.as_str()))?;
        return Ok(ResolvedRoleBinary {
            role,
            path,
            version: verified.version().to_string(),
            build: verified.build(),
            release_id: Some(rid),
            bootstrap_id: None,
            component_hash: spec.sha256.clone(),
            protocols: if spec.protocols.is_empty() {
                default_protocols_for_role(role)
            } else {
                spec.protocols.clone()
            },
            from_live_daemon: false,
        });
    }
    if let Some(a) = anchor {
        if a.bootstrap_id == r {
            let mut resolved = resolve_bundled_role(role, bundled, Some(a))?;
            if let Some(expected_hash) = a.component_hashes.get(role.as_str()) {
                if &resolved.component_hash != expected_hash {
                    return Err(format!(
                        "role {} bootstrap anchor {} hash mismatch (expected {expected_hash}, got {})",
                        role.as_str(),
                        a.bootstrap_id,
                        resolved.component_hash
                    ));
                }
            }
            resolved.bootstrap_id = Some(a.bootstrap_id.clone());
            resolved.version = a.version.clone();
            resolved.build = a.build;
            return Ok(resolved);
        }
    }
    Err(format!(
        "role {} references unknown/unverified source '{r}'",
        role.as_str()
    ))
}

fn verify_and_attach_live_daemons(
    shell_protocols: &BTreeMap<String, ProtocolRange>,
    worker: &ResolvedRoleBinary,
    muxd: &mut ResolvedRoleBinary,
    cored: &mut ResolvedRoleBinary,
    live: &StartupLiveDaemons,
    notes: &mut Vec<String>,
) -> std::result::Result<(), String> {
    if !proto_maps_overlap(shell_protocols, &worker.protocols, "surface") {
        return Err(format!(
            "running Shell surface protocol {:?} is incompatible with resolved UI worker {:?}",
            shell_protocols.get("surface"),
            worker.protocols.get("surface")
        ));
    }

    if let Some(ref live_mux) = live.muxd {
        if live_mux.reachable {
            if !proto_maps_overlap(&worker.protocols, &live_mux.protocols, "mux") {
                return Err(format!(
                    "resolved UI worker mux protocol {:?} is incompatible with live muxd {:?}",
                    worker.protocols.get("mux"),
                    live_mux.protocols.get("mux")
                ));
            }
            muxd.from_live_daemon = true;
            if !live_mux.component_hash.is_empty() && live_mux.component_hash != muxd.component_hash
            {
                notes.push(format!(
                    "reusing compatible live muxd (pid={:?}) instead of respawning conflicting daemon",
                    live_mux.pid
                ));
            }
        }
    }
    if !muxd.from_live_daemon && !proto_maps_overlap(&worker.protocols, &muxd.protocols, "mux") {
        return Err(format!(
            "resolved UI worker mux protocol {:?} is incompatible with resolved muxd {:?}",
            worker.protocols.get("mux"),
            muxd.protocols.get("mux")
        ));
    }

    if let Some(ref live_cored) = live.cored {
        if live_cored.reachable {
            if !proto_maps_overlap(&worker.protocols, &live_cored.protocols, "cored") {
                return Err(format!(
                    "resolved UI worker cored protocol {:?} is incompatible with live cored {:?}",
                    worker.protocols.get("cored"),
                    live_cored.protocols.get("cored")
                ));
            }
            cored.from_live_daemon = true;
            if !live_cored.component_hash.is_empty()
                && live_cored.component_hash != cored.component_hash
            {
                notes.push(format!(
                    "reusing compatible live cored (pid={:?}) instead of respawning conflicting daemon",
                    live_cored.pid
                ));
            }
        }
    }
    if !cored.from_live_daemon && !proto_maps_overlap(&worker.protocols, &cored.protocols, "cored") {
        return Err(format!(
            "resolved UI worker cored protocol {:?} is incompatible with resolved cored {:?}",
            worker.protocols.get("cored"),
            cored.protocols.get("cored")
        ));
    }
    Ok(())
}

fn try_resolve_runtime_set(
    engine: &UpdateEngine,
    set: &RuntimeSetRecord,
    bundled: &StartupBundledBinaries,
    anchor: Option<&snaildock_update::BootstrapAnchor>,
    live: &StartupLiveDaemons,
) -> std::result::Result<StartupRuntimeResolution, String> {
    let mut verified_cache: HashMap<ReleaseId, VerifiedRelease> = HashMap::new();
    let worker = resolve_single_role_from_ref(
        engine,
        ComponentId::UiWorker,
        set.worker_release.as_deref(),
        bundled,
        anchor,
        &mut verified_cache,
    )?;
    let mut muxd = resolve_single_role_from_ref(
        engine,
        ComponentId::Muxd,
        set.muxd_release.as_deref(),
        bundled,
        anchor,
        &mut verified_cache,
    )?;
    let mut cored = resolve_single_role_from_ref(
        engine,
        ComponentId::Cored,
        set.cored_release.as_deref(),
        bundled,
        anchor,
        &mut verified_cache,
    )?;
    let shell_protos = if bundled.shell_protocols.is_empty() {
        default_protocols_for_role(ComponentId::Shell)
    } else {
        bundled.shell_protocols.clone()
    };
    let mut notes = Vec::new();
    verify_and_attach_live_daemons(
        &shell_protos,
        &worker,
        &mut muxd,
        &mut cored,
        live,
        &mut notes,
    )?;
    Ok(StartupRuntimeResolution {
        worker,
        muxd,
        cored,
        used_fallback_lkg: false,
        manual_higher_build_detected: false,
        notes,
    })
}

/// Resolve each runtime role (`UiWorker`, `Muxd`, `Cored`) independently from its verified source
/// (`ReleaseStore` or `BootstrapAnchor`), check live running daemons and pairwise protocol
/// compatibility, detect manual higher-build `.app` installs, fall back to verified LKG when the
/// current set is broken/incompatible, or fail closed with `UpdateErrorCode::RecoveryRequired`
/// (R07, Doc 07 §6 / §8).
pub fn resolve_startup_runtime_binaries(
    engine: &UpdateEngine,
    bundled: &StartupBundledBinaries,
    live: &StartupLiveDaemons,
) -> std::result::Result<StartupRuntimeResolution, UpdateError> {
    let mut dep = engine.journal().load_deployment()?;

    // Determine highest build among currently recorded runtime roles.
    let mut max_recorded_build = 0u64;
    if let Some(ref set) = dep.current_runtime_set {
        for r in [
            set.shell_release.as_deref(),
            set.worker_release.as_deref(),
            set.muxd_release.as_deref(),
            set.cored_release.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            if let Ok(rid) = ReleaseId::from_hex(r) {
                if let Ok(env) = engine.store().load_verified_envelope(rid, engine.trust()) {
                    max_recorded_build = max_recorded_build.max(env.payload.build);
                }
            } else if let Some(ref a) = dep.bootstrap_anchor {
                if a.bootstrap_id == r {
                    max_recorded_build = max_recorded_build.max(a.build);
                }
            }
        }
    }

    // 0. Managed pending Shell upgrade: if `pending_shell_release_id` matches the running Shell
    //    build, resolve directly from that verified release slot without mistaking it for an
    //    untracked manual install or clearing `pending_shell_release_id` before BootReady runs!
    if let Some(pending_rid) = dep.pending_shell_release_id {
        if let Ok(env) = engine.store().load_verified_envelope(pending_rid, engine.trust()) {
            if env.payload.build == bundled.shell_build {
                let pending_hex = pending_rid.to_hex();
                let pending_set = RuntimeSetRecord {
                    set_id: format!("pending-shell-{}", pending_rid.to_hex()),
                    shell_release: Some(pending_hex.clone()),
                    worker_release: Some(pending_hex.clone()),
                    muxd_release: Some(pending_hex.clone()),
                    cored_release: Some(pending_hex.clone()),
                    hook_release: Some(pending_hex),
                    verified_healthy_at: None,
                };
                if let Ok(mut res) = try_resolve_runtime_set(
                    engine,
                    &pending_set,
                    bundled,
                    dep.bootstrap_anchor.as_ref(),
                    live,
                ) {
                    res.notes.push(format!(
                        "resolved managed pending Shell release {} (build {}) awaiting BootReady",
                        pending_rid.to_hex(),
                        bundled.shell_build
                    ));
                    return Ok(res);
                }
            }
        }
    }

    // 1. Detect manual higher-build installation of `.app` bundle -> re-verify & use higher build!
    let manual_higher_build = dep.current_runtime_set.is_some()
        && bundled.shell_build > max_recorded_build
        && max_recorded_build > 0;
    if manual_higher_build {
        if let Some(ref app_path) = bundled.app_bundle_path {
            // Re-verify manually installed bundle before trusting it!
            engine.import_bootstrap_anchor(app_path)?;
            dep = engine.journal().load_deployment()?;
            if dep.desired_release_id.is_some_and(|rid| {
                engine
                    .store()
                    .load_verified_envelope(rid, engine.trust())
                    .is_ok_and(|e| e.payload.build <= bundled.shell_build)
            }) {
                dep.pending_shell_release_id = None;
                dep.status_meta.bundle_sync_pending = false;
                dep.status_meta.bundle_sync_error = None;
                dep.status_meta.deferred_components.clear();
                let _ = engine.journal().save_deployment(&dep);
            }
        }
        let anchor = dep.bootstrap_anchor.as_ref();
        let shell_protos = if bundled.shell_protocols.is_empty() {
            default_protocols_for_role(ComponentId::Shell)
        } else {
            bundled.shell_protocols.clone()
        };
        let worker = resolve_bundled_role(ComponentId::UiWorker, bundled, anchor).map_err(|e| {
            UpdateError::new(ErrorStage::Recover, UpdateErrorCode::RecoveryRequired, e)
        })?;
        let mut muxd = resolve_bundled_role(ComponentId::Muxd, bundled, anchor).map_err(|e| {
            UpdateError::new(ErrorStage::Recover, UpdateErrorCode::RecoveryRequired, e)
        })?;
        let mut cored = resolve_bundled_role(ComponentId::Cored, bundled, anchor).map_err(|e| {
            UpdateError::new(ErrorStage::Recover, UpdateErrorCode::RecoveryRequired, e)
        })?;
        let mut notes = vec![format!(
            "manual higher-build installation detected (build {} > stored max build {}); re-verified bundle",
            bundled.shell_build, max_recorded_build
        )];
        if let Err(err) = verify_and_attach_live_daemons(
            &shell_protos,
            &worker,
            &mut muxd,
            &mut cored,
            live,
            &mut notes,
        ) {
            return Err(UpdateError::new(
                ErrorStage::Recover,
                UpdateErrorCode::RecoveryRequired,
                format!("manual higher-build bundle incompatible with live runtime: {err}"),
            ));
        }
        return Ok(StartupRuntimeResolution {
            worker,
            muxd,
            cored,
            used_fallback_lkg: false,
            manual_higher_build_detected: true,
            notes,
        });
    }

    // 2. Resolve each role independently from `current_runtime_set` (supports legal mixed generations!).
    let anchor = dep.bootstrap_anchor.as_ref();
    if let Some(ref cur_set) = dep.current_runtime_set {
        match try_resolve_runtime_set(engine, cur_set, bundled, anchor, live) {
            Ok(res) => return Ok(res),
            Err(cur_err) => {
                // Current set is unprovable/corrupted/incompatible -> fall back to verified LKG if possible!
                if let Some(ref lkg_set) = dep.last_known_good_set {
                    if let Ok(mut lkg_res) =
                        try_resolve_runtime_set(engine, lkg_set, bundled, anchor, live)
                    {
                        lkg_res.used_fallback_lkg = true;
                        lkg_res.notes.push(format!(
                            "current runtime set '{}' could not be verified ({cur_err}); fell back to verified LKG '{}'",
                            cur_set.set_id, lkg_set.set_id
                        ));
                        return Ok(lkg_res);
                    }
                }
                return Err(UpdateError::new(
                    ErrorStage::Recover,
                    UpdateErrorCode::RecoveryRequired,
                    format!(
                        "cannot prove legal runtime combination for current set '{}' and no valid LKG fallback exists: {cur_err}",
                        cur_set.set_id
                    ),
                ));
            }
        }
    }

    // 3. Fresh first boot (no recorded runtime set yet): resolve verified bundled components & check live daemons.
    let shell_protos = if bundled.shell_protocols.is_empty() {
        default_protocols_for_role(ComponentId::Shell)
    } else {
        bundled.shell_protocols.clone()
    };
    let worker = resolve_bundled_role(ComponentId::UiWorker, bundled, anchor).map_err(|e| {
        UpdateError::new(ErrorStage::Recover, UpdateErrorCode::RecoveryRequired, e)
    })?;
    let mut muxd = resolve_bundled_role(ComponentId::Muxd, bundled, anchor).map_err(|e| {
        UpdateError::new(ErrorStage::Recover, UpdateErrorCode::RecoveryRequired, e)
    })?;
    let mut cored = resolve_bundled_role(ComponentId::Cored, bundled, anchor).map_err(|e| {
        UpdateError::new(ErrorStage::Recover, UpdateErrorCode::RecoveryRequired, e)
    })?;
    let mut notes = Vec::new();
    verify_and_attach_live_daemons(
        &shell_protos,
        &worker,
        &mut muxd,
        &mut cored,
        live,
        &mut notes,
    )
    .map_err(|e| UpdateError::new(ErrorStage::Recover, UpdateErrorCode::RecoveryRequired, e))?;
    Ok(StartupRuntimeResolution {
        worker,
        muxd,
        cored,
        used_fallback_lkg: false,
        manual_higher_build_detected: false,
        notes,
    })
}

/// Probe currently live Tier 3 daemons (if any) BEFORE deciding whether missing daemons need spawn (R07).
pub fn probe_startup_live_daemons(
    engine: &UpdateEngine,
    mux_sock: &Path,
    cored_sock: &Path,
    shell_version: &str,
) -> StartupLiveDaemons {
    let muxd = MuxClient::connect(mux_sock, shell_version)
        .and_then(|c| c.ping_detailed())
        .ok()
        .map(|p| {
            let mut protocols = BTreeMap::from([(
                "mux".into(),
                ProtocolRange(p.protocol_version, p.protocol_version),
            )]);
            let hash = read_proc_exe_hash(p.daemon_pid);
            let prov = engine.resolve_component_provenance_by_hash(ComponentId::Muxd, &hash);
            if let Some(ref mp) = prov {
                if !mp.protocols.is_empty() {
                    protocols = mp.protocols.clone();
                }
            }
            LiveComponentInventory {
                id: ComponentId::Muxd,
                release_id: prov.as_ref().and_then(|mp| mp.release_id),
                bootstrap_id: prov.as_ref().and_then(|mp| mp.bootstrap_id.clone()),
                version: p.daemon_version,
                build: prov.as_ref().map(|mp| mp.build).unwrap_or(0),
                build_id: p.daemon_build_id,
                component_hash: hash,
                shell_code_fingerprint: None,
                pid: Some(p.daemon_pid),
                pid_start_identity: read_pid_start_identity(p.daemon_pid),
                exec_generation: p.exec_generation,
                writer_epoch: 0,
                protocols,
                activation_epoch: None,
                handoff_read: Some(ProtocolRange(1, 1)),
                handoff_write: Some(1),
                db_read: None,
                db_write: None,
                reachable: true,
                health_detail: Some("healthy".into()),
            }
        });

    let cored = CoredClient::new(cored_sock.to_path_buf())
        .ping_detailed()
        .ok()
        .map(|p| {
            let mut protocols = BTreeMap::from([(
                "cored".into(),
                ProtocolRange(p.protocol_version, p.protocol_version),
            )]);
            let hash = read_proc_exe_hash(p.daemon_pid);
            let prov = engine.resolve_component_provenance_by_hash(ComponentId::Cored, &hash);
            if let Some(ref cp) = prov {
                if !cp.protocols.is_empty() {
                    protocols = cp.protocols.clone();
                }
            }
            let db_ver = p.db_schema_version.max(1);
            LiveComponentInventory {
                id: ComponentId::Cored,
                release_id: prov.as_ref().and_then(|cp| cp.release_id),
                bootstrap_id: prov.as_ref().and_then(|cp| cp.bootstrap_id.clone()),
                version: p.daemon_version,
                build: prov.as_ref().map(|cp| cp.build).unwrap_or(0),
                build_id: prov
                    .as_ref()
                    .map(|cp| cp.build_id.clone())
                    .unwrap_or_else(|| format!("cored-pid-{}", p.daemon_pid)),
                component_hash: hash,
                shell_code_fingerprint: None,
                pid: Some(p.daemon_pid),
                pid_start_identity: read_pid_start_identity(p.daemon_pid),
                exec_generation: 0,
                writer_epoch: p.active_generation,
                protocols,
                activation_epoch: None,
                handoff_read: Some(ProtocolRange(1, 1)),
                handoff_write: Some(1),
                db_read: Some(ProtocolRange(1, db_ver)),
                db_write: Some(db_ver),
                reachable: true,
                health_detail: Some("healthy".into()),
            }
        });

    StartupLiveDaemons { muxd, cored }
}

fn read_proc_exe_hash(pid: u32) -> String {
    #[cfg(target_os = "macos")]
    {
        let mut buf = [0u8; 4096];
        let len = unsafe {
            libc::proc_pidpath(pid as libc::c_int, buf.as_mut_ptr().cast(), buf.len() as u32)
        };
        if len > 0 {
            if let Ok(path_str) = std::str::from_utf8(&buf[..len as usize]) {
                if let Ok(h) = sha256_file_hex(Path::new(path_str)) {
                    return h;
                }
            }
        }
    }
    let _ = pid;
    String::new()
}

/// Ensure Tier 3a (`snaildock-muxd`) and Tier 3b (`snaildock-cored`) are running using the
/// consistent verified binary paths.
pub fn ensure_tier3_daemons_running(
    data_dir: &Path,
    muxd_bin: &Path,
    cored_bin: &Path,
) -> (PathBuf, PathBuf) {
    let mux_sock = mux_socket_path();
    if UnixStream::connect(&mux_sock).is_err() && muxd_bin.is_file() {
        let _ = Command::new(muxd_bin)
            .args(["--daemonize", "--socket"])
            .arg(&mux_sock)
            .env("SNAILDOCK_DATA_DIR", data_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        let dl = Instant::now() + Duration::from_secs(3);
        while Instant::now() < dl && UnixStream::connect(&mux_sock).is_err() {
            thread::sleep(Duration::from_millis(20));
        }
    }

    let cored_sock = cored_socket_path();
    if UnixStream::connect(&cored_sock).is_err() && cored_bin.is_file() {
        let _ = Command::new(cored_bin)
            .args(["--daemonize", "--data-dir"])
            .arg(data_dir)
            .args(["--socket"])
            .arg(&cored_sock)
            .env("SNAILDOCK_DATA_DIR", data_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        let dl = Instant::now() + Duration::from_secs(3);
        while Instant::now() < dl && UnixStream::connect(&cored_sock).is_err() {
            thread::sleep(Duration::from_millis(20));
        }
    }

    (mux_sock, cored_sock)
}

/// Classified control-socket transport error so CLI can strictly distinguish "no running Shell
/// owner" (`ENOENT`/`ECONNREFUSED`) from timeout, permission error, peer disconnect, or malformed
/// JSON before ever attempting an offline bootstrap (R10).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellControlError {
    NoOnlineOwner(String),
    PermissionDenied(String),
    Timeout(String),
    PeerClosed(String),
    MalformedResponse(String),
    Other(String),
}

impl std::fmt::Display for ShellControlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoOnlineOwner(m) => write!(f, "no online Shell owner: {m}"),
            Self::PermissionDenied(m) => write!(f, "control socket permission denied: {m}"),
            Self::Timeout(m) => write!(f, "control socket timed out: {m}"),
            Self::PeerClosed(m) => write!(f, "control socket peer closed: {m}"),
            Self::MalformedResponse(m) => write!(f, "malformed control socket response: {m}"),
            Self::Other(m) => write!(f, "control socket error: {m}"),
        }
    }
}

impl std::error::Error for ShellControlError {}

impl ShellControlError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::NoOnlineOwner(_) => "shell_offline",
            Self::PermissionDenied(_) => "permission_denied",
            Self::Timeout(_) => "timeout",
            Self::PeerClosed(_) => "peer_closed",
            Self::MalformedResponse(_) => "malformed_response",
            Self::Other(_) => "shell_unreachable",
        }
    }

    pub fn is_retryable(&self) -> bool {
        matches!(self, Self::Timeout(_) | Self::PeerClosed(_) | Self::NoOnlineOwner(_))
    }
}

/// Send a single NDJSON control request to Tier 1 Shell (`shell-ctl.sock`) with strict error
/// classification (R10).
pub fn send_shell_control_request_classified(
    socket_path: &Path,
    req: &ShellControlRequest,
    timeout: Duration,
) -> std::result::Result<ShellControlResponse, ShellControlError> {
    let mut stream = UnixStream::connect(socket_path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused => {
            ShellControlError::NoOnlineOwner(format!("{} ({e})", socket_path.display()))
        }
        std::io::ErrorKind::PermissionDenied => {
            ShellControlError::PermissionDenied(format!("{} ({e})", socket_path.display()))
        }
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => {
            ShellControlError::Timeout(format!("connect {} ({e})", socket_path.display()))
        }
        _ => ShellControlError::Other(format!("connect {} ({e})", socket_path.display())),
    })?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let payload = serde_json::to_vec(req)
        .map_err(|e| ShellControlError::Other(format!("encode request: {e}")))?;
    let map_io = |op: &str, e: std::io::Error| match e.kind() {
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => {
            ShellControlError::Timeout(format!("{op}: {e}"))
        }
        std::io::ErrorKind::BrokenPipe
        | std::io::ErrorKind::ConnectionReset
        | std::io::ErrorKind::UnexpectedEof => ShellControlError::PeerClosed(format!("{op}: {e}")),
        std::io::ErrorKind::PermissionDenied => {
            ShellControlError::PermissionDenied(format!("{op}: {e}"))
        }
        _ => ShellControlError::Other(format!("{op}: {e}")),
    };
    stream
        .write_all(&payload)
        .and_then(|_| stream.write_all(b"\n"))
        .and_then(|_| stream.flush())
        .map_err(|e| map_io("write control request", e))?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    let n = reader
        .read_line(&mut line)
        .map_err(|e| map_io("read control response", e))?;
    if n == 0 {
        return Err(ShellControlError::PeerClosed(
            "Tier 1 Shell closed control socket without returning a response".into(),
        ));
    }
    serde_json::from_str(line.trim())
        .map_err(|e| ShellControlError::MalformedResponse(format!("parse ShellControlResponse JSON: {e}")))
}

/// Send a single NDJSON control request to the running Tier 1 Shell (`shell-ctl.sock`).
pub fn send_shell_control_request(
    socket_path: &Path,
    req: &ShellControlRequest,
    timeout: Duration,
) -> Result<ShellControlResponse> {
    send_shell_control_request_classified(socket_path, req, timeout).map_err(anyhow::Error::new)
}

/// Command-specific semantics for computing CLI exit codes (Doc 07 §4.2.2, §12.2, R10).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CliUpdateCommandKind {
    ImportLocal { stage_only: bool },
    Apply,
    Retry,
    Prepare,
    Check,
    Cancel,
    RestartShell,
    Status,
    ReloadUi,
}

/// Compute exit code strictly per command semantics (R10):
/// - `ImportLocal { stage_only: false }` / `Apply` / `Retry`:
///   - `0` ONLY for confirmed `FullyApplied` (or explicit `already_latest` on `Apply` when nothing pending)
///   - `2` for `WaitingSafe`, `AwaitingShellRestart`, `PartialCompatible`, `RuntimeCommitted`,
///     `Installing`, `Ready` (not yet applied), or any busy/pending/timed-out state
///   - `1` for `RecoveryRequired`, errors, or failed/rolled-back/rejected states
/// - `ImportLocal { stage_only: true }` / `Prepare`:
///   - `0` ONLY for verified `Ready` (or `Idle` + `already_latest` for `Prepare`)
///   - `2` for busy/pending/waiting
///   - `1` for errors/`RecoveryRequired`
/// - `Check` / `Status` / `Cancel` / `RestartShell` / `ReloadUi`: each per its own command semantics.
pub fn exit_code_for_command_snapshot(
    snap: &snaildock_domain::UpdateSnapshotDto,
    cmd: CliUpdateCommandKind,
) -> i32 {
    use snaildock_domain::UpdatePhase as P;

    if cmd == CliUpdateCommandKind::Status {
        return 0;
    }
    if snap.phase == P::RecoveryRequired || snap.result == "recovery_required" {
        return 1;
    }
    if snap.result == "pending_timeout" {
        return 2;
    }
    if matches!(
        snap.result.as_str(),
        "failed" | "rolled_back" | "rejected" | "retryable_failed"
    ) {
        return 1;
    }
    if snap.error.is_some()
        && !matches!(
            snap.phase,
            P::RuntimeCommitted | P::AwaitingShellRestart | P::PartialCompatible | P::WaitingSafe
        )
    {
        return 1;
    }

    match cmd {
        CliUpdateCommandKind::ImportLocal { stage_only: true } => match snap.phase {
            P::Ready if snap.error.is_none() => 0,
            p if p.is_busy() || p == P::WaitingSafe => 2,
            _ => 1,
        },
        CliUpdateCommandKind::ImportLocal { stage_only: false }
        | CliUpdateCommandKind::Apply
        | CliUpdateCommandKind::Retry => match snap.phase {
            P::FullyApplied
                if !snap.bundle_sync_pending
                    && !snap.shell_restart_required
                    && !snap.partial_compatible =>
            {
                0
            }
            P::Idle
                if matches!(cmd, CliUpdateCommandKind::Apply)
                    && snap.result == "already_latest"
                    && snap.error.is_none() =>
            {
                0
            }
            P::WaitingSafe
            | P::AwaitingShellRestart
            | P::PartialCompatible
            | P::RuntimeCommitted
            | P::Ready
            | P::FullyApplied => 2,
            p if p.is_busy() => 2,
            _ => 1,
        },
        CliUpdateCommandKind::Prepare => match snap.phase {
            P::Ready if snap.error.is_none() => 0,
            P::Idle if snap.result == "already_latest" && snap.error.is_none() => 0,
            p if p.is_busy() || p == P::WaitingSafe => 2,
            _ => 1,
        },
        CliUpdateCommandKind::Check => match snap.phase {
            P::Idle | P::Ready | P::FullyApplied if snap.error.is_none() => 0,
            p if p.is_busy() => 2,
            _ => 1,
        },
        CliUpdateCommandKind::Cancel => {
            if snap.error.is_some() {
                1
            } else {
                0
            }
        }
        CliUpdateCommandKind::RestartShell => match snap.phase {
            P::WaitingSafe => 2,
            P::Installing | P::FullyApplied | P::AwaitingShellRestart if snap.error.is_none() => {
                if snap.phase == P::AwaitingShellRestart {
                    2
                } else {
                    0
                }
            }
            p if p.is_busy() => 2,
            _ => 1,
        },
        CliUpdateCommandKind::ReloadUi => match snap.phase {
            P::FullyApplied if snap.error.is_none() => 0,
            p if p.is_busy() => 2,
            _ => 1,
        },
        CliUpdateCommandKind::Status => 0,
    }
}

/// Poll Tier 1 Shell strictly for `target_tx_id` until THAT transaction reaches a terminal/non-busy
/// state or `timeout` elapses (R10).
///
/// Guarantees:
/// - Queries `ShellControlRequest::StatusForTx { tx_id }` first so an unrelated concurrent/later
///   `tx-B` finishing with `FullyApplied` NEVER satisfies a wait for `tx-A`!
/// - If an older Shell does not implement `StatusForTx`, falls back to `Status` ONLY when the
///   returned snapshot's `tx_id` matches `target_tx_id` — snapshots with any other `tx_id` are
///   ignored!
/// - On timeout, returns a snapshot preserving `target_tx_id` and its busy phase with
///   `result = "pending_timeout"` (exit code 2; background task continues uninterrupted in Shell).
pub fn wait_for_tx_terminal(
    sock: &Path,
    initial: snaildock_domain::UpdateSnapshotDto,
    timeout: Duration,
    stage_only: bool,
) -> snaildock_domain::UpdateSnapshotDto {
    use snaildock_domain::UpdatePhase as P;

    let target_tx_id = initial.tx_id.clone();
    let mut latest = initial;
    let is_done = |snap: &snaildock_domain::UpdateSnapshotDto| {
        if stage_only && snap.phase == P::Ready {
            return true;
        }
        !snap.phase.is_busy()
    };
    if is_done(&latest) {
        return latest;
    }

    let dl = Instant::now() + timeout;
    let mut use_legacy_status = false;

    while Instant::now() < dl {
        thread::sleep(Duration::from_millis(120));
        let req = match (&target_tx_id, use_legacy_status) {
            (Some(tid), false) => ShellControlRequest::StatusForTx { tx_id: tid.clone() },
            _ => ShellControlRequest::Status,
        };
        let remaining = dl.saturating_duration_since(Instant::now());
        let call_timeout = remaining.min(Duration::from_secs(3)).max(Duration::from_millis(100));
        match send_shell_control_request_classified(sock, &req, call_timeout) {
            Ok(ShellControlResponse::Snapshot { snapshot }) => {
                // Strictly verify snapshot belongs to `target_tx_id`! NEVER mistake `tx-B` for `tx-A`!
                if let Some(ref want_tx) = target_tx_id {
                    if snapshot.tx_id.as_deref() != Some(want_tx.as_str()) {
                        continue;
                    }
                }
                latest = snapshot;
                if is_done(&latest) {
                    return latest;
                }
            }
            Ok(ShellControlResponse::Error { message, .. })
                if !use_legacy_status
                    && (message.contains("unknown variant") || message.contains("status_for_tx")) =>
            {
                use_legacy_status = true;
            }
            _ => {}
        }
    }

    // Timeout while waiting: preserve original `tx_id` and mark pending_timeout (exit code 2).
    if let Some(tid) = target_tx_id {
        latest.tx_id = Some(tid);
    }
    if latest.phase.is_busy() {
        latest.result = "pending_timeout".into();
        if latest.next_action.is_empty() {
            latest.next_action = "wait_or_check_status".into();
        }
    }
    latest
}

pub fn format_shell_control_response_json(resp: &ShellControlResponse) -> String {
    serde_json::to_string_pretty(resp).unwrap_or_else(|_| format!("{resp:?}"))
}

pub(crate) fn enclosing_app_bundle_for_exe(exe: &Path) -> Option<(PathBuf, PathBuf)> {
    let macos_dir = exe.parent()?;
    if macos_dir.file_name() != Some(std::ffi::OsStr::new("MacOS")) {
        return None;
    }
    let contents_dir = macos_dir.parent()?;
    if contents_dir.file_name() != Some(std::ffi::OsStr::new("Contents")) {
        return None;
    }
    let app_bundle = contents_dir.parent()?;
    if app_bundle.extension() != Some(std::ffi::OsStr::new("app")) || !app_bundle.is_dir() {
        return None;
    }
    if !contents_dir.join("Info.plist").is_file() {
        return None;
    }
    let rel_exe = exe.strip_prefix(app_bundle).ok()?.to_path_buf();
    Some((app_bundle.to_path_buf(), rel_exe))
}

pub(crate) fn remove_staged_helper_artifact(path: &Path) {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {
            let _ = fs::remove_dir_all(path);
        }
        Ok(_) => {
            let _ = fs::remove_file(path);
        }
        Err(_) => {}
    }
}

pub(crate) fn cleanup_staged_helper_for_exe(exe: &Path, staging_dir: &Path) {
    let Ok(canon_staging) = fs::canonicalize(staging_dir) else {
        return;
    };
    let canon_exe = fs::canonicalize(exe).unwrap_or_else(|_| exe.to_path_buf());
    if !canon_exe.starts_with(&canon_staging) {
        return;
    }
    if let Some((app_bundle, _)) = enclosing_app_bundle_for_exe(&canon_exe) {
        if app_bundle.parent() == Some(canon_staging.as_path()) {
            remove_staged_helper_artifact(&app_bundle);
            return;
        }
    }
    if canon_exe.parent() == Some(canon_staging.as_path()) {
        remove_staged_helper_artifact(&canon_exe);
    }
}

pub(crate) fn verify_controlled_helper_binary(
    helper_path: &Path,
    staging_dir: &Path,
    expected_sha256: Option<&str>,
    channel: ReleaseChannel,
    verify_codesign: bool,
) -> Result<String> {
    let meta = fs::symlink_metadata(helper_path)
        .with_context(|| format!("stat helper binary {}", helper_path.display()))?;
    anyhow::ensure!(
        meta.is_file() && !meta.file_type().is_symlink(),
        "helper executable must be a regular non-symlink file"
    );
    let self_uid = unsafe { libc::geteuid() };
    anyhow::ensure!(
        meta.uid() == self_uid,
        "helper executable uid {} != current uid {self_uid}",
        meta.uid()
    );
    let canon_helper = fs::canonicalize(helper_path)?;
    let canon_staging = fs::canonicalize(staging_dir)?;
    anyhow::ensure!(
        canon_helper.starts_with(&canon_staging),
        "helper executable {} is outside controlled staging dir {}",
        canon_helper.display(),
        canon_staging.display()
    );
    if canon_helper.parent() != Some(canon_staging.as_path()) {
        // Staged macOS `.app` bundle layout: `<staging>/installer-<tx>.app/Contents/MacOS/<exe>`.
        let Some((app_bundle, _)) = enclosing_app_bundle_for_exe(&canon_helper) else {
            anyhow::bail!(
                "helper executable {} must reside directly in staging dir {} or inside a staged .app bundle",
                canon_helper.display(),
                canon_staging.display()
            );
        };
        anyhow::ensure!(
            app_bundle.parent() == Some(canon_staging.as_path()),
            "helper .app bundle {} must reside directly inside controlled staging dir {}",
            app_bundle.display(),
            canon_staging.display()
        );
        // Verify the staged bundle root and intermediate Contents/MacOS directories are non-symlink
        // directories owned by the current user (no symlink escape into staging).
        let Some(macos_dir) = helper_path.parent() else {
            anyhow::bail!("helper path missing parent directory");
        };
        let Some(contents_dir) = macos_dir.parent() else {
            anyhow::bail!("helper path missing Contents directory");
        };
        let Some(raw_bundle) = contents_dir.parent() else {
            anyhow::bail!("helper path missing .app bundle directory");
        };
        for dir in [raw_bundle, contents_dir, macos_dir] {
            let dmeta = fs::symlink_metadata(dir)
                .with_context(|| format!("stat helper bundle directory {}", dir.display()))?;
            anyhow::ensure!(
                dmeta.is_dir() && !dmeta.file_type().is_symlink(),
                "helper bundle directory {} must be a real non-symlink directory",
                dir.display()
            );
            anyhow::ensure!(
                dmeta.uid() == self_uid,
                "helper bundle directory {} uid {} != current uid {self_uid}",
                dir.display(),
                dmeta.uid()
            );
        }
    }
    let actual_sha = sha256_file_hex(&canon_helper)
        .map_err(|e| anyhow::anyhow!("hash helper binary: {e}"))?;
    if let Some(exp) = expected_sha256 {
        anyhow::ensure!(
            actual_sha == exp,
            "helper executable sha256 {actual_sha} != authorized {exp}"
        );
    }
    #[cfg(target_os = "macos")]
    if verify_codesign && channel == ReleaseChannel::Stable {
        let out = Command::new("/usr/bin/codesign")
            .args(["--verify", "--strict"])
            .arg(&canon_helper)
            .stdin(Stdio::null())
            .output()
            .context("run codesign --verify on restricted installer helper")?;
        anyhow::ensure!(
            out.status.success(),
            "stable installer helper failed Apple code signature verification: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (channel, verify_codesign);
    Ok(actual_sha)
}

/// Restricted independent installer subcommand (`snaildock update _install-tx`, Doc 07 §10.2–10.3, R03).
///
/// Consumes ONLY a single-use authorized `InstallRequest` validated by `(tx_id, nonce, expiration)`,
/// verifies helper identity & channel trust root (never mis-selecting dev trust for stable!), sends
/// `InstallerReadyAck` BEFORE waiting for old Shell exit or acquiring `engine.lock`, re-verifies
/// authorization after old Shell exits, executes unified I0–I7 install preserving backup, launches
/// the verified target `.app`, waits for a persisted matching `BootReceiptRow`, and performs AT MOST
/// ONE bounded LKG rollback if the candidate fails to confirm BootReady (never swapping while alive).
pub fn run_restricted_installer(tx_id: &str, nonce: &str, data_dir: &Path) -> Result<()> {
    let update_root = data_dir.join("update");
    let pre_req = coordinator::load_authorized_install_request(&update_root, tx_id, nonce)?;
    let trust = resolve_trust_root_for_data_dir_for_channel(data_dir, Some(pre_req.channel))?;
    let adapter = Arc::new(MacOsBundleAdapter::new());
    let data_dir_owned = data_dir.to_path_buf();
    run_restricted_installer_with_runtime(
        tx_id,
        nonce,
        data_dir,
        trust,
        adapter,
        true,
        Duration::from_secs(20),
        Duration::from_secs(20),
        move |app_path, silent| {
            if let Some(opts) = try_load_isolated_shell_host_relaunch_descriptor(&data_dir_owned, app_path)? {
                return spawn_isolated_shell_host_detached(&opts, 0);
            }
            snaildock_platform::spawn_detached_app_relaunch_after_pid_with_options(
                app_path, 0, silent,
            )
            .map_err(|e| anyhow::anyhow!("launch target app {}: {e}", app_path.display()))
        },
    )
}

#[allow(clippy::too_many_arguments)]
pub fn run_restricted_installer_with_runtime<F>(
    tx_id: &str,
    nonce: &str,
    data_dir: &Path,
    trust: TrustRoot,
    adapter: Arc<dyn BundleAdapter>,
    enforce_controlled_helper_path: bool,
    exit_wait_timeout: Duration,
    boot_ready_timeout: Duration,
    mut launch_app: F,
) -> Result<()>
where
    F: FnMut(&Path, bool) -> Result<()>,
{
    let engine = UpdateEngine::open(data_dir, trust, adapter)?;
    let update_root = engine.store().root_dir();

    // 1. Validate single-use authorized request BEFORE touching engine.lock (old Shell holds it!).
    let req = coordinator::load_authorized_install_request(update_root, tx_id, nonce)?;
    anyhow::ensure!(
        req.channel == engine.trust().channel,
        "InstallRequest channel ({}) != TrustRoot channel ({})",
        req.channel.as_str(),
        engine.trust().channel.as_str()
    );
    let cur_exe = std::env::current_exe().context("resolve installer helper exe path")?;
    let helper_sha256 = if enforce_controlled_helper_path {
        verify_controlled_helper_binary(
            &cur_exe,
            &engine.store().staging_dir(),
            req.expected_helper_sha256.as_deref(),
            req.channel,
            true,
        )?
    } else {
        let actual_sha = sha256_file_hex(&cur_exe)
            .map_err(|e| anyhow::anyhow!("hash helper binary: {e}"))?;
        if let Some(ref exp) = req.expected_helper_sha256 {
            anyhow::ensure!(
                &actual_sha == exp,
                "helper executable sha256 {actual_sha} != authorized {exp}"
            );
        }
        actual_sha
    };

    // Verify candidate exists and matches expected new tree BEFORE acknowledging ReadyToInstall!
    let pre_verified = engine.open_verified(req.verified_release_id)?;
    if let Some(ref exp_new) = req.expected_new_tree_sha256 {
        anyhow::ensure!(
            &pre_verified.payload().bundle.tree_sha256 == exp_new,
            "candidate tree_sha256 does not match authorized InstallRequest"
        );
    }

    // Verify caller Shell is still the authorized identity before sending ReadyToInstall ACK.
    if let (Some(pid), Some(ref exp_start)) =
        (req.expected_shell_pid, req.expected_shell_pid_start_identity.as_ref())
    {
        let actual = read_pid_start_identity(pid);
        anyhow::ensure!(
            actual.as_deref() == Some(exp_start.as_str()),
            "calling Shell pid {pid} identity changed before ReadyToInstall handshake"
        );
    }

    // 2. Send ReadyToInstall ACK over private 0600 socket BEFORE waiting for old Shell exit or engine.lock!
    if let Some(ref ack_sock) = req.ready_ack_socket {
        let ack = InstallerReadyAck {
            tx_id: tx_id.to_string(),
            nonce: nonce.to_string(),
            helper_pid: std::process::id(),
            helper_pid_start_identity: current_pid_start_identity(),
            helper_sha256,
        };
        send_installer_ready_ack(ack_sock, &ack)?;
    }

    // 3. Wait cleanly for old Shell `(pid, start_identity)` to exit (handles PID reuse without killing!).
    if let Some(wait_pid) = req.expected_shell_pid {
        wait_for_process_exit_by_identity(
            wait_pid,
            req.expected_shell_pid_start_identity.as_deref(),
            exit_wait_timeout,
        )?;
    }

    // 4. Acquire engine owner lock (with bounded retry while OS reclaims old Shell's flock) & RE-VERIFY auth!
    let owner_lock = {
        let dl = Instant::now() + Duration::from_secs(5);
        loop {
            match engine.try_acquire_owner_lock() {
                Ok(l) => break l,
                Err(e) if e.code == UpdateErrorCode::LockContended && Instant::now() < dl => {
                    thread::sleep(Duration::from_millis(25));
                }
                Err(e) => return Err(e.into()),
            }
        }
    };
    let req_rechecked: InstallRequest =
        coordinator::load_authorized_install_request(update_root, tx_id, nonce)?;
    anyhow::ensure!(
        req_rechecked == req,
        "InstallRequest changed between ReadyToInstall ACK and lock acquisition"
    );

    let verified = engine.open_verified(req_rechecked.verified_release_id)?;
    let outcome = execute_install_request(
        &req_rechecked,
        &verified,
        engine.trust(),
        engine.adapter().as_ref(),
        engine.journal(),
        None,
    )?;
    // Consume single-use authorization immediately after install!
    coordinator::clear_authorized_install_request(update_root, tx_id);

    // Release owner lock BEFORE launching new Shell so it can claim ownership immediately!
    drop(owner_lock);

    // 5. Launch new Shell; if launch itself fails, attempt bounded 1-time LKG rollback!
    if let Err(launch_err) = launch_app(&outcome.target_path, req_rechecked.silent_relaunch) {
        if let Ok(lock) = engine.try_acquire_owner_lock() {
            if let Ok(restored_app) = attempt_bounded_rollback_to_backup(
                engine.journal(),
                engine.adapter().as_ref(),
                engine.trust(),
                tx_id,
                &format!("candidate launch failed: {launch_err}"),
            ) {
                drop(lock);
                let _ = launch_app(&restored_app, req_rechecked.silent_relaunch);
            }
        }
        anyhow::bail!("launching newly installed Shell failed: {launch_err}");
    }

    // 6. Wait for persisted MATCHING BootReceiptRow (NEVER trust `pending_install_json.is_none()`!).
    let dl = Instant::now() + boot_ready_timeout;
    while Instant::now() < dl {
        if has_verified_boot_receipt(
            engine.journal(),
            tx_id,
            nonce,
            verified.id(),
            &verified.payload().bundle.tree_sha256,
            &outcome.target_path,
        )
        .unwrap_or(false)
        {
            if let Ok(cur) = std::env::current_exe() {
                cleanup_staged_helper_for_exe(&cur, &engine.store().staging_dir());
            }
            return Ok(());
        }
        thread::sleep(Duration::from_millis(50));
    }

    // 7. BootReady timed out: verify candidate exited & NO live owner holds engine.lock before bounded rollback!
    match engine.try_acquire_owner_lock() {
        Ok(lock) => {
            // Re-check receipt once under lock in case it landed right at deadline!
            if has_verified_boot_receipt(
                engine.journal(),
                tx_id,
                nonce,
                verified.id(),
                &verified.payload().bundle.tree_sha256,
                &outcome.target_path,
            )
            .unwrap_or(false)
            {
                if let Ok(cur) = std::env::current_exe() {
                    cleanup_staged_helper_for_exe(&cur, &engine.store().staging_dir());
                }
                return Ok(());
            }
            match attempt_bounded_rollback_to_backup(
                engine.journal(),
                engine.adapter().as_ref(),
                engine.trust(),
                tx_id,
                "candidate Shell failed to persist verified BootReceipt within timeout",
            ) {
                Ok(restored_app) => {
                    drop(lock);
                    let _ = launch_app(&restored_app, req_rechecked.silent_relaunch);
                    anyhow::bail!(
                        "candidate Shell did not confirm BootReady within {:?}; rolled back once to verified LKG",
                        boot_ready_timeout
                    );
                }
                Err(rb_err) => {
                    anyhow::bail!(
                        "candidate Shell did not confirm BootReady within {:?} and automatic LKG rollback stopped safely (preserved scene): {rb_err}",
                        boot_ready_timeout
                    );
                }
            }
        }
        Err(_) => {
            // Candidate (or another Shell owner) is STILL ALIVE! NEVER swap bundle under a live process!
            anyhow::bail!(
                "candidate Shell did not confirm BootReady within {:?}, but an owner process is still holding engine.lock; refused blind swap and preserved backup",
                boot_ready_timeout
            );
        }
    }
}

#[cfg(target_os = "macos")]
fn load_saved_settings(data_dir: &Path) -> snaildock_domain::Settings {
    std::fs::read(data_dir.join("settings.json"))
        .ok()
        .and_then(|raw| serde_json::from_slice(&raw).ok())
        .unwrap_or_default()
}

/// Fast cryptographically-verified runtime resolver for clean controlled Shell relaunches:
/// verifies the Ed25519 release envelope (<1ms) + direct SHA-256 of the single `snaildock-ui-worker`
/// binary (~25ms via hardware SHA-256) and confirms live `muxd`/`cored` protocol compatibility,
/// avoiding redundant full-bundle tree seals and `codesign --verify --deep --strict` before first
/// frame. Full bundle + codesign verification still executes immediately on the background
/// BootReady confirmation thread; returns `None` on any mismatch to fall back to full resolution.
#[cfg(target_os = "macos")]
fn fast_resolve_relaunch_runtime_binaries(
    engine: &UpdateEngine,
    bundled: &StartupBundledBinaries,
    live: &StartupLiveDaemons,
) -> Option<StartupRuntimeResolution> {
    let dep = engine.journal().load_deployment().ok()?;
    let target_rid = dep
        .pending_shell_release_id
        .or_else(|| {
            dep.current_runtime_set
                .as_ref()
                .and_then(|s| s.worker_release.as_deref())
                .and_then(|hex| ReleaseId::from_hex(hex).ok())
        })?;
    let verified_env = engine
        .store()
        .load_verified_envelope(target_rid, engine.trust())
        .ok()?;
    let payload = &verified_env.payload;
    if payload.build != bundled.shell_build {
        return None;
    }
    let worker_spec = payload.component(ComponentId::UiWorker)?;
    let muxd_spec = payload.component(ComponentId::Muxd)?;
    let cored_spec = payload.component(ComponentId::Cored)?;

    let store_app = engine
        .store()
        .release_dir(target_rid)
        .join(&payload.bundle.name);
    let worker_path = {
        let bundled_cand = bundled.worker_bin.as_deref();
        let store_cand = store_app.join(ComponentId::UiWorker.bundle_rel_path());
        if let Some(bp) = bundled_cand.filter(|p| p.is_file()) {
            if sha256_file_hex(bp).ok().as_deref() == Some(worker_spec.sha256.as_str()) {
                bp.to_path_buf()
            } else if store_cand.is_file()
                && sha256_file_hex(&store_cand).ok().as_deref() == Some(worker_spec.sha256.as_str())
            {
                store_cand
            } else {
                return None;
            }
        } else if store_cand.is_file()
            && sha256_file_hex(&store_cand).ok().as_deref() == Some(worker_spec.sha256.as_str())
        {
            store_cand
        } else {
            return None;
        }
    };

    // Fast path requires both live daemons to be reachable so we don't have to spawn unverified
    // helper daemons before full bundle verification finishes.
    if !live.muxd.as_ref().is_some_and(|m| m.reachable)
        || !live.cored.as_ref().is_some_and(|c| c.reachable)
    {
        return None;
    }

    let worker = ResolvedRoleBinary {
        role: ComponentId::UiWorker,
        path: worker_path,
        version: payload.version.clone(),
        build: payload.build,
        release_id: Some(target_rid),
        bootstrap_id: None,
        component_hash: worker_spec.sha256.clone(),
        protocols: if worker_spec.protocols.is_empty() {
            default_protocols_for_role(ComponentId::UiWorker)
        } else {
            worker_spec.protocols.clone()
        },
        from_live_daemon: false,
    };
    let mut muxd = ResolvedRoleBinary {
        role: ComponentId::Muxd,
        path: store_app.join(ComponentId::Muxd.bundle_rel_path()),
        version: payload.version.clone(),
        build: payload.build,
        release_id: Some(target_rid),
        bootstrap_id: None,
        component_hash: muxd_spec.sha256.clone(),
        protocols: if muxd_spec.protocols.is_empty() {
            default_protocols_for_role(ComponentId::Muxd)
        } else {
            muxd_spec.protocols.clone()
        },
        from_live_daemon: false,
    };
    let mut cored = ResolvedRoleBinary {
        role: ComponentId::Cored,
        path: store_app.join(ComponentId::Cored.bundle_rel_path()),
        version: payload.version.clone(),
        build: payload.build,
        release_id: Some(target_rid),
        bootstrap_id: None,
        component_hash: cored_spec.sha256.clone(),
        protocols: if cored_spec.protocols.is_empty() {
            default_protocols_for_role(ComponentId::Cored)
        } else {
            cored_spec.protocols.clone()
        },
        from_live_daemon: false,
    };
    let shell_protos = if bundled.shell_protocols.is_empty() {
        default_protocols_for_role(ComponentId::Shell)
    } else {
        bundled.shell_protocols.clone()
    };
    let mut notes = vec![format!(
        "fast-path verified worker {} for controlled relaunch (build {})",
        target_rid.to_hex(),
        payload.build
    )];
    verify_and_attach_live_daemons(
        &shell_protos,
        &worker,
        &mut muxd,
        &mut cored,
        live,
        &mut notes,
    )
    .ok()?;
    Some(StartupRuntimeResolution {
        worker,
        muxd,
        cored,
        used_fallback_lkg: false,
        manual_higher_build_detected: false,
        notes,
    })
}

#[cfg(target_os = "macos")]
fn can_defer_heavy_startup_recovery(
    engine: &UpdateEngine,
    running_bundle: Option<&Path>,
    shell_build: u64,
    relaunch_state: Option<&snaildock_domain::ShellRelaunchState>,
) -> bool {
    let Some(st) = relaunch_state else {
        return false;
    };
    if st.tx_id.is_none() || st.boot_nonce.is_none() {
        return false;
    }
    if st.target_build.is_some_and(|b| b != shell_build) {
        return false;
    }
    let Ok(dep) = engine.journal().load_deployment() else {
        return false;
    };
    if dep.status_meta.recovery_required_reason.is_some() {
        return false;
    }
    let Ok(open_attempts) = engine.journal().list_open_attempts() else {
        return false;
    };
    if open_attempts.iter().any(|a| {
        a.phase == snaildock_domain::UpdatePhase::RecoveryRequired
            || matches!(
                a.operation,
                snaildock_domain::UpdateOperation::Apply
                    | snaildock_domain::UpdateOperation::ReloadUi
            )
    }) {
        return false;
    }
    if let Some(ref raw) = dep.pending_install_json {
        let Ok(intent) = serde_json::from_str::<DurableInstallIntent>(raw) else {
            return false;
        };
        if intent.state != InstallIntentState::InstalledAwaitingBootReady
            || !intent.validate_controlled_artifact_paths()
        {
            return false;
        }
        if let Some(cur_bundle) = running_bundle {
            let canon_cur = fs::canonicalize(cur_bundle).unwrap_or_else(|_| cur_bundle.to_path_buf());
            let canon_tgt =
                fs::canonicalize(&intent.target_path).unwrap_or_else(|_| intent.target_path.clone());
            if canon_cur != canon_tgt {
                return false;
            }
        }
    }
    true
}

/// Launch the Tier 1 Immortal Window Shell on macOS with unified `UpdateEngine` + `UpgradeCoordinator`.
#[cfg(target_os = "macos")]
pub fn run_immortal_shell() -> Result<()> {
    use host_macos::imp::MacOsShellPresenter;
    use objc2::MainThreadMarker;

    let mtm = MainThreadMarker::new().ok_or_else(|| {
        anyhow::anyhow!("Tier 1 Immortal Shell must start on the macOS main thread")
    })?;
    let data_dir = snaildock_sys::app_data_dir();
    snaildock_sys::install_crash_log_panic_hook(
        data_dir.join("logs/crash.log"),
        "snaildock-shell",
        None,
    );

    // 1. Open unified UpdateEngine, acquire single-writer engine lock, and inspect relaunch state
    //    FIRST so a clean controlled Shell restart can paint its first frame in <400ms and run
    //    heavy full-bundle codesign + tree-seal verification immediately on a serialized background
    //    thread after visual cutover.
    let trust = resolve_trust_root_for_data_dir(&data_dir)?;
    let adapter = Arc::new(MacOsBundleAdapter::new());
    let engine = Arc::new(UpdateEngine::open(&data_dir, trust, adapter)?);
    let relay_cfg = relay::HandoffRelayClientConfig::from_env();
    let owner_lock = if relay_cfg.is_some() {
        let dl = Instant::now() + Duration::from_millis(500);
        loop {
            match engine.try_acquire_owner_lock() {
                Ok(l) => break l,
                Err(_) if Instant::now() < dl => thread::sleep(Duration::from_millis(10)),
                Err(e) => return Err(e.into()),
            }
        }
    } else {
        engine.try_acquire_owner_lock()?
    };
    let engine_owner_lock = Arc::new(parking_lot::Mutex::new(Some(owner_lock)));
    let mux_sock_default = mux_socket_path();
    let cored_sock_default = cored_socket_path();
    let running_bundle = snaildock_platform::current_app_bundle_path();
    let shell_build = snaildock_domain::compiled_build_number();

    let relaunch_state =
        match coordinator::inspect_relaunch_state_and_checkpoint(engine.store().root_dir(), 300) {
            coordinator::RelaunchStateInspection::Ready { state, .. } => Some(state),
            coordinator::RelaunchStateInspection::NotDeclared => None,
            coordinator::RelaunchStateInspection::DeclaredButFailed {
                state,
                code,
                reason,
            } => {
                eprintln!(
                    "[snaildock-shell] WARNING startup relaunch checkpoint inspection failed ({code:?}): {reason}; preserving recovery artifacts"
                );
                state
            }
        };

    let defer_heavy_startup_verify = can_defer_heavy_startup_recovery(
        &engine,
        running_bundle.as_deref(),
        shell_build,
        relaunch_state.as_ref(),
    );

    let (mut recovery_blocked, mut recovery_block_reason) = if defer_heavy_startup_verify {
        (false, None)
    } else {
        let startup_rec = execute_production_startup_recovery(
            &engine,
            Some(&mux_sock_default),
            Some(&cored_sock_default),
            env!("CARGO_PKG_VERSION"),
        );
        match &startup_rec {
            StartupReconciliation::RecoveryBlocked { reason } => {
                eprintln!("[snaildock-shell] CRITICAL startup update recovery blocked: {reason}");
                (true, Some(reason.clone()))
            }
            StartupReconciliation::PendingBootConfirmation { tx_id, release_id } => {
                eprintln!(
                    "[snaildock-shell] startup reconciled install tx {tx_id} (release {}); awaiting measured BootReady proof",
                    release_id.to_hex()
                );
                (false, None)
            }
            StartupReconciliation::RestoredToLkg { tx_id, reason } => {
                eprintln!("[snaildock-shell] startup restored LKG for tx {tx_id}: {reason}");
                (false, None)
            }
            StartupReconciliation::Clean => (false, None),
        }
    };

    // 2. Import BootstrapAnchor from the running verified `.app` bundle ONLY when recovery is not
    //    blocked (deferred to background thread on fast clean relaunch).
    if !recovery_blocked && !defer_heavy_startup_verify {
        if let Some(ref cur_bundle) = running_bundle {
            let _ = engine.import_bootstrap_anchor(cur_bundle);
        }
    }

    // 3. Probe live daemons first, then resolve each role independently from verified sources
    //    (supports legal mixed generations, manual higher-build installs, LKG fallback, and
    //    fail-closed RecoveryRequired per R07).
    let live_daemons = probe_startup_live_daemons(
        &engine,
        &mux_sock_default,
        &cored_sock_default,
        env!("CARGO_PKG_VERSION"),
    );
    let bundled = StartupBundledBinaries {
        app_bundle_path: running_bundle.clone(),
        shell_version: env!("CARGO_PKG_VERSION").to_string(),
        shell_build,
        shell_protocols: default_protocols_for_role(ComponentId::Shell),
        worker_bin: resolve_bundled_helper_binary("snaildock-ui-worker", None),
        muxd_bin: resolve_bundled_helper_binary("snaildock-muxd", Some("SnailDockMuxd.app")),
        cored_bin: resolve_bundled_helper_binary("snaildock-cored", Some("SnailDockCored.app")),
    };
    let fast_res = if defer_heavy_startup_verify {
        fast_resolve_relaunch_runtime_binaries(&engine, &bundled, &live_daemons)
    } else {
        None
    };
    let (active_worker_bin, muxd_bin, cored_bin, active_ver) = if let Some(res) = fast_res {
        for note in &res.notes {
            eprintln!("[snaildock-shell] startup runtime resolution: {note}");
        }
        (
            res.worker.path,
            res.muxd.path,
            res.cored.path,
            res.worker.version,
        )
    } else {
        match resolve_startup_runtime_binaries(&engine, &bundled, &live_daemons) {
            Ok(res) => {
                for note in &res.notes {
                    eprintln!("[snaildock-shell] startup runtime resolution: {note}");
                }
                (
                    res.worker.path,
                    res.muxd.path,
                    res.cored.path,
                    res.worker.version,
                )
            }
            Err(err) => {
                eprintln!("[snaildock-shell] CRITICAL startup runtime resolution failed (RecoveryRequired): {err}");
                recovery_blocked = true;
                if recovery_block_reason.is_none() {
                    recovery_block_reason = Some(err.message.clone());
                }
                if let Ok(mut dep) = engine.journal().load_deployment() {
                    dep.status_meta.recovery_required_reason = Some(err.message.clone());
                    let _ = engine.journal().save_deployment(&dep);
                }
                let fallback_w = bundled
                    .worker_bin
                    .clone()
                    .ok_or_else(|| anyhow::anyhow!("missing bundled snaildock-ui-worker: {err}"))?;
                let fallback_m = bundled
                    .muxd_bin
                    .clone()
                    .ok_or_else(|| anyhow::anyhow!("missing bundled snaildock-muxd: {err}"))?;
                let fallback_c = bundled
                    .cored_bin
                    .clone()
                    .ok_or_else(|| anyhow::anyhow!("missing bundled snaildock-cored: {err}"))?;
                (
                    fallback_w,
                    fallback_m,
                    fallback_c,
                    env!("CARGO_PKG_VERSION").to_string(),
                )
            }
        }
    };
    // P1-05: When `recovery_blocked`, NEVER spawn unverified fallback daemons — keep existing socket
    // paths for read-only inspection only!
    let (mux_sock, cored_sock) = if recovery_blocked {
        (mux_sock_default, cored_sock_default)
    } else {
        ensure_tier3_daemons_running(&data_dir, &muxd_bin, &cored_bin)
    };

    let settings = load_saved_settings(&data_dir);
    let saved_geom = &settings.window_geometry;
    let silent_relaunch = relay_cfg.as_ref().is_some_and(|c| c.mode.is_silent())
        || relaunch_state.as_ref().is_some_and(|s| s.silent)
        || snaildock_platform::is_silent_relaunch_env();
    let saved_frame = relaunch_state.as_ref().and_then(|s| s.frame);
    let target_display_uuid = relaunch_state
        .as_ref()
        .and_then(|s| s.display_uuid.clone())
        .or_else(|| saved_geom.display_uuid.clone());
    let was_fullscreen = relaunch_state
        .as_ref()
        .map(|s| s.was_fullscreen)
        .unwrap_or(saved_geom.fullscreen);
    let was_borderless = relaunch_state
        .as_ref()
        .is_some_and(|s| s.was_borderless_fullscreen);
    let (init_w, init_h) = saved_frame
        .map(|f| (f[2] as f32, f[3] as f32))
        .or_else(|| {
            (saved_geom.has_saved_bounds && saved_geom.width >= 480.0 && saved_geom.height >= 360.0)
                .then_some((saved_geom.width, saved_geom.height))
        })
        .unwrap_or((1360.0, 860.0));

    let _desc = if let Some(ref rcfg) = relay_cfg {
        MacOsShellPresenter::bootstrap_for_relay(
            mtm,
            "SnailDock",
            init_w,
            init_h,
            saved_frame,
            target_display_uuid.as_deref(),
            was_borderless,
            rcfg.mode,
        )?
    } else {
        MacOsShellPresenter::bootstrap_primary_window(
            mtm,
            "SnailDock",
            init_w,
            init_h,
            !silent_relaunch && was_fullscreen && !was_borderless,
            was_borderless,
            saved_frame,
            target_display_uuid.as_deref(),
            silent_relaunch,
            silent_relaunch && was_fullscreen && !was_borderless,
        )?
    };

    let bundled_worker = resolve_bundled_helper_binary("snaildock-ui-worker", None)
        .ok_or_else(|| anyhow::anyhow!("missing bundled snaildock-ui-worker helper binary"))?;
    let cfg = OrchestratorConfig {
        data_dir,
        shell_version: env!("CARGO_PKG_VERSION").to_string(),
        shell_build,
        cored_socket: Some(cored_sock),
        muxd_socket: Some(mux_sock),
        prefer_iosurface: true,
        bundled_worker_fallback: Some(bundled_worker),
        shell_control_socket: Some(shell_control_socket_path()),
        silent_relaunch,
        recovery_blocked,
        ..Default::default()
    };
    let presenter = Arc::new(MacOsShellPresenter);
    let orch = ShellOrchestrator::new(cfg, presenter);

    let policy = UpdatePolicy {
        auto_check: settings.auto_check_updates && !recovery_blocked,
        auto_install: settings.auto_install_updates && !recovery_blocked,
        allow_background_shell_restart: settings.allow_background_shell_restart && !recovery_blocked,
        ..Default::default()
    };
    // R11: Never `.unwrap_or_default()` an invalid custom proxy into `System`; preserve it so
    // app startup succeeds undisturbed while network update checks/downloads fail closed with `ProxyInvalid`!
    let proxy = UpdateProxy::from_config_unchecked(&settings.proxy);
    let coord = UpgradeCoordinator::new(Arc::clone(&engine), orch.clone(), policy, proxy);
    coord.attach_engine_owner_lock(Arc::clone(&engine_owner_lock));
    if recovery_blocked {
        coord.set_recovery_blocked(
            recovery_block_reason
                .or_else(|| Some("startup update recovery blocked".to_string())),
        );
    }
    orch.attach_coordinator(coord.clone());
    MacOsShellPresenter::attach_orchestrator(orch.clone());

    if relay_cfg.is_none() {
        if let Err(e) = orch.start_control_server() {
            eprintln!("[snaildock-shell] warning: failed to bind shell control socket: {e}");
        }
    }
    if let Err(e) = orch.start_initial_worker(&active_worker_bin, &active_ver) {
        orch.shutdown_all();
        return Err(e);
    }

    // 4b. Restore relaunch draft/layout checkpoint synchronously before visual cutover / event loop
    //     (fast ~100-300ms; fails closed immediately if checkpoint delivery fails).
    let (restored_state, restore_status) = execute_startup_relaunch_restore_only(
        &engine,
        &orch,
        &coord,
        recovery_blocked,
        300,
        Duration::from_secs(3),
    );
    let restore_failed = matches!(
        restore_status,
        StartupRelaunchRestoreStatus::DeclaredButFailed { .. }
    );

    // Commit the Worker's freshly rendered post-handoff IOSurface directly to CALayer BEFORE
    // revealing windows or taking over from Old Shell!
    MacOsShellPresenter::flush_presented_surfaces_on_main(mtm);

    // 4c. Complete Dual-Window Overlap Relay visual cutover with Old Shell.
    if let Some(ref rcfg) = relay_cfg {
        let focused_wid = restored_state
            .as_ref()
            .and_then(|s| s.focused_window_id);
        match rcfg.mode {
            relay::HandoffRelayMode::Windowed => {
                MacOsShellPresenter::reveal_relay_windowed_on_main(mtm, false);
                let _ = relay::notify_handoff_cutover_complete(rcfg);
                let _ = relay::wait_for_old_shell_exit(rcfg.old_pid, Duration::from_millis(500));
                MacOsShellPresenter::promote_relay_app_to_regular(mtm, true, focused_wid);
            }
            relay::HandoffRelayMode::SilentBackground => {
                MacOsShellPresenter::reveal_relay_windowed_on_main(mtm, true);
                let _ = relay::notify_handoff_cutover_complete(rcfg);
                let _ = relay::wait_for_old_shell_exit(rcfg.old_pid, Duration::from_millis(500));
                MacOsShellPresenter::promote_relay_app_to_regular(mtm, false, None);
            }
            relay::HandoffRelayMode::SilentBackgroundFullscreen => {
                // Keep window ordered out off-screen with `pending_deferred_fullscreen = true`;
                // Old Shell exits its off-screen fullscreen Space with zero animation on screen!
                let _ = relay::notify_handoff_cutover_complete(rcfg);
                let _ = relay::wait_for_old_shell_exit(rcfg.old_pid, Duration::from_millis(500));
                MacOsShellPresenter::promote_relay_app_to_regular(mtm, false, None);
            }
            relay::HandoffRelayMode::Fullscreen => {
                MacOsShellPresenter::show_fullscreen_relay_cover_on_main(mtm);
                let _ = relay::notify_handoff_cutover_complete(rcfg);
                let _ = relay::wait_for_old_shell_exit(rcfg.old_pid, Duration::from_millis(500));
                MacOsShellPresenter::enter_fullscreen_after_relay_on_main(mtm);
            }
        }
        if let Err(e) = orch.start_control_server() {
            eprintln!("[snaildock-shell] warning: failed to bind shell control socket after relay: {e}");
        }
    }

    // 5. Run heavy full-bundle cryptographic verification, codesign check, BootReceipt persistence,
    //    and backup/checkpoint cleanup asynchronously on a serialized background thread so AppKit
    //    starts presenting IOSurface frames immediately instead of starving the main run loop!
    if !recovery_blocked && !restore_failed {
        let bg_engine = Arc::clone(&engine);
        let bg_orch = orch.clone();
        let bg_coord = coord.clone();
        let bg_bundle = running_bundle.clone();
        let bg_mux_sock = mux_socket_path();
        let bg_cored_sock = cored_socket_path();
        let _ = thread::Builder::new()
            .name("shell-boot-verify".into())
            .spawn(move || {
                let boot_blocked = bg_coord.run_serialized_maintenance(|| {
                    if defer_heavy_startup_verify {
                        let rec = execute_production_startup_recovery(
                            &bg_engine,
                            Some(&bg_mux_sock),
                            Some(&bg_cored_sock),
                            env!("CARGO_PKG_VERSION"),
                        );
                        if let StartupReconciliation::RecoveryBlocked { reason } = rec {
                            eprintln!(
                                "[snaildock-shell] CRITICAL deferred startup recovery blocked: {reason}"
                            );
                            bg_coord.set_recovery_blocked(Some(reason));
                            return true;
                        }
                        if let Some(ref cur_bundle) = bg_bundle {
                            let _ = bg_engine.import_bootstrap_anchor(cur_bundle);
                        }
                    }
                    let _ = confirm_startup_boot_ready_only(
                        &bg_engine,
                        &bg_orch,
                        &bg_coord,
                        bg_bundle.as_deref(),
                        env!("CARGO_PKG_VERSION"),
                        shell_build,
                        false,
                        restored_state.as_ref(),
                        restore_status,
                    );
                    false
                });
                if !boot_blocked {
                    bg_coord.start_background_scheduler();
                }
            });
    } else if !recovery_blocked {
        coord.start_background_scheduler();
    }
    MacOsShellPresenter::run_event_loop(mtm, silent_relaunch);
    coord.shutdown();
    orch.shutdown_all();
    Ok(())
}

#[cfg(not(target_os = "macos"))]
pub fn run_immortal_shell() -> Result<()> {
    bail!("Tier 1 Immortal Window Shell is only implemented for macOS")
}

const RELAUNCH_CHECKPOINT_RECOVERY_PREFIX: &str = "relaunch_checkpoint_recovery_required";

/// Tri-state startup relaunch draft/window restore classification (P0-03, R06, DATA-01).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartupRelaunchRestoreStatus {
    /// Explicitly no relaunch state or checkpoint was declared on disk.
    NotDeclared,
    /// Declared relaunch state and checkpoint (if any) were delivered and confirmed across all
    /// host windows.
    RestoredAndConfirmed,
    /// A relaunch state or checkpoint was declared, but failed validation, loading, or per-window
    /// Worker consumption confirmation. State, checkpoint, and install backup are preserved;
    /// `BootReady` and automatic cleanup are blocked!
    DeclaredButFailed {
        code: snaildock_update::UpdateErrorCode,
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartupBootConfirmationReport {
    pub relaunch_restore: StartupRelaunchRestoreStatus,
    pub window_and_drafts_restored: bool,
    pub boot_ready_confirmed: bool,
    pub boot_outcome: Option<snaildock_update::BootReadyOutcome>,
    pub boot_ready_error: Option<String>,
}

fn record_relaunch_checkpoint_recovery_required(
    engine: &Arc<UpdateEngine>,
    coord: &UpgradeCoordinator,
    relaunch_tx_id: Option<&str>,
    code: UpdateErrorCode,
    reason: &str,
) -> String {
    let diag = format!(
        "{RELAUNCH_CHECKPOINT_RECOVERY_PREFIX} ({}): {reason}",
        code.as_str()
    );
    if let Ok(mut dep) = engine.journal().load_deployment() {
        dep.status_meta.recovery_required_reason = Some(diag.clone());
        let _ = engine.journal().save_deployment(&dep);
    }
    let err = UpdateError::new(ErrorStage::Recover, code, diag.clone());
    snaildock_update::record_relaunch_boot_verification_failure(
        engine.journal(),
        relaunch_tx_id,
        &err,
    );
    let _ = coord.refresh_snapshot_from_journal();
    diag
}

fn clear_relaunch_checkpoint_recovery_required_if_owned(
    engine: &Arc<UpdateEngine>,
    recovery_blocked: bool,
) {
    if recovery_blocked {
        return;
    }
    if let Ok(mut dep) = engine.journal().load_deployment() {
        if dep
            .status_meta
            .recovery_required_reason
            .as_deref()
            .is_some_and(|r| r.starts_with(RELAUNCH_CHECKPOINT_RECOVERY_PREFIX))
        {
            dep.status_meta.recovery_required_reason = None;
            let _ = engine.journal().save_deployment(&dep);
        }
    }
}

/// Phase 1 of startup relaunch confirmation: inspect `shell_relaunch_state.json`, verify and
/// deliver the `0600` draft/layout checkpoint to the active Worker across all host windows.
/// Fast and synchronous; records `relaunch_checkpoint_recovery_required` immediately on failure.
pub fn execute_startup_relaunch_restore_only(
    engine: &Arc<UpdateEngine>,
    orch: &ShellOrchestrator,
    coord: &UpgradeCoordinator,
    recovery_blocked: bool,
    relaunch_max_age_secs: i64,
    handoff_timeout: Duration,
) -> (
    Option<snaildock_domain::ShellRelaunchState>,
    StartupRelaunchRestoreStatus,
) {
    let inspection = coordinator::inspect_relaunch_state_and_checkpoint(
        engine.store().root_dir(),
        relaunch_max_age_secs,
    );

    let (relaunch_state, relaunch_restore) = match inspection {
        coordinator::RelaunchStateInspection::NotDeclared => {
            (None, StartupRelaunchRestoreStatus::NotDeclared)
        }
        coordinator::RelaunchStateInspection::DeclaredButFailed {
            state,
            code,
            reason,
        } => {
            let _ = record_relaunch_checkpoint_recovery_required(
                engine,
                coord,
                state.as_ref().and_then(|s| s.tx_id.as_deref()),
                code,
                &reason,
            );
            return (
                state,
                StartupRelaunchRestoreStatus::DeclaredButFailed { code, reason },
            );
        }
        coordinator::RelaunchStateInspection::Ready { state, checkpoint } => {
            if let Some(env) = checkpoint {
                let restore_tx = state.tx_id.as_deref().unwrap_or("relaunch-restore");
                if let Err(err) =
                    orch.deliver_initial_relaunch_handoff(restore_tx, env, handoff_timeout)
                {
                    let reason = format!(
                        "worker failed per-window restart checkpoint confirmation: {err}"
                    );
                    let code = UpdateErrorCode::RecoveryRequired;
                    let _ = record_relaunch_checkpoint_recovery_required(
                        engine,
                        coord,
                        state.tx_id.as_deref(),
                        code,
                        &reason,
                    );
                    return (
                        Some(state),
                        StartupRelaunchRestoreStatus::DeclaredButFailed { code, reason },
                    );
                }
            }
            (Some(state), StartupRelaunchRestoreStatus::RestoredAndConfirmed)
        }
    };

    clear_relaunch_checkpoint_recovery_required_if_owned(engine, recovery_blocked);
    (relaunch_state, relaunch_restore)
}

/// Phase 2 of startup relaunch confirmation: verify active Worker & daemons, run full bundle +
/// Apple codesign verification via `verify_and_confirm_boot_ready`, sync live Worker provenance
/// into the journal, and clean up confirmed backup & relaunch checkpoint files.
#[allow(clippy::too_many_arguments)]
pub fn confirm_startup_boot_ready_only(
    engine: &Arc<UpdateEngine>,
    orch: &ShellOrchestrator,
    coord: &UpgradeCoordinator,
    running_bundle: Option<&Path>,
    running_version: &str,
    shell_build: u64,
    recovery_blocked: bool,
    relaunch_state: Option<&snaildock_domain::ShellRelaunchState>,
    relaunch_restore: StartupRelaunchRestoreStatus,
) -> StartupBootConfirmationReport {
    if let StartupRelaunchRestoreStatus::DeclaredButFailed { ref code, ref reason } =
        relaunch_restore
    {
        let diag = format!(
            "{RELAUNCH_CHECKPOINT_RECOVERY_PREFIX} ({}): {reason}",
            code.as_str()
        );
        return StartupBootConfirmationReport {
            relaunch_restore,
            window_and_drafts_restored: false,
            boot_ready_confirmed: false,
            boot_outcome: None,
            boot_ready_error: Some(diag),
        };
    }

    let mut boot_ready_confirmed = false;
    let mut boot_outcome = None;
    let mut boot_ready_error = None;
    if !recovery_blocked {
        if let Some(cur_bundle) = running_bundle {
            let (worker_first_frame_ok, worker_main_thread_ok) =
                orch.probe_active_worker_health(Duration::from_secs(3));
            let (muxd_healthy, cored_healthy, cored_authority_ok) =
                coord.probe_daemon_boot_health();
            let evidence = BootVerificationEvidence {
                running_bundle_path: cur_bundle.to_path_buf(),
                running_version: running_version.to_string(),
                running_build: shell_build,
                running_shell_pid: std::process::id(),
                running_shell_pid_start_identity: current_pid_start_identity(),
                relaunch_tx_id: relaunch_state.and_then(|s| s.tx_id.clone()),
                relaunch_nonce: relaunch_state.and_then(|s| s.boot_nonce.clone()),
                worker_first_frame_ok,
                worker_main_thread_ok,
                window_and_drafts_restored: true,
                muxd_healthy,
                cored_healthy,
                cored_authority_ok,
            };
            match verify_and_confirm_boot_ready(
                engine.store(),
                engine.trust(),
                engine.adapter().as_ref(),
                engine.journal(),
                &evidence,
                None,
            ) {
                Ok(outcome) => {
                    if let snaildock_update::BootReadyOutcome::Confirmed { ref receipt, .. } =
                        outcome
                    {
                        boot_ready_confirmed = true;
                        // Sync live active UiWorker provenance into journal (essential when
                        // `--restart-shell` skipped in-place Worker cutover in the exiting Shell).
                        if let Some(rid) = receipt.release_id {
                            if let Ok(env) =
                                engine.store().load_verified_envelope(rid, engine.trust())
                            {
                                if let Some(w_spec) = env.payload.component(ComponentId::UiWorker) {
                                    if let Some(w_hash) = orch.active_worker_hash() {
                                        if w_spec.sha256 == w_hash {
                                            let now = chrono::Utc::now().timestamp();
                                            let w_pid = orch.active_worker_pid().unwrap_or(0);
                                            let _ = engine.journal().upsert_component_instance(
                                                &ComponentInstanceRow {
                                                    role: ComponentId::UiWorker,
                                                    release_id: Some(rid),
                                                    bootstrap_id: None,
                                                    component_hash: w_hash,
                                                    build_id: w_spec.build_id.clone(),
                                                    pid: w_pid,
                                                    pid_start_identity: (w_pid != 0)
                                                        .then(|| read_pid_start_identity(w_pid))
                                                        .flatten()
                                                        .unwrap_or_default(),
                                                    exec_generation: 0,
                                                    protocol_json: serde_json::to_string(
                                                        &w_spec.protocols,
                                                    )
                                                    .unwrap_or_else(|_| "{}".into()),
                                                    writer_epoch: orch.active_worker_generation(),
                                                    health: "healthy".into(),
                                                    tx_id: Some(receipt.tx_id.clone()),
                                                    updated_at: now,
                                                },
                                            );
                                            if let Ok(mut dep) = engine.journal().load_deployment() {
                                                if let Some(ref mut rt) = dep.current_runtime_set {
                                                    rt.worker_release = Some(rid.to_hex());
                                                    rt.verified_healthy_at = Some(now);
                                                    dep.last_known_good_set = Some(rt.clone());
                                                }
                                                let _ = engine.journal().save_deployment(&dep);
                                            }
                                        }
                                    }
                                } else if let Ok(mut dep) = engine.journal().load_deployment() {
                                    // 3-component 2-process bundle: no separate `ui_worker` / `cored` role;
                                    // advance `shell_release`, `muxd_release`, and `hook_release` to `rid`.
                                    let now = chrono::Utc::now().timestamp();
                                    let hex = rid.to_hex();
                                    let set = RuntimeSetRecord {
                                        set_id: format!("set-{hex}"),
                                        shell_release: Some(hex.clone()),
                                        worker_release: None,
                                        muxd_release: Some(hex.clone()),
                                        cored_release: None,
                                        hook_release: Some(hex),
                                        verified_healthy_at: Some(now),
                                    };
                                    dep.current_runtime_set = Some(set.clone());
                                    dep.last_known_good_set = Some(set);
                                    dep.pending_shell_release_id = None;
                                    let _ = engine.journal().save_deployment(&dep);
                                }
                            }
                        }
                    }
                    if let snaildock_update::BootReadyOutcome::NoPendingInstall = outcome {
                        // Clean restart on an already-confirmed `.app` (e.g. explicit `--restart-shell`
                        // when disk bundle already matched): mark the restart attempt terminal so
                        // `snaildock update ... --restart-shell --wait` completes with exit code 0!
                        if let Some(rtx) = relaunch_state.and_then(|s| s.tx_id.as_deref()) {
                            if let Ok(Some(mut att)) = engine.journal().load_attempt(rtx) {
                                att.phase = snaildock_domain::UpdatePhase::FullyApplied;
                                att.status = snaildock_update::AttemptStatus::Completed;
                                att.cleanup_pending = false;
                                att.updated_at = chrono::Utc::now().timestamp();
                                let _ = engine.journal().save_attempt(&att);
                            }
                        }
                    }
                    boot_outcome = Some(outcome);
                    if let Some(st) = relaunch_state {
                        coordinator::confirm_relaunch_checkpoint_restored(
                            engine.store().root_dir(),
                            st,
                        );
                    }
                    let _ = coord.refresh_snapshot_from_journal();
                }
                Err(e) => {
                    boot_ready_error = Some(e.to_string());
                    snaildock_update::record_relaunch_boot_verification_failure(
                        engine.journal(),
                        evidence.relaunch_tx_id.as_deref(),
                        &e,
                    );
                    let _ = coord.refresh_snapshot_from_journal();
                }
            }
        } else if let Some(st) = relaunch_state {
            let has_pending_install = engine
                .journal()
                .load_deployment()
                .ok()
                .and_then(|d| d.pending_install_json)
                .is_some();
            if !has_pending_install {
                coordinator::confirm_relaunch_checkpoint_restored(engine.store().root_dir(), st);
            }
        }
    }

    StartupBootConfirmationReport {
        relaunch_restore,
        window_and_drafts_restored: true,
        boot_ready_confirmed,
        boot_outcome,
        boot_ready_error,
    }
}

#[allow(clippy::too_many_arguments)]
pub fn execute_startup_relaunch_restore_and_boot_ready(
    engine: &Arc<UpdateEngine>,
    orch: &ShellOrchestrator,
    coord: &UpgradeCoordinator,
    running_bundle: Option<&Path>,
    running_version: &str,
    shell_build: u64,
    recovery_blocked: bool,
    relaunch_max_age_secs: i64,
    handoff_timeout: Duration,
) -> StartupBootConfirmationReport {
    let (relaunch_state, relaunch_restore) = execute_startup_relaunch_restore_only(
        engine,
        orch,
        coord,
        recovery_blocked,
        relaunch_max_age_secs,
        handoff_timeout,
    );
    confirm_startup_boot_ready_only(
        engine,
        orch,
        coord,
        running_bundle,
        running_version,
        shell_build,
        recovery_blocked,
        relaunch_state.as_ref(),
        relaunch_restore,
    )
}

pub use snaildock_runtime::isolated_rehearsal::{
    run_isolated_headless_worker_from_env, verify_isolated_rehearsal_containment,
};

/// Configuration for the isolated headless Tier 1 Shell rehearsal host (`P1-06`).
/// All paths MUST canonicalize strictly inside `isolation_root`, and the running executable MUST
/// canonicalize strictly inside `app_bundle`.
#[derive(Debug, Clone)]
pub struct IsolatedShellHostOptions {
    pub isolation_root: PathBuf,
    pub app_bundle: PathBuf,
    pub data_dir: PathBuf,
    pub shell_ctl_socket: PathBuf,
    pub mux_socket: PathBuf,
    pub cored_socket: PathBuf,
    pub release_api_base: Option<String>,
    pub handoff_state_file: Option<PathBuf>,
    pub pid_file: Option<PathBuf>,
    pub stop_file: Option<PathBuf>,
    pub inject_fail_boot_build: Option<u64>,
    pub probation_ms: Option<u64>,
    pub drive_live_input_20hz: bool,
}

impl IsolatedShellHostOptions {
    fn to_json_value(&self) -> serde_json::Value {
        serde_json::json!({
            "isolation_root": self.isolation_root,
            "app_bundle": self.app_bundle,
            "data_dir": self.data_dir,
            "shell_ctl_socket": self.shell_ctl_socket,
            "mux_socket": self.mux_socket,
            "cored_socket": self.cored_socket,
            "release_api_base": self.release_api_base,
            "handoff_state_file": self.handoff_state_file,
            "pid_file": self.pid_file,
            "stop_file": self.stop_file,
            "inject_fail_boot_build": self.inject_fail_boot_build,
            "probation_ms": self.probation_ms,
            "drive_live_input_20hz": self.drive_live_input_20hz,
        })
    }

    fn from_json_value(v: &serde_json::Value) -> Result<Self> {
        let req_path = |k: &str| -> Result<PathBuf> {
            v.get(k)
                .and_then(|x| x.as_str())
                .map(PathBuf::from)
                .ok_or_else(|| anyhow::anyhow!("missing string field '{k}' in isolated host options"))
        };
        let opt_path = |k: &str| -> Option<PathBuf> {
            v.get(k).and_then(|x| x.as_str()).map(PathBuf::from)
        };
        Ok(Self {
            isolation_root: req_path("isolation_root")?,
            app_bundle: req_path("app_bundle")?,
            data_dir: req_path("data_dir")?,
            shell_ctl_socket: req_path("shell_ctl_socket")?,
            mux_socket: req_path("mux_socket")?,
            cored_socket: req_path("cored_socket")?,
            release_api_base: v
                .get("release_api_base")
                .and_then(|x| x.as_str())
                .map(str::to_string),
            handoff_state_file: opt_path("handoff_state_file"),
            pid_file: opt_path("pid_file"),
            stop_file: opt_path("stop_file"),
            inject_fail_boot_build: v.get("inject_fail_boot_build").and_then(|x| x.as_u64()),
            probation_ms: v.get("probation_ms").and_then(|x| x.as_u64()),
            drive_live_input_20hz: v
                .get("drive_live_input_20hz")
                .and_then(|x| x.as_bool())
                .unwrap_or(false),
        })
    }
}

const ISOLATED_HOST_RELAUNCH_DESC_FILE: &str = "isolated_shell_host_relaunch.json";

fn save_isolated_shell_host_relaunch_descriptor(opts: &IsolatedShellHostOptions) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let locks_dir = opts.data_dir.join("update/locks");
    fs::create_dir_all(&locks_dir)?;
    let _ = fs::set_permissions(&locks_dir, fs::Permissions::from_mode(0o700));
    let desc_path = locks_dir.join(ISOLATED_HOST_RELAUNCH_DESC_FILE);
    snaildock_sys::write_json_durable(&desc_path, &opts.to_json_value())?;
    let _ = fs::set_permissions(&desc_path, fs::Permissions::from_mode(0o600));
    Ok(())
}

fn try_load_isolated_shell_host_relaunch_descriptor(
    data_dir: &Path,
    app_path: &Path,
) -> Result<Option<IsolatedShellHostOptions>> {
    let desc_path = data_dir
        .join("update/locks")
        .join(ISOLATED_HOST_RELAUNCH_DESC_FILE);
    let Ok(meta) = fs::symlink_metadata(&desc_path) else {
        return Ok(None);
    };
    anyhow::ensure!(
        meta.is_file() && !meta.file_type().is_symlink(),
        "isolated_shell_host_relaunch.json must be a regular non-symlink file"
    );
    let raw = fs::read(&desc_path)?;
    let val: serde_json::Value = serde_json::from_slice(&raw)?;
    let mut opts = IsolatedShellHostOptions::from_json_value(&val)?;
    opts.app_bundle = app_path.to_path_buf();
    verify_isolated_rehearsal_containment(
        &opts.isolation_root,
        &[
            ("app_bundle", &opts.app_bundle),
            ("data_dir", &opts.data_dir),
            ("shell_ctl_socket", &opts.shell_ctl_socket),
            ("mux_socket", &opts.mux_socket),
            ("cored_socket", &opts.cored_socket),
        ],
        None,
    )?;
    Ok(Some(opts))
}

fn build_isolated_shell_host_cli_args(opts: &IsolatedShellHostOptions) -> Vec<String> {
    let mut a = vec![
        "update".to_string(),
        "_isolated-shell-host".to_string(),
        "--isolation-root".to_string(),
        opts.isolation_root.to_string_lossy().into_owned(),
        "--app-bundle".to_string(),
        opts.app_bundle.to_string_lossy().into_owned(),
        "--data-dir".to_string(),
        opts.data_dir.to_string_lossy().into_owned(),
        "--shell-ctl-socket".to_string(),
        opts.shell_ctl_socket.to_string_lossy().into_owned(),
        "--mux-socket".to_string(),
        opts.mux_socket.to_string_lossy().into_owned(),
        "--cored-socket".to_string(),
        opts.cored_socket.to_string_lossy().into_owned(),
    ];
    if let Some(ref api) = opts.release_api_base {
        a.push("--release-api-base".into());
        a.push(api.clone());
    }
    if let Some(ref hf) = opts.handoff_state_file {
        a.push("--handoff-state-file".into());
        a.push(hf.to_string_lossy().into_owned());
    }
    if let Some(ref pf) = opts.pid_file {
        a.push("--pid-file".into());
        a.push(pf.to_string_lossy().into_owned());
    }
    if let Some(ref sf) = opts.stop_file {
        a.push("--stop-file".into());
        a.push(sf.to_string_lossy().into_owned());
    }
    if let Some(fb) = opts.inject_fail_boot_build {
        a.push("--inject-fail-boot-build".into());
        a.push(fb.to_string());
    }
    if let Some(pms) = opts.probation_ms {
        a.push("--probation-ms".into());
        a.push(pms.to_string());
    }
    if opts.drive_live_input_20hz {
        a.push("--drive-live-input-20hz".into());
    }
    a
}

fn spawn_isolated_shell_host_detached(
    opts: &IsolatedShellHostOptions,
    wait_for_pid: u32,
) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let canon_root = verify_isolated_rehearsal_containment(
        &opts.isolation_root,
        &[
            ("app_bundle", &opts.app_bundle),
            ("data_dir", &opts.data_dir),
            ("shell_ctl_socket", &opts.shell_ctl_socket),
            ("mux_socket", &opts.mux_socket),
            ("cored_socket", &opts.cored_socket),
        ],
        None,
    )?;
    let bin = opts.app_bundle.join("Contents/MacOS/snaildock");
    anyhow::ensure!(
        bin.is_file(),
        "missing target snaildock executable at {}",
        bin.display()
    );
    let cli_args = build_isolated_shell_host_cli_args(opts);
    let log_path = opts.data_dir.join("logs/isolated-shell-host.log");
    if let Some(parent) = log_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if wait_for_pid == 0 {
        let log_f = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)?;
        let err_f = log_f.try_clone()?;
        Command::new(&bin)
            .args(&cli_args)
            .env("SNAILDOCK_DATA_DIR", &opts.data_dir)
            .env("SNAILDOCK_ISOLATION_ROOT", &canon_root)
            .stdin(Stdio::null())
            .stdout(Stdio::from(log_f))
            .stderr(Stdio::from(err_f))
            .spawn()
            .with_context(|| format!("spawn isolated shell host {}", bin.display()))?;
        return Ok(());
    }

    // Stage an out-of-bundle helper inside `isolation_root/.relaunch-helper/` so if the newly
    // installed candidate exits without confirming BootReady, bounded LKG rollback swaps
    // `app_bundle` ONLY AFTER the candidate process has completely exited (never while alive!).
    let helper_dir = canon_root.join(".relaunch-helper");
    fs::create_dir_all(&helper_dir)?;
    let _ = fs::set_permissions(&helper_dir, fs::Permissions::from_mode(0o700));
    let helper_bin = helper_dir.join("snaildock");
    fs::copy(&bin, &helper_bin)?;
    let _ = fs::set_permissions(&helper_bin, fs::Permissions::from_mode(0o755));

    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c").arg(
        r#"pid="$1"; bin="$2"; helper="$3"; root="$4"; data="$5"; app="$6"; log="$7"; shift 7;
           i=0; while kill -0 "$pid" 2>/dev/null && [ $i -lt 400 ]; do sleep 0.02; i=$((i+1)); done;
           "$bin" "$@" >>"$log" 2>&1
           rc=$?
           if [ "$rc" -ne 0 ]; then
             "$helper" update _isolated-boot-failure-rollback --isolation-root "$root" --data-dir "$data" --app-bundle "$app" >>"$log" 2>&1 || true
           fi
           exit "$rc""#,
    );
    cmd.arg("sh")
        .arg(wait_for_pid.to_string())
        .arg(&bin)
        .arg(&helper_bin)
        .arg(&canon_root)
        .arg(&opts.data_dir)
        .arg(&opts.app_bundle)
        .arg(&log_path)
        .args(&cli_args)
        .env("SNAILDOCK_DATA_DIR", &opts.data_dir)
        .env("SNAILDOCK_ISOLATION_ROOT", &canon_root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd.spawn().context("spawn detached isolated shell relauncher")?;
    Ok(())
}

/// Out-of-bundle post-exit LKG rollback helper for isolated upgrade rehearsals (`P1-06`).
/// Acquires `engine.lock` (proving the failed candidate Shell process has exited), executes at most
/// one bounded LKG rollback via `attempt_bounded_rollback_to_backup`, and relaunches the restored
/// LKG Shell strictly inside `isolation_root`.
pub fn run_isolated_boot_failure_rollback(
    isolation_root: &Path,
    data_dir: &Path,
    app_bundle: &Path,
) -> Result<()> {
    let canon_root = verify_isolated_rehearsal_containment(
        isolation_root,
        &[("data_dir", data_dir), ("app_bundle", app_bundle)],
        None,
    )?;
    let cur_exe = fs::canonicalize(std::env::current_exe().context("resolve rollback helper exe")?)?;
    anyhow::ensure!(
        cur_exe.starts_with(&canon_root),
        "rollback helper executable ({}) must run inside isolation_root ({})",
        cur_exe.display(),
        canon_root.display()
    );
    if let Ok(canon_bundle) = fs::canonicalize(app_bundle) {
        anyhow::ensure!(
            !cur_exe.starts_with(&canon_bundle),
            "refusing to swap app_bundle while running inside app_bundle ({})",
            cur_exe.display()
        );
    }

    let trust = resolve_trust_root_for_data_dir(data_dir)?;
    let adapter = Arc::new(MacOsBundleAdapter::new());
    let engine = UpdateEngine::open(data_dir, trust, adapter)?;
    let lock_dl = Instant::now() + Duration::from_secs(5);
    let lock = loop {
        match engine.try_acquire_owner_lock() {
            Ok(l) => break l,
            Err(e) if Instant::now() < lock_dl => {
                let _ = e;
                thread::sleep(Duration::from_millis(30));
            }
            Err(e) => return Err(e.into()),
        }
    };

    let dep = engine.journal().load_deployment()?;
    let Some(ref raw_intent) = dep.pending_install_json else {
        return Ok(());
    };
    let intent_v: serde_json::Value = serde_json::from_str(raw_intent)?;
    let Some(tx_id) = intent_v.get("tx_id").and_then(|x| x.as_str()) else {
        return Ok(());
    };
    let state = intent_v.get("state").and_then(|x| x.as_str()).unwrap_or("");
    if state == "rolled_back" {
        return Ok(());
    }
    let restored_app = attempt_bounded_rollback_to_backup(
        engine.journal(),
        engine.adapter().as_ref(),
        engine.trust(),
        tx_id,
        "candidate Shell exited before confirming BootReady",
    )?;
    drop(lock);
    if let Some(mut opts) = try_load_isolated_shell_host_relaunch_descriptor(data_dir, &restored_app)? {
        opts.app_bundle = restored_app;
        spawn_isolated_shell_host_detached(&opts, 0)?;
    }
    Ok(())
}

struct IsolatedHeadlessPresenter {
    windows: parking_lot::Mutex<Vec<snaildock_domain::RemoteWindowDescriptor>>,
    quit_requested: Arc<std::sync::atomic::AtomicBool>,
    presented_frames: std::sync::atomic::AtomicUsize,
    black_frames: std::sync::atomic::AtomicUsize,
    window_opens: std::sync::atomic::AtomicUsize,
    window_closes: std::sync::atomic::AtomicUsize,
}

impl IsolatedHeadlessPresenter {
    fn new(quit_requested: Arc<std::sync::atomic::AtomicBool>) -> Arc<Self> {
        let wins = vec![
            snaildock_domain::RemoteWindowDescriptor {
                window_id: 1,
                kind: "main".into(),
                title: "Isolated Window Alpha".into(),
                x: 80.0,
                y: 80.0,
                logical_width: 960.0,
                logical_height: 640.0,
                scale_factor: 1.0,
                display_id: 1,
                is_active: true,
                is_fullscreen: false,
                is_borderless_fullscreen: false,
                is_minimized: false,
                is_dark_mode: true,
            },
            snaildock_domain::RemoteWindowDescriptor {
                window_id: 2,
                kind: "secondary".into(),
                title: "Isolated Window Beta".into(),
                x: 160.0,
                y: 140.0,
                logical_width: 900.0,
                logical_height: 600.0,
                scale_factor: 1.0,
                display_id: 1,
                is_active: false,
                is_fullscreen: false,
                is_borderless_fullscreen: false,
                is_minimized: false,
                is_dark_mode: true,
            },
        ];
        Arc::new(Self {
            windows: parking_lot::Mutex::new(wins),
            quit_requested,
            presented_frames: std::sync::atomic::AtomicUsize::new(0),
            black_frames: std::sync::atomic::AtomicUsize::new(0),
            window_opens: std::sync::atomic::AtomicUsize::new(0),
            window_closes: std::sync::atomic::AtomicUsize::new(0),
        })
    }
}

impl ShellPresenter for IsolatedHeadlessPresenter {
    fn displays(&self) -> Vec<snaildock_domain::RemoteDisplayInfo> {
        vec![snaildock_domain::RemoteDisplayInfo {
            display_id: 1,
            uuid: "ISOLATED-DISPLAY-UUID-0001".into(),
            x: 0.0,
            y: 0.0,
            width: 1920.0,
            height: 1080.0,
            scale_factor: 1.0,
            is_primary: true,
        }]
    }

    fn windows(&self) -> Vec<snaildock_domain::RemoteWindowDescriptor> {
        self.windows.lock().clone()
    }

    fn present_surface(
        &self,
        _window_id: u64,
        _worker_id: u64,
        surface: Arc<snaildock_sys::SharedPixelSurface>,
        _logical_width: f32,
        _logical_height: f32,
        _scale_factor: f32,
        _frame_seq: u64,
        _resize_token: u64,
    ) {
        self.presented_frames
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let is_black = match surface.read_bgra_prefix(4) {
            Ok(b) => b.len() < 4 || b[..4] == [0, 0, 0, 0],
            Err(_) => true,
        };
        if is_black {
            self.black_frames
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    fn update_ime_anchor(
        &self,
        _window_id: u64,
        _focused: bool,
        _caret_x: f32,
        _caret_y: f32,
        _caret_w: f32,
        _caret_h: f32,
        _has_marked_text: bool,
    ) {
    }

    fn set_cursor(&self, _style: snaildock_domain::RemoteCursorStyle) {}
    fn set_window_title(&self, _window_id: u64, _title: &str) {}

    fn open_window(
        &self,
        kind: &str,
        title: &str,
        width: f32,
        height: f32,
        fullscreen: bool,
        borderless_fullscreen: bool,
    ) -> Result<snaildock_domain::RemoteWindowDescriptor> {
        let mut g = self.windows.lock();
        let next_id = g.iter().map(|w| w.window_id).max().unwrap_or(0) + 1;
        let desc = snaildock_domain::RemoteWindowDescriptor {
            window_id: next_id,
            kind: kind.into(),
            title: title.into(),
            x: 100.0,
            y: 100.0,
            logical_width: width,
            logical_height: height,
            scale_factor: 1.0,
            display_id: 1,
            is_active: true,
            is_fullscreen: fullscreen,
            is_borderless_fullscreen: borderless_fullscreen,
            is_minimized: false,
            is_dark_mode: true,
        };
        self.window_opens
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        g.push(desc.clone());
        Ok(desc)
    }

    fn close_window(&self, window_id: u64) {
        self.window_closes
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.windows.lock().retain(|w| w.window_id != window_id);
    }

    fn window_action(&self, _window_id: u64, _action: snaildock_domain::RemoteWindowAction) {}
    fn sync_webview(&self, _: u64, _: bool, _: f32, _: f32, _: f32, _: f32, _: Option<&str>, _: bool) {}
    fn clipboard_write(&self, _text: &str) {}
    fn haptic_feedback(&self) {}
    fn open_external_url(&self, _url: &str) {}
    fn reveal_in_finder(&self, _path: &str) {}

    fn request_quit(&self) {
        self.quit_requested
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Run an isolated, headless Tier 1 Shell rehearsal host strictly inside `opts.isolation_root`
/// (`P1-06`). Exercises the real `UpdateEngine`, `UpgradeCoordinator`, `ShellOrchestrator`,
/// `muxd`, `cored`, HSPv1 UI Worker, `0600` workspace/draft checkpoint handoff, and `BootReady`
/// confirmation without touching `/Applications`, user data, or macOS WindowServer.
pub fn run_isolated_shell_host(mut opts: IsolatedShellHostOptions) -> Result<()> {
    use std::sync::atomic::{AtomicBool, Ordering};

    let mut check_paths: Vec<(&str, &Path)> = vec![
        ("app_bundle", &opts.app_bundle),
        ("data_dir", &opts.data_dir),
        ("shell_ctl_socket", &opts.shell_ctl_socket),
        ("mux_socket", &opts.mux_socket),
        ("cored_socket", &opts.cored_socket),
    ];
    if let Some(ref hf) = opts.handoff_state_file {
        check_paths.push(("handoff_state_file", hf));
    }
    if let Some(ref pf) = opts.pid_file {
        check_paths.push(("pid_file", pf));
    }
    if let Some(ref sf) = opts.stop_file {
        check_paths.push(("stop_file", sf));
    }
    let canon_root = verify_isolated_rehearsal_containment(
        &opts.isolation_root,
        &check_paths,
        Some(&opts.app_bundle),
    )?;
    opts.isolation_root = canon_root.clone();
    fs::create_dir_all(&opts.data_dir)?;
    opts.data_dir = fs::canonicalize(&opts.data_dir)?;
    opts.app_bundle = fs::canonicalize(&opts.app_bundle)?;

    let shell_version = snaildock_sys::read_app_bundle_version(&opts.app_bundle)
        .unwrap_or_else(|| snaildock_domain::effective_release_version().to_string());
    let shell_build = snaildock_sys::read_app_bundle_build(&opts.app_bundle)
        .unwrap_or_else(snaildock_domain::compiled_build_number);

    let trust = resolve_trust_root_for_data_dir(&opts.data_dir)?;
    let adapter = Arc::new(MacOsBundleAdapter::new());
    let engine = Arc::new(UpdateEngine::open(&opts.data_dir, trust, adapter)?);

    // Retry owner lock briefly across old->new Shell restart handoff.
    let owner_dl = Instant::now() + Duration::from_secs(6);
    let _engine_owner_lock = loop {
        match engine.try_acquire_owner_lock() {
            Ok(g) => break g,
            Err(e) if Instant::now() < owner_dl => {
                let _ = e;
                thread::sleep(Duration::from_millis(40));
            }
            Err(e) => return Err(e.into()),
        }
    };

    save_isolated_shell_host_relaunch_descriptor(&opts)?;

    // Fault-injection hook (`--inject-fail-boot-build <build>`): simulate candidate failing
    // startup before `BootReady`, exiting cleanly so the external post-exit supervisor performs
    // bounded LKG rollback AFTER this process has exited (never swapping while alive!).
    if opts.inject_fail_boot_build == Some(shell_build) {
        let err = UpdateError::new(
            ErrorStage::Restart,
            UpdateErrorCode::RecoveryRequired,
            format!("injected candidate BootReady startup failure on build {shell_build}"),
        );
        snaildock_update::record_relaunch_boot_verification_failure(engine.journal(), None, &err);
        drop(_engine_owner_lock);
        anyhow::bail!(
            "injected candidate BootReady startup failure on build {shell_build}"
        );
    }

    let is_two_process_bundle =
        !opts.app_bundle.join(ComponentId::UiWorker.bundle_rel_path()).is_file();

    let startup_rec = execute_production_startup_recovery(
        &engine,
        Some(&opts.mux_socket),
        if is_two_process_bundle {
            None
        } else {
            Some(&opts.cored_socket)
        },
        &shell_version,
    );
    let (mut recovery_blocked, mut recovery_reason) = match &startup_rec {
        StartupReconciliation::RecoveryBlocked { reason } => (true, Some(reason.clone())),
        _ => (false, None),
    };

    if !recovery_blocked {
        let _ = engine.import_bootstrap_anchor(&opts.app_bundle);
    }

    let (active_worker_bin, muxd_bin, cored_bin, active_ver) = if is_two_process_bundle {
        (
            opts.app_bundle.join(ComponentId::Shell.bundle_rel_path()),
            opts.app_bundle.join(ComponentId::Muxd.bundle_rel_path()),
            opts.app_bundle.join(ComponentId::Cored.bundle_rel_path()),
            shell_version.clone(),
        )
    } else {
        let live_daemons = probe_startup_live_daemons(
            &engine,
            &opts.mux_socket,
            &opts.cored_socket,
            &shell_version,
        );
        let bundled = StartupBundledBinaries {
            app_bundle_path: Some(opts.app_bundle.clone()),
            shell_version: shell_version.clone(),
            shell_build,
            shell_protocols: default_protocols_for_role(ComponentId::Shell),
            worker_bin: Some(opts.app_bundle.join(ComponentId::UiWorker.bundle_rel_path())),
            muxd_bin: Some(opts.app_bundle.join(ComponentId::Muxd.bundle_rel_path())),
            cored_bin: Some(opts.app_bundle.join(ComponentId::Cored.bundle_rel_path())),
        };
        match resolve_startup_runtime_binaries(&engine, &bundled, &live_daemons) {
            Ok(res) => (
                res.worker.path,
                res.muxd.path,
                res.cored.path,
                res.worker.version,
            ),
            Err(err) => {
                recovery_blocked = true;
                if recovery_reason.is_none() {
                    recovery_reason = Some(err.message.clone());
                }
                if let Ok(mut dep) = engine.journal().load_deployment() {
                    dep.status_meta.recovery_required_reason = Some(err.message.clone());
                    let _ = engine.journal().save_deployment(&dep);
                }
                (
                    bundled.worker_bin.unwrap(),
                    bundled.muxd_bin.unwrap(),
                    bundled.cored_bin.unwrap(),
                    shell_version.clone(),
                )
            }
        }
    };

    let mut bin_checks: Vec<(&str, &Path)> = vec![
        ("resolved_worker_bin", &active_worker_bin),
        ("resolved_muxd_bin", &muxd_bin),
    ];
    if !is_two_process_bundle {
        bin_checks.push(("resolved_cored_bin", &cored_bin));
    }
    verify_isolated_rehearsal_containment(&canon_root, &bin_checks, None)?;

    if !recovery_blocked {
        if UnixStream::connect(&opts.mux_socket).is_err() && muxd_bin.is_file() {
            Command::new(&muxd_bin)
                .args(["--daemonize", "--idle-exit-secs", "900", "--socket"])
                .arg(&opts.mux_socket)
                .env("SNAILDOCK_DATA_DIR", &opts.data_dir)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .context("spawn isolated muxd")?;
            let dl = Instant::now() + Duration::from_secs(4);
            while Instant::now() < dl && UnixStream::connect(&opts.mux_socket).is_err() {
                thread::sleep(Duration::from_millis(20));
            }
        }
        if UnixStream::connect(&opts.cored_socket).is_err() && cored_bin.is_file() {
            let hook_sock = opts.isolation_root.join("cored-hook.sock");
            let ctl_sock_cored = opts.isolation_root.join("cored-ctl.sock");
            Command::new(&cored_bin)
                .args(["--daemonize", "--data-dir"])
                .arg(&opts.data_dir)
                .arg("--socket")
                .arg(&opts.cored_socket)
                .arg("--hook-socket")
                .arg(&hook_sock)
                .arg("--ctl-socket")
                .arg(&ctl_sock_cored)
                .env("SNAILDOCK_DATA_DIR", &opts.data_dir)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .context("spawn isolated cored")?;
            let dl = Instant::now() + Duration::from_secs(4);
            while Instant::now() < dl && UnixStream::connect(&opts.cored_socket).is_err() {
                thread::sleep(Duration::from_millis(20));
            }
        }
    }

    // Export strictly scoped env vars inherited by spawned HSPv1 UI Worker children.
    std::env::set_var("SNAILDOCK_ISOLATED_HEADLESS_WORKER", "1");
    std::env::set_var("SNAILDOCK_ISOLATION_ROOT", &canon_root);
    std::env::set_var("SNAILDOCK_DATA_DIR", &opts.data_dir);
    if let Some(ref hf) = opts.handoff_state_file {
        std::env::set_var("SNAILDOCK_ISOLATED_HANDOFF_STATE_FILE", hf);
    }

    let quit_requested = Arc::new(AtomicBool::new(false));
    let presenter = IsolatedHeadlessPresenter::new(Arc::clone(&quit_requested));
    let probation_duration = Duration::from_millis(opts.probation_ms.unwrap_or(150).max(20));
    let cfg = OrchestratorConfig {
        data_dir: opts.data_dir.clone(),
        shell_version: shell_version.clone(),
        shell_build,
        cored_socket: if is_two_process_bundle {
            None
        } else {
            Some(opts.cored_socket.clone())
        },
        muxd_socket: Some(opts.mux_socket.clone()),
        prefer_iosurface: cfg!(target_os = "macos"),
        shadow_warmup_timeout: Duration::from_secs(8),
        post_promote_ready_timeout: Duration::from_millis(1200),
        probation_duration,
        quiescence_idle_window: Duration::from_millis(25),
        quiescence_max_wait: Duration::from_secs(2),
        target_app_bundle_override: Some(opts.app_bundle.clone()),
        bundled_worker_fallback: Some(active_worker_bin.clone()),
        shell_control_socket: Some(opts.shell_ctl_socket.clone()),
        recovery_blocked,
        ..Default::default()
    };
    let orch = ShellOrchestrator::new(cfg, Arc::clone(&presenter) as Arc<dyn ShellPresenter>);

    let remote_source: Option<Arc<dyn snaildock_update::ReleaseSource>> =
        if let Some(ref api_base) = opts.release_api_base {
            let allow_loopback = api_base.starts_with("http://127.0.0.1:")
                || api_base.starts_with("http://localhost:");
            let transport = Arc::new(
                snaildock_update::ReqwestTransport::new(UpdateProxy::Off)
                    .with_loopback_http_for_tests(allow_loopback),
            );
            let tokens = Arc::new(snaildock_update::SystemGitHubTokenProvider {
                allow_gh_cli: false,
            });
            let gh = snaildock_update::GitHubReleaseSource::new(
                engine.trust().github_repo.clone(),
                transport,
                tokens,
            )?
            .with_api_base_for_tests(api_base.clone());
            Some(Arc::new(gh))
        } else {
            None
        };

    let coord = UpgradeCoordinator::new_with_source(
        Arc::clone(&engine),
        orch.clone(),
        UpdatePolicy {
            auto_check: false,
            auto_install: false,
            allow_background_shell_restart: false,
            check_interval_secs: 3600,
            keep_recent_healthy_releases: 2,
        },
        UpdateProxy::Off,
        remote_source,
    );
    if recovery_blocked {
        coord.set_recovery_blocked(recovery_reason);
    }
    let relaunch_opts_base = opts.clone();
    coord.set_detached_relauncher_override_for_tests(Some(Arc::new(
        move |target_app, wait_pid, _silent| {
            let mut next_opts = try_load_isolated_shell_host_relaunch_descriptor(
                &relaunch_opts_base.data_dir,
                target_app,
            )
            .ok()
            .flatten()
            .unwrap_or_else(|| relaunch_opts_base.clone());
            next_opts.app_bundle = target_app.to_path_buf();
            spawn_isolated_shell_host_detached(&next_opts, wait_pid).map_err(|e| {
                UpdateError::new(
                    ErrorStage::Restart,
                    UpdateErrorCode::Internal,
                    format!("spawn isolated shell relauncher: {e:#}"),
                )
            })
        },
    )));
    orch.attach_coordinator(coord.clone());

    if let Err(e) = orch.start_initial_worker(&active_worker_bin, &active_ver) {
        orch.shutdown_all();
        return Err(e);
    }

    let boot_rep = execute_startup_relaunch_restore_and_boot_ready(
        &engine,
        &orch,
        &coord,
        Some(&opts.app_bundle),
        &shell_version,
        shell_build,
        recovery_blocked,
        300,
        Duration::from_secs(4),
    );
    // Start accepting external control-socket requests ONLY AFTER startup restoration & BootReady
    // have settled so callers (`restart-shell --wait`, next round `check`) never observe mid-boot state!
    orch.start_control_server()?;

    let input_stop = Arc::new(AtomicBool::new(false));
    let input_thread = if opts.drive_live_input_20hz && !recovery_blocked {
        let orch_in = orch.clone();
        let stop_in = Arc::clone(&input_stop);
        Some(thread::spawn(move || {
            let mut tick = 0u64;
            while !stop_in.load(Ordering::Acquire) {
                tick += 1;
                let wid = if tick % 2 == 1 { 1 } else { 2 };
                let _ = orch_in.dispatch_input(
                    wid,
                    snaildock_domain::RemoteInputEvent::KeyDown {
                        key: "a".into(),
                        key_char: Some("a".into()),
                        modifiers: snaildock_domain::RemoteModifiers::default(),
                        is_held: false,
                    },
                );
                thread::sleep(Duration::from_millis(50));
            }
        }))
    } else {
        None
    };

    if let Some(ref pf) = opts.pid_file {
        let exe_now = std::env::current_exe().unwrap_or_default();
        let meta = serde_json::json!({
            "pid": std::process::id(),
            "version": shell_version,
            "build": shell_build,
            "commit": snaildock_domain::effective_commit_sha(),
            "exe": exe_now,
            "app_bundle": opts.app_bundle,
            "boot_ready_confirmed": boot_rep.boot_ready_confirmed,
            "window_and_drafts_restored": boot_rep.window_and_drafts_restored,
            "boot_ready_error": boot_rep.boot_ready_error,
        });
        let _ = snaildock_sys::write_json_durable(pf, &meta);
    }

    let metrics_jsonl = opts.data_dir.join("update/isolated_host_metrics.jsonl");
    let append_metrics_sample = |tag: &str| {
        use std::io::Write;
        let cut = orch.last_cutover_timings().map(|t| {
            serde_json::json!({
                "short_barrier_us": t.short_barrier_us,
                "short_barrier_ms": t.short_barrier_ms,
                "flip_us": t.flip_us,
                "flip_ms": t.flip_ms,
                "probation_us": t.probation_us,
                "probation_ms": t.probation_ms,
            })
        });
        let rb = orch.last_rollback_timings().map(|r| {
            serde_json::json!({
                "standby_visual_restore_us": r.standby_visual_restore_us,
                "cored_authority_recovery_us": r.cored_authority_recovery_us,
                "standby_full_ack_us": r.standby_full_ack_us,
                "total_rollback_us": r.total_rollback_us,
                "total_rollback_ms": r.total_rollback_ms,
            })
        });
        let input_us = orch.drain_measured_input_latencies_us();
        let open_fds = fs::read_dir("/dev/fd").map(|it| it.count()).unwrap_or(0);
        let row = serde_json::json!({
            "tag": tag,
            "pid": std::process::id(),
            "version": shell_version,
            "build": shell_build,
            "probation_cfg_ms": probation_duration.as_millis() as u64,
            "active_surfaces": orch.active_surface_count(),
            "presented_frames": presenter.presented_frames.load(Ordering::Relaxed),
            "black_frames": presenter.black_frames.load(Ordering::Relaxed),
            "window_opens": presenter.window_opens.load(Ordering::Relaxed),
            "window_closes": presenter.window_closes.load(Ordering::Relaxed),
            "open_fds": open_fds,
            "cutover": cut,
            "rollback": rb,
            "input_latencies_us": input_us,
        });
        if let Ok(mut f) = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&metrics_jsonl)
        {
            let _ = writeln!(f, "{row}");
        }
    };
    append_metrics_sample("boot_settled");

    while !quit_requested.load(Ordering::Acquire) {
        if let Some(ref sf) = opts.stop_file {
            if sf.exists() {
                break;
            }
        }
        thread::sleep(Duration::from_millis(40));
    }

    input_stop.store(true, Ordering::Release);
    if let Some(h) = input_thread {
        let _ = h.join();
    }
    append_metrics_sample("before_exit");

    // Brief drain so any pending control-socket reply (`restart-shell`) flushes to the caller CLI.
    thread::sleep(Duration::from_millis(80));
    coord.shutdown();
    orch.shutdown_all();
    let _ = fs::remove_file(&opts.shell_ctl_socket);
    drop(_engine_owner_lock);
    Ok(())
}
