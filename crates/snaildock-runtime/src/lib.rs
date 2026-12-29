mod ctl_runtime;
mod git_files;
mod handoff;
pub mod orchestration;
mod pty_signals;
mod session;
#[cfg(test)]
mod tests;
mod tick;
pub mod worktree;

pub use ctl_runtime::{PrApproveBgJob, PrApproveBgOutcome, PrApproveCleanupTask};
pub use git_files::{
    attribute_review_git_changes, build_review_send_back_prompt, classify_file, classify_file_kind,
    classify_file_with_is_dir, evaluate_review_send_back_guard, execute_pr_approve_git_bg,
    inspect_git_head_oid, inspect_git_line_gutter_marks, inspect_git_summary,
    inspect_git_summary_full, is_review_report_finalized, is_review_state_terminal,
    list_git_changes, list_project_files_in_subdir, load_local_pr_diff_from_data_dir_checked,
    prepare_new_worktree_in_background, read_git_diff, run_pr_approve_cleanup_bg, FilePreviewKind,
    GitChangeItem, ProjectFileItem, ReviewAttributionMode, ReviewAttributionSummary,
    ReviewParentDeliveryGuard, ReviewSendBackOutcome,
};
pub use handoff::{default_handoff_child_title, HandoffStageNode, PendingHandoffDistill};
#[cfg(test)]
pub use orchestration::evaluate_spawn_guards;
pub use orchestration::{
    authorize_ctl_command, build_pending_orchestration_run, build_worker_rework_recovery_prompt,
    build_worker_task_prompt, collect_local_pr_git_evidence,
    evaluate_spawn_guards_with_live_sessions,
    evaluate_spawn_guards_with_live_sessions_and_inflight, flush_ctl_identity_writes,
    push_board_entry, record_pr_review_comment, start_ctl_ipc_server,
    start_ctl_ipc_server_with_listener, step_occupies_live_concurrency_slot, upsert_local_pr,
    validate_finish_orchestration, visible_runs_for_caller, CtlIdentityRegistry, CtlRole,
    IncomingCtlEnvelope, IpcServerHandle, OrchestrationWaitHub, PendingPlanApproval,
    TrustedCtlCaller, TrustedCtlIdentity,
};
pub use pty_signals::{
    detect_pty_active_bg_task_count, detect_pty_active_subagent_count,
    detect_pty_active_working_signal, detect_pty_waiting_approval,
};
pub use session::{
    arrange_project_session_indices, collect_session_busy_reasons, filter_global_prompt_entries,
    is_session_visible_in_window, probe_mux_for_preflight, reorder_project_task_order,
    update_measured_tps, BusyReason,
    BusySessionItem, FocusHistory, GlobalPromptSearchHit, GlobalPromptSearchResult,
    HotUpdateBlocker, HotUpdateBlockerKind, HotUpdatePreflightReport,
    ManagedSession, MuxPreflightProbe, PendingMuxReattach, ProjectEntry, PromptLocateResult,
    SettingsProbeSnapshot, WindowScope, WorkerDeliveryOutcome,
};
pub use snaildock_sys::read_app_bundle_version;
pub use worktree::{
    build_readonly_repo_sandbox_profile, create_managed_worktree,
    create_readonly_snapshot_worktree, detect_rust_shared_cargo_target,
    execute_local_worktree_merge_with_options, git_ahead_behind_checked, git_current_branch,
    git_dirty_file_count, git_dirty_file_count_checked, git_head_oid, git_is_ancestor_checked,
    git_repo_root, git_tree_oid, prepare_worktree_merge_plan, remove_managed_worktree,
    remove_managed_worktree_forced, remove_managed_worktree_with_policy,
    remove_readonly_snapshot_worktree, retry_pending_worktree_cleanups,
    run_worktree_setup_commands, sync_worktree_rebase, wrap_command_for_readonly_isolation,
};
#[cfg(test)]
pub use worktree::{execute_local_worktree_merge, execute_local_worktree_merge_verified};

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use anyhow::Result;
use chrono::Local;
use snaildock_adapters::{
    are_codex_hooks_trusted, augmented_path_dirs, connect_agent_l3_hook, disconnect_agent_l3_hook,
    discover_existing_account_dirs, discover_recent_native_sessions, expand_tilde, find_executable,
    is_valid_restored_native_id, probe_account_auth_state, probe_all_agents,
    provision_isolated_account, read_prompt_search_entries, sanitize_prompt_as_title,
    AgentConnectionStatus, DiscoveredAccountDir, DiscoveredNativeSession, PromptSearchEntry,
    PromptSearchLocator, QuotaWindowSample,
};
use snaildock_domain::{
    AgentAccount, AgentKind, ClosedSessionRecord, HookEnvelope, I18n, OrchestrationStoreFile,
    OrchestrationWorkspaceMode, ProxyMode, SessionLifecyclePhase, SessionState, Settings,
    TrustedWorktreeConfigs, WorktreeStoreFile,
};
use snaildock_platform::{
    detect_system_proxy, hook_socket_path, resolve_hook_binary_path, SystemMetricsSampler,
    SHELL_JUMP_DB_ENV,
};
use snaildock_storage::{SnailDockStorage, PersistedSessionRecord};
use parking_lot::Mutex;
use snaildock_terminal::{
    MuxClient, MuxDaemonStatus, MuxOwnerTransferItem, MuxSessionSummary, MuxTransferredSession,
    PtyTerminal,
};
use uuid::Uuid;

use crate::ctl_runtime::CompletedCtlBgOp;
use crate::git_files::{
    parse_parent_info_from_handoff_doc, prepare_shell_integration_dir, remove_git_window_activity,
    start_background_telemetry_worker, start_hook_socket_server,
    start_hook_socket_server_with_listener, trigger_background_usage_scan,
    update_git_window_activity,
};
use crate::handoff::HandoffBgEvent;
use crate::pty_signals::inspect_pty_screen_signals_cached;
use crate::session::{
    build_workspace_persist_state, canon_str, default_model_for_agent, detach_session_in_scopes,
    is_dir_str, last_session_user_submit_epoch, live_osc_dir, load_persisted_quota_cache,
    pending_baseline_registry, read_session_input_guard_fast, remove_session_input_guard_fast,
    short_dir_name, start_baseline, update_session_input_guard_fast, BgProbeInput, BgProbeOutput,
    BgSessionProbeSpec, BoolGuard, QuotaCacheMap, RestoreSpawnOptions,
};
#[cfg(test)]
use crate::{
    ctl_runtime::PreparedSpawnWorkspace,
    git_files::{
        current_git_window_activity, inspect_git_head_oid_fast, inspect_git_repo_branch_head_fast,
        list_stage_commits, parse_agent_kind_label, parse_parent_info_from_handoff_markdown,
    },
    handoff::{
        strip_ansi_for_handoff_excerpt, truncate_inline_budget, HandoffBgContext,
        HandoffFinalizeRequest, COMPACT_DISTILL_PROMPT_EN, COMPACT_DISTILL_PROMPT_ZH,
        DISTILL_PROMPT_EN, DISTILL_PROMPT_ZH,
    },
    pty_signals::extract_positive_count_before_phrases,
    session::{
        clear_all_session_input_guards_fast, is_session_input_active_fast,
        save_persisted_quota_cache, PendingBaselineCapture,
    },
};

type CtlSpawnKeySet = HashSet<(String, String)>;
type BgReattachResult = (String, Result<Arc<PtyTerminal>>);

struct InitializedHubResources {
    storage: Arc<SnailDockStorage>,
    usage_syncing: Arc<AtomicBool>,
    incoming_hooks: Arc<Mutex<Vec<HookEnvelope>>>,
    incoming_ctl: Arc<Mutex<Vec<IncomingCtlEnvelope>>>,
    completed_ctl_bg_ops: Arc<Mutex<Vec<CompletedCtlBgOp>>>,
    in_flight_ctl_spawns: Arc<Mutex<CtlSpawnKeySet>>,
    in_flight_pr_approves: Arc<Mutex<HashSet<String>>>,
    orchestration_wait_hub: Arc<OrchestrationWaitHub>,
    ctl_identities: CtlIdentityRegistry,
    pending_plan_approvals: Arc<Mutex<VecDeque<PendingPlanApproval>>>,
    quota_cache: Arc<Mutex<QuotaCacheMap>>,
    quota_polling: Arc<AtomicBool>,
}

#[derive(Default)]
struct GlobalRuntimeState {
    resources: Option<InitializedHubResources>,
    revision: u64,
    settings_rev: u64,
    workspace_rev: u64,
    worktree_rev: u64,
    orchestration_rev: u64,
    agents_rev: u64,
    next_window_slot: u64,
    settings: Settings,
    projects: Vec<ProjectEntry>,
    recent_projects: Vec<String>,
    sessions: Vec<ManagedSession>,
    agent_statuses: Vec<AgentConnectionStatus>,
    detected_system_proxy: Option<String>,
    worktree_store: WorktreeStoreFile,
    trusted_worktree_configs: TrustedWorktreeConfigs,
    orchestration_store: Arc<OrchestrationStoreFile>,
    shell_zdotdir: Option<PathBuf>,
    shell_bashrc: Option<PathBuf>,
    window_wakers: Vec<(u64, async_channel::Sender<()>)>,
    window_active_sessions: HashMap<u64, String>,
    window_scopes: HashMap<u64, WindowScope>,
    saved_term_versions: HashMap<String, u64>,
    bg_input: Arc<Mutex<BgProbeInput>>,
    bg_output: Arc<Mutex<Option<BgProbeOutput>>>,
    mux_client: Option<Arc<MuxClient>>,
    reattached_mux_count: usize,
    _hook_ipc_handle: Option<IpcServerHandle>,
    _ctl_ipc_handle: Option<IpcServerHandle>,
}

impl GlobalRuntimeState {
    fn is_initialized(&self) -> bool {
        self.resources.is_some()
    }

    fn is_active_for(&self, storage: &SnailDockStorage) -> bool {
        self.resources
            .as_ref()
            .is_some_and(|r| r.storage.data_dir() == storage.data_dir())
    }
}

static GLOBAL_RUNTIME_HUB: OnceLock<Mutex<GlobalRuntimeState>> = OnceLock::new();
static HUB_INIT_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
static HISTORY_FLUSH_IN_FLIGHT: AtomicBool = AtomicBool::new(false);
static MUX_ROTATE_IN_FLIGHT: AtomicBool = AtomicBool::new(false);
static STANDBY_RELAY_MODE: AtomicBool = AtomicBool::new(false);
static HANDED_OFF_SKIP_QUIT_SAVE: AtomicBool = AtomicBool::new(false);
static TELEMETRY_WORKER_STARTED: AtomicBool = AtomicBool::new(false);

const HOOK_DEDUP_LEDGER_CAP: usize = 4096;

#[derive(Default)]
struct HookDedupLedger {
    loaded_dir: Option<PathBuf>,
    order: VecDeque<String>,
    seen: HashSet<String>,
}

static HOOK_DEDUP_LEDGER: OnceLock<Mutex<HookDedupLedger>> = OnceLock::new();

fn hook_dedup_ledger() -> &'static Mutex<HookDedupLedger> {
    HOOK_DEDUP_LEDGER.get_or_init(Default::default)
}

fn hook_dedup_persist_path(data_dir: &Path) -> PathBuf {
    data_dir.join("hooks/consumed_event_ids.json")
}

fn ensure_hook_dedup_loaded(g: &mut HookDedupLedger, data_dir: &Path) {
    if g.loaded_dir.as_deref() == Some(data_dir) {
        return;
    }
    g.loaded_dir = Some(data_dir.to_path_buf());
    g.order.clear();
    g.seen.clear();
    let p = hook_dedup_persist_path(data_dir);
    if let Ok(raw) = fs::read_to_string(&p) {
        if let Ok(ids) = serde_json::from_str::<Vec<String>>(&raw) {
            for id in ids {
                if !id.is_empty() && g.seen.insert(id.clone()) {
                    g.order.push_back(id);
                }
            }
            while g.order.len() > HOOK_DEDUP_LEDGER_CAP {
                if let Some(old) = g.order.pop_front() {
                    g.seen.remove(&old);
                }
            }
        }
    }
}

fn persist_hook_dedup_locked(g: &HookDedupLedger, data_dir: &Path) {
    if snaildock_storage::is_storage_standby_readonly() {
        return;
    }
    let p = hook_dedup_persist_path(data_dir);
    if let Some(dir) = p.parent() {
        let _ = fs::create_dir_all(dir);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
        }
    }
    let vec: Vec<&String> = g.order.iter().collect();
    if let Ok(bytes) = serde_json::to_vec(&vec) {
        let _ = snaildock_sys::write_atomic_durable(&p, &bytes);
    }
}

pub(crate) fn accept_deduped_hook_event_id(event_id: &str, data_dir: &Path) -> bool {
    let trimmed = event_id.trim();
    if trimmed.is_empty() {
        return true;
    }
    let mut g = hook_dedup_ledger().lock();
    ensure_hook_dedup_loaded(&mut g, data_dir);
    if !g.seen.insert(trimmed.to_string()) {
        return false;
    }
    g.order.push_back(trimmed.to_string());
    while g.order.len() > HOOK_DEDUP_LEDGER_CAP {
        if let Some(old) = g.order.pop_front() {
            g.seen.remove(&old);
        }
    }
    persist_hook_dedup_locked(&g, data_dir);
    true
}

pub fn export_consumed_hook_event_ids(data_dir: &Path) -> Vec<String> {
    let mut g = hook_dedup_ledger().lock();
    ensure_hook_dedup_loaded(&mut g, data_dir);
    g.order.iter().cloned().collect()
}

pub fn import_consumed_hook_event_ids(data_dir: &Path, ids: Vec<String>) {
    let mut g = hook_dedup_ledger().lock();
    ensure_hook_dedup_loaded(&mut g, data_dir);
    for id in ids {
        let t = id.trim();
        if !t.is_empty() && g.seen.insert(t.to_string()) {
            g.order.push_back(t.to_string());
        }
    }
    while g.order.len() > HOOK_DEDUP_LEDGER_CAP {
        if let Some(old) = g.order.pop_front() {
            g.seen.remove(&old);
        }
    }
    persist_hook_dedup_locked(&g, data_dir);
}

/// Enable or disable Standby Relay Mode for Candidate App B before initializing GPUI/runtime.
/// While active, App B opens storage strictly read-only, skips socket binds / scans / spawns,
/// and attaches to `muxd` in strict read-only mode.
pub fn set_standby_relay_mode(standby: bool) {
    STANDBY_RELAY_MODE.store(standby, Ordering::SeqCst);
    snaildock_storage::set_storage_standby_readonly(standby);
    snaildock_platform::set_media_server_standby_deferred(standby);
}

pub fn is_standby_relay_mode() -> bool {
    STANDBY_RELAY_MODE.load(Ordering::Acquire)
}

/// Mark Old App A as handed off so its shutdown/Drop paths never overwrite New App B's disk state.
pub fn mark_runtime_handed_off_skip_quit_save() {
    HANDED_OFF_SKIP_QUIT_SAVE.store(true, Ordering::SeqCst);
    snaildock_storage::set_storage_standby_readonly(true);
}

pub fn is_runtime_handed_off_skip_quit_save() -> bool {
    HANDED_OFF_SKIP_QUIT_SAVE.load(Ordering::Acquire)
}

/// Exported listener FDs, owned `muxd` session generations, media grants, and hook dedup state
/// captured when Old App A enters `Quiescing` for `A -> B` single-writer handoff.
#[derive(Debug, Default)]
pub struct RuntimeQuiesceExport {
    pub mux_client_id: u64,
    pub owned_mux_sessions: Vec<MuxOwnerTransferItem>,
    pub hook_listener_fd: Option<std::os::unix::io::RawFd>,
    pub ctl_listener_fd: Option<std::os::unix::io::RawFd>,
    pub media_handoff: Option<(
        std::os::unix::io::RawFd,
        u16,
        String,
        Vec<snaildock_domain::SerializedMediaGrant>,
    )>,
    pub consumed_hook_event_ids: Vec<String>,
}

fn hub_init_lock() -> &'static Mutex<()> {
    HUB_INIT_LOCK.get_or_init(|| Mutex::new(()))
}

#[allow(clippy::too_many_arguments)]
fn merge_workspace_snapshots(
    local_projects: Vec<ProjectEntry>,
    local_recent: Vec<String>,
    local_sessions: Vec<ManagedSession>,
    hub_projects: &[ProjectEntry],
    hub_recent: &[String],
    hub_sessions: &[ManagedSession],
    known_sessions: &HashSet<String>,
    known_projects: &HashSet<String>,
) -> (Vec<ProjectEntry>, Vec<String>, Vec<ManagedSession>, bool) {
    let mut folded_remote = false;
    let remote_sessions: HashMap<&str, &ManagedSession> =
        hub_sessions.iter().map(|s| (s.id.as_str(), s)).collect();
    let local_ids: HashSet<String> = local_sessions.iter().map(|s| s.id.clone()).collect();
    let mut merged_sessions = Vec::with_capacity(local_sessions.len().max(hub_sessions.len()));
    for mut ls in local_sessions {
        if let Some(rs) = remote_sessions.get(ls.id.as_str()) {
            for msg in &rs.pending_orchestration_messages {
                if !ls.pending_orchestration_messages.contains(msg) {
                    ls.pending_orchestration_messages.push_back(msg.clone());
                    folded_remote = true;
                }
            }
            merged_sessions.push(ls);
        } else if !known_sessions.contains(&ls.id) {
            merged_sessions.push(ls);
        } else {
            folded_remote = true;
        }
    }
    for rs in hub_sessions {
        if !local_ids.contains(&rs.id) && !known_sessions.contains(&rs.id) {
            merged_sessions.push(rs.clone());
            folded_remote = true;
        }
    }

    let remote_proj_paths: HashSet<&str> = hub_projects.iter().map(|p| p.path.as_str()).collect();
    let needed_proj_paths: HashSet<&str> = merged_sessions
        .iter()
        .map(|s| s.project_path.as_str())
        .collect();
    let mut merged_projects = Vec::with_capacity(local_projects.len().max(hub_projects.len()));
    let mut seen_proj_paths: HashSet<String> = HashSet::new();
    for lp in local_projects {
        if remote_proj_paths.contains(lp.path.as_str())
            || !known_projects.contains(&lp.path)
            || needed_proj_paths.contains(lp.path.as_str())
        {
            if seen_proj_paths.insert(lp.path.clone()) {
                merged_projects.push(lp);
            }
        } else {
            folded_remote = true;
        }
    }
    for rp in hub_projects {
        if !seen_proj_paths.contains(&rp.path)
            && (!known_projects.contains(&rp.path) || needed_proj_paths.contains(rp.path.as_str()))
            && seen_proj_paths.insert(rp.path.clone())
        {
            merged_projects.push(rp.clone());
            folded_remote = true;
        }
    }

    let mut merged_recent = local_recent;
    for path in hub_recent {
        if !merged_recent.contains(path) {
            merged_recent.push(path.clone());
            folded_remote = true;
        }
    }

    (
        merged_projects,
        merged_recent,
        merged_sessions,
        folded_remote,
    )
}

pub(crate) fn runtime_hub() -> &'static Mutex<GlobalRuntimeState> {
    GLOBAL_RUNTIME_HUB.get_or_init(Default::default)
}

pub(crate) fn broadcast_hub_wake(wakers: &[(u64, async_channel::Sender<()>)], skip: Option<u64>) {
    for (slot, tx) in wakers {
        if Some(*slot) != skip {
            let _ = tx.try_send(());
        }
    }
}

pub(crate) fn wake_all_hub_windows(fallback_tx: &async_channel::Sender<()>) {
    let wakers = {
        let hub = runtime_hub().lock();
        if hub.is_initialized() {
            hub.window_wakers.clone()
        } else {
            Vec::new()
        }
    };
    if wakers.is_empty() {
        let _ = fallback_tx.try_send(());
    } else {
        broadcast_hub_wake(&wakers, None);
    }
}

fn pstr(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}
fn home_fallback() -> String {
    pstr(&dirs::home_dir().unwrap_or_else(|| PathBuf::from("/tmp")))
}
fn non_blank(s: Option<&str>) -> Option<&str> {
    s.filter(|x| !x.trim().is_empty())
}
fn has_newline(b: &[u8]) -> bool {
    b.iter().any(|&c| c == b'\r' || c == b'\n')
}
fn has_submit_enter(bytes: &[u8]) -> bool {
    let (mut i, mut pasted) = (0usize, false);
    while i < bytes.len() {
        let b = bytes[i];
        if b == 0x1b {
            let rem = &bytes[i..];
            if rem.starts_with(b"\x1b[200~") || rem.starts_with(b"\x1b[201~") {
                pasted = rem[4] == b'0';
                i += 6;
            } else if !pasted && rem.starts_with(b"\x1b[13u") {
                return true;
            } else if !pasted && matches!(bytes.get(i + 1), Some(b'\r' | b'\n')) {
                i += 2;
            } else if !pasted && bytes.get(i + 1) == Some(&b'[') {
                i += 2;
                while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                    i += 1;
                }
                i = (i + 1).min(bytes.len());
            } else {
                i += 1;
            }
            continue;
        }
        if !pasted && matches!(b, b'\r' | b'\n') {
            return true;
        }
        i += 1;
    }
    false
}
fn doc_parent_info(s: &ManagedSession) -> (Option<String>, Option<AgentKind>, Option<String>) {
    s.handoff_doc_path
        .as_deref()
        .map(parse_parent_info_from_handoff_doc)
        .unwrap_or((None, None, None))
}
fn readonly_extra_envs(
    has_ro: bool,
    cwd: Option<&String>,
    always_flag: bool,
) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if has_ro && (always_flag || cwd.is_some()) {
        out.push(("SNAILDOCK_ORCH_READ_ONLY".into(), "1".into()));
        if let Some(snap) = cwd {
            out.push(("SNAILDOCK_READONLY_SNAPSHOT".into(), snap.clone()));
        }
    }
    out
}
fn is_mux_disabled() -> bool {
    std::env::var("SNAILDOCK_DISABLE_MUXD").ok().as_deref() == Some("1")
        || (cfg!(test) && std::env::var("SNAILDOCK_MUX_SOCK").is_err())
}
fn has_live_mux_pty(sessions: &[ManagedSession]) -> bool {
    sessions.iter().any(|s| {
        s.live_pty()
            .is_some_and(|p| p.is_mux_backed() && !p.is_exited())
    })
}
fn bump_rev(h: &mut u64, l: &AtomicU64) {
    *h = h.wrapping_add(1);
    l.store(*h, Ordering::Relaxed);
}
fn pull_rev(h: u64, l: &AtomicU64) -> bool {
    if l.load(Ordering::Relaxed) == h {
        return false;
    }
    l.store(h, Ordering::Relaxed);
    true
}
fn publish_hub_mux_client(storage: &SnailDockStorage, fresh: Arc<MuxClient>, skip_busy: bool) {
    let wakers = {
        let mut hub = runtime_hub().lock();
        let busy = skip_busy
            && hub.mux_client.as_ref().is_some_and(|c| c.is_connected())
            && has_live_mux_pty(&hub.sessions);
        if hub.is_active_for(storage) && !busy {
            hub.mux_client = Some(fresh);
            hub.revision = hub.revision.wrapping_add(1);
            hub.window_wakers.clone()
        } else {
            Vec::new()
        }
    };
    broadcast_hub_wake(&wakers, None);
}
fn mk_blocker(
    kind: HotUpdateBlockerKind,
    session_id: Option<String>,
    message: String,
) -> HotUpdateBlocker {
    HotUpdateBlocker {
        kind,
        message,
        session_id,
    }
}
fn history_divider_for(
    kind: AgentKind,
    dyn_ov: Option<AgentKind>,
    nid: Option<&str>,
    verified: bool,
) -> String {
    if kind == AgentKind::Shell {
        if let (Some(dk), Some(id)) = (dyn_ov, nid) {
            let hint = match dk {
                AgentKind::Claude => format!("claude --resume {id}"),
                AgentKind::Codex => format!("codex resume {id}"),
                AgentKind::CodeBuddy => format!("codebuddy -r {id}"),
                AgentKind::Agy => format!("agy --resume {id}"),
                _ => String::new(),
            };
            if !hint.is_empty() {
                return format!("─── 上次会话历史已恢复（继续原对话可运行: {hint}）───");
            }
        }
        "─── 上次会话历史已恢复 ───".into()
    } else if verified {
        "─── 上次会话历史已恢复 · 正在继续原对话 ───".into()
    } else {
        "─── 上次会话历史已恢复 ───".into()
    }
}

fn is_mux_daemon_stale(client: &MuxClient) -> bool {
    let (cur, st) = (env!("CARGO_PKG_VERSION"), client.status());
    let bid = snaildock_platform::resolve_muxd_binary_build_id(cur);
    st.daemon_version != cur || bid.as_deref().is_some_and(|exp| st.daemon_build_id != exp)
}

fn rotate_idle_mux_daemon(
    client: Arc<MuxClient>,
    sock: &Path,
    cur_ver: &str,
) -> Option<Arc<MuxClient>> {
    if let Ok((_, old_pid, 0, _)) = client.ping() {
        client.shutdown_if_idle();
        drop(client);
        let dl = Instant::now() + Duration::from_millis(600);
        while Instant::now() < dl {
            if !snaildock_platform::is_pid_alive(old_pid)
                && std::os::unix::net::UnixStream::connect(sock).is_err()
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        if snaildock_platform::ensure_muxd_running(sock).is_ok() {
            if let Ok(fresh) = MuxClient::connect(sock, cur_ver) {
                return Some(fresh);
            }
        }
        return MuxClient::connect(sock, cur_ver).ok();
    }
    Some(client)
}

fn connect_or_spawn_mux_client(allow_idle_rotate: bool) -> Option<Arc<MuxClient>> {
    if is_mux_disabled() {
        return None;
    }
    let sock = snaildock_platform::mux_socket_path();
    if let Err(e) = snaildock_platform::ensure_muxd_running(&sock) {
        eprintln!(
            "[snaildock-runtime] snaildock-muxd unavailable ({e}), falling back to local PTY"
        );
        return None;
    }
    let cur = env!("CARGO_PKG_VERSION");
    let c = match MuxClient::connect(&sock, cur) {
        Ok(c) => c,
        Err(e) => {
            eprintln!(
                "[snaildock-runtime] failed to connect snaildock-muxd ({e}), falling back to local PTY"
            );
            return None;
        }
    };
    if allow_idle_rotate && is_mux_daemon_stale(&c) {
        return rotate_idle_mux_daemon(c, &sock, cur);
    }
    Some(c)
}

fn connect_standby_readonly_mux_client() -> Option<Arc<MuxClient>> {
    if is_mux_disabled() {
        return None;
    }
    let sock = snaildock_platform::mux_socket_path();
    if !sock.exists() {
        return None;
    }
    let cur = env!("CARGO_PKG_VERSION");
    MuxClient::connect_standby_readonly(&sock, cur).ok()
}

pub fn flush_all_sessions_to_disk() {
    if is_standby_relay_mode()
        || is_runtime_handed_off_skip_quit_save()
        || snaildock_storage::is_storage_standby_readonly()
    {
        return;
    }
    let (storage, ws, ptys) = {
        let h = runtime_hub().lock();
        let Some(st) = h.resources.as_ref().map(|r| Arc::clone(&r.storage)) else {
            return;
        };
        let act = h
            .window_active_sessions
            .get(&1)
            .cloned()
            .or_else(|| h.window_active_sessions.values().next().cloned())
            .or_else(|| h.sessions.first().map(|s| s.id.clone()));
        let ws = build_workspace_persist_state(&h.projects, &h.recent_projects, &h.sessions, act);
        let ptys: Vec<_> = h
            .sessions
            .iter()
            .filter_map(|s| s.live_pty().map(|p| (s.id.clone(), Arc::clone(p))))
            .collect();
        (st, ws, ptys)
    };
    flush_ctl_identity_writes();
    storage.flush_async_writes();
    for (sid, pty) in &ptys {
        let ansi = pty.export_history_ansi(2500);
        if !ansi.is_empty() {
            let _ = storage.save_terminal_history(sid, &ansi);
        }
    }
    let _ = storage.save_workspace_state(&ws);
}

pub fn prepare_hot_detach_all(reason: &str, grace_secs: u64) {
    flush_all_sessions_to_disk();
    let client = runtime_hub().lock().mux_client.clone();
    if let Some(c) = client {
        let _ = c.notify_client_detach(reason, grace_secs);
    }
}

pub fn shutdown_all_sessions_and_muxd() {
    flush_all_sessions_to_disk();
    let (ptys, client) = {
        let h = runtime_hub().lock();
        (
            h.sessions
                .iter()
                .filter_map(|s| s.live_pty().cloned())
                .collect::<Vec<_>>(),
            h.mux_client.clone(),
        )
    };
    ptys.iter().for_each(|p| p.terminate());
    if let Some(c) = client {
        c.shutdown_if_idle();
    }
}

/// Snapshot the running runtime's `muxd` `client_id` and per-session output sequence numbers
/// (used by Standby App B to report `StandbyReady` and verify terminal stream catch-up).
pub fn current_mux_client_id_and_seqs() -> Option<(u64, HashMap<String, u64>)> {
    let client = runtime_hub().lock().mux_client.clone()?;
    if !client.is_connected() {
        return None;
    }
    Some((client.client_id(), client.attached_session_seqs()))
}

/// Snapshot `(mux_client_id, Vec<MuxOwnerTransferItem>, HashMap<String, u64>)` for all live `muxd`
/// sessions ACTUALLY OWNED by Old App A (`ms.owner_client_id == Some(cid)`), strictly obeying
/// `docs/architecture.md` ("切换时只转移 A 实际拥有的会话，保留其他只读连接").
pub fn snapshot_active_mux_owned_sessions() -> (u64, Vec<MuxOwnerTransferItem>, HashMap<String, u64>) {
    let (client, sessions) = {
        let h = runtime_hub().lock();
        (h.mux_client.clone(), h.sessions.clone())
    };
    let Some(c) = client.filter(|c| c.is_connected()) else {
        return (0, Vec::new(), HashMap::new());
    };
    let cid = c.client_id();
    let mut seqs = c.attached_session_seqs();
    let mut items = Vec::new();
    if cid > 0 {
        if let Ok(live_list) = c.list_sessions() {
            for ms in live_list {
                if !ms.exited && ms.owner_client_id == Some(cid) {
                    seqs.entry(ms.session_id.clone()).or_insert(ms.seq);
                    items.push(MuxOwnerTransferItem {
                        session_id: ms.session_id,
                        expected_generation: ms.generation.max(1),
                    });
                }
            }
        } else {
            for s in &sessions {
                if let Some(pty) = s.live_pty().filter(|p| p.is_mux_backed() && !p.is_exited()) {
                    let gen = pty.mux_generation();
                    if gen > 0 {
                        items.push(MuxOwnerTransferItem {
                            session_id: s.id.clone(),
                            expected_generation: gen,
                        });
                    }
                }
            }
        }
    }
    items.sort_by(|a, b| a.session_id.cmp(&b.session_id));
    items.dedup_by(|a, b| a.session_id == b.session_id);
    (cid, items, seqs)
}

/// Quiesce Old App A's business request entrypoints, wake parked CTL waiters with `handoff_retry`,
/// drain in-flight short IPC requests, flush storage, fence Old App A read-only, and export
/// listener FDs + owned `muxd` session generations + media grants + hook dedup IDs.
pub fn quiesce_and_export_runtime_handoff(drain_timeout: Duration) -> RuntimeQuiesceExport {
    let (storage, wait_hub, hook_ipc, ctl_ipc) = {
        let h = runtime_hub().lock();
        (
            h.resources.as_ref().map(|r| Arc::clone(&r.storage)),
            h.resources
                .as_ref()
                .map(|r| Arc::clone(&r.orchestration_wait_hub)),
            h._hook_ipc_handle.clone(),
            h._ctl_ipc_handle.clone(),
        )
    };
    if let Some(ref wh) = wait_hub {
        wh.set_handoff_draining(true);
    }
    if let Some(ref h) = hook_ipc {
        h.pause_accept();
    }
    if let Some(ref c) = ctl_ipc {
        c.pause_accept();
    }
    let media_handoff = snaildock_platform::LocalMediaServer::pause_and_export_handoff();
    let dl = Instant::now() + drain_timeout;
    if let Some(ref h) = hook_ipc {
        let _ = h.wait_in_flight_drain(dl.saturating_duration_since(Instant::now()));
    }
    if let Some(ref c) = ctl_ipc {
        let _ = c.wait_in_flight_drain(dl.saturating_duration_since(Instant::now()));
    }
    flush_all_sessions_to_disk();
    snaildock_storage::set_storage_standby_readonly(true);
    let (mux_client_id, owned_mux_sessions, _) = snapshot_active_mux_owned_sessions();
    let consumed_hook_event_ids = storage
        .as_ref()
        .map(|s| export_consumed_hook_event_ids(s.data_dir()))
        .unwrap_or_default();
    RuntimeQuiesceExport {
        mux_client_id,
        owned_mux_sessions,
        hook_listener_fd: hook_ipc
            .as_ref()
            .map(IpcServerHandle::listener_raw_fd)
            .filter(|&fd| fd >= 0),
        ctl_listener_fd: ctl_ipc
            .as_ref()
            .map(IpcServerHandle::listener_raw_fd)
            .filter(|&fd| fd >= 0),
        media_handoff,
        consumed_hook_event_ids,
    }
}

/// Immediately unfreeze Old App A if handoff is aborted or exceeds freeze budget before `Committed`.
pub fn abort_quiesce_and_resume_runtime() {
    HANDED_OFF_SKIP_QUIT_SAVE.store(false, Ordering::SeqCst);
    snaildock_storage::set_storage_standby_readonly(false);
    let (wait_hub, hook_ipc, ctl_ipc) = {
        let h = runtime_hub().lock();
        (
            h.resources
                .as_ref()
                .map(|r| Arc::clone(&r.orchestration_wait_hub)),
            h._hook_ipc_handle.clone(),
            h._ctl_ipc_handle.clone(),
        )
    };
    if let Some(wh) = wait_hub {
        wh.set_handoff_draining(false);
    }
    if let Some(h) = hook_ipc {
        h.resume_accept();
    }
    if let Some(c) = ctl_ipc {
        c.resume_accept();
    }
    snaildock_platform::LocalMediaServer::resume_after_aborted_handoff();
}

/// Atomically transfer `muxd` write ownership from Old App A to Standby App B (`target_client_id`)
/// and immediately fence Old App A's `MuxClient` read-only (`A4`).
pub fn transfer_mux_owners_from_active(
    tx_id: &str,
    target_client_id: u64,
    sessions: &[MuxOwnerTransferItem],
    timeout: Duration,
) -> Result<Vec<MuxTransferredSession>> {
    let client = runtime_hub()
        .lock()
        .mux_client
        .clone();
    if sessions.is_empty() || target_client_id == 0 {
        if let Some(ref c) = client {
            c.demote_to_standby_readonly();
        }
        return Ok(Vec::new());
    }
    let client = client.ok_or_else(|| anyhow::anyhow!("active runtime has no muxd connection"))?;
    let res = client.transfer_owners(tx_id, target_client_id, sessions.to_vec(), false, timeout)?;
    client.demote_to_standby_readonly();
    Ok(res.sessions)
}

/// Query real `muxd` ownership & generation by transaction, reclaim write ownership at a new
/// generation after Candidate App B fails, and verify the new ownership via `query_transfer`
/// before unfencing Old App A (`A4`).
pub fn query_and_reclaim_mux_owners_verified(
    tx_id: &str,
    session_ids: &[String],
    timeout: Duration,
) -> Result<()> {
    if std::env::var("SNAILDOCK_RELAY_FAULT_POINT")
        .ok()
        .as_deref()
        == Some("reclaim_query_fail_ambiguous")
    {
        anyhow::bail!("injected ambiguous muxd ownership fault during reclaim");
    }
    let client = runtime_hub().lock().mux_client.clone();
    if session_ids.is_empty() {
        if let Some(ref c) = client {
            c.promote_from_standby_readonly(&[]);
        }
        return Ok(());
    }
    let client =
        client.ok_or_else(|| anyhow::anyhow!("active runtime has no muxd connection for reclaim"))?;
    let my_cid = client.client_id();
    if my_cid == 0 {
        anyhow::bail!("cannot reclaim muxd ownership with client_id == 0");
    }

    let reclaim_tx = format!("{tx_id}:recovery-reclaim");
    let dl = Instant::now() + Duration::from_millis(450);
    loop {
        let queried = match client.query_transfer(tx_id, session_ids.to_vec(), timeout) {
            Ok(q) => q,
            Err(e) if Instant::now() < dl => {
                std::thread::sleep(Duration::from_millis(12));
                let _ = e;
                continue;
            }
            Err(e) => return Err(e),
        };

        let mut need_reclaim = Vec::new();
        let mut already_mine = Vec::new();
        for st in &queried.sessions {
            if st.exited {
                continue;
            }
            if st.owner_client_id == Some(my_cid) {
                already_mine.push(MuxTransferredSession {
                    session_id: st.session_id.clone(),
                    generation: st.generation,
                    seq: st.seq,
                    exited: false,
                });
            } else {
                need_reclaim.push(MuxOwnerTransferItem {
                    session_id: st.session_id.clone(),
                    expected_generation: st.generation,
                });
            }
        }

        if need_reclaim.is_empty() {
            client.promote_from_standby_readonly(&already_mine);
            return Ok(());
        }

        match client.transfer_owners(&reclaim_tx, my_cid, need_reclaim, true, timeout) {
            Ok(transferred) => {
                let verify = client.query_transfer(&reclaim_tx, session_ids.to_vec(), timeout)?;
                let all_confirmed = verify
                    .sessions
                    .iter()
                    .all(|s| s.exited || s.owner_client_id == Some(my_cid));
                if !all_confirmed {
                    if Instant::now() < dl {
                        std::thread::sleep(Duration::from_millis(12));
                        continue;
                    }
                    anyhow::bail!(
                        "muxd ownership verification after reclaim did not confirm sole ownership for client {my_cid}"
                    );
                }
                let mut combined = already_mine;
                combined.extend(transferred.sessions);
                client.promote_from_standby_readonly(&combined);
                return Ok(());
            }
            Err(e) if Instant::now() < dl => {
                std::thread::sleep(Duration::from_millis(12));
                let _ = e;
            }
            Err(e) => return Err(e),
        }
    }
}

/// Keep Old App A strictly fenced in read-only mode (both SQLite/JSON storage and `MuxClient`)
/// whenever write ownership cannot be unambiguously reclaimed (`A4`).
pub fn fence_runtime_readonly_on_ambiguous_ownership() {
    snaildock_storage::set_storage_standby_readonly(true);
    if let Some(ref c) = runtime_hub().lock().mux_client {
        c.demote_to_standby_readonly();
    }
}

/// Attach or clear `mux_client` in the runtime hub for isolated integration tests (`A4`).
pub fn set_active_mux_client_for_tests(client: Option<Arc<MuxClient>>) {
    runtime_hub().lock().mux_client = client;
}

/// Stop Old App A's socket acceptors after `Committed` WITHOUT unlinking bound socket files.
pub fn finalize_old_runtime_after_commit() {
    mark_runtime_handed_off_skip_quit_save();
    let (hook_ipc, ctl_ipc) = {
        let mut h = runtime_hub().lock();
        (h._hook_ipc_handle.take(), h._ctl_ipc_handle.take())
    };
    if let Some(h) = hook_ipc {
        h.stop_without_unlinking();
    }
    if let Some(c) = ctl_ipc {
        c.stop_without_unlinking();
    }
    snaildock_platform::LocalMediaServer::shutdown_global();
}

/// Promote Standby App B's runtime to the sole active writer after acquiring `.instance.lock` +
/// `engine.lock` and recording durable `Committed`:
/// - Unfences SQLite/JSON storage to read-write
/// - Reloads final quiesced workspace/settings/worktree/orchestration/CTL identity state from A
/// - Promotes `MuxClient` & syncs live terminal dimensions
/// - Adopts `SCM_RIGHTS` listener FDs (`hook.sock`, `ctl.sock`, `LocalMediaServer`) & drains offline hooks
/// - Starts shell integration, usage index scan, and background telemetry worker
pub fn promote_standby_runtime_to_active(
    transferred_sessions: &[MuxTransferredSession],
    adopted_hook_listener: Option<std::os::unix::net::UnixListener>,
    adopted_ctl_listener: Option<std::os::unix::net::UnixListener>,
    adopted_media: Option<(
        std::net::TcpListener,
        String,
        Vec<snaildock_domain::SerializedMediaGrant>,
    )>,
    consumed_hook_ids: Vec<String>,
) -> Result<()> {
    set_standby_relay_mode(false);
    HANDED_OFF_SKIP_QUIT_SAVE.store(false, Ordering::SeqCst);

    let (storage, hooks_q, ctl_q, wait_hub, ids, syncing, bg_in, bg_out, wake_tx) = {
        let h = runtime_hub().lock();
        let res = h
            .resources
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("standby runtime hub is not initialized"))?;
        let tx = h
            .window_wakers
            .first()
            .map(|(_, tx)| tx.clone())
            .unwrap_or_else(|| async_channel::bounded::<()>(1).0);
        (
            Arc::clone(&res.storage),
            Arc::clone(&res.incoming_hooks),
            Arc::clone(&res.incoming_ctl),
            Arc::clone(&res.orchestration_wait_hub),
            res.ctl_identities.clone(),
            Arc::clone(&res.usage_syncing),
            Arc::clone(&h.bg_input),
            Arc::clone(&h.bg_output),
            tx,
        )
    };

    storage.promote_to_active_writer()?;
    import_consumed_hook_event_ids(storage.data_dir(), consumed_hook_ids);
    ids.reload_from_disk();

    let fresh_settings = storage.load_settings();
    let fresh_worktrees = storage.load_session_worktrees();
    let fresh_trusted_wt = storage.load_trusted_worktree_configs();
    let (fresh_orch, _) = storage.load_orchestration_runs_checked();
    let shared_orch = Arc::new(fresh_orch);
    wait_hub.publish_shared(Arc::clone(&shared_orch));

    // Drain any offline hooks queued during the brief cutover window in strict FIFO order.
    if let Ok(offline_hooks) = snaildock_sys::drain_offline_hook_envelopes(&hook_socket_path()) {
        if !offline_hooks.is_empty() {
            let mut g = hooks_q.lock();
            let mut combined = offline_hooks;
            combined.append(&mut *g);
            *g = combined;
        }
    }

    let hook_sock = hook_socket_path();
    let hook_handle = match adopted_hook_listener {
        Some(listener) => {
            start_hook_socket_server_with_listener(listener, &hook_sock, false, Arc::clone(&hooks_q))
                .ok()
        }
        None => start_hook_socket_server(&hook_sock, Arc::clone(&hooks_q)).ok(),
    };

    let ctl_sock = snaildock_platform::ctl_socket_path();
    let ctl_handle = match adopted_ctl_listener {
        Some(listener) => start_ctl_ipc_server_with_listener(
            listener,
            ctl_sock,
            false,
            Arc::clone(&ctl_q),
            Arc::clone(&wait_hub),
            ids.clone(),
            wake_tx.clone(),
        )
        .ok(),
        None => start_ctl_ipc_server(
            ctl_sock,
            Arc::clone(&ctl_q),
            Arc::clone(&wait_hub),
            ids.clone(),
            wake_tx.clone(),
        )
        .ok(),
    };

    if let Some((tcp_listener, secret_token, grants)) = adopted_media {
        let _ = snaildock_platform::LocalMediaServer::adopt_handed_off_server(
            tcp_listener,
            secret_token,
            grants,
            false,
        );
    } else {
        snaildock_platform::set_media_server_standby_deferred(false);
    }

    let (zdir, brc) = prepare_shell_integration_dir(storage.data_dir())
        .map_or((None, None), |(z, b)| (Some(z), Some(b)));

    let fresh_ws = storage.load_workspace_state();
    let wakers = {
        let mut h = runtime_hub().lock();
        if h.mux_client.is_none() {
            h.mux_client = connect_or_spawn_mux_client(false);
        }
        if let Some(ref mux) = h.mux_client {
            mux.promote_from_standby_readonly(transferred_sessions);
        }
        // Merge any new projects/sessions created on Old App A while Standby App B was warming up.
        for p in &fresh_ws.projects {
            if is_dir_str(p) && !h.projects.iter().any(|ep| &ep.path == p) {
                h.projects.push(ProjectEntry {
                    path: p.clone(),
                    name: short_dir_name(p, false),
                    pinned: fresh_settings.pinned_projects.contains(p),
                    collapsed: fresh_settings.collapsed_projects.contains(p),
                    git_branch: None,
                    git_dirty_count: 0,
                    git_added_lines: 0,
                    git_deleted_lines: 0,
                });
            }
        }
        let mux_clone = h.mux_client.clone();
        for rec in &fresh_ws.sessions {
            if !h.sessions.iter().any(|s| s.id == rec.id) && is_dir_str(&rec.project_path) {
                let surf = format!(
                    "surf_{}",
                    rec.id
                        .trim_start_matches("sess_")
                        .chars()
                        .take(12)
                        .collect::<String>()
                );
                let mut s = ManagedSession::new_skeleton(
                    rec.id.clone(),
                    surf,
                    rec.project_path.clone(),
                    rec.agent_kind,
                    rec.title.clone(),
                    rec.model.clone(),
                    rec.created_at,
                    rec.updated_at,
                );
                s.apply_persisted_metadata(rec.clone());
                s.runtime_phase = SessionLifecyclePhase::Dormant;
                if let Some(ref c) = mux_clone {
                    if transferred_sessions
                        .iter()
                        .any(|t| t.session_id == rec.id && !t.exited)
                    {
                        if let Ok(pty) = PtyTerminal::attach_via_mux_with_options(
                            Arc::clone(c),
                            &rec.id,
                            true,
                            false,
                            Some(wake_tx.clone()),
                        ) {
                            c.promote_from_standby_readonly(transferred_sessions);
                            s.pty = Some(pty);
                            s.runtime_phase = SessionLifecyclePhase::Running;
                            s.state = SessionState::Ready;
                        }
                    }
                }
                h.sessions.push(s);
            }
        }
        // Sync owner terminal dimensions to muxd now that B holds write ownership.
        for s in &h.sessions {
            if let Some(pty) = s.live_pty().filter(|p| p.is_mux_backed() && !p.is_exited()) {
                pty.sync_owner_dimensions_to_mux();
            }
        }
        h.settings = fresh_settings.clone();
        h.worktree_store = fresh_worktrees;
        h.trusted_worktree_configs = fresh_trusted_wt;
        h.orchestration_store = shared_orch;
        h.shell_zdotdir = zdir;
        h.shell_bashrc = brc;
        if let Some(hh) = hook_handle {
            h._hook_ipc_handle = Some(hh);
        }
        if let Some(ch) = ctl_handle {
            h._ctl_ipc_handle = Some(ch);
        }
        h.settings_rev = h.settings_rev.wrapping_add(1);
        h.workspace_rev = h.workspace_rev.wrapping_add(1);
        h.worktree_rev = h.worktree_rev.wrapping_add(1);
        h.orchestration_rev = h.orchestration_rev.wrapping_add(1);
        h.revision = h.revision.wrapping_add(1);
        h.window_wakers.clone()
    };

    if !syncing.swap(true, Ordering::SeqCst) {
        trigger_background_usage_scan(
            Arc::clone(&storage),
            fresh_settings.agent_accounts,
            fresh_settings.extra_usage_roots,
            syncing,
        );
    }
    if !TELEMETRY_WORKER_STARTED.swap(true, Ordering::AcqRel) {
        start_background_telemetry_worker(bg_in, bg_out);
    }
    broadcast_hub_wake(&wakers, None);
    let _ = wake_tx.try_send(());
    Ok(())
}

pub struct SnailDockCoordinator {
    pub window_slot_id: u64,
    pub owns_terminal_stage: bool,
    pub window_scopes: HashMap<u64, WindowScope>,
    local_hub_revision: AtomicU64,
    local_settings_rev: AtomicU64,
    local_workspace_rev: AtomicU64,
    local_worktree_rev: AtomicU64,
    local_orchestration_rev: AtomicU64,
    local_agents_rev: AtomicU64,
    known_hub_session_ids: Mutex<HashSet<String>>,
    known_hub_project_paths: Mutex<HashSet<String>>,
    pub storage: Arc<SnailDockStorage>,
    pub settings: Settings,
    pub projects: Vec<ProjectEntry>,
    pub recent_projects: Vec<String>,
    pub sessions: Vec<ManagedSession>,
    pub active_session_id: Option<String>,
    pub previous_session_id: Option<String>,
    pub focus_history: FocusHistory,
    pub closed_sessions: Vec<ClosedSessionRecord>,
    pub worktree_store: WorktreeStoreFile,
    pub trusted_worktree_configs: TrustedWorktreeConfigs,
    pub orchestration_store: OrchestrationStoreFile,
    pub orchestration_wait_hub: Arc<OrchestrationWaitHub>,
    pub ctl_identities: CtlIdentityRegistry,
    pub incoming_ctl: Arc<Mutex<Vec<IncomingCtlEnvelope>>>,
    completed_ctl_bg_ops: Arc<Mutex<Vec<CompletedCtlBgOp>>>,
    in_flight_ctl_spawns: Arc<Mutex<HashSet<(String, String)>>>,
    in_flight_pr_approves: Arc<Mutex<HashSet<String>>>,
    pub pending_plan_approvals: Arc<Mutex<VecDeque<PendingPlanApproval>>>,
    pub agent_statuses: Vec<AgentConnectionStatus>,
    pub metrics: SystemMetricsSampler,
    pub usage_syncing: Arc<AtomicBool>,
    pub detected_system_proxy: Option<String>,
    incoming_hooks: Arc<Mutex<Vec<HookEnvelope>>>,
    quota_cache: Arc<Mutex<QuotaCacheMap>>,
    quota_polling: Arc<AtomicBool>,
    bg_input: Arc<Mutex<BgProbeInput>>,
    bg_output: Arc<Mutex<Option<BgProbeOutput>>>,
    ui_wake_tx: async_channel::Sender<()>,
    ui_wake_rx: Option<async_channel::Receiver<()>>,
    pub pending_notifications: Vec<(String, String, String)>,
    pub last_toast: Option<(String, Instant)>,
    pub pending_handoff_distill: Option<PendingHandoffDistill>,
    handoff_op_seq: u64,
    handoff_bg_results: Arc<Mutex<Vec<HandoffBgEvent>>>,
    last_history_autosave: Instant,
    pub shell_zdotdir: Option<PathBuf>,
    pub shell_bashrc: Option<PathBuf>,
    pub mux_client: Option<Arc<MuxClient>>,
    pub reattached_mux_count: usize,
    pub pending_background_reattaches: VecDeque<PendingMuxReattach>,
    background_reattach_in_flight: HashSet<String>,
    background_reattach_results: Arc<Mutex<Vec<BgReattachResult>>>,
    pub background_reattach_failed: HashMap<String, String>,
    pub background_reattach_completed: usize,
    last_mux_rotate_check: Instant,
    #[cfg(test)]
    pub test_ctl_socket_path: Option<PathBuf>,
    #[cfg(test)]
    pub test_agent_bin_override: Option<PathBuf>,
}

impl SnailDockCoordinator {
    fn sess(&self, id: &str) -> Option<&ManagedSession> {
        self.sessions.iter().find(|s| s.id == id)
    }
    fn sess_mut(&mut self, id: &str) -> Option<&mut ManagedSession> {
        self.sessions.iter_mut().find(|s| s.id == id)
    }
    fn acct_dir(&self, id: Option<&str>) -> Option<String> {
        let aid = id?;
        self.settings
            .agent_accounts
            .iter()
            .find(|a| a.id == aid)
            .map(|a| a.config_dir.clone())
    }
    fn attach_mux(&self, c: Arc<MuxClient>, sid: &str) -> Result<Arc<PtyTerminal>> {
        let w = Some(self.ui_wake_tx.clone());
        if c.is_standby_readonly() || is_standby_relay_mode() {
            PtyTerminal::attach_via_mux_strict_readonly(c, sid, true, w)
        } else {
            PtyTerminal::attach_via_mux_with_options(c, sid, true, true, w)
        }
    }
    fn bind_reattached_pty(s: &mut ManagedSession, pty: Arc<PtyTerminal>, cwd: &str) {
        s.pty = Some(pty);
        s.runtime_phase = SessionLifecyclePhase::Running;
        s.state = SessionState::Ready;
        if !cwd.is_empty() {
            s.dormant_cwd = Some(cwd.into());
        }
    }
    fn try_attach_mux(&self, sid: &str) -> Option<Arc<PtyTerminal>> {
        self.attach_mux(self.mux_client.clone()?, sid).ok()
    }
    fn first_visible_session_id(&self) -> Option<String> {
        self.sessions
            .iter()
            .find(|s| self.is_session_visible(&s.id))
            .map(|s| s.id.clone())
    }
    /// Pick the best replacement active session after `closed_id` is removed or becomes invisible:
    /// prefer the adjacent remaining visible session inside the same project (following the
    /// sidebar's visual order: next sibling first, then previous sibling if closing the last item),
    /// and only fall back to another project when that project has no visible sessions left.
    fn next_visible_session_after_loss(
        &self,
        closed_id: &str,
        prev_project_path: Option<&str>,
        prev_project_order: &[String],
    ) -> Option<String> {
        let still_vis = |id: &String| {
            id != closed_id && self.sess(id).is_some() && self.is_session_visible(id)
        };
        if let Some(pos) = prev_project_order.iter().position(|id| id == closed_id) {
            if let Some(next) = prev_project_order[pos + 1..].iter().find(|id| still_vis(id)) {
                return Some(next.clone());
            }
            if let Some(prev) = prev_project_order[..pos]
                .iter()
                .rev()
                .find(|id| still_vis(id))
            {
                return Some(prev.clone());
            }
        }
        if let Some(same_proj) = prev_project_order.iter().find(|id| still_vis(id)) {
            return Some(same_proj.clone());
        }
        if let Some(proj) = prev_project_path {
            if let Some(same_proj) = self
                .ordered_visible_session_ids_for_project(proj)
                .into_iter()
                .find(|id| still_vis(id))
            {
                return Some(same_proj);
            }
        }
        self.first_visible_session_id()
    }
    fn record_reattach_ok(&mut self, sid: &str) {
        self.background_reattach_failed.remove(sid);
        self.reattached_mux_count += 1;
        self.background_reattach_completed += 1;
    }
    fn readonly_iso_for(
        &self,
        sid: &str,
        ro: Option<&str>,
        ov: Option<&str>,
    ) -> Option<(String, Option<String>)> {
        self.readonly_worker_isolation_for_session(sid)
            .or_else(|| ro.map(|r| (r.into(), ov.map(str::to_string))))
    }
    #[allow(clippy::too_many_arguments)]
    fn spawn_basic(
        &mut self,
        proj: &str,
        kind: AgentKind,
        acct: Option<String>,
        title: Option<String>,
        badge: Option<String>,
        resume: Option<String>,
        opts: Option<RestoreSpawnOptions>,
    ) -> Result<String> {
        self.spawn_session_internal(
            proj, kind, acct, title, badge, None, None, resume, true, opts,
        )
    }

    fn attach_window_from_hub(
        hub: &GlobalRuntimeState,
        res: &InitializedHubResources,
        slot: u64,
        active_session_id: Option<String>,
        ui_wake_tx: async_channel::Sender<()>,
        ui_wake_rx: async_channel::Receiver<()>,
    ) -> Self {
        let known_sessions: HashSet<String> = hub.sessions.iter().map(|s| s.id.clone()).collect();
        let known_projects: HashSet<String> = hub.projects.iter().map(|p| p.path.clone()).collect();
        Self {
            window_slot_id: slot,
            owns_terminal_stage: true,
            window_scopes: hub.window_scopes.clone(),
            local_hub_revision: AtomicU64::new(hub.revision),
            local_settings_rev: AtomicU64::new(hub.settings_rev),
            local_workspace_rev: AtomicU64::new(hub.workspace_rev),
            local_worktree_rev: AtomicU64::new(hub.worktree_rev),
            local_orchestration_rev: AtomicU64::new(hub.orchestration_rev),
            local_agents_rev: AtomicU64::new(hub.agents_rev),
            known_hub_session_ids: Mutex::new(known_sessions),
            known_hub_project_paths: Mutex::new(known_projects),
            storage: Arc::clone(&res.storage),
            settings: hub.settings.clone(),
            projects: hub.projects.clone(),
            recent_projects: hub.recent_projects.clone(),
            sessions: hub.sessions.clone(),
            active_session_id,
            previous_session_id: None,
            focus_history: FocusHistory::default(),
            closed_sessions: Vec::new(),
            worktree_store: hub.worktree_store.clone(),
            trusted_worktree_configs: hub.trusted_worktree_configs.clone(),
            orchestration_store: (*hub.orchestration_store).clone(),
            orchestration_wait_hub: Arc::clone(&res.orchestration_wait_hub),
            ctl_identities: res.ctl_identities.clone(),
            incoming_ctl: Arc::clone(&res.incoming_ctl),
            completed_ctl_bg_ops: Arc::clone(&res.completed_ctl_bg_ops),
            in_flight_ctl_spawns: Arc::clone(&res.in_flight_ctl_spawns),
            in_flight_pr_approves: Arc::clone(&res.in_flight_pr_approves),
            pending_plan_approvals: Arc::clone(&res.pending_plan_approvals),
            agent_statuses: hub.agent_statuses.clone(),
            metrics: SystemMetricsSampler::new(),
            usage_syncing: Arc::clone(&res.usage_syncing),
            detected_system_proxy: hub.detected_system_proxy.clone(),
            incoming_hooks: Arc::clone(&res.incoming_hooks),
            quota_cache: Arc::clone(&res.quota_cache),
            quota_polling: Arc::clone(&res.quota_polling),
            bg_input: Arc::clone(&hub.bg_input),
            bg_output: Arc::clone(&hub.bg_output),
            ui_wake_tx,
            ui_wake_rx: Some(ui_wake_rx),
            pending_notifications: Vec::new(),
            last_toast: None,
            pending_handoff_distill: None,
            handoff_op_seq: 0,
            handoff_bg_results: Arc::new(Mutex::new(Vec::new())),
            last_history_autosave: Instant::now(),
            shell_zdotdir: hub.shell_zdotdir.clone(),
            shell_bashrc: hub.shell_bashrc.clone(),
            mux_client: hub.mux_client.clone(),
            reattached_mux_count: hub.reattached_mux_count,
            pending_background_reattaches: VecDeque::new(),
            background_reattach_in_flight: HashSet::new(),
            background_reattach_results: Arc::new(Mutex::new(Vec::new())),
            background_reattach_failed: HashMap::new(),
            background_reattach_completed: 0,
            last_mux_rotate_check: Instant::now(),
            #[cfg(test)]
            test_ctl_socket_path: None,
            #[cfg(test)]
            test_agent_bin_override: None,
        }
    }

    fn try_attach_existing_hub(
        hub: &mut GlobalRuntimeState,
        tx: async_channel::Sender<()>,
        rx: async_channel::Receiver<()>,
    ) -> Option<Self> {
        if !hub.is_initialized() {
            return None;
        }
        hub.next_window_slot += 1;
        let slot = hub.next_window_slot;
        hub.window_wakers.push((slot, tx.clone()));
        let owned: HashSet<_> = hub.window_active_sessions.values().cloned().collect();
        let vis =
            |s: &&ManagedSession| is_session_visible_in_window(slot, &s.id, &hub.window_scopes);
        let act = hub
            .sessions
            .iter()
            .filter(vis)
            .find(|s| !owned.contains(&s.id))
            .or_else(|| hub.sessions.iter().find(vis))
            .map(|s| s.id.clone());
        if let Some(sid) = act.as_ref().filter(|s| !owned.contains(*s)) {
            hub.window_active_sessions.insert(slot, sid.clone());
        }
        let res = hub.resources.as_ref()?;
        Some(Self::attach_window_from_hub(hub, res, slot, act, tx, rx))
    }

    pub fn initialize() -> Result<Self> {
        let (tx, rx) = async_channel::bounded::<()>(1);
        if let Some(coord) =
            Self::try_attach_existing_hub(&mut runtime_hub().lock(), tx.clone(), rx.clone())
        {
            return Ok(coord);
        }
        let _init_guard = hub_init_lock().lock();
        if let Some(coord) =
            Self::try_attach_existing_hub(&mut runtime_hub().lock(), tx.clone(), rx.clone())
        {
            return Ok(coord);
        }
        let standby = is_standby_relay_mode();
        let st = Arc::new(SnailDockStorage::open_default()?);
        let settings = st.load_settings();
        let (hooks, ctl) = (
            Arc::new(Mutex::new(Vec::new())),
            Arc::new(Mutex::new(Vec::new())),
        );
        let (orch_init, orch_warn) = st.load_orchestration_runs_checked();
        let wait_hub = Arc::new(OrchestrationWaitHub::new(orch_init.clone()));
        let ids = CtlIdentityRegistry::load_or_new(st.data_dir().join("ctl_identities.json"));
        let hook_ipc = if standby {
            None
        } else {
            if let Ok(offline_hooks) = snaildock_sys::drain_offline_hook_envelopes(&hook_socket_path())
            {
                if !offline_hooks.is_empty() {
                    hooks.lock().extend(offline_hooks);
                }
            }
            start_hook_socket_server(&hook_socket_path(), Arc::clone(&hooks)).ok()
        };
        let syncing = Arc::new(AtomicBool::new(!standby));
        if !standby {
            trigger_background_usage_scan(
                Arc::clone(&st),
                settings.agent_accounts.clone(),
                settings.extra_usage_roots.clone(),
                Arc::clone(&syncing),
            );
        }
        let (zdir, brc) = if standby {
            let zd = st.data_dir().join("shell/zsh");
            let bp = st.data_dir().join("shell/bash/bash.rc");
            (zd.is_dir().then_some(zd), bp.is_file().then_some(bp))
        } else {
            prepare_shell_integration_dir(st.data_dir())
                .map_or((None, None), |(z, b)| (Some(z), Some(b)))
        };
        let (bg_in, bg_out) = {
            let h = runtime_hub().lock();
            (Arc::clone(&h.bg_input), Arc::clone(&h.bg_output))
        };
        let qcache = Arc::new(Mutex::new(load_persisted_quota_cache(st.data_dir())));
        let resources = InitializedHubResources {
            storage: Arc::clone(&st),
            usage_syncing: Arc::clone(&syncing),
            incoming_hooks: hooks,
            incoming_ctl: Arc::clone(&ctl),
            completed_ctl_bg_ops: Default::default(),
            in_flight_ctl_spawns: Default::default(),
            in_flight_pr_approves: Default::default(),
            orchestration_wait_hub: Arc::clone(&wait_hub),
            ctl_identities: ids.clone(),
            pending_plan_approvals: Default::default(),
            quota_cache: qcache,
            quota_polling: Default::default(),
        };
        let mux_client = if standby {
            connect_standby_readonly_mux_client()
        } else {
            connect_or_spawn_mux_client(true)
        };
        let mut lhub = GlobalRuntimeState {
            resources: None,
            revision: 1,
            settings_rev: 1,
            workspace_rev: 1,
            worktree_rev: 1,
            orchestration_rev: 1,
            agents_rev: 1,
            next_window_slot: 1,
            settings,
            agent_statuses: probe_all_agents(),
            detected_system_proxy: detect_system_proxy(),
            worktree_store: st.load_session_worktrees(),
            trusted_worktree_configs: st.load_trusted_worktree_configs(),
            orchestration_store: Arc::new(orch_init),
            shell_zdotdir: zdir,
            shell_bashrc: brc,
            bg_input: Arc::clone(&bg_in),
            bg_output: Arc::clone(&bg_out),
            mux_client,
            _hook_ipc_handle: hook_ipc,
            window_wakers: vec![(1, tx.clone())],
            ..Default::default()
        };
        let mut c = Self::attach_window_from_hub(&lhub, &resources, 1, None, tx.clone(), rx);
        lhub.resources = Some(resources);
        c.restore_or_bootstrap_workspace();
        if !standby {
            let pend: HashSet<_> = c
                .pending_background_reattaches
                .iter()
                .map(|p| p.rec.id.as_str())
                .collect();
            let keep: HashSet<String> = c
                .sessions
                .iter()
                .filter(|s| {
                    !matches!(s.state, SessionState::Stopped(_) | SessionState::Error(_))
                        && !matches!(
                            s.runtime_phase,
                            SessionLifecyclePhase::Exited(_) | SessionLifecyclePhase::Failed(_)
                        )
                        && (!matches!(s.runtime_phase, SessionLifecyclePhase::Dormant)
                            || pend.contains(s.id.as_str()))
                })
                .map(|s| s.id.clone())
                .collect();
            c.ctl_identities.prune_to_sessions(&keep);
        }
        let ctl_ipc = if standby {
            None
        } else {
            start_ctl_ipc_server(
                snaildock_platform::ctl_socket_path(),
                ctl,
                wait_hub,
                ids,
                tx,
            )
            .ok()
        };
        if let Some(w) = orch_warn {
            eprintln!("[snaildock-runtime] {w}");
            if !standby {
                c.show_toast(w);
            }
        }
        if !standby && retry_pending_worktree_cleanups(&mut c.worktree_store) > 0 {
            c.storage
                .enqueue_save_session_worktrees(c.worktree_store.clone());
        }
        lhub.settings = c.settings.clone();
        lhub.projects = c.projects.clone();
        lhub.recent_projects = c.recent_projects.clone();
        lhub.sessions = c.sessions.clone();
        lhub.worktree_store = c.worktree_store.clone();
        lhub.mux_client = c.mux_client.clone();
        lhub.reattached_mux_count = if standby { 0 } else { c.reattached_mux_count };
        if standby {
            c.reattached_mux_count = 0;
        }
        lhub._ctl_ipc_handle = ctl_ipc;
        if let Some(ref sid) = c.active_session_id {
            lhub.window_active_sessions.insert(1, sid.clone());
        }
        *c.known_hub_session_ids.lock() = c.sessions.iter().map(|s| s.id.clone()).collect();
        *c.known_hub_project_paths.lock() = c.projects.iter().map(|p| p.path.clone()).collect();
        *runtime_hub().lock() = lhub;
        if !standby {
            c.push_bg_probe_input();
            if !TELEMETRY_WORKER_STARTED.swap(true, Ordering::AcqRel) {
                start_background_telemetry_worker(bg_in, bg_out);
            }
        }
        Ok(c)
    }

    pub fn initialize_detached_session(session_id: &str) -> Result<Self> {
        let (tx, rx) = async_channel::bounded::<()>(1);
        let (coord, wakers) = {
            let mut h = runtime_hub().lock();
            if !h.is_initialized() {
                anyhow::bail!("runtime hub is not initialized");
            }
            let t = h
                .sessions
                .iter()
                .find(|s| s.id == session_id)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("session not found: {session_id}"))?;
            h.next_window_slot += 1;
            let slot = h.next_window_slot;
            h.window_wakers.push((slot, tx.clone()));
            let snap = h.sessions.clone();
            detach_session_in_scopes(&mut h.window_scopes, slot, &t.id, &t.project_path, &snap);
            h.window_active_sessions
                .retain(|&s, sid| s == slot || sid.as_str() != session_id);
            h.window_active_sessions.insert(slot, t.id.clone());
            if let Some(p) = t.live_pty() {
                p.set_wake_sender(tx.clone());
            }
            h.revision = h.revision.wrapping_add(1);
            let ws = h.window_wakers.clone();
            let res = h
                .resources
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("runtime hub is not initialized"))?;
            (
                Self::attach_window_from_hub(&h, res, slot, Some(t.id), tx, rx),
                ws,
            )
        };
        broadcast_hub_wake(&wakers, Some(coord.window_slot_id));
        Ok(coord)
    }

    pub fn is_isolated_window(&self) -> bool {
        self.window_scopes.contains_key(&self.window_slot_id)
    }
    pub fn is_session_visible(&self, session_id: &str) -> bool {
        is_session_visible_in_window(self.window_slot_id, session_id, &self.window_scopes)
    }
    pub fn visible_sessions(&self) -> Vec<&ManagedSession> {
        self.sessions
            .iter()
            .filter(|s| self.is_session_visible(&s.id))
            .collect()
    }

    pub fn visible_projects(&self) -> Vec<&ProjectEntry> {
        if let Some(sc) = self.window_scopes.get(&self.window_slot_id) {
            let sp: HashSet<&str> = self
                .sessions
                .iter()
                .filter(|s| sc.session_ids.contains(&s.id))
                .map(|s| s.project_path.as_str())
                .collect();
            return self
                .projects
                .iter()
                .filter(|p| sc.project_paths.contains(&p.path) || sp.contains(p.path.as_str()))
                .collect();
        }
        let (mut vis, mut det) = (HashSet::new(), HashSet::new());
        for s in &self.sessions {
            if self.is_session_visible(&s.id) {
                vis.insert(s.project_path.as_str());
            } else {
                det.insert(s.project_path.as_str());
            }
        }
        let out: Vec<_> = self
            .projects
            .iter()
            .filter(|p| {
                vis.contains(p.path.as_str())
                    || !det.contains(p.path.as_str())
                    || self.settings.pinned_projects.contains(&p.path)
            })
            .collect();
        if out.is_empty() && !self.projects.is_empty() {
            self.projects.iter().collect()
        } else {
            out
        }
    }

    fn mutate_scopes(&mut self, f: impl FnOnce(&mut HashMap<u64, WindowScope>)) {
        let mut h = runtime_hub().lock();
        f(&mut h.window_scopes);
        self.window_scopes = h.window_scopes.clone();
        if h.mux_client.is_some() {
            self.mux_client = h.mux_client.clone();
        }
    }
    fn register_project_in_current_scope(&mut self, project_path: &str) {
        if !self.is_isolated_window() {
            return;
        }
        let slot = self.window_slot_id;
        self.mutate_scopes(|sc| {
            if let Some(s) = sc.get_mut(&slot) {
                s.project_paths.insert(project_path.into());
            }
        });
    }
    fn register_session_in_current_scope(&mut self, session_id: &str, project_path: &str) {
        if !self.is_isolated_window() {
            return;
        }
        let slot = self.window_slot_id;
        self.mutate_scopes(|sc| {
            if let Some(s) = sc.get_mut(&slot) {
                s.session_ids.insert(session_id.into());
                s.project_paths.insert(project_path.into());
            }
        });
    }
    fn remove_session_from_all_scopes(&mut self, sid: &str) {
        self.mutate_scopes(|sc| {
            sc.values_mut().for_each(|s| {
                s.session_ids.remove(sid);
            })
        });
    }

    fn update_hub_window_active_session(&self, hub: &mut GlobalRuntimeState) {
        if let (true, Some(sid)) = (self.owns_terminal_stage, self.active_session_id.as_ref()) {
            let other = hub
                .window_active_sessions
                .iter()
                .any(|(&sl, s)| sl != self.window_slot_id && s == sid);
            if !other {
                hub.window_active_sessions
                    .insert(self.window_slot_id, sid.clone());
            } else if hub.window_active_sessions.get(&self.window_slot_id) == Some(sid) {
                hub.window_active_sessions.remove(&self.window_slot_id);
            }
        } else {
            hub.window_active_sessions.remove(&self.window_slot_id);
        }
    }

    fn commit_to_hub(&self, sync_local: bool, f: impl FnOnce(&mut GlobalRuntimeState)) {
        let wakers = {
            let mut h = runtime_hub().lock();
            if !h.is_active_for(&self.storage) {
                return;
            }
            f(&mut h);
            h.revision = h.revision.wrapping_add(1);
            let pairs = [
                (&self.local_settings_rev, h.settings_rev),
                (&self.local_workspace_rev, h.workspace_rev),
                (&self.local_worktree_rev, h.worktree_rev),
                (&self.local_orchestration_rev, h.orchestration_rev),
                (&self.local_agents_rev, h.agents_rev),
            ];
            if sync_local && pairs.iter().all(|(l, r)| l.load(Ordering::Relaxed) == *r) {
                self.local_hub_revision.store(h.revision, Ordering::Relaxed);
            }
            h.window_wakers.clone()
        };
        broadcast_hub_wake(&wakers, Some(self.window_slot_id));
    }

    pub fn sync_settings_to_hub(&self) {
        self.commit_to_hub(true, |h| {
            h.settings = self.settings.clone();
            bump_rev(&mut h.settings_rev, &self.local_settings_rev);
        });
        self.push_bg_probe_input();
    }
    #[cfg(test)]
    pub fn sync_orchestration_to_hub(&self) {
        self.sync_orchestration_to_hub_shared(Arc::new(self.orchestration_store.clone()));
    }
    pub(crate) fn sync_orchestration_to_hub_shared(&self, shared: Arc<OrchestrationStoreFile>) {
        self.commit_to_hub(true, |h| {
            h.orchestration_store = shared;
            bump_rev(&mut h.orchestration_rev, &self.local_orchestration_rev);
        });
    }
    pub fn sync_worktrees_to_hub(&self) {
        self.commit_to_hub(true, |h| {
            h.worktree_store = self.worktree_store.clone();
            h.trusted_worktree_configs = self.trusted_worktree_configs.clone();
            bump_rev(&mut h.worktree_rev, &self.local_worktree_rev);
        });
    }
    pub fn sync_agents_to_hub(&self) {
        self.commit_to_hub(true, |h| {
            h.agent_statuses = self.agent_statuses.clone();
            h.detected_system_proxy = self.detected_system_proxy.clone();
            bump_rev(&mut h.agents_rev, &self.local_agents_rev);
        });
    }
    pub fn sync_workspace_to_hub(&self) {
        if !runtime_hub().lock().is_active_for(&self.storage) {
            return;
        }
        let (ps, rp, mut ss) = (
            self.projects.clone(),
            self.recent_projects.clone(),
            self.sessions.clone(),
        );
        for s in &mut ss {
            if let Some((b, ime)) = read_session_input_guard_fast(&s.id) {
                (s.input_line_buf, s.ime_composing) = (b, ime);
            }
        }
        let mut need_self_pull = false;
        self.commit_to_hub(true, |h| {
            let local_rev = self.local_workspace_rev.load(Ordering::Relaxed);
            if h.workspace_rev == local_rev {
                let known_s: HashSet<String> = ss.iter().map(|s| s.id.clone()).collect();
                let known_p: HashSet<String> = ps.iter().map(|p| p.path.clone()).collect();
                (h.projects, h.recent_projects, h.sessions) = (ps, rp, ss);
                *self.known_hub_session_ids.lock() = known_s;
                *self.known_hub_project_paths.lock() = known_p;
                self.update_hub_window_active_session(h);
                bump_rev(&mut h.workspace_rev, &self.local_workspace_rev);
            } else {
                let known_s = self.known_hub_session_ids.lock().clone();
                let known_p = self.known_hub_project_paths.lock().clone();
                let (merged_p, merged_r, merged_s, folded_remote) = merge_workspace_snapshots(
                    ps,
                    rp,
                    ss,
                    &h.projects,
                    &h.recent_projects,
                    &h.sessions,
                    &known_s,
                    &known_p,
                );
                let next_known_s: HashSet<String> = merged_s.iter().map(|s| s.id.clone()).collect();
                let next_known_p: HashSet<String> =
                    merged_p.iter().map(|p| p.path.clone()).collect();
                (h.projects, h.recent_projects, h.sessions) = (merged_p, merged_r, merged_s);
                self.update_hub_window_active_session(h);
                if folded_remote {
                    h.workspace_rev = h.workspace_rev.wrapping_add(1);
                    need_self_pull = true;
                } else {
                    *self.known_hub_session_ids.lock() = next_known_s;
                    *self.known_hub_project_paths.lock() = next_known_p;
                    bump_rev(&mut h.workspace_rev, &self.local_workspace_rev);
                }
            }
        });
        if need_self_pull {
            let _ = self.ui_wake_tx.try_send(());
        }
        self.push_bg_probe_input();
    }
    pub fn notify_approval_queue_changed(&self) {
        self.commit_to_hub(true, |_| {});
    }
    pub fn set_owns_terminal_stage(&mut self, owns: bool) {
        self.owns_terminal_stage = owns;
        self.commit_to_hub(false, |h| {
            if !owns {
                h.window_active_sessions.remove(&self.window_slot_id);
            } else if let Some(ref sid) = self.active_session_id {
                h.window_active_sessions
                    .insert(self.window_slot_id, sid.clone());
            }
        });
    }

    pub fn pull_from_hub_if_newer(&mut self) -> bool {
        let mut h = runtime_hub().lock();
        if !h.is_active_for(&self.storage) || !pull_rev(h.revision, &self.local_hub_revision) {
            return false;
        }
        let prev_active_id = self.active_session_id.clone();
        let prev_active_proj = prev_active_id
            .as_deref()
            .and_then(|id| self.sess(id))
            .map(|s| s.project_path.clone());
        let prev_active_order = prev_active_proj
            .as_deref()
            .map(|p| self.ordered_visible_session_ids_for_project(p))
            .unwrap_or_default();
        if pull_rev(h.settings_rev, &self.local_settings_rev) {
            self.settings = h.settings.clone();
        }
        if pull_rev(h.workspace_rev, &self.local_workspace_rev) {
            let lp: HashMap<_, _> = self
                .sessions
                .iter()
                .filter(|s| !s.pending_orchestration_messages.is_empty())
                .map(|s| (s.id.clone(), s.pending_orchestration_messages.clone()))
                .collect();
            (self.projects, self.recent_projects, self.sessions) = (
                h.projects.clone(),
                h.recent_projects.clone(),
                h.sessions.clone(),
            );
            for s in &mut self.sessions {
                if let Some((b, ime)) = read_session_input_guard_fast(&s.id) {
                    (s.input_line_buf, s.ime_composing) = (b, ime);
                }
                if let Some(q) = lp.get(&s.id) {
                    for m in q {
                        if !s.pending_orchestration_messages.contains(m) {
                            s.pending_orchestration_messages.push_back(m.clone());
                        }
                    }
                }
            }
            *self.known_hub_session_ids.lock() =
                self.sessions.iter().map(|s| s.id.clone()).collect();
            *self.known_hub_project_paths.lock() =
                self.projects.iter().map(|p| p.path.clone()).collect();
        }
        if pull_rev(h.worktree_rev, &self.local_worktree_rev) {
            self.worktree_store = h.worktree_store.clone();
            self.trusted_worktree_configs = h.trusted_worktree_configs.clone();
        }
        if pull_rev(h.orchestration_rev, &self.local_orchestration_rev) {
            self.orchestration_store = (*h.orchestration_store).clone();
        }
        if pull_rev(h.agents_rev, &self.local_agents_rev) {
            self.agent_statuses = h.agent_statuses.clone();
            self.detected_system_proxy = h.detected_system_proxy.clone();
        }
        self.window_scopes = h.window_scopes.clone();
        if h.mux_client.is_some() {
            self.mux_client = h.mux_client.clone();
        }
        let inv = self
            .active_session_id
            .as_deref()
            .is_none_or(|c| self.sess(c).is_none() || !self.is_session_visible(c));
        if inv {
            self.active_session_id = match prev_active_id.as_deref() {
                Some(closed_id) => self.next_visible_session_after_loss(
                    closed_id,
                    prev_active_proj.as_deref(),
                    &prev_active_order,
                ),
                None => self.first_visible_session_id(),
            };
            if let Some(p) = self
                .active_session_id
                .as_deref()
                .and_then(|id| self.sess(id))
                .and_then(|s| s.live_pty())
            {
                p.set_wake_sender(self.ui_wake_tx.clone());
            }
        }
        self.update_hub_window_active_session(&mut h);
        true
    }

    fn session_busy_reasons(&self, s: &ManagedSession) -> Vec<BusyReason> {
        let d = self
            .pending_handoff_distill
            .as_ref()
            .is_some_and(|p| p.source_session_id == s.id);
        collect_session_busy_reasons(&s.state, &s.listening_ports, d, s.live_pty().is_some())
    }
    pub fn busy_reasons_for_session_id(&self, session_id: &str) -> Vec<BusyReason> {
        self.sess(session_id)
            .map_or_else(Vec::new, |s| self.session_busy_reasons(s))
    }
    pub fn busy_sessions_snapshot(
        &self,
        dirty_markdown: Option<(&Path, bool)>,
    ) -> Vec<BusySessionItem> {
        let mut out = Vec::new();
        if let Some((md, conf)) = dirty_markdown {
            let title = md
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("Markdown")
                .into();
            let reason = if conf {
                BusyReason::MarkdownConflict
            } else {
                BusyReason::UnsavedMarkdown
            };
            out.push(BusySessionItem {
                session_id: None,
                title,
                agent_kind: None,
                reason,
                file_path: Some(md.to_path_buf()),
            });
        }
        for s in &self.sessions {
            if let Some(reason) = self.session_busy_reasons(s).into_iter().next() {
                out.push(BusySessionItem {
                    session_id: Some(s.id.clone()),
                    title: s.display_title(),
                    agent_kind: Some(s.effective_agent_kind()),
                    reason,
                    file_path: None,
                });
            }
        }
        out
    }

    pub fn other_window_owning_session(&self, session_id: &str) -> Option<u64> {
        let h = runtime_hub().lock();
        h.window_active_sessions
            .iter()
            .find(|(&sl, s)| sl != self.window_slot_id && s.as_str() == session_id)
            .map(|(&sl, _)| sl)
    }
    pub fn other_windows_active_sessions_snapshot(&self) -> Vec<(u64, String)> {
        let h = runtime_hub().lock();
        let mut out: Vec<_> = h
            .window_active_sessions
            .iter()
            .filter(|(&sl, _)| sl != self.window_slot_id)
            .map(|(&sl, s)| (sl, s.clone()))
            .collect();
        out.sort_unstable_by_key(|(sl, _)| *sl);
        out
    }
    pub fn pr_approve_lock_handle(&self) -> Arc<Mutex<HashSet<String>>> {
        Arc::clone(&self.in_flight_pr_approves)
    }
    pub fn claim_session_to_this_window(&mut self, session_id: &str) {
        self.active_session_id = Some(session_id.into());
        self.commit_to_hub(true, |h| {
            h.window_active_sessions
                .retain(|&sl, s| sl == self.window_slot_id || s.as_str() != session_id);
            if self.owns_terminal_stage {
                h.window_active_sessions
                    .insert(self.window_slot_id, session_id.into());
            }
        });
    }
    pub fn set_window_activity_state(&self, focused: bool, visible: bool) {
        update_git_window_activity(self.window_slot_id, focused, visible);
    }
    pub fn release_window_slot(&self) {
        remove_git_window_activity(self.window_slot_id);
        self.commit_to_hub(false, |h| {
            h.window_active_sessions.remove(&self.window_slot_id);
            h.window_scopes.remove(&self.window_slot_id);
            h.window_wakers.retain(|(sl, _)| *sl != self.window_slot_id);
        });
    }

    pub(crate) fn session_probe_work_root(&self, s: &ManagedSession) -> String {
        if let Some(ov) = s.work_root_override.as_deref().filter(|d| is_dir_str(d)) {
            return ov.into();
        }
        if let Some(p) = s
            .worktree_id
            .as_deref()
            .and_then(|w| self.worktree_by_id(w))
            .map(|w| w.worktree_path.as_str())
            .filter(|d| is_dir_str(d))
        {
            return p.into();
        }
        s.project_path.clone()
    }

    pub(crate) fn push_bg_probe_input(&self) {
        let mut specs = Vec::with_capacity(self.sessions.len());
        for s in &self.sessions {
            let (eff, base) = (s.effective_agent_kind(), self.session_probe_work_root(s));
            let proj_path = if s.agent_kind == AgentKind::Shell {
                s.live_pty()
                    .and_then(|p| live_osc_dir(p))
                    .or_else(|| s.dormant_cwd.clone().filter(|d| is_dir_str(d)))
                    .unwrap_or(base)
            } else {
                base
            };
            let (pty_pid, pty_exited, scr_act) = match s.live_pty() {
                Some(p) => {
                    let ex = p.is_exited();
                    let act = !ex && eff != AgentKind::Shell && {
                        let sig = inspect_pty_screen_signals_cached(&s.id, eff, p);
                        sig.waiting_approval.is_some() || sig.actively_working
                    };
                    (p.child_pid(), ex, act)
                }
                None => (0, true, false),
            };
            let pb = s
                .native_session_id
                .is_none()
                .then(|| pending_baseline_registry().lock().get(&s.id).cloned())
                .flatten();
            let submit_ts = last_session_user_submit_epoch(&s.id);
            let recent_submit =
                submit_ts > 0 && Local::now().timestamp().saturating_sub(submit_ts) <= 120;
            let pty_active_hint = scr_act
                || recent_submit
                || s.state.is_running()
                || matches!(s.state, SessionState::WaitingApproval(_));
            let can_auto_bind_transcript = s.agent_kind == AgentKind::Shell
                || submit_ts > 0
                || !s.prompts.is_empty()
                || s.pending_initial_paste.is_some()
                || s.pending_initial_submit.is_some()
                || scr_act
                || (s.native_session_id.is_none()
                    && (s.state.is_running()
                        || matches!(s.state, SessionState::WaitingApproval(_))));
            specs.push(BgSessionProbeSpec {
                session_id: s.id.clone(),
                pty_pid,
                pty_exited,
                pty_active_hint,
                can_auto_bind_transcript,
                has_prior_prompts: !s.prompts.is_empty(),
                explicit_resume: s.explicit_resume,
                eff_kind: (eff != AgentKind::Shell).then_some(eff),
                is_shell_origin: s.agent_kind == AgentKind::Shell,
                project_path: proj_path,
                account_config_dir: self.acct_dir(s.account_id.as_deref()),
                bound_native_id: s.native_session_id.clone(),
                excluded_native_ids: s.excluded_native_ids.clone(),
                shell_baseline_mtimes: s.shell_baseline_mtimes.clone(),
                pending_baseline: pb,
                last_user_submit_epoch: submit_ts,
                created_at: s.created_at,
            });
        }
        let dpid = self
            .mux_client
            .as_ref()
            .map(|m| m.status().daemon_pid)
            .filter(|&p| p > 0)
            .map(|p| p as i32);
        let mut roots: Vec<i32> = dpid.into_iter().collect();
        roots.extend(
            specs
                .iter()
                .filter(|s| !s.pty_exited && s.pty_pid > 0)
                .map(|s| s.pty_pid),
        );
        snaildock_platform::update_managed_metrics_root_pids(&roots);
        let mut inp = self.bg_input.lock();
        inp.project_paths = self.projects.iter().map(|p| p.path.clone()).collect();
        inp.sessions = Arc::new(specs);
    }

    pub fn take_ui_wake_receiver(&mut self) -> Option<async_channel::Receiver<()>> {
        self.ui_wake_rx.take()
    }
    pub(crate) fn effective_proxy_url(&self) -> Option<String> {
        match self.settings.proxy.mode {
            ProxyMode::Off => None,
            ProxyMode::Custom => Some(self.settings.proxy.custom_url.trim().into())
                .filter(|u: &String| !u.is_empty()),
            ProxyMode::System => self.detected_system_proxy.clone(),
        }
    }

    fn restore_one_persisted_session(
        &mut self,
        rec: PersistedSessionRecord,
        wake_t: Option<&str>,
        live_mux: &mut HashMap<String, MuxSessionSummary>,
    ) {
        if !Path::new(&rec.project_path).is_dir() {
            return;
        }
        let acct = self.acct_dir(rec.account_id.as_deref());
        let (lc, wt, wo) = (
            rec.last_cwd.as_deref(),
            rec.worktree_id.as_deref(),
            rec.work_root_override.as_deref(),
        );
        let pr = self
            .resolve_session_restore_cwd(rec.agent_kind, lc, wt, wo)
            .unwrap_or_else(|| rec.project_path.clone());
        let vnid = rec.native_session_id.clone().filter(|nid| {
            is_valid_restored_native_id(rec.agent_kind, &pr, acct.as_deref(), nid, rec.created_at)
                || (pr != rec.project_path
                    && is_valid_restored_native_id(
                        rec.agent_kind,
                        &rec.project_path,
                        acct.as_deref(),
                        nid,
                        rec.created_at,
                    ))
        });
        let ct = sanitize_prompt_as_title(&rec.title);
        if let Some(ms) = live_mux.remove(&rec.id) {
            if self.reattach_persisted_mux_session(rec.clone(), ms, vnid.clone(), ct.clone()) {
                self.reattached_mux_count += 1;
                return;
            }
        }
        let wake = wake_t == Some(rec.id.as_str());
        let hist = self.storage.load_terminal_history(&rec.id);
        let has_div = hist
            .as_ref()
            .and_then(|b| std::str::from_utf8(b).ok())
            .and_then(|s| s.lines().rev().find(|l| !l.trim().is_empty()))
            .is_some_and(|l| l.contains("上次会话历史已恢复"));
        let div = (hist.is_some() && !has_div).then(|| {
            history_divider_for(
                rec.agent_kind,
                rec.dynamic_agent_override,
                rec.native_session_id.as_deref(),
                vnid.is_some(),
            )
        });
        let ro = self.readonly_iso_for(
            &rec.id,
            rec.readonly_repo_root.as_deref(),
            rec.work_root_override.as_deref(),
        );
        let root = ro
            .as_ref()
            .and_then(|(_, s)| s.clone())
            .or_else(|| rec.work_root_override.clone());
        let cwd = ro
            .as_ref()
            .and_then(|(_, s)| s.clone().or_else(|| rec.work_root_override.clone()))
            .or_else(|| {
                self.resolve_session_restore_cwd(
                    rec.agent_kind,
                    rec.last_cwd.as_deref(),
                    rec.worktree_id.as_deref(),
                    rec.work_root_override.as_deref(),
                )
            });
        if !wake || is_standby_relay_mode() {
            self.restore_dormant_session_record(rec, vnid, ct, cwd);
            return;
        }
        let ro_repo = ro.as_ref().map(|(r, _)| r.clone());
        let opts = RestoreSpawnOptions {
            existing_session_id: Some(rec.id.clone()),
            preserved_created_at: Some(rec.created_at),
            extra_envs: readonly_extra_envs(ro_repo.is_some(), cwd.as_ref(), false),
            initial_cwd: cwd,
            initial_history_ansi: hist,
            history_divider: div,
            seed_history_to_scrollback_only: rec.agent_kind != AgentKind::Shell && vnid.is_some(),
            suppress_persist: true,
            worktree_id: rec.worktree_id.clone(),
            work_root_override: root,
            readonly_repo_root: ro_repo,
            ctl_role_worker: self.worker_binding_for_session(&rec.id),
            ..Default::default()
        };
        let res = self.spawn_session_internal(
            &rec.project_path,
            rec.agent_kind,
            rec.account_id.clone(),
            ct,
            rec.lineage_note.clone(),
            rec.handoff_doc_path.clone(),
            rec.review_parent_id.clone(),
            vnid,
            false,
            Some(opts),
        );
        if let Ok(sid) = res {
            if let Some(s) = self.sess_mut(&sid) {
                s.apply_persisted_metadata(rec);
            }
        }
    }

    fn restore_or_bootstrap_workspace(&mut self) {
        let mut live_mux: HashMap<String, MuxSessionSummary> = self
            .mux_client
            .as_ref()
            .and_then(|c| c.list_sessions().ok())
            .map(|ls| {
                ls.into_iter()
                    .filter(|s| !s.exited)
                    .map(|s| (s.session_id.clone(), s))
                    .collect()
            })
            .unwrap_or_default();
        let pers = self.storage.load_workspace_state();
        if self.settings.restore_workspace && !pers.projects.is_empty() {
            for p in pers.projects.iter().filter(|p| is_dir_str(p)) {
                self.ensure_project(p);
            }
            self.recent_projects = pers
                .recent_projects
                .into_iter()
                .filter(|p| is_dir_str(p))
                .collect();
            let has = |a: &String| pers.sessions.iter().any(|s| &s.id == a);
            let wake_t = pers
                .active_session_id
                .clone()
                .filter(has)
                .or_else(|| pers.sessions.first().map(|s| s.id.clone()));
            for rec in pers.sessions {
                self.restore_one_persisted_session(rec, wake_t.as_deref(), &mut live_mux);
            }
            if let Some(a) = pers.active_session_id.filter(|a| self.sess(a).is_some()) {
                self.active_session_id = Some(a);
            }
            if !self.sessions.is_empty() {
                self.persist_workspace();
            }
        }
        if !live_mux.is_empty() && !is_standby_relay_mode() {
            let mut orphans: Vec<_> = live_mux.into_values().collect();
            orphans.sort_by_key(|s| s.created_at_ms);
            for s in orphans {
                if self.adopt_orphan_mux_session(s) {
                    self.reattached_mux_count += 1;
                }
            }
            if !self.sessions.is_empty() {
                self.persist_workspace();
            }
        }
        if self.projects.is_empty() {
            let d = std::env::current_dir()
                .map(|p| pstr(&p))
                .unwrap_or_else(|_| home_fallback());
            self.ensure_project(&d);
            if !is_standby_relay_mode() {
                let _ = self.spawn_session(&d, AgentKind::Shell, None);
            }
        }
        if self.active_session_id.is_none() {
            self.active_session_id = self.sessions.first().map(|s| s.id.clone());
        }
    }

    pub fn persist_workspace(&self) {
        if is_standby_relay_mode()
            || is_runtime_handed_off_skip_quit_save()
            || snaildock_storage::is_storage_standby_readonly()
        {
            return;
        }
        let st = build_workspace_persist_state(
            &self.projects,
            &self.recent_projects,
            &self.sessions,
            self.active_session_id.clone(),
        );
        self.storage.enqueue_save_workspace_state(st);
        self.sync_workspace_to_hub();
    }

    pub(crate) fn autosave_dirty_terminal_histories_async(&mut self) {
        if is_standby_relay_mode()
            || is_runtime_handed_off_skip_quit_save()
            || snaildock_storage::is_storage_standby_readonly()
        {
            return;
        }
        if self.last_history_autosave.elapsed() < Duration::from_secs(5) {
            return;
        }
        self.last_history_autosave = Instant::now();
        if HISTORY_FLUSH_IN_FLIGHT.swap(true, Ordering::AcqRel) {
            return;
        }
        let g = BoolGuard(&HISTORY_FLUSH_IN_FLIGHT, Ordering::Release);
        let dirty: Vec<_> = {
            let h = runtime_hub().lock();
            self.sessions
                .iter()
                .filter_map(|s| {
                    let p = s.live_pty()?;
                    let v = p.version();
                    (h.saved_term_versions.get(&s.id).copied().unwrap_or(0) != v)
                        .then(|| (s.id.clone(), Arc::clone(p), v))
                })
                .collect()
        };
        if dirty.is_empty() {
            return;
        }
        let st = Arc::clone(&self.storage);
        let _ = std::thread::Builder::new()
            .name("snaildock-history-autosave".into())
            .spawn(move || {
                let _g = g;
                for (sid, p, v) in dirty {
                    let ansi = p.export_history_ansi(2500);
                    if ansi.is_empty() || st.save_terminal_history(&sid, &ansi).is_ok() {
                        runtime_hub().lock().saved_term_versions.insert(sid, v);
                    }
                }
            });
    }

    pub fn save_settings(&mut self) {
        if is_standby_relay_mode()
            || is_runtime_handed_off_skip_quit_save()
            || snaildock_storage::is_storage_standby_readonly()
        {
            return;
        }
        self.storage.enqueue_save_settings(self.settings.clone());
        self.sync_settings_to_hub();
    }
    pub fn save_settings_sync(&mut self) {
        if is_standby_relay_mode()
            || is_runtime_handed_off_skip_quit_save()
            || snaildock_storage::is_storage_standby_readonly()
        {
            return;
        }
        self.storage.flush_async_writes();
        let _ = self.storage.save_settings(&self.settings);
        self.sync_settings_to_hub();
    }
    pub fn record_milestone(&mut self, key: &str) {
        if !self.settings.onboarding_milestones.iter().any(|k| k == key) {
            self.settings.onboarding_milestones.push(key.into());
            self.save_settings();
        }
    }
    pub const TOAST_TTL: Duration = Duration::from_millis(3500);

    pub fn show_toast(&mut self, msg: impl Into<String>) {
        self.last_toast = Some((msg.into(), Instant::now()));
    }

    pub fn active_toast(&self) -> Option<(&str, Instant)> {
        self.last_toast
            .as_ref()
            .filter(|(_, ts)| ts.elapsed() < Self::TOAST_TTL)
            .map(|(m, ts)| (m.as_str(), *ts))
    }

    pub fn expire_toast_if_needed(&mut self) -> bool {
        if self
            .last_toast
            .as_ref()
            .is_some_and(|(_, ts)| ts.elapsed() >= Self::TOAST_TTL)
        {
            self.last_toast = None;
            true
        } else {
            false
        }
    }

    pub fn refresh_usage_index(&self) {
        let exp = Instant::now()
            .checked_sub(Duration::from_secs(3600))
            .unwrap_or_else(Instant::now);
        self.quota_cache.lock().values_mut().for_each(|e| e.1 = exp);
        if !self.usage_syncing.swap(true, Ordering::SeqCst) {
            trigger_background_usage_scan(
                Arc::clone(&self.storage),
                self.settings.agent_accounts.clone(),
                self.settings.extra_usage_roots.clone(),
                Arc::clone(&self.usage_syncing),
            );
        }
    }

    pub fn all_cached_account_quotas(&self) -> Vec<(AgentKind, String, Vec<QuotaWindowSample>)> {
        let c = self.quota_cache.lock();
        let mut out = Vec::new();
        for k in AgentKind::AI_AGENTS {
            if let Some((b, _)) = c.get(&(k, String::new())).filter(|(b, _)| !b.is_empty()) {
                out.push((k, String::new(), b.clone()));
            }
            for a in self
                .settings
                .agent_accounts
                .iter()
                .filter(|a| a.agent_kind == k && !a.config_dir.is_empty())
            {
                if let Some((b, _)) = c
                    .get(&(k, a.config_dir.clone()))
                    .filter(|(b, _)| !b.is_empty())
                {
                    out.push((k, a.label.clone(), b.clone()));
                }
            }
        }
        out
    }

    pub fn ui_wake_sender(&self) -> async_channel::Sender<()> {
        self.ui_wake_tx.clone()
    }
    pub fn apply_rechecked_agents(
        &mut self,
        statuses: Vec<AgentConnectionStatus>,
        proxy: Option<String>,
    ) {
        (self.agent_statuses, self.detected_system_proxy) = (statuses, proxy);
        self.sync_agents_to_hub();
    }
    pub fn connect_l3_hook(&mut self, kind: AgentKind) -> Result<Option<PathBuf>> {
        let bak = connect_agent_l3_hook(
            kind,
            &snaildock_adapters::default_agent_config_path(kind),
            &resolve_hook_binary_path(),
        )?;
        self.agent_statuses = probe_all_agents();
        self.sync_agents_to_hub();
        Ok(bak)
    }
    pub fn disconnect_l3_hook(&mut self, kind: AgentKind) -> Result<bool> {
        let ok =
            disconnect_agent_l3_hook(kind, &snaildock_adapters::default_agent_config_path(kind))?;
        self.agent_statuses = probe_all_agents();
        self.sync_agents_to_hub();
        Ok(ok)
    }
    pub fn all_recent_native_sessions(&self, limit: usize) -> Vec<DiscoveredNativeSession> {
        discover_recent_native_sessions(&self.storage, limit)
    }
    pub fn resume_native_session(
        &mut self,
        proj: &str,
        nid: &str,
        kind: AgentKind,
        title: Option<String>,
    ) -> Result<String> {
        let sid = self.spawn_basic(proj, kind, None, title, None, Some(nid.into()), None)?;
        self.show_toast(format!(
            "已恢复 {} 会话 ({})",
            kind.short_name(),
            &nid[..nid.len().min(8)]
        ));
        Ok(sid)
    }

    pub fn ensure_project(&mut self, dir_path: &str) {
        let can = canon_str(dir_path);
        self.storage.enqueue_touch_frecency(can.clone());
        self.recent_projects.retain(|p| p != &can);
        self.register_project_in_current_scope(&can);
        if self.projects.iter().any(|p| p.path == can) {
            return;
        }
        self.projects.push(ProjectEntry {
            name: short_dir_name(&can, false),
            pinned: self.settings.pinned_projects.contains(&can),
            collapsed: self.settings.collapsed_projects.contains(&can),
            path: can.clone(),
            ..Default::default()
        });
        if !self.settings.project_order.contains(&can) {
            self.settings.project_order.push(can);
        }
        self.sort_projects();
        self.push_bg_probe_input();
    }

    pub fn sort_projects(&mut self) {
        let po = &self.settings.project_order;
        let ord: HashMap<_, _> = po
            .iter()
            .enumerate()
            .map(|(i, p)| (p.as_str(), i))
            .collect();
        let idx = |p: &ProjectEntry| ord.get(p.path.as_str()).copied().unwrap_or(usize::MAX);
        self.projects.sort_by(|a, b| {
            b.pinned
                .cmp(&a.pinned)
                .then_with(|| idx(a).cmp(&idx(b)))
                .then_with(|| a.name.cmp(&b.name))
        });
    }

    pub fn reorder_project(&mut self, dragged_path: &str, target_path: &str) {
        if dragged_path == target_path {
            return;
        }
        let mut ord: Vec<String> = self.projects.iter().map(|p| p.path.clone()).collect();
        let (Some(from), Some(to)) = (
            ord.iter().position(|p| p == dragged_path),
            ord.iter().position(|p| p == target_path),
        ) else {
            return;
        };
        let item = ord.remove(from);
        ord.insert(to, item);
        self.settings.project_order = ord;
        self.sort_projects();
        self.save_settings();
    }

    fn toggle_project_flag(&mut self, path: &str, is_pin: bool) {
        if let Some(p) = self.projects.iter_mut().find(|p| p.path == path) {
            let (flag, list) = if is_pin {
                (&mut p.pinned, &mut self.settings.pinned_projects)
            } else {
                (&mut p.collapsed, &mut self.settings.collapsed_projects)
            };
            *flag = !*flag;
            if *flag {
                if !list.contains(&p.path) {
                    list.push(p.path.clone());
                }
            } else {
                list.retain(|x| x != &p.path);
            }
        }
        if is_pin {
            self.sort_projects();
        }
        self.save_settings();
    }
    pub fn toggle_pin_project(&mut self, project_path: &str) {
        self.toggle_project_flag(project_path, true);
    }
    pub fn toggle_collapse_project(&mut self, project_path: &str) {
        self.toggle_project_flag(project_path, false);
    }

    pub fn spawn_session(
        &mut self,
        project_path: &str,
        agent_kind: AgentKind,
        account_id: Option<String>,
    ) -> Result<String> {
        if agent_kind != AgentKind::Shell {
            self.record_milestone("launch_agent");
        }
        if self.sessions.iter().any(|s| s.project_path == project_path) {
            self.record_milestone("parallel_sessions");
        }
        let acct = account_id.or_else(|| {
            self.settings
                .default_account_by_agent
                .get(agent_kind.id())
                .cloned()
                .filter(|id| self.settings.agent_accounts.iter().any(|a| &a.id == id))
        });
        self.spawn_basic(project_path, agent_kind, acct, None, None, None, None)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn spawn_session_internal(
        &mut self,
        project_path: &str,
        agent_kind: AgentKind,
        account_id: Option<String>,
        explicit_title: Option<String>,
        lineage_badge: Option<String>,
        handoff_doc_path: Option<String>,
        review_parent_id: Option<String>,
        resume_native_id: Option<String>,
        make_active: bool,
        restore: Option<RestoreSpawnOptions>,
    ) -> Result<String> {
        let ro = restore.unwrap_or_default();
        self.ensure_project(project_path);
        let can = canon_str(project_path);
        let sid = ro
            .existing_session_id
            .filter(|i| !i.trim().is_empty())
            .unwrap_or_else(|| format!("sess_{}", Uuid::new_v4().simple()));
        let surf = format!(
            "surf_{}",
            sid.trim_start_matches("sess_")
                .chars()
                .take(12)
                .collect::<String>()
        );
        let acct_dir = self.acct_dir(account_id.as_deref());
        #[cfg(test)]
        let ctl_sock = self
            .test_ctl_socket_path
            .clone()
            .unwrap_or_else(snaildock_platform::ctl_socket_path);
        #[cfg(not(test))]
        let ctl_sock = snaildock_platform::ctl_socket_path();
        let (tok, depth) = match ro.ctl_role_worker {
            Some((ref rid, ref stid)) => (
                self.ctl_identities
                    .issue_worker_token(sid.clone(), rid.clone(), stid.clone()),
                "1",
            ),
            None => (self.ctl_identities.issue_lead_token(sid.clone()), "0"),
        };
        let path_env = augmented_path_dirs()
            .into_iter()
            .map(|p| pstr(&p))
            .collect::<Vec<_>>()
            .join(":");
        let mut envs: Vec<(String, String)> = [
            ("PATH", path_env),
            ("SNAILDOCK_SURFACE_ID", surf.clone()),
            ("SNAILDOCK_MANAGED_SESSION_ID", sid.clone()),
            ("SNAILDOCK_AGENT_KIND", agent_kind.id().into()),
            ("SNAILDOCK_HOOK_IPC", pstr(&hook_socket_path())),
            ("SNAILDOCK_HOOK_BIN", pstr(&resolve_hook_binary_path())),
            ("SNAILDOCK_CTL_IPC", pstr(&ctl_sock)),
            ("SNAILDOCK_CTL_TOKEN", tok),
            ("SNAILDOCK_ORCH_DEPTH", depth.into()),
            (SHELL_JUMP_DB_ENV, pstr(&self.storage.frecency_db_path())),
        ]
        .into_iter()
        .map(|(k, v)| (k.into(), v))
        .collect();
        let user_sh = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".into());
        let use_bash = user_sh.ends_with("/bash") || user_sh == "bash";
        if agent_kind == AgentKind::Shell && self.settings.shell.integration_enabled {
            let sh = &self.settings.shell;
            let b01 = |v: bool| if v { "1" } else { "0" }.to_string();
            for (k, v) in [
                (
                    "SNAILDOCK_SHELL_JUMP_ENABLED",
                    b01(sh.directory_jump_enabled),
                ),
                ("SNAILDOCK_SHELL_EZA_ENABLED", b01(sh.eza_alias_enabled)),
                (
                    "SNAILDOCK_SHELL_PLUGINS_ENABLED",
                    b01(sh.builtin_plugins_enabled),
                ),
                (
                    "SNAILDOCK_DISABLED_ZSH_PLUGINS",
                    self.settings.disabled_zsh_plugins.join(","),
                ),
            ] {
                envs.push((k.into(), v));
            }
            if let Some(zdir) = (!use_bash).then_some(self.shell_zdotdir.as_ref()).flatten() {
                if let Some(o) = std::env::var("ZDOTDIR")
                    .ok()
                    .filter(|o| !o.is_empty() && Path::new(o) != zdir.as_path())
                {
                    envs.push(("SNAILDOCK_ORIG_ZDOTDIR".into(), o));
                }
                envs.push(("ZDOTDIR".into(), pstr(zdir)));
            }
        }
        if let Some(ref doc) = handoff_doc_path {
            envs.push(("SNAILDOCK_HANDOFF_CONTEXT_FILE".into(), doc.clone()));
        }
        if let Some(acct) = account_id
            .as_deref()
            .and_then(|aid| self.settings.agent_accounts.iter().find(|a| a.id == aid))
        {
            let dir = expand_tilde(&acct.config_dir);
            let _ = fs::create_dir_all(&dir);
            if let Some(ev) = agent_kind.config_env_var() {
                envs.push((ev.into(), pstr(&dir)));
            }
            envs.push(("SNAILDOCK_AGENT_ACCOUNT_ID".into(), acct.id.clone()));
        }
        let use_px = agent_kind != AgentKind::Shell || self.settings.proxy.apply_to_shell;
        if let Some(u) = use_px.then(|| self.effective_proxy_url()).flatten() {
            for (k, v) in [
                ("HTTP_PROXY", u.clone()),
                ("HTTPS_PROXY", u.clone()),
                ("ALL_PROXY", u),
                ("NO_PROXY", self.settings.proxy.bypass.clone()),
            ] {
                envs.push((k.into(), v));
            }
        }
        for (ek, ev) in &ro.extra_envs {
            if !matches!(ek.as_str(), "SNAILDOCK_CTL_TOKEN" | "SNAILDOCK_ORCH_DEPTH") {
                envs.push((ek.clone(), ev.clone()));
            }
        }

        #[cfg(test)]
        let bin = self
            .test_agent_bin_override
            .clone()
            .or_else(|| find_executable(agent_kind.executable()));
        #[cfg(not(test))]
        let bin = find_executable(agent_kind.executable());
        let mut paste_fb = None;
        let prompt = ro.initial_prompt.as_ref().filter(|p| !p.trim().is_empty());
        let (prog, args, init_st, model) = if agent_kind == AgentKind::Shell {
            if let Some(p) = prompt {
                paste_fb = Some(p.clone());
            }
            if use_bash {
                let ba = match (
                    self.settings.shell.integration_enabled,
                    self.shell_bashrc.as_ref(),
                ) {
                    (true, Some(rc)) => vec!["--rcfile".into(), pstr(rc), "-i".into()],
                    _ => vec!["-l".into()],
                };
                (user_sh, ba, SessionState::Ready, "bash".into())
            } else {
                (
                    "/bin/zsh".into(),
                    vec!["-l".into()],
                    SessionState::Ready,
                    "zsh".into(),
                )
            }
        } else if let Some(ref b) = bin {
            let mut ca: Vec<String> = Vec::new();
            if let Some(ref rid) = resume_native_id {
                let flag = match agent_kind {
                    AgentKind::Claude | AgentKind::Agy => Some("--resume"),
                    AgentKind::CodeBuddy => Some("-r"),
                    AgentKind::Codex => Some("resume"),
                    _ => None,
                };
                if let Some(fl) = flag {
                    ca.extend([fl.into(), rid.clone()]);
                }
            }
            let mut st = SessionState::Ready;
            if let Some(p) = prompt {
                match agent_kind {
                    AgentKind::Agy => {
                        ca.extend(["--prompt-interactive".into(), p.clone()]);
                        st = SessionState::Thinking;
                    }
                    AgentKind::Codex | AgentKind::Claude | AgentKind::CodeBuddy => {
                        ca.push(p.clone());
                        st = SessionState::Thinking;
                    }
                    _ => paste_fb = Some(p.clone()),
                }
            }
            (pstr(b), ca, st, default_model_for_agent(agent_kind))
        } else {
            let dn = agent_kind.display_name();
            (
                "/bin/zsh".into(),
                vec![
                    "-c".into(),
                    "printf '\\033[1;33m[SnailDock]\\033[0m %s CLI 未在 PATH 中检测到，已为您打开项目终端 (%s)\\n' \"$1\" \"$2\"; exec /bin/zsh -l".into(),
                    "_".into(),
                    dn.into(),
                    can.clone(),
                ],
                SessionState::Ready,
                default_model_for_agent(agent_kind),
            )
        };

        let ro_guard = ro
            .readonly_repo_root
            .clone()
            .map(|r| (r, None))
            .or_else(|| {
                let (rid, stid) = ro.ctl_role_worker.as_ref()?;
                let r = self
                    .orchestration_store
                    .runs
                    .iter()
                    .find(|r| r.run_id == *rid)?;
                let st = r.steps.iter().find(|s| {
                    s.step_id == *stid
                        && s.workspace_mode == OrchestrationWorkspaceMode::InheritReadOnly
                })?;
                Some((r.repo_root.clone(), st.readonly_snapshot_path.clone()))
            })
            .or_else(|| self.readonly_worker_isolation_for_session(&sid));
        let eff_ro = ro_guard.as_ref().map(|(r, _)| r.clone());
        let (prog, args, spawn_cwd) = if let Some((ro_repo, snap)) = ro_guard {
            let iso = ro
                .initial_cwd
                .as_deref()
                .or(ro.work_root_override.as_deref())
                .or(snap.as_deref())
                .map(str::to_string)
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "只读隔离校验失败：缺少只读快照目录，拒绝回退至主仓库 `{ro_repo}`"
                    )
                })?;
            for (k, v) in [
                ("SNAILDOCK_ORCH_READ_ONLY", "1"),
                ("SNAILDOCK_READONLY_SNAPSHOT", iso.as_str()),
            ] {
                if !envs.iter().any(|(ek, _)| ek == k) {
                    envs.push((k.into(), v.into()));
                }
            }
            let (wp, wa) = wrap_command_for_readonly_isolation(
                &prog,
                &args,
                Path::new(&ro_repo),
                Path::new(&iso),
            )
            .map_err(anyhow::Error::msg)?;
            (wp, wa, iso)
        } else {
            let ok = |d: &&str| Path::new(d).is_dir();
            let wt_p = ro
                .worktree_id
                .as_deref()
                .and_then(|w| self.worktree_by_id(w))
                .map(|w| w.worktree_path.as_str())
                .filter(ok);
            let cwd = ro
                .initial_cwd
                .as_deref()
                .filter(ok)
                .or_else(|| ro.work_root_override.as_deref().filter(ok))
                .or(wt_p)
                .unwrap_or(&can)
                .into();
            (prog, args, cwd)
        };

        if resume_native_id.is_none() && agent_kind != AgentKind::Shell {
            let sec = (spawn_cwd != can).then(|| can.clone());
            start_baseline(
                &sid,
                agent_kind,
                spawn_cwd.clone(),
                sec,
                acct_dir,
                None,
                Some(std::time::SystemTime::now()),
                false,
            );
        }
        self.try_reconnect_disconnected_mux_client();
        let (cp, wk, hist, div, sbo) = (
            Path::new(&spawn_cwd),
            Some(self.ui_wake_tx.clone()),
            ro.initial_history_ansi.as_deref(),
            ro.history_divider.as_deref(),
            ro.seed_history_to_scrollback_only,
        );
        let mut mux_pty = None;
        if let Some(m) = self.mux_client.as_ref().filter(|m| m.is_connected()) {
            match PtyTerminal::spawn_via_mux(
                Arc::clone(m),
                &sid,
                &prog,
                &args,
                cp,
                &envs,
                36,
                120,
                wk.clone(),
                hist,
                div,
                sbo,
            ) {
                Ok(p) => mux_pty = Some(p),
                Err(e) => eprintln!(
                    "[snaildock-runtime] muxd spawn failed ({e}), falling back to local PTY"
                ),
            }
        }
        let pty = match mux_pty {
            Some(p) => p,
            None => PtyTerminal::spawn_with_waker_and_history(
                &prog, &args, cp, &envs, 36, 120, wk, hist, div, sbo,
            )?,
        };
        let now = Local::now().timestamp();
        let cr = ro.preserved_created_at.filter(|&t| t > 0).unwrap_or(now);
        let title =
            explicit_title.unwrap_or_else(|| short_dir_name(&can, agent_kind == AgentKind::Shell));
        let mut s = ManagedSession::new_skeleton(
            sid.clone(),
            surf,
            can.clone(),
            agent_kind,
            title,
            model,
            cr,
            now,
        );
        let had_initial_prompt = prompt.is_some();
        let is_restored_spawn = ro.preserved_created_at.is_some();
        s.native_session_id = resume_native_id;
        s.explicit_resume = s.native_session_id.is_some() && !is_restored_spawn;
        s.account_id = account_id;
        s.state = init_st;
        if had_initial_prompt {
            update_session_input_guard_fast(&sid, "", false, Some(now));
        } else {
            s.process_started_at = now;
        }
        s.dormant_cwd = ro.initial_cwd;
        s.worktree_id = ro.worktree_id;
        s.work_root_override = ro
            .work_root_override
            .or_else(|| eff_ro.as_ref().map(|_| spawn_cwd.clone()));
        s.readonly_repo_root = eff_ro;
        s.pty = Some(pty);
        s.pending_initial_paste = paste_fb.map(|p| (p, Instant::now()));
        s.lineage_badge = lineage_badge;
        s.handoff_doc_path = handoff_doc_path;
        s.review_parent_id = review_parent_id.clone();
        s.parent_session_id = review_parent_id;
        s.base_head_oid = ro
            .preserved_created_at
            .is_none()
            .then(|| inspect_git_head_oid(Path::new(&can)))
            .flatten();
        self.sessions.push(s);
        self.register_session_in_current_scope(&sid, &can);
        if make_active {
            self.select_session(&sid);
        }
        if !ro.suppress_persist {
            self.persist_workspace();
        }
        Ok(sid)
    }

    fn select_session_internal(&mut self, sid: &str, record_hist: bool) {
        if !self.is_session_visible(sid) {
            return;
        }
        let Some(s) = self.sess(sid) else {
            return;
        };
        if let Some(p) = s.live_pty() {
            p.set_wake_sender(self.ui_wake_tx.clone());
        }
        let (prev, rev) = (
            self.active_session_id.clone(),
            self.mark_session_done_reviewed(sid),
        );
        if prev.as_deref() != Some(sid) {
            if let Some(ref pid) = prev {
                self.disarm_manual_unread_on_leave(pid);
                if let Some(s) = self.sess_mut(pid).filter(|s| s.ime_composing) {
                    s.ime_composing = false;
                    Self::mirror_session_input_guard_to_hub(pid, &s.input_line_buf, false);
                }
            }
            self.previous_session_id = prev;
            self.active_session_id = Some(sid.into());
            if record_hist {
                self.focus_history.record(sid);
            }
            self.clear_unread_on_enter_if_not_sticky(sid);
            self.persist_workspace();
        } else {
            if record_hist {
                self.focus_history.record(sid);
            }
            if rev {
                self.sync_workspace_to_hub();
            }
        }
    }

    pub fn select_session(&mut self, session_id: &str) {
        self.select_session_internal(session_id, true);
    }
    pub fn mark_session_done_reviewed(&mut self, session_id: &str) -> bool {
        let Some(s) = self
            .sess_mut(session_id)
            .filter(|s| matches!(s.state, SessionState::Done) && !s.done_reviewed)
        else {
            return false;
        };
        s.done_reviewed = true;
        true
    }
    pub fn disarm_manual_unread_on_leave(&mut self, leaving_session_id: &str) {
        if let Some(s) = self.sess_mut(leaving_session_id) {
            s.manual_unread_sticky = false;
        }
    }
    pub fn clear_unread_on_enter_if_not_sticky(&mut self, entering_session_id: &str) {
        if let Some(s) = self
            .sess_mut(entering_session_id)
            .filter(|s| s.manual_unread && !s.manual_unread_sticky)
        {
            s.manual_unread = false;
        }
    }
    pub fn mark_session_manual_unread(&mut self, session_id: &str) -> bool {
        let cur = self.active_session_id.as_deref() == Some(session_id);
        let Some(s) = self.sess_mut(session_id) else {
            return false;
        };
        (s.manual_unread, s.manual_unread_sticky) = (true, cur);
        self.persist_workspace();
        self.show_toast("已标为未读（切走再切回后自动清除）");
        true
    }

    fn visible_id_set(&self) -> HashSet<String> {
        self.sessions
            .iter()
            .filter(|s| self.is_session_visible(&s.id))
            .map(|s| s.id.clone())
            .collect()
    }
    pub fn navigate_focus_back(&mut self) -> bool {
        let v = self.visible_id_set();
        let t = self
            .focus_history
            .go_back(|id| v.contains(id))
            .or_else(|| self.previous_session_id.clone().filter(|p| v.contains(p)));
        t.is_some_and(|x| {
            self.select_session_internal(&x, false);
            true
        })
    }
    pub fn navigate_focus_forward(&mut self) -> bool {
        let v = self.visible_id_set();
        self.focus_history
            .go_forward(|id| v.contains(id))
            .is_some_and(|x| {
                self.select_session_internal(&x, false);
                true
            })
    }

    pub fn find_live_parent_session_id(&self, child_session_id: &str) -> Option<String> {
        let c = self.sess(child_session_id)?;
        let direct = c
            .parent_session_id
            .as_deref()
            .or(c.review_parent_id.as_deref())
            .filter(|&p| p != child_session_id && self.sess(p).is_some());
        if let Some(p) = direct {
            return Some(p.into());
        }
        let nid = non_blank(c.parent_native_session_id.as_deref())
            .map(str::to_string)
            .or_else(|| doc_parent_info(c).0)?;
        self.sessions
            .iter()
            .find(|s| s.id != child_session_id && s.native_session_id.as_deref() == Some(&nid))
            .map(|s| s.id.clone())
    }
    pub fn parent_display_title(&self, child_session_id: &str) -> Option<(String, bool)> {
        if let Some(p) = self
            .find_live_parent_session_id(child_session_id)
            .and_then(|id| self.sess(&id))
        {
            return Some((p.display_title(), true));
        }
        let c = self.sess(child_session_id)?;
        non_blank(c.parent_title.as_deref())
            .map(str::to_string)
            .or_else(|| doc_parent_info(c).2)
            .map(|t| (t, false))
    }
    pub fn can_jump_or_resume_parent_session(&self, child_session_id: &str) -> bool {
        self.find_live_parent_session_id(child_session_id).is_some()
            || self.sess(child_session_id).is_some_and(|c| {
                non_blank(c.parent_native_session_id.as_deref()).is_some()
                    || doc_parent_info(c).0.is_some()
            })
    }

    pub fn jump_or_resume_parent_session(&mut self, child_session_id: &str) -> Option<String> {
        if let Some(pid) = self.find_live_parent_session_id(child_session_id) {
            if let Some(c) = self.sess_mut(child_session_id) {
                c.parent_session_id = Some(pid.clone());
            }
            self.select_session(&pid);
            return Some(pid);
        }
        let c = self.sess(child_session_id)?;
        let (dn, dk, dt) = doc_parent_info(c);
        let pnid = non_blank(c.parent_native_session_id.as_deref())
            .map(str::to_string)
            .or(dn)?;
        let pk = c
            .parent_agent_kind
            .or(dk)
            .unwrap_or_else(|| c.effective_agent_kind());
        if pk == AgentKind::Shell {
            return None;
        }
        let pt = non_blank(c.parent_title.as_deref())
            .map(str::to_string)
            .or(dt);
        let (proj, p_acct, is_rev) = (
            c.project_path.clone(),
            c.parent_account_id.clone(),
            c.review_parent_id.is_some(),
        );
        let badge = (!is_rev).then(|| {
            I18n::global()
                .get(self.settings.language, "handoff.lineage.handedOffBadge")
                .into()
        });
        let sid = self
            .spawn_basic(
                &proj,
                pk,
                p_acct,
                pt.clone(),
                badge,
                Some(pnid.clone()),
                None,
            )
            .ok()?;
        if let Some(ch) = self.sess_mut(child_session_id) {
            ch.parent_session_id = Some(sid.clone());
            ch.parent_native_session_id
                .get_or_insert_with(|| pnid.clone());
            ch.parent_agent_kind.get_or_insert(pk);
            if ch.parent_title.is_none() {
                ch.parent_title = pt;
            }
            if ch.review_parent_id.is_some() {
                ch.review_parent_id = Some(sid.clone());
            }
        }
        self.persist_workspace();
        self.show_toast(format!(
            "已恢复上一棒 {} 会话 ({})",
            pk.short_name(),
            &pnid[..pnid.len().min(8)]
        ));
        Some(sid)
    }

    pub fn handoff_lineage_chain(&self, session_id: &str) -> Vec<HandoffStageNode> {
        if self
            .sess(session_id)
            .is_none_or(|s| s.review_parent_id.is_some())
        {
            return Vec::new();
        }
        let mk = |leg, id, title, cur, live| HandoffStageNode {
            leg,
            session_id: id,
            title,
            is_current: cur,
            is_live: live,
        };
        let (mut chain, mut vis, mut cur) = (Vec::new(), HashSet::new(), session_id.to_string());
        for _ in 0..12 {
            if !vis.insert(cur.clone()) {
                break;
            }
            let Some(s) = self.sess(&cur) else {
                break;
            };
            chain.push(mk(
                s.handoff_leg.max(1),
                Some(s.id.clone()),
                s.display_title(),
                s.id == session_id,
                true,
            ));
            if let Some(pid) = self.find_live_parent_session_id(&s.id) {
                cur = pid;
            } else {
                if let Some(t) = non_blank(s.parent_title.as_deref()) {
                    chain.push(mk(
                        s.handoff_leg.saturating_sub(1).max(1),
                        None,
                        t.into(),
                        false,
                        false,
                    ));
                }
                break;
            }
        }
        chain.reverse();
        let mut tail = session_id.to_string();
        for _ in 0..12 {
            let Some(ch) = self.sessions.iter().find(|s| {
                s.review_parent_id.is_none()
                    && s.parent_session_id.as_deref() == Some(&tail)
                    && !vis.contains(&s.id)
            }) else {
                break;
            };
            vis.insert(ch.id.clone());
            chain.push(mk(
                ch.handoff_leg.max(1),
                Some(ch.id.clone()),
                ch.display_title(),
                false,
                true,
            ));
            tail = ch.id.clone();
        }
        chain
    }

    pub fn ping_pong_previous_session(&mut self) {
        if let Some(p) = self
            .previous_session_id
            .clone()
            .filter(|p| self.is_session_visible(p) && self.sess(p).is_some())
        {
            self.select_session(&p);
        }
    }
    pub fn cycle_session(&mut self, delta: isize) {
        let vis: Vec<_> = self
            .sessions
            .iter()
            .filter(|s| self.is_session_visible(&s.id))
            .map(|s| s.id.clone())
            .collect();
        if vis.is_empty() {
            return;
        }
        let cur = self
            .active_session_id
            .as_ref()
            .and_then(|id| vis.iter().position(|v| v == id))
            .unwrap_or(0);
        self.select_session(&vis[(cur as isize + delta).rem_euclid(vis.len() as isize) as usize]);
    }
    fn ensure_project_expanded_for_session(&mut self, sid: &str) {
        let Some(proj) = self.sess(sid).map(|s| s.project_path.clone()) else {
            return;
        };
        let mut ch = false;
        if let Some(p) = self
            .projects
            .iter_mut()
            .find(|p| p.path == proj && p.collapsed)
        {
            p.collapsed = false;
            ch = true;
        }
        let before = self.settings.collapsed_projects.len();
        self.settings.collapsed_projects.retain(|x| x != &proj);
        if ch || self.settings.collapsed_projects.len() != before {
            self.save_settings();
        }
    }
    fn find_next_visible_session_by(
        &self,
        pred: impl Fn(&ManagedSession) -> bool,
    ) -> Option<String> {
        let vis: Vec<usize> = self
            .sessions
            .iter()
            .enumerate()
            .filter(|(_, s)| self.is_session_visible(&s.id))
            .map(|(i, _)| i)
            .collect();
        if vis.is_empty() {
            return None;
        }
        let act = self.active_session_id.as_deref();
        let start = act
            .and_then(|a| vis.iter().position(|&i| self.sessions[i].id == a))
            .map_or(0, |p| (p + 1) % vis.len());
        let mut fb = None;
        for off in 0..vis.len() {
            let s = &self.sessions[vis[(start + off) % vis.len()]];
            if !pred(s) {
                continue;
            }
            if act == Some(s.id.as_str()) {
                fb = Some(s.id.clone());
            } else {
                return Some(s.id.clone());
            }
        }
        fb
    }
    fn jump_to_match(&mut self, target: Option<String>) -> bool {
        target.is_some_and(|id| {
            self.ensure_project_expanded_for_session(&id);
            self.select_session(&id);
            true
        })
    }
    pub fn jump_next_attention(&mut self) -> bool {
        let t = self
            .find_next_visible_session_by(|s| {
                s.effective_agent_kind() != AgentKind::Shell && s.state.is_waiting()
            })
            .or_else(|| self.find_next_visible_session_by(|s| s.manual_unread))
            .or_else(|| self.find_next_visible_session_by(|s| s.needs_done_review()));
        self.jump_to_match(t)
    }
    pub fn jump_next_done(&mut self) -> bool {
        let t = self.find_next_visible_session_by(|s| s.needs_done_review());
        self.jump_to_match(t)
    }
    pub fn jump_next_running(&mut self) -> bool {
        let t = self.find_next_visible_session_by(|s| {
            s.effective_agent_kind() != AgentKind::Shell && s.state.is_running()
        });
        self.jump_to_match(t)
    }

    pub fn prompt_search_job(
        &self,
        query: String,
        scope_project: Option<String>,
        limit: usize,
    ) -> impl FnOnce(Box<dyn Fn() -> bool + Send>) -> GlobalPromptSearchResult + Send + 'static
    {
        let (mut corpus, mut live_nids, mut unidx, mut live_p) =
            (Vec::new(), HashSet::new(), HashSet::new(), 0usize);
        let sref = non_blank(scope_project.as_deref()).map(str::trim);
        for s in &self.sessions {
            let kind = s.effective_agent_kind();
            if kind == AgentKind::Shell {
                continue;
            }
            let in_sc = sref.is_none_or(|sp| s.project_path == sp);
            if let Some(n) = non_blank(s.native_session_id.as_deref()) {
                live_nids.insert(n.to_string());
            } else if in_sc {
                unidx.insert(s.id.clone());
            }
            let title = s.display_title();
            if s.prompts.is_empty() {
                corpus.push(PromptSearchEntry {
                    session_key: s.id.clone(),
                    is_live: true,
                    agent_kind: kind,
                    project_path: s.project_path.clone(),
                    session_title: title,
                    timestamp: s.updated_at,
                    turn_index: 0,
                    prompt_text: String::new(),
                    locator: None,
                });
            } else {
                if in_sc {
                    live_p = live_p.saturating_add(s.prompts.len());
                }
                for (i, (ts, p)) in s.prompts.iter().enumerate() {
                    corpus.push(PromptSearchEntry {
                        session_key: s.id.clone(),
                        is_live: true,
                        agent_kind: kind,
                        project_path: s.project_path.clone(),
                        session_title: title.clone(),
                        timestamp: *ts,
                        turn_index: i + 1,
                        prompt_text: p.clone(),
                        locator: None,
                    });
                }
            }
        }
        let mut adirs: HashMap<AgentKind, Vec<Option<String>>> = HashMap::new();
        for a in &self.settings.agent_accounts {
            let d = a.config_dir.trim();
            if !d.is_empty() {
                let ls = adirs.entry(a.agent_kind).or_insert_with(|| vec![None]);
                let o = Some(d.into());
                if !ls.contains(&o) {
                    ls.push(o);
                }
            }
        }
        let (st, unidx_n) = (Arc::clone(&self.storage), unidx.len());
        move |cancelled| {
            if cancelled() {
                return GlobalPromptSearchResult::default();
            }
            let sc = scope_project.as_deref();
            let idx = st.query_indexed_prompts(&query, sc, limit.saturating_mul(3).max(120));
            let title_or = |t: Option<String>, p: &str| {
                t.filter(|s| !s.trim().is_empty()).unwrap_or_else(|| {
                    Path::new(p)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("History")
                        .into()
                })
            };
            if idx.has_v3_indexed_files {
                for r in idx.rows {
                    if cancelled() {
                        return GlobalPromptSearchResult::default();
                    }
                    let kind = AgentKind::from_id(&r.agent_kind);
                    if live_nids.contains(&r.native_session_id) || kind == AgentKind::Shell {
                        continue;
                    }
                    let loc = (!r.locator.is_empty() && (r.byte_len > 0 || r.line_number > 0))
                        .then(|| PromptSearchLocator {
                            file_path: PathBuf::from(&r.locator),
                            line_number: r.line_number,
                            byte_offset: r.byte_offset,
                            byte_len: r.byte_len,
                        });
                    let turn = if r.snippet.is_empty() && loc.is_none() {
                        0
                    } else {
                        r.prompt_seq as usize + 1
                    };
                    let title = title_or(r.session_title, &r.project_path);
                    let ts = if r.created_at_us > 0 {
                        r.created_at_us / 1_000_000
                    } else {
                        0
                    };
                    corpus.push(PromptSearchEntry {
                        session_key: r.native_session_id,
                        is_live: false,
                        agent_kind: kind,
                        project_path: r.project_path,
                        session_title: title,
                        timestamp: ts,
                        turn_index: turn,
                        prompt_text: r.snippet,
                        locator: loc,
                    });
                }
                let mut res = filter_global_prompt_entries(&corpus, &query, sc, limit);
                res.total_sessions_scanned = res
                    .total_sessions_scanned
                    .max(idx.total_indexed_sessions.saturating_add(unidx_n));
                res.total_prompts_indexed = res
                    .total_prompts_indexed
                    .max(idx.total_indexed_prompts.saturating_add(live_p));
                return res;
            }
            for r in st.query_recent_native_sessions(sc, 60) {
                if cancelled() {
                    return GlobalPromptSearchResult::default();
                }
                let kind = AgentKind::from_id(&r.agent_kind);
                if live_nids.contains(&r.native_session_id) || kind == AgentKind::Shell {
                    continue;
                }
                let title = title_or(r.title.clone(), &r.project_path);
                let mut es = Vec::new();
                for ad in adirs.get(&kind).map(Vec::as_slice).unwrap_or(&[None]) {
                    es = read_prompt_search_entries(
                        kind,
                        &r.project_path,
                        ad.as_deref(),
                        &r.native_session_id,
                        &title,
                        r.updated_at_epoch,
                        16,
                    );
                    if !es.is_empty() {
                        break;
                    }
                }
                if es.is_empty() {
                    corpus.push(PromptSearchEntry {
                        session_key: r.native_session_id,
                        is_live: false,
                        agent_kind: kind,
                        project_path: r.project_path,
                        session_title: title,
                        timestamp: r.updated_at_epoch,
                        turn_index: 0,
                        prompt_text: String::new(),
                        locator: None,
                    });
                } else {
                    corpus.append(&mut es);
                }
            }
            filter_global_prompt_entries(&corpus, &query, sc, limit)
        }
    }

    fn reattach_persisted_mux_session(
        &mut self,
        rec: PersistedSessionRecord,
        ms: MuxSessionSummary,
        vnid: Option<String>,
        ct: Option<String>,
    ) -> bool {
        let Some(pty) = self.try_attach_mux(&rec.id) else {
            return false;
        };
        let can = canon_str(&rec.project_path);
        self.ensure_project(&can);
        let nid = vnid.or_else(|| rec.native_session_id.clone());
        let cwd = (!ms.cwd.is_empty()).then_some(ms.cwd);
        self.sessions.push(ManagedSession::from_persisted(
            rec,
            can,
            nid,
            ct,
            cwd,
            Some(pty),
        ));
        true
    }

    fn adopt_orphan_mux_session(&mut self, sum: MuxSessionSummary) -> bool {
        let Some(pty) = self.try_attach_mux(&sum.session_id) else {
            return false;
        };
        let raw = if is_dir_str(&sum.cwd) {
            sum.cwd.clone()
        } else {
            home_fallback()
        };
        let can = canon_str(&raw);
        self.ensure_project(&can);
        let title = if !sum.title.trim().is_empty() {
            sum.title
        } else {
            short_dir_name(&can, true)
        };
        let now = Local::now().timestamp();
        let surf = format!("term_{}", &sum.session_id[..sum.session_id.len().min(8)]);
        let cr = (sum.created_at_ms / 1000).max(now - 3600);
        let mut s = ManagedSession::new_skeleton(
            sum.session_id,
            surf,
            can,
            AgentKind::Shell,
            title,
            String::new(),
            cr,
            now,
        );
        (s.dormant_cwd, s.pty) = (Some(sum.cwd), Some(pty));
        self.sessions.push(s);
        true
    }

    pub fn muxd_status(&self) -> Option<MuxDaemonStatus> {
        self.mux_client.as_ref().map(|c| c.status())
    }
    pub fn prepare_hot_detach(&self, reason: &str, grace_secs: u64) {
        self.persist_workspace();
        prepare_hot_detach_all(reason, grace_secs);
    }
    pub fn shutdown_all_sessions_for_full_quit(&mut self) {
        self.persist_workspace();
        shutdown_all_sessions_and_muxd();
    }

    pub fn drain_pending_background_reattaches(&mut self, budget: usize) -> usize {
        let mut attached = 0;
        let ready = std::mem::take(&mut *self.background_reattach_results.lock());
        for (sid, res) in ready {
            self.background_reattach_in_flight.remove(&sid);
            let pos = self
                .pending_background_reattaches
                .iter()
                .position(|p| p.rec.id == sid);
            let Some(item) = pos.and_then(|p| self.pending_background_reattaches.remove(p)) else {
                if let Ok(p) = res {
                    if self.sess(&sid).is_none() {
                        p.terminate();
                    }
                }
                continue;
            };
            match res {
                Ok(pty) => {
                    if let Some(s) = self.sess_mut(&sid) {
                        if s.live_pty().is_none() {
                            Self::bind_reattached_pty(s, pty, &item.mux_summary.cwd);
                        }
                    } else {
                        let _ = self.reattach_persisted_mux_session(
                            item.rec,
                            item.mux_summary,
                            item.verified_nid,
                            item.clean_title,
                        );
                    }
                    self.record_reattach_ok(&sid);
                    attached += 1;
                }
                Err(e) => {
                    self.background_reattach_failed
                        .insert(sid, format!("后台接回失败：{e}"));
                }
            }
        }
        if !self.pending_background_reattaches.is_empty() && budget > 0 {
            if let Some(c) = self.mux_client.clone() {
                let av = budget.saturating_sub(self.background_reattach_in_flight.len());
                let go: Vec<_> = self
                    .pending_background_reattaches
                    .iter()
                    .filter(|p| !self.background_reattach_in_flight.contains(&p.rec.id))
                    .take(av)
                    .map(|p| p.rec.id.clone())
                    .collect();
                if !go.is_empty() {
                    self.background_reattach_in_flight
                        .extend(go.iter().cloned());
                    let (wk, q, ids) = (
                        self.ui_wake_tx.clone(),
                        Arc::clone(&self.background_reattach_results),
                        go.clone(),
                    );
                    let spawn = std::thread::Builder::new()
                        .name("snaildock-bg-reattach".into())
                        .spawn(move || {
                            let readonly = c.is_standby_readonly() || is_standby_relay_mode();
                            let out: Vec<_> = ids
                                .into_iter()
                                .map(|sid| {
                                    let r = if readonly {
                                        PtyTerminal::attach_via_mux_strict_readonly(
                                            Arc::clone(&c),
                                            &sid,
                                            true,
                                            Some(wk.clone()),
                                        )
                                    } else {
                                        PtyTerminal::attach_via_mux_with_options(
                                            Arc::clone(&c),
                                            &sid,
                                            true,
                                            true,
                                            Some(wk.clone()),
                                        )
                                    };
                                    (sid, r)
                                })
                                .collect();
                            q.lock().extend(out);
                            let _ = wk.try_send(());
                        });
                    if spawn.is_err() {
                        go.iter().for_each(|s| {
                            self.background_reattach_in_flight.remove(s);
                        });
                    }
                }
            } else {
                let mut kept = VecDeque::new();
                while let Some(it) = self.pending_background_reattaches.pop_front() {
                    if self.background_reattach_in_flight.contains(&it.rec.id) {
                        kept.push_back(it);
                    } else {
                        self.background_reattach_failed
                            .insert(it.rec.id, "muxd 客户端未连接，无法在后台接回会话".into());
                    }
                }
                self.pending_background_reattaches = kept;
            }
        }
        if attached > 0 {
            self.sync_workspace_to_hub();
        }
        attached
    }

    fn try_reconnect_disconnected_mux_client(&mut self) {
        if is_mux_disabled() {
            return;
        }
        let Some(sock) = self
            .mux_client
            .as_ref()
            .filter(|c| !c.is_connected())
            .map(|c| c.socket_path().to_path_buf())
        else {
            return;
        };
        if let Ok(fresh) = snaildock_platform::ensure_muxd_running(&sock)
            .and_then(|_| MuxClient::connect(&sock, env!("CARGO_PKG_VERSION")))
        {
            self.mux_client = Some(Arc::clone(&fresh));
            publish_hub_mux_client(&self.storage, fresh, false);
        }
    }

    pub(crate) fn maybe_rotate_stale_idle_mux_daemon_async(&mut self) {
        if self.last_mux_rotate_check.elapsed() < Duration::from_secs(10) {
            return;
        }
        self.last_mux_rotate_check = Instant::now();
        let skip = !self.owns_terminal_stage
            || (cfg!(test) && std::env::var("SNAILDOCK_MUX_SOCK").is_err())
            || !self.pending_background_reattaches.is_empty()
            || !self.background_reattach_in_flight.is_empty();
        if skip {
            return;
        }
        let Some(c) = self.mux_client.clone() else {
            return;
        };
        if c.is_connected() && (has_live_mux_pty(&self.sessions) || !is_mux_daemon_stale(&c)) {
            return;
        }
        if MUX_ROTATE_IN_FLIGHT
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let (st, sock) = (Arc::clone(&self.storage), c.socket_path().to_path_buf());
        let sp = std::thread::Builder::new()
            .name("snaildock-mux-rotate".into())
            .spawn(move || {
                let _g = BoolGuard(&MUX_ROTATE_IN_FLIGHT, Ordering::Release);
                let v = env!("CARGO_PKG_VERSION");
                let next = if !c.is_connected() {
                    snaildock_platform::ensure_muxd_running(&sock)
                        .ok()
                        .and_then(|_| MuxClient::connect(&sock, v).ok())
                } else {
                    rotate_idle_mux_daemon(Arc::clone(&c), &sock, v)
                };
                if let Some(fresh) = next.filter(|f| !Arc::ptr_eq(f, &c)) {
                    publish_hub_mux_client(&st, fresh, true);
                }
            });
        if sp.is_err() {
            MUX_ROTATE_IN_FLIGHT.store(false, Ordering::Release);
        }
    }

    pub fn mux_client_clone(&self) -> Option<Arc<MuxClient>> {
        self.mux_client.clone()
    }

    pub fn preflight_hot_update_local_only(&self) -> HotUpdatePreflightReport {
        self.preflight_hot_update_local_only_for(false)
    }
    pub fn preflight_hot_update_local_only_for(&self, automatic: bool) -> HotUpdatePreflightReport {
        let p = match self.mux_client.as_ref() {
            Some(c) => {
                let st = c.status();
                MuxPreflightProbe {
                    has_client: true,
                    daemon_pid: st.daemon_pid,
                    daemon_version: st.daemon_version,
                    protocol_version: st.protocol_version,
                    ..Default::default()
                }
            }
            None => MuxPreflightProbe {
                protocol_version: snaildock_terminal::MUX_PROTOCOL_VERSION,
                ..Default::default()
            },
        };
        self.preflight_hot_update_with_probe_for(automatic, Some(p))
    }

    fn collect_local_hot_update_blockers(&self, automatic: bool, bs: &mut Vec<HotUpdateBlocker>) {
        for s in &self.sessions {
            let t = s.display_title();
            if s.live_pty()
                .is_some_and(|p| !p.is_exited() && !p.is_mux_backed())
            {
                bs.push(mk_blocker(
                    HotUpdateBlockerKind::LocalNonMuxPty,
                    Some(s.id.clone()),
                    format!("会话 `{t}` 为本地非 muxd 终端，热重启会导致其进程中断"),
                ));
            }
            if s.is_blocking_hot_update_input(automatic) {
                let m = if s.ime_composing {
                    format!("会话 `{t}` 正在输入法拼字中，请先完成上屏或按 Esc 取消后再更新")
                } else {
                    format!("会话 `{t}` 正在输入中，已延后自动热更新")
                };
                bs.push(mk_blocker(
                    HotUpdateBlockerKind::ActiveUserInput,
                    Some(s.id.clone()),
                    m,
                ));
            }
            if !s.pending_orchestration_messages.is_empty() {
                let n = s.pending_orchestration_messages.len();
                bs.push(mk_blocker(HotUpdateBlockerKind::PendingOrchestrationMessages, Some(s.id.clone()), format!("会话 `{t}` 存在 {n} 条待投递的编排返工/通知指令，请等待自动投递完成后再更新")));
            }
        }
        if self.pending_plan_approval_count() > 0 {
            bs.push(mk_blocker(
                HotUpdateBlockerKind::PendingPlanApproval,
                None,
                "存在待人工审批的编排派单计划，请先批准或取消后再更新".into(),
            ));
        }
    }

    pub fn preflight_hot_update_with_probe(
        &self,
        mux_probe: Option<MuxPreflightProbe>,
    ) -> HotUpdatePreflightReport {
        self.preflight_hot_update_with_probe_for(false, mux_probe)
    }
    pub fn preflight_hot_update_with_probe_for(
        &self,
        automatic: bool,
        mux_probe: Option<MuxPreflightProbe>,
    ) -> HotUpdatePreflightReport {
        let p = mux_probe.unwrap_or_else(|| probe_mux_for_preflight(self.mux_client.clone()));
        let mut bs = Vec::new();
        if p.has_client {
            if let Some(e) = p.error {
                bs.push(mk_blocker(HotUpdateBlockerKind::MuxUnavailable, None, e));
            }
        } else if self.sessions.iter().any(|s| s.live_pty().is_some()) {
            bs.push(mk_blocker(
                HotUpdateBlockerKind::MuxUnavailable,
                None,
                "当前未连接 snaildock-muxd 守护进程，无法执行无感热切换".into(),
            ));
        }
        self.collect_local_hot_update_blockers(automatic, &mut bs);
        HotUpdatePreflightReport {
            ok: bs.is_empty(),
            blockers: bs,
            mux_daemon_pid: p.daemon_pid,
            mux_daemon_version: p.daemon_version,
            mux_protocol_version: p.protocol_version,
            mux_live_session_count: p.live_session_count,
        }
    }

    pub fn isolated_session_id(&self) -> Option<String> {
        let sc = self.window_scopes.get(&self.window_slot_id)?;
        self.active_session_id
            .clone()
            .filter(|id| sc.session_ids.contains(id))
            .or_else(|| sc.session_ids.iter().next().cloned())
    }

    pub fn mark_all_mux_sessions_for_resync(&self) {
        self.sessions
            .iter()
            .filter_map(|s| s.live_pty())
            .filter(|p| p.is_mux_backed())
            .for_each(|p| p.mark_needs_resync());
    }

    fn restore_dormant_session_record(
        &mut self,
        rec: PersistedSessionRecord,
        vnid: Option<String>,
        ct: Option<String>,
        cwd: Option<String>,
    ) {
        let can = canon_str(&rec.project_path);
        self.ensure_project(&can);
        self.sessions.push(ManagedSession::from_persisted(
            rec, can, vnid, ct, cwd, None,
        ));
    }

    pub fn wake_dormant_session(&mut self, session_id: &str) -> Result<bool> {
        let Some(idx) = self.sessions.iter().position(|s| s.id == session_id) else {
            return Ok(false);
        };
        if self.sessions[idx]
            .live_pty()
            .is_some_and(|p| !p.is_exited())
        {
            return Ok(false);
        }
        let ppos = self
            .pending_background_reattaches
            .iter()
            .position(|p| p.rec.id == session_id);
        if let (Some(pos), Some(c)) = (ppos, self.mux_client.clone()) {
            let item = self.pending_background_reattaches.remove(pos).unwrap();
            self.background_reattach_in_flight.remove(session_id);
            let pty = self.attach_mux(c, session_id)?;
            Self::bind_reattached_pty(&mut self.sessions[idx], pty, &item.mux_summary.cwd);
            self.record_reattach_ok(session_id);
            self.sync_workspace_to_hub();
            return Ok(true);
        }
        if self.background_reattach_failed.contains_key(session_id) {
            if self.mux_client.as_ref().is_none_or(|c| !c.is_connected()) {
                self.try_reconnect_disconnected_mux_client();
            }
            if let Some(c) = self.mux_client.clone().filter(|c| c.is_connected()) {
                if let Ok(pty) = self.attach_mux(c, session_id) {
                    let cwd = pty.osc_cwd().unwrap_or_default();
                    Self::bind_reattached_pty(&mut self.sessions[idx], pty, &cwd);
                    self.record_reattach_ok(session_id);
                    self.sync_workspace_to_hub();
                    return Ok(true);
                }
            }
        }
        let prev = self.sessions[idx].clone();
        let next_gen = prev.process_generation.saturating_add(1);
        let live_cwd = prev.live_pty().and_then(|p| live_osc_dir(p));
        let hist = prev
            .live_pty()
            .map(|p| p.export_history_ansi(2500))
            .filter(|b| !b.is_empty())
            .or_else(|| self.storage.load_terminal_history(&prev.id));
        if let Some(ref h) = hist {
            let _ = self.storage.save_terminal_history(&prev.id, h);
        }
        let div = hist.as_ref().map(|_| {
            history_divider_for(
                prev.agent_kind,
                None,
                None,
                prev.native_session_id.is_some(),
            )
        });
        let ro = self.readonly_iso_for(
            &prev.id,
            prev.readonly_repo_root.as_deref(),
            prev.work_root_override.as_deref(),
        );
        let dorm = live_cwd.or_else(|| prev.dormant_cwd.clone());
        let cwd = match ro {
            Some((_, ref snap)) => snap
                .clone()
                .or_else(|| prev.work_root_override.clone())
                .or(dorm),
            None => self.resolve_session_restore_cwd(
                prev.agent_kind,
                dorm.as_deref(),
                prev.worktree_id.as_deref(),
                prev.work_root_override.as_deref(),
            ),
        };
        let ro_repo = ro.as_ref().map(|(r, _)| r.clone());
        let opts = RestoreSpawnOptions {
            existing_session_id: Some(prev.id.clone()),
            preserved_created_at: Some(prev.created_at),
            extra_envs: readonly_extra_envs(ro_repo.is_some(), cwd.as_ref(), true),
            initial_cwd: cwd,
            initial_history_ansi: hist,
            history_divider: div,
            seed_history_to_scrollback_only: prev.agent_kind != AgentKind::Shell
                && prev.native_session_id.is_some(),
            suppress_persist: true,
            worktree_id: prev.worktree_id.clone(),
            work_root_override: prev.work_root_override.clone(),
            readonly_repo_root: ro_repo,
            ctl_role_worker: self.worker_binding_for_session(&prev.id),
            ..Default::default()
        };
        self.sessions.remove(idx);
        let res = self.spawn_session_internal(
            &prev.project_path,
            prev.agent_kind,
            prev.account_id.clone(),
            Some(prev.title.clone()),
            prev.lineage_badge.clone(),
            prev.handoff_doc_path.clone(),
            prev.review_parent_id.clone(),
            prev.native_session_id.clone(),
            false,
            Some(opts),
        );
        match res {
            Ok(sid) => {
                if let Some(ni) = self.sessions.iter().position(|s| s.id == sid) {
                    let mut w = self.sessions.remove(ni);
                    w.carry_lineage_from(&prev);
                    w.process_generation = next_gen;
                    w.runtime_phase = SessionLifecyclePhase::Running;
                    w.prompts = prev.prompts;
                    w.review_sent_back_at = prev.review_sent_back_at;
                    w.review_fallback_reason = prev.review_fallback_reason;
                    w.manual_unread = prev.manual_unread;
                    w.manual_unread_sticky = prev.manual_unread_sticky;
                    w.done_reviewed = prev.done_reviewed;
                    self.sessions.insert(idx.min(self.sessions.len()), w);
                }
                self.background_reattach_failed.remove(&prev.id);
                self.background_reattach_failed.remove(&sid);
                self.persist_workspace();
                Ok(true)
            }
            Err(e) => {
                let mut f = prev;
                f.runtime_phase = SessionLifecyclePhase::Failed(e.to_string());
                self.sessions.insert(idx.min(self.sessions.len()), f);
                Err(e)
            }
        }
    }

    pub fn reopen_last_closed_session(&mut self) -> Option<String> {
        let r = self.closed_sessions.pop()?;
        if !Path::new(&r.project_path).is_dir() {
            self.show_toast("无法恢复：原项目目录已不存在");
            return None;
        }
        let cwd = if r.readonly_repo_root.is_some() {
            r.work_root_override.clone().or(r.last_cwd.clone())
        } else {
            r.work_root_override
                .clone()
                .filter(|d| Path::new(d).is_dir())
                .or_else(|| r.last_cwd.filter(|d| Path::new(d).is_dir()))
        };
        let opts = RestoreSpawnOptions {
            initial_cwd: cwd,
            worktree_id: r.worktree_id,
            work_root_override: r.work_root_override,
            readonly_repo_root: r.readonly_repo_root,
            ..Default::default()
        };
        match self.spawn_basic(
            &r.project_path,
            r.agent_kind,
            r.account_id,
            Some(r.custom_title.unwrap_or(r.title)),
            None,
            r.native_session_id,
            Some(opts),
        ) {
            Ok(sid) => {
                self.show_toast("已重新打开最近关闭的会话");
                Some(sid)
            }
            Err(e) => {
                self.show_toast(format!("重新打开会话失败：{e}"));
                None
            }
        }
    }

    pub fn locate_prompt_in_terminal(
        &self,
        session_id: &str,
        prompt_text: &str,
    ) -> PromptLocateResult {
        let Some(p) = self.sess(session_id).and_then(|s| s.live_pty()) else {
            return PromptLocateResult::SessionNotLive;
        };
        if p.is_in_alt_screen() {
            return PromptLocateResult::AltScreenActive;
        }
        let needle: String = prompt_text
            .lines()
            .next()
            .unwrap_or(prompt_text)
            .trim()
            .chars()
            .take(40)
            .collect();
        if needle.is_empty() {
            return PromptLocateResult::ScrollbackEvicted;
        }
        match p.search_lines(&needle).last() {
            Some((abs, _)) => {
                p.scroll_to_abs_line(*abs);
                PromptLocateResult::JumpedToLine(*abs)
            }
            None => PromptLocateResult::ScrollbackEvicted,
        }
    }

    pub fn reorder_project_task(
        &mut self,
        project_path: &str,
        dragged_id: &str,
        target_id: &str,
    ) -> bool {
        let ps: Vec<_> = self
            .sessions
            .iter()
            .filter(|s| s.project_path == project_path)
            .map(|s| {
                (
                    s.id.clone(),
                    s.parent_session_id
                        .clone()
                        .or_else(|| s.review_parent_id.clone()),
                )
            })
            .collect();
        let cur = self
            .settings
            .task_order_by_project
            .get(project_path)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let Some(next) = reorder_project_task_order(&ps, cur, dragged_id, target_id) else {
            return false;
        };
        self.settings
            .task_order_by_project
            .insert(project_path.into(), next);
        self.save_settings();
        true
    }

    pub fn close_session(&mut self, session_id: &str) {
        let was_pend = self
            .pending_background_reattaches
            .iter()
            .any(|p| p.rec.id == session_id);
        self.pending_background_reattaches
            .retain(|p| p.rec.id != session_id);
        self.background_reattach_in_flight.remove(session_id);
        self.background_reattach_failed.remove(session_id);
        self.focus_history.remove(session_id);
        self.ctl_identities.revoke_session(session_id);
        self.cancel_pending_plans_for_lead_session(
            session_id,
            "主控会话已关闭，待审批编排计划已自动取消",
        );
        let Some(idx) = self.sessions.iter().position(|s| s.id == session_id) else {
            return;
        };
        let was_active = self.active_session_id.as_deref() == Some(session_id);
        let prev_order = if was_active {
            let proj_path = self.sessions[idx].project_path.clone();
            self.ordered_visible_session_ids_for_project(&proj_path)
        } else {
            Vec::new()
        };
        let r = self.sessions.remove(idx);
        if let Some(ref wid) = r.worktree_id {
            if let Some(wt) = self
                .worktree_store
                .worktrees
                .iter_mut()
                .find(|w| w.worktree_id == *wid)
            {
                wt.remove_member(session_id);
            }
            self.save_worktree_store();
        }
        let closed = ClosedSessionRecord {
            session_id: r.id.clone(),
            project_path: r.project_path.clone(),
            title: r.title.clone(),
            custom_title: r.custom_title.clone(),
            agent_kind: r.agent_kind,
            account_id: r.account_id.clone(),
            native_session_id: r.native_session_id.clone(),
            last_cwd: Some(r.effective_cwd()),
            worktree_id: r.worktree_id.clone(),
            work_root_override: r.work_root_override.clone(),
            readonly_repo_root: r.readonly_repo_root.clone(),
            closed_at: Local::now().timestamp(),
        };
        self.closed_sessions
            .retain(|x| x.session_id != closed.session_id);
        self.closed_sessions.push(closed);
        if self.closed_sessions.len() > 20 {
            let n = self.closed_sessions.len() - 20;
            self.closed_sessions.drain(0..n);
        }
        if let Some(p) = r.live_pty() {
            p.terminate();
        } else if let Some(c) = was_pend.then_some(self.mux_client.as_ref()).flatten() {
            c.kill_session(session_id);
        }
        remove_session_input_guard_fast(session_id);
        pending_baseline_registry().lock().remove(session_id);
        self.storage
            .enqueue_delete_terminal_history(session_id.into());
        runtime_hub().lock().saved_term_versions.remove(session_id);
        self.remove_session_from_all_scopes(session_id);
        let proj = r.project_path;
        let orphan = !self.sessions.iter().any(|s| s.project_path == proj)
            && !self.settings.pinned_projects.contains(&proj)
            && self.projects.len() > 1;
        if orphan {
            self.projects.retain(|p| p.path != proj);
            if !self.recent_projects.contains(&proj) {
                self.recent_projects.insert(0, proj.clone());
            }
        }
        if was_active {
            self.active_session_id =
                self.next_visible_session_after_loss(session_id, Some(&proj), &prev_order);
            if let Some(next_id) = self.active_session_id.clone() {
                if let Some(p) = self.sess(&next_id).and_then(|s| s.live_pty()) {
                    p.set_wake_sender(self.ui_wake_tx.clone());
                }
                self.mark_session_done_reviewed(&next_id);
                self.clear_unread_on_enter_if_not_sticky(&next_id);
                self.focus_history.record(&next_id);
            }
        }
        self.reconcile_orchestration_worker_lifecycle();
        self.persist_workspace();
    }

    pub fn rename_session(&mut self, session_id: &str, new_name: &str) {
        if let Some(s) = self.sess_mut(session_id) {
            let t = new_name.trim();
            s.custom_title = (!t.is_empty()).then(|| t.into());
            s.updated_at = Local::now().timestamp();
        }
        self.persist_workspace();
    }

    pub fn active_session(&self) -> Option<&ManagedSession> {
        let id = self.active_session_id.as_deref()?;
        self.is_session_visible(id).then(|| self.sess(id)).flatten()
    }
    pub fn active_session_mut(&mut self) -> Option<&mut ManagedSession> {
        let id = self.active_session_id.clone()?;
        self.is_session_visible(&id)
            .then(|| self.sess_mut(&id))
            .flatten()
    }
    pub fn active_project_path(&self) -> Option<String> {
        self.active_session()
            .map(|s| s.project_path.clone())
            .or_else(|| self.visible_projects().first().map(|p| p.path.clone()))
            .or_else(|| self.projects.first().map(|p| p.path.clone()))
    }
    pub fn active_work_root(&self) -> Option<String> {
        self.active_session()
            .map(|s| s.effective_work_root())
            .or_else(|| self.active_project_path())
    }
    /// Pick the best visible session belonging to `project_path` (matching either `project_path`
    /// or `effective_work_root()`): active session first, then most recently focused in
    /// `focus_history`, then most recently updated. Returns `None` when the project has no
    /// visible sessions in this window.
    pub fn preferred_visible_session_for_project(&self, project_path: &str) -> Option<String> {
        fn norm(p: &str) -> &str {
            let t = p.trim_end_matches('/');
            if t.is_empty() {
                p
            } else {
                t
            }
        }
        let target = norm(project_path);
        let matches = |s: &ManagedSession| {
            norm(&s.project_path) == target || norm(&s.effective_work_root()) == target
        };
        if let Some(s) = self.active_session().filter(|s| matches(s)) {
            return Some(s.id.clone());
        }
        if let Some(id) = self
            .focus_history
            .latest_matching(|id| self.is_session_visible(id) && self.sess(id).is_some_and(matches))
        {
            return Some(id);
        }
        self.visible_sessions()
            .into_iter()
            .filter(|s| matches(s))
            .max_by_key(|s| s.updated_at)
            .map(|s| s.id.clone())
    }
    /// Return visible session IDs belonging to `project_path` (resolving worktree paths back to
    /// their parent project) in the exact top-to-bottom visual order shown under that project card
    /// in the sidebar (`task_order_by_project` + parent-child lineage DFS).
    pub fn ordered_visible_session_ids_for_project(&self, project_path: &str) -> Vec<String> {
        fn norm(p: &str) -> &str {
            let t = p.trim_end_matches('/');
            if t.is_empty() {
                p
            } else {
                t
            }
        }
        let target = norm(project_path);
        let vis = self.visible_sessions();
        let canon = vis
            .iter()
            .find(|s| norm(&s.project_path) == target)
            .or_else(|| vis.iter().find(|s| norm(&s.effective_work_root()) == target))
            .map(|s| s.project_path.as_str());
        let Some(canon) = canon else {
            return Vec::new();
        };
        let pairs: Vec<(String, Option<String>)> = vis
            .iter()
            .filter(|s| s.project_path == canon)
            .map(|s| {
                (
                    s.id.clone(),
                    s.parent_session_id
                        .clone()
                        .or_else(|| s.review_parent_id.clone()),
                )
            })
            .collect();
        let ord = self
            .settings
            .task_order_by_project
            .get(canon)
            .map(Vec::as_slice);
        arrange_project_session_indices(&pairs, ord)
            .into_iter()
            .map(|(i, _)| pairs[i].0.clone())
            .collect()
    }

    fn send_bytes_to_active(&mut self, bytes: &[u8], keep_scroll: bool) {
        let now = Local::now().timestamp();
        let mir = self.active_session_mut().map(|s| {
            s.updated_at = now;
            s.track_user_input_bytes(bytes);
            if let Some(p) = s.live_pty() {
                if keep_scroll {
                    p.write_input_keep_scroll(bytes);
                } else {
                    p.write_input(bytes);
                }
            }
            (s.id.clone(), s.input_line_buf.clone(), s.ime_composing)
        });
        let sub = has_submit_enter(bytes).then_some(now);
        if let Some((sid, b, ime)) = mir {
            update_session_input_guard_fast(&sid, &b, ime, sub);
        }
    }
    pub fn send_input_to_active(&mut self, bytes: &[u8]) {
        self.send_bytes_to_active(bytes, false);
    }
    pub fn send_input_to_active_keep_scroll(&mut self, bytes: &[u8]) {
        self.send_bytes_to_active(bytes, true);
    }

    /// Idempotent, full-write-confirmed PTY input op forwarding a stable `op_id` through
    /// `Worker -> runtime -> MuxClient -> muxd` (R04).
    pub fn send_input_to_active_op(
        &mut self,
        op_id: &str,
        bytes: &[u8],
        keep_scroll: bool,
    ) -> anyhow::Result<snaildock_terminal::MuxWriteOpOutcome> {
        let now = Local::now().timestamp();
        let mut outcome = Ok(snaildock_terminal::MuxWriteOpOutcome {
            accepted: false,
            deduplicated: false,
            bytes_written: 0,
            generation: 0,
        });
        let mir = self.active_session_mut().map(|s| {
            s.updated_at = now;
            s.track_user_input_bytes(bytes);
            if let Some(p) = s.live_pty() {
                outcome = p.write_input_op(op_id, bytes, !keep_scroll);
            }
            (s.id.clone(), s.input_line_buf.clone(), s.ime_composing)
        });
        let sub = has_submit_enter(bytes).then_some(now);
        if let Some((sid, b, ime)) = mir {
            update_session_input_guard_fast(&sid, &b, ime, sub);
        }
        outcome
    }

    fn paste_to_session_impl(
        &mut self,
        sid: Option<&str>,
        text: &str,
        keep_scroll: bool,
        rec_sub: bool,
    ) -> Option<String> {
        let now = Local::now().timestamp();
        let s = match sid {
            Some(id) => self.sess_mut(id),
            None => self.active_session_mut(),
        }?;
        if rec_sub {
            s.updated_at = now;
        }
        let br = s.live_pty().is_some_and(|p| p.is_bracketed_paste());
        s.track_user_paste_text(text, br);
        if let Some(p) = s.live_pty() {
            if keep_scroll {
                p.paste_text_keep_scroll(text);
            } else {
                p.paste_text(text);
            }
        }
        let (id, b, ime, name) = (
            s.id.clone(),
            s.input_line_buf.clone(),
            s.ime_composing,
            s.effective_agent_kind().short_name().into(),
        );
        let sub = (rec_sub && !br && has_newline(text.as_bytes())).then_some(now);
        update_session_input_guard_fast(&id, &b, ime, sub);
        Some(name)
    }
    pub fn paste_text_to_active(&mut self, text: &str, keep_scroll: bool) {
        let _ = self.paste_to_session_impl(None, text, keep_scroll, true);
    }
    pub fn paste_text_to_session(&mut self, session_id: &str, text: &str) {
        let _ = self.paste_to_session_impl(Some(session_id), text, false, true);
    }

    pub fn set_active_session_ime_composing(&mut self, composing: bool) {
        let act = self.active_session_id.clone();
        for s in &mut self.sessions {
            let is_a = act.as_deref() == Some(s.id.as_str());
            let next = composing && is_a;
            if s.ime_composing != next || is_a {
                s.ime_composing = next;
                Self::mirror_session_input_guard_to_hub(&s.id, &s.input_line_buf, next);
            }
        }
    }

    pub fn feed_files_to_session(&mut self, session_id: &str, paths: &[PathBuf]) -> usize {
        if paths.is_empty() || self.sess(session_id).is_none() {
            return 0;
        }
        let joined: String = paths
            .iter()
            .map(|p| {
                let s = p.to_string_lossy();
                if s.contains(' ') {
                    format!("@\"{s}\" ")
                } else {
                    format!("@{s} ")
                }
            })
            .collect();
        self.paste_to_session_impl(Some(session_id), &joined, false, false);
        self.select_session(session_id);
        paths.len()
    }

    pub fn throw_citation_to_active(
        &mut self,
        rel_path: &str,
        line_range: Option<(usize, usize)>,
    ) -> Option<String> {
        self.record_milestone("open_deck");
        let cit = match line_range {
            Some((s, e)) if s == e => format!("@{rel_path}#L{s} "),
            Some((s, e)) => format!("@{rel_path}#L{}-L{} ", s.min(e), s.max(e)),
            None => format!("@{rel_path} "),
        };
        self.paste_to_session_impl(None, &cit, false, false)
            .map(|n| format!("已将 {} 抛给 {n}", cit.trim()))
    }

    pub fn add_agent_account(
        &mut self,
        agent_kind: AgentKind,
        label: String,
        config_dir: String,
        command_alias: Option<String>,
        expose_externally: bool,
    ) -> Result<()> {
        let id = format!("acct_{}", &Uuid::new_v4().simple().to_string()[..10]);
        let acct = AgentAccount {
            id,
            agent_kind,
            label: label.clone(),
            config_dir,
            command_alias,
            expose_externally,
        };
        let notes = provision_isolated_account(&acct, &resolve_hook_binary_path())?;
        self.settings.agent_accounts.push(acct);
        self.save_settings();
        let ex = if notes.is_empty() {
            String::new()
        } else {
            format!("（{}）", notes.join("，"))
        };
        self.show_toast(format!("已添加 {} · {label}{ex}", agent_kind.short_name()));
        Ok(())
    }

    pub fn remove_agent_account(&mut self, account_id: &str) {
        self.settings.agent_accounts.retain(|a| a.id != account_id);
        self.settings
            .default_account_by_agent
            .retain(|_, v| v != account_id);
        self.save_settings();
        self.show_toast("已移除该账号配置（磁盘目录与历史保留未删）");
    }

    pub fn update_agent_account(
        &mut self,
        account_id: &str,
        label: String,
        config_dir: String,
        command_alias: Option<String>,
        expose_externally: bool,
    ) -> Result<()> {
        let upd = self
            .settings
            .agent_accounts
            .iter_mut()
            .find(|x| x.id == account_id)
            .map(|a| {
                (a.label, a.config_dir, a.command_alias, a.expose_externally) =
                    (label.clone(), config_dir, command_alias, expose_externally);
                a.clone()
            });
        if let Some(acct) = upd {
            let _ = provision_isolated_account(&acct, &resolve_hook_binary_path())?;
            self.save_settings();
            self.show_toast(format!("✓ 已更新账号配置：{label}"));
        }
        Ok(())
    }

    pub fn set_default_agent_account(&mut self, kind: AgentKind, account_id: Option<String>) {
        let short = kind.short_name();
        if let Some(aid) = account_id {
            self.settings
                .default_account_by_agent
                .insert(kind.id().into(), aid);
            self.show_toast(format!("✓ 已设为 {short} 默认启动账号"));
        } else {
            self.settings.default_account_by_agent.remove(kind.id());
            self.show_toast(format!("已恢复 {short} 使用主配置目录"));
        }
        self.save_settings();
    }

    pub fn discovered_account_dirs(&self) -> Vec<DiscoveredAccountDir> {
        discover_existing_account_dirs(&self.settings.agent_accounts)
    }

    pub fn probe_settings_snapshot_bg(
        accounts: Vec<AgentAccount>,
        active_project: Option<String>,
    ) -> SettingsProbeSnapshot {
        let crash = snaildock_platform::app_data_dir()
            .join("logs/crash.log")
            .metadata()
            .is_ok_and(|m| m.len() > 0);
        let cfg = snaildock_adapters::default_agent_config_path(AgentKind::Codex);
        let trusted = active_project
            .as_deref()
            .is_none_or(|p| are_codex_hooks_trusted(Path::new(p), &cfg));
        let auth = accounts
            .iter()
            .map(|a| {
                (
                    a.id.clone(),
                    probe_account_auth_state(a.agent_kind, &a.config_dir),
                )
            })
            .collect();
        SettingsProbeSnapshot {
            permissions: Some(snaildock_platform::probe_macos_permissions_detailed()),
            crash_log_exists: crash,
            discovered_account_dirs: discover_existing_account_dirs(&accounts),
            codex_project_trusted: trusted,
            hook_socket_alive: hook_socket_path().exists(),
            account_auth_states: auth,
            loaded: true,
        }
    }

    pub fn probe_agents_and_proxy_bg() -> (Vec<AgentConnectionStatus>, Option<String>) {
        (probe_all_agents(), detect_system_proxy())
    }

    pub fn launch_account_login_session(&mut self, account_id: &str) -> Result<String> {
        let a = self
            .settings
            .agent_accounts
            .iter()
            .find(|a| a.id == account_id)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("account not found"))?;
        let proj = self.active_project_path().unwrap_or_else(home_fallback);
        let sh = a.agent_kind.short_name();
        let title = Some(format!("登录授权 · {sh} ({})", a.label));
        let sid = self.spawn_basic(
            &proj,
            a.agent_kind,
            Some(a.id.clone()),
            title,
            Some("登录".into()),
            None,
            None,
        )?;
        if matches!(a.agent_kind, AgentKind::Claude | AgentKind::CodeBuddy) {
            if let Some(s) = self.sess_mut(&sid) {
                s.pending_initial_paste = Some(("/login\r".into(), Instant::now()));
            }
        }
        self.show_toast(format!(
            "已打开 {sh} ({}) 专属登录终端，请按提示完成授权",
            a.label
        ));
        Ok(sid)
    }
}

impl Drop for SnailDockCoordinator {
    fn drop(&mut self) {
        if self.owns_terminal_stage {
            flush_all_sessions_to_disk();
        }
        let slot = self.window_slot_id;
        remove_git_window_activity(slot);
        let wakers = {
            let mut h = runtime_hub().lock();
            h.window_active_sessions.remove(&slot);
            h.window_scopes.remove(&slot);
            h.window_wakers.retain(|(s, _)| *s != slot);
            h.revision = h.revision.wrapping_add(1);
            h.window_wakers.clone()
        };
        broadcast_hub_wake(&wakers, Some(slot));
    }
}
