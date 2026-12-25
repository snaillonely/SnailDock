use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::sync::Arc;

use chrono::Local;
use snaildock_domain::{
    AgentKind, BoardEntryKind, CtlCommand, CtlRequest, CtlResponse, LocalPr, LocalPrState,
    OrchestrationRun, OrchestrationRunState, OrchestrationStep, OrchestrationStepState,
    OrchestrationWorkspaceMode, SessionLifecyclePhase, SessionState, SessionWorktreeRecord,
    WorktreeConfigManifest, WorktreeLifecycleState, WorktreeMergeBlocker, WorktreeMergeMode,
};
use snaildock_storage::SnailDockStorage;
use parking_lot::Mutex;
use serde_json::json;
use uuid::Uuid;

use crate::git_files::{
    execute_pr_approve_git_bg, git_probe_output, git_readonly_cmd,
    inspect_git_repo_branch_head_fast, run_pr_approve_cleanup_bg,
};
use crate::orchestration::{
    authorize_ctl_command, build_pending_orchestration_run, build_worker_rework_recovery_prompt,
    build_worker_task_prompt, collect_local_pr_git_evidence,
    evaluate_spawn_guards_with_live_sessions_and_inflight, push_board_entry,
    record_pr_review_comment, upsert_local_pr, validate_finish_orchestration,
    visible_runs_for_caller, PendingPlanApproval, TrustedCtlCaller, TrustedCtlIdentity,
};
use crate::session::{
    collect_session_busy_reasons, is_session_input_active_fast, update_session_input_guard_fast,
    BusyReason, ManagedSession, RestoreSpawnOptions, WorkerDeliveryOutcome,
};
use crate::worktree::{
    create_managed_worktree, create_readonly_snapshot_worktree, git_current_branch,
    remove_managed_worktree, remove_managed_worktree_forced, remove_readonly_snapshot_worktree,
};
use crate::{wake_all_hub_windows, SnailDockCoordinator};

use LocalPrState as PrSt;
use OrchestrationRunState as RunSt;
use OrchestrationStepState as StepSt;
use OrchestrationWorkspaceMode as WsMode;
use SessionLifecyclePhase as Phase;
use WorkerDeliveryOutcome as Deliv;
use WorktreeLifecycleState as WtSt;

macro_rules! ensure {
    ($cond:expr, $($arg:tt)*) => {
        if !$cond {
            return Err(format!($($arg)*));
        }
    };
}

pub type WorktreeMergePlanInputs = (
    SessionWorktreeRecord,
    Vec<(String, String)>,
    Vec<(String, Vec<u16>)>,
    Vec<String>,
);

pub(crate) enum PreparedSpawnWorkspace {
    SharedWorktree {
        new_record: Option<Box<SessionWorktreeRecord>>,
        wt_id: String,
        wt_path: String,
        alias: String,
        cargo_dir: Option<String>,
    },
    ReadOnlySnapshot {
        ro_path: String,
    },
}

pub struct PrApproveBgJob {
    pub run_id: String,
    pub pr_id: String,
    pub step_id: String,
    pub comment: String,
    pub strategy: Option<WorktreeMergeMode>,
    pub workspace_mode: OrchestrationWorkspaceMode,
    pub worker_sid_opt: Option<String>,
    pub base_head: String,
    pub pr_head_commit: String,
    pub pr_branch_name: String,
    pub pr_title: String,
    pub repo_root: String,
    pub ro_snap_path: Option<String>,
    pub wt_record: Option<SessionWorktreeRecord>,
    pub running_companions: Vec<(String, String)>,
    pub listening_ports: Vec<(String, Vec<u16>)>,
    pub unsaved_drafts: Vec<String>,
}

pub enum PrApproveBgOutcome {
    Merged {
        merged_head: String,
        updated_wt: Option<Box<SessionWorktreeRecord>>,
    },
    DriftRefreshed {
        err_msg: String,
        board_msg: String,
        new_head: String,
        files: Vec<String>,
        stat: String,
        diff: String,
    },
    Failed(String),
}

pub enum PrApproveCleanupTask {
    None,
    RemoveWorktree { wt: Box<SessionWorktreeRecord> },
    RemoveReadOnlySnapshot { repo_root: String, ro_path: String },
}

pub(crate) enum CompletedCtlBgOp {
    PrSubmitReady {
        run_id: String,
        step_id: String,
        summary: String,
        verification_passed: bool,
        branch_name: String,
        evidence_result: Result<(String, Vec<String>, String, String), String>,
        reply_tx: Sender<CtlResponse>,
    },
    SpawnWorkspaceReady {
        run_id: String,
        step_id: String,
        caller_depth: u32,
        pending_sid: String,
        is_rework_recovery: bool,
        workspace_result: Result<PreparedSpawnWorkspace, String>,
        reply_tx: Sender<CtlResponse>,
    },
    PrApproveGitReady {
        job: Box<PrApproveBgJob>,
        outcome: PrApproveBgOutcome,
        reply_tx: Sender<CtlResponse>,
    },
    PrApproveCleanupDone {
        run_id: String,
        pr_id: String,
        comment: String,
        merged_head: String,
        wt_id_opt: Option<String>,
        cleanup_result: Result<(), String>,
        reply_tx: Sender<CtlResponse>,
    },
    FinishCleanupDone {
        run_id: String,
        cleaned_wt_ids: Vec<String>,
        reply_tx: Sender<CtlResponse>,
    },
}

use CompletedCtlBgOp as BgOp;
use PrApproveBgOutcome as ApOut;
use PrApproveCleanupTask as CleanTask;
use PreparedSpawnWorkspace as PrepWs;

fn ctl_res(r: Result<serde_json::Value, String>) -> CtlResponse {
    r.map_or_else(CtlResponse::err, CtlResponse::success)
}

fn send_res(tx: &Sender<CtlResponse>, r: Result<serde_json::Value, String>) {
    let _ = tx.send(ctl_res(r));
}

fn send_err(tx: &Sender<CtlResponse>, e: impl Into<String>) {
    let _ = tx.send(CtlResponse::err(e));
}

fn catch_bg<T>(f: impl FnOnce() -> T, on_panic: impl FnOnce() -> T) -> T {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or_else(|_| on_panic())
}

fn is_busy_for_delivery(st: &SessionState) -> bool {
    matches!(
        st,
        SessionState::Thinking
            | SessionState::ToolUse(_)
            | SessionState::WaitingApproval(_)
            | SessionState::SubagentRunning(_)
            | SessionState::BackgroundRunning(_)
    )
}

fn push_wt_envs(envs: &mut Vec<(String, String)>, id: &str, alias: &str, cargo: Option<&str>) {
    envs.push(("SNAILDOCK_WORKTREE_ID".into(), id.into()));
    envs.push(("SNAILDOCK_WORKTREE_ALIAS".into(), alias.into()));
    if let Some(c) = cargo {
        envs.push(("CARGO_TARGET_DIR".into(), c.into()));
    }
}

fn wt_spawn_opts(rec: &SessionWorktreeRecord, existing_sid: Option<String>) -> RestoreSpawnOptions {
    let mut envs = Vec::new();
    push_wt_envs(
        &mut envs,
        &rec.worktree_id,
        &rec.shell_dir_alias,
        rec.cargo_target_dir.as_deref(),
    );
    RestoreSpawnOptions {
        existing_session_id: existing_sid,
        initial_cwd: Some(rec.worktree_path.clone()),
        worktree_id: Some(rec.worktree_id.clone()),
        work_root_override: Some(rec.worktree_path.clone()),
        extra_envs: envs,
        ..Default::default()
    }
}

fn mk_shared_wt(w: &SessionWorktreeRecord, is_new: bool) -> PrepWs {
    PrepWs::SharedWorktree {
        wt_id: w.worktree_id.clone(),
        wt_path: w.worktree_path.clone(),
        alias: w.shell_dir_alias.clone(),
        cargo_dir: w.cargo_target_dir.clone(),
        new_record: is_new.then(|| Box::new(w.clone())),
    }
}

fn session_inactive_reason(s: &ManagedSession, pending_reattach: bool) -> Option<String> {
    match (&s.state, &s.runtime_phase) {
        (SessionState::Stopped(c), _) => Some(format!("Worker 进程已退出（exit {c}）")),
        (SessionState::Error(m), _) => Some(format!("Worker 执行出错（{m}）")),
        (_, Phase::Exited(_)) => Some("Worker 进程已退出".into()),
        (_, Phase::Failed(d)) => Some(format!("Worker 启动失败（{d}）")),
        (_, Phase::Dormant) if !pending_reattach => {
            Some("Worker 会话处于休眠态（无存活进程）".into())
        }
        _ if s.live_pty().is_some_and(|p| p.is_exited()) => Some("Worker 进程已退出".into()),
        _ => None,
    }
}

fn is_session_inactive(s: &ManagedSession, pending_reattach: bool) -> bool {
    session_inactive_reason(s, pending_reattach).is_some()
}

fn cleanup_task_wt_id(task: &CleanTask) -> Option<String> {
    match task {
        CleanTask::RemoveWorktree { wt } => Some(wt.worktree_id.clone()),
        _ => None,
    }
}

fn store_pr_diff(storage: &SnailDockStorage, run_id: &str, pr: &mut LocalPr, diff: String) {
    if diff.is_empty() {
        return;
    }
    match storage.write_orchestration_pr_diff(run_id, &pr.pr_id, pr.revision, &diff) {
        Ok(art) => {
            pr.diff_artifact_path = Some(art);
            pr.diff_text.clear();
        }
        Err(_) => pr.diff_text = diff,
    }
}

type PrEvidenceResult = (
    String,
    Result<(String, Vec<String>, String, String), String>,
);

fn collect_pr_evidence(
    ws_mode: WsMode,
    dir: &Path,
    base_head: &str,
    branch_opt: Option<String>,
) -> PrEvidenceResult {
    let br =
        branch_opt.unwrap_or_else(|| git_current_branch(dir).unwrap_or_else(|_| "main".into()));
    let ev = if ws_mode == WsMode::SharedWorktree {
        collect_local_pr_git_evidence(dir, base_head)
    } else {
        Ok(collect_local_pr_git_evidence(dir, base_head)
            .unwrap_or_else(|_| ("HEAD".into(), Vec::new(), String::new(), String::new())))
    };
    (br, ev)
}

fn run_finish_cleanup(
    repo_root: &str,
    ro_snaps: Vec<String>,
    merged_wts: Vec<SessionWorktreeRecord>,
) -> Vec<String> {
    for ro in ro_snaps {
        let _ = remove_readonly_snapshot_worktree(Path::new(repo_root), Path::new(&ro));
    }
    merged_wts
        .into_iter()
        .filter_map(|mut wt| {
            remove_managed_worktree(&mut wt, true)
                .ok()
                .map(|()| wt.worktree_id)
        })
        .collect()
}

impl SnailDockCoordinator {
    fn run(&self, id: &str) -> Result<&OrchestrationRun, String> {
        self.orchestration_store
            .runs
            .iter()
            .find(|r| r.run_id == id)
            .ok_or_else(|| format!("未找到编排运行 {id}"))
    }

    fn run_mut(&mut self, id: &str) -> Result<&mut OrchestrationRun, String> {
        self.orchestration_store
            .runs
            .iter_mut()
            .find(|r| r.run_id == id)
            .ok_or_else(|| format!("未找到编排运行 {id}"))
    }

    fn c_sess(&self, id: &str) -> Option<&ManagedSession> {
        self.sessions.iter().find(|s| s.id == id)
    }

    fn wt_mut(&mut self, id: &str) -> Option<&mut SessionWorktreeRecord> {
        self.worktree_store
            .worktrees
            .iter_mut()
            .find(|w| w.worktree_id == id)
    }

    fn is_pending_reattach(&self, sid: &str) -> bool {
        self.pending_background_reattaches
            .iter()
            .any(|p| p.rec.id == sid)
    }

    fn session_repo_path(&self, sid: Option<&str>) -> String {
        sid.and_then(|id| self.c_sess(id))
            .map(|s| s.project_path.clone())
            .or_else(|| self.active_project_path())
            .unwrap_or_default()
    }

    fn finish_json(&self, run_id: &str) -> serde_json::Value {
        json!({ "finished": true, "run": self.run(run_id).ok().cloned() })
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_ctl_sess(
        &mut self,
        repo: &str,
        kind: AgentKind,
        acct: Option<String>,
        title: String,
        badge: String,
        active: bool,
        opts: RestoreSpawnOptions,
    ) -> anyhow::Result<String> {
        self.spawn_session_internal(
            repo,
            kind,
            acct,
            Some(title),
            Some(badge),
            None,
            None,
            None,
            active,
            Some(opts),
        )
    }

    fn save_runs_or_rollback<T>(
        &mut self,
        f: impl FnOnce(&mut Self) -> Result<T, String>,
    ) -> Result<T, String> {
        let prev = self.orchestration_store.runs.clone();
        let val = f(self)?;
        if let Err(err) = self.save_orchestration_store() {
            self.orchestration_store.runs = prev;
            return Err(err);
        }
        Ok(val)
    }

    fn spawn_ctl_bg_job<W>(
        &self,
        name: &str,
        reply_tx: Sender<CtlResponse>,
        work: W,
    ) -> Result<(), (Sender<CtlResponse>, std::io::Error)>
    where
        W: FnOnce(Sender<CtlResponse>) -> CompletedCtlBgOp + Send + 'static,
    {
        let (bg_ops, wake_tx) = (
            Arc::clone(&self.completed_ctl_bg_ops),
            self.ui_wake_tx.clone(),
        );
        let tx_cell = Arc::new(Mutex::new(Some(reply_tx)));
        let tx_bg = Arc::clone(&tx_cell);
        if let Err(err) = std::thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                let Some(tx) = tx_bg.lock().take() else {
                    return;
                };
                bg_ops.lock().push(work(tx));
                wake_all_hub_windows(&wake_tx);
            })
        {
            if let Some(tx) = tx_cell.lock().take() {
                return Err((tx, err));
            }
        }
        Ok(())
    }

    pub fn worktree_for_session(&self, session_id: &str) -> Option<&SessionWorktreeRecord> {
        self.worktree_by_id(self.c_sess(session_id)?.worktree_id.as_deref()?)
    }

    pub fn is_last_live_member_of_active_worktree(
        &self,
        session_id: &str,
    ) -> Option<(String, String)> {
        let wt = self.worktree_for_session(session_id)?;
        let active = matches!(
            wt.state,
            WtSt::Active | WtSt::Syncing | WtSt::SyncVerified { .. }
        );
        let other = self
            .sessions
            .iter()
            .any(|s| s.id != session_id && s.worktree_id.as_deref() == Some(&wt.worktree_id));
        (active && !other).then(|| (wt.worktree_id.clone(), wt.branch_name.clone()))
    }

    pub fn worktree_by_id(&self, worktree_id: &str) -> Option<&SessionWorktreeRecord> {
        self.worktree_store
            .worktrees
            .iter()
            .find(|w| w.worktree_id == worktree_id)
    }

    pub(crate) fn save_worktree_store(&self) {
        if crate::cored_client::is_tier2_shadow_readonly() {
            return;
        }
        if let Some(cored) = crate::cored_client::active_cored_client() {
            let _ = cored.save_worktree_store(self.worktree_store.clone());
        } else {
            self.storage
                .enqueue_save_session_worktrees(self.worktree_store.clone());
        }
        self.sync_worktrees_to_hub();
    }

    pub fn spawn_session_in_worktree(
        &mut self,
        worktree_id: &str,
        agent_kind: AgentKind,
        account_id: Option<String>,
        explicit_title: Option<String>,
        make_active: bool,
    ) -> Result<String, String> {
        let rec = self.clone_worktree_record(worktree_id)?;
        ensure!(
            Path::new(&rec.worktree_path).is_dir(),
            "目标 Worktree 目录已不存在"
        );
        let title = explicit_title.unwrap_or_else(|| {
            let lbl = if agent_kind == AgentKind::Shell {
                "Shell"
            } else {
                agent_kind.short_name()
            };
            format!("🌿 {lbl} · {}", rec.shell_dir_alias)
        });
        let badge = format!("Worktree · {}", rec.shell_dir_alias);
        let sid = self
            .spawn_ctl_sess(
                &rec.repo_root,
                agent_kind,
                account_id,
                title,
                badge,
                make_active,
                wt_spawn_opts(&rec, None),
            )
            .map_err(|e| format!("在 Worktree 中启动同伴会话失败：{e}"))?;
        if let Some(wt) = self.wt_mut(worktree_id) {
            wt.add_member(&sid);
        }
        self.save_worktree_store();
        self.persist_workspace();
        Ok(sid)
    }

    pub fn retain_session_worktree(&mut self, worktree_id: &str) {
        if let Some(wt) = self.wt_mut(worktree_id) {
            wt.state = WtSt::Retained;
        }
        self.save_worktree_store();
    }

    pub fn storage_data_dir(&self) -> PathBuf {
        self.storage.data_dir().to_path_buf()
    }

    pub fn attach_prepared_worktree_session(
        &mut self,
        pending_sid: String,
        rec: SessionWorktreeRecord,
        agent_kind: AgentKind,
        account_id: Option<String>,
        make_active: bool,
    ) -> Result<String, String> {
        let (title, badge) = (
            format!("🌿 {}", rec.branch_name),
            format!("Worktree · {}", rec.shell_dir_alias),
        );
        let opts = wt_spawn_opts(&rec, Some(pending_sid));
        let sid = self
            .spawn_ctl_sess(
                &rec.repo_root,
                agent_kind,
                account_id,
                title,
                badge,
                make_active,
                opts,
            )
            .map_err(|e| format!("启动 Worktree 会话失败：{e}"))?;
        self.worktree_store.worktrees.push(rec);
        self.save_worktree_store();
        self.persist_workspace();
        Ok(sid)
    }

    pub fn mark_worktree_config_trusted(
        &mut self,
        worktree_id: &str,
        manifest: &WorktreeConfigManifest,
    ) -> Result<PathBuf, String> {
        let rec = self.clone_worktree_record(worktree_id)?;
        self.trusted_worktree_configs
            .mark_trusted(&rec.repo_root, &manifest.sha256_hex);
        self.storage
            .enqueue_save_trusted_worktree_configs(self.trusted_worktree_configs.clone());
        self.sync_worktrees_to_hub();
        Ok(PathBuf::from(rec.worktree_path))
    }

    pub fn collect_worktree_merge_plan_inputs(
        &self,
        worktree_id: &str,
        unsaved_drafts: Vec<String>,
    ) -> Result<WorktreeMergePlanInputs, String> {
        fn canonicalize_or_parent(path: &Path) -> PathBuf {
            if let Ok(c) = std::fs::canonicalize(path) {
                return c;
            }
            let (mut tail, mut cur) = (Vec::new(), path);
            while let Some(p) = cur.parent() {
                tail.extend(cur.file_name().map(|n| n.to_os_string()));
                if let Ok(mut base) = std::fs::canonicalize(p) {
                    tail.into_iter().rev().for_each(|c| base.push(c));
                    return base;
                }
                cur = p;
            }
            path.to_path_buf()
        }
        let rec = self.clone_worktree_record(worktree_id)?;
        let wtp = Path::new(&rec.worktree_path);
        let wt_canon = canonicalize_or_parent(wtp);
        let (mut seen, mut comps, mut ports) = (HashSet::new(), Vec::new(), Vec::new());
        for s in &self.sessions {
            let in_wt = s.work_root_override.as_deref().is_some_and(|wr| {
                let c = canonicalize_or_parent(Path::new(wr));
                c == wt_canon || c.starts_with(&wt_canon)
            });
            let member = rec.member_session_ids.iter().any(|id| id == &s.id)
                || s.worktree_id.as_deref() == Some(worktree_id)
                || in_wt;
            if !member || !seen.insert(s.id.clone()) {
                continue;
            }
            let busy = collect_session_busy_reasons(
                &s.state,
                &s.listening_ports,
                false,
                s.live_pty().is_some(),
            );
            if busy.iter().any(|r| {
                matches!(
                    r,
                    BusyReason::Running | BusyReason::WaitingApproval | BusyReason::BackgroundTask
                )
            }) {
                comps.push((s.id.clone(), s.display_title()));
            }
            if !s.listening_ports.is_empty() {
                ports.push((s.id.clone(), s.listening_ports.clone()));
            }
        }
        Ok((rec, comps, ports, unsaved_drafts))
    }

    pub fn clone_worktree_record(
        &self,
        worktree_id: &str,
    ) -> Result<SessionWorktreeRecord, String> {
        self.worktree_by_id(worktree_id)
            .cloned()
            .ok_or_else(|| "未找到目标 Worktree 记录".into())
    }

    pub fn apply_updated_worktree_record(
        &mut self,
        updated: SessionWorktreeRecord,
        remove_record: bool,
    ) {
        if remove_record {
            self.worktree_store
                .worktrees
                .retain(|w| w.worktree_id != updated.worktree_id);
        } else if let Some(slot) = self.wt_mut(&updated.worktree_id) {
            *slot = updated;
        }
        self.save_worktree_store();
    }

    fn save_orchestration_store(&mut self) -> Result<(), String> {
        if crate::cored_client::is_tier2_shadow_readonly() {
            return Ok(());
        }
        let persist_res = if let Some(cored) = crate::cored_client::active_cored_client() {
            cored
                .publish_orchestration(self.orchestration_store.clone())
                .map_err(|e| e.to_string())
        } else {
            self.storage
                .save_orchestration_runs(&self.orchestration_store)
                .map_err(|e| e.to_string())
        };
        if let Err(e) = persist_res {
            let err = format!("持久化 orchestration_runs.json 失败：{e}");
            eprintln!("[snaildock-runtime] {err}");
            self.show_toast(err.clone());
            return Err(err);
        }
        let shared = Arc::new(self.orchestration_store.clone());
        self.orchestration_wait_hub
            .publish_shared(Arc::clone(&shared));
        self.sync_orchestration_to_hub_shared(shared);
        Ok(())
    }

    pub fn pending_plan_approval_count(&self) -> usize {
        self.pending_plan_approvals.lock().len()
    }

    pub fn front_pending_plan_snapshot_with_version(&self) -> Option<(OrchestrationRun, u64)> {
        self.pending_plan_approvals
            .lock()
            .front()
            .map(|p| (p.run.clone(), p.revision))
    }

    #[cfg(test)]
    pub fn front_pending_plan_snapshot(&self) -> Option<OrchestrationRun> {
        self.front_pending_plan_snapshot_with_version()
            .map(|(r, _)| r)
    }

    pub fn mutate_pending_plan_checked<F: FnOnce(&mut OrchestrationRun)>(
        &mut self,
        expected_run_id: &str,
        expected_revision: u64,
        f: F,
    ) -> Result<u64, String> {
        self.pull_from_hub_if_newer();
        let next_rev = {
            let mut q = self.pending_plan_approvals.lock();
            let front = q
                .front_mut()
                .ok_or_else(|| "待审批计划队列已清空，界面已刷新".to_string())?;
            ensure!(
                front.run.run_id == expected_run_id && front.revision == expected_revision,
                "待审批计划已变化（界面显示 {expected_run_id} v{expected_revision}，当前队首为 {} v{}），已刷新，请确认最新计划后再编辑",
                front.run.run_id,
                front.revision
            );
            f(&mut front.run);
            front.revision = front.revision.saturating_add(1).max(1);
            front.revision
        };
        self.notify_approval_queue_changed();
        Ok(next_rev)
    }

    pub fn reconcile_orchestration_worker_lifecycle(&mut self) -> bool {
        let mut changed = false;
        let mut revoke = Vec::new();
        for run in &mut self.orchestration_store.runs {
            if run.state != RunSt::Running {
                continue;
            }
            let mut posts = Vec::new();
            for step in &mut run.steps {
                let Some(wsid) = step.worker_session_id.clone() else {
                    continue;
                };
                let sess_opt = self.sessions.iter().find(|s| s.id == wsid);
                let pending = self
                    .pending_background_reattaches
                    .iter()
                    .any(|p| p.rec.id == wsid);
                let exited = match sess_opt {
                    None => Some("Worker 会话已关闭".into()),
                    Some(s) => session_inactive_reason(s, pending),
                };
                if let Some(reason) = exited {
                    step.worker_session_id = None;
                    revoke.push(wsid);
                    let sid = &step.step_id;
                    match step.state {
                        StepSt::Running | StepSt::StandingBy => {
                            step.state = StepSt::Failed;
                            step.last_note = Some(reason.clone());
                            posts.push((BoardEntryKind::Warning, format!("步骤 {sid} 的 {reason}，状态已标记为 Failed 并释放并发槽位")));
                        }
                        StepSt::PrOpen => posts.push((BoardEntryKind::Status, format!("步骤 {sid} 的 {reason}，待审 PR 保持开放并已释放并发槽位"))),
                        StepSt::ChangesRequested => posts.push((BoardEntryKind::Warning, format!("步骤 {sid} 的 {reason}，并发槽位已释放，可通过 `ctl spawn` 恢复离线返工"))),
                        _ => {}
                    }
                    changed = true;
                    continue;
                }
                if let Some(s) = sess_opt {
                    match &s.state {
                        SessionState::Done | SessionState::WaitingInput
                            if step.state == StepSt::Running =>
                        {
                            step.state = StepSt::StandingBy;
                            changed = true;
                        }
                        SessionState::Thinking
                        | SessionState::ToolUse(_)
                        | SessionState::SubagentRunning(_)
                        | SessionState::BackgroundRunning(_)
                            if step.state == StepSt::StandingBy =>
                        {
                            step.state = StepSt::Running;
                            changed = true;
                        }
                        _ => {}
                    }
                }
            }
            for (k, msg) in posts {
                push_board_entry(run, "system", k, msg);
            }
        }
        for sid in revoke {
            self.ctl_identities.revoke_session(&sid);
        }
        if changed {
            let _ = self.save_orchestration_store();
        }
        changed
    }

    pub(crate) fn live_orchestration_session_ids(&self) -> HashSet<&str> {
        let pend: HashSet<&str> = self
            .pending_background_reattaches
            .iter()
            .map(|p| p.rec.id.as_str())
            .collect();
        self.sessions
            .iter()
            .filter(|s| !is_session_inactive(s, pend.contains(s.id.as_str())))
            .map(|s| s.id.as_str())
            .collect()
    }

    pub fn readonly_worker_isolation_for_session(
        &self,
        session_id: &str,
    ) -> Option<(String, Option<String>)> {
        self.orchestration_store.runs.iter().rev().find_map(|r| {
            let st = r.steps.iter().find(|s| {
                s.worker_session_id.as_deref() == Some(session_id)
                    && s.workspace_mode == WsMode::InheritReadOnly
            })?;
            Some((r.repo_root.clone(), st.readonly_snapshot_path.clone()))
        })
    }

    pub fn resolve_session_restore_cwd(
        &self,
        agent_kind: AgentKind,
        last_cwd: Option<&str>,
        worktree_id: Option<&str>,
        work_root_override: Option<&str>,
    ) -> Option<String> {
        let dir_ok = |d: &str| Path::new(d).is_dir().then(|| d.to_string());
        work_root_override
            .and_then(dir_ok)
            .or_else(|| {
                worktree_id
                    .and_then(|w| self.worktree_by_id(w))
                    .and_then(|w| dir_ok(&w.worktree_path))
            })
            .or_else(|| {
                (agent_kind == AgentKind::Shell)
                    .then(|| last_cwd.and_then(dir_ok))
                    .flatten()
            })
    }

    pub fn worker_binding_for_session(&self, session_id: &str) -> Option<(String, String)> {
        self.orchestration_store.runs.iter().rev().find_map(|r| {
            let st = r
                .steps
                .iter()
                .find(|s| s.worker_session_id.as_deref() == Some(session_id))?;
            Some((r.run_id.clone(), st.step_id.clone()))
        })
    }

    pub fn orchestration_run_for_session(&self, session_id: &str) -> Option<&OrchestrationRun> {
        self.orchestration_store.runs.iter().rev().find(|r| {
            r.state != RunSt::Cancelled
                && (r.lead_session_id == session_id
                    || r.steps
                        .iter()
                        .any(|s| s.worker_session_id.as_deref() == Some(session_id)))
        })
    }

    pub(crate) fn cancel_pending_plans_for_lead_session(
        &self,
        lead_session_id: &str,
        reason: &str,
    ) -> bool {
        let mut q = self.pending_plan_approvals.lock();
        let (mut removed, mut kept) = (false, VecDeque::with_capacity(q.len()));
        while let Some(item) = q.pop_front() {
            if item.run.lead_session_id == lead_session_id {
                if let Some(tx) = item.reply_tx {
                    send_err(&tx, reason);
                }
                removed = true;
            } else {
                kept.push_back(item);
            }
        }
        *q = kept;
        removed
    }

    fn revalidate_ctl_envelope_identity(
        &self,
        req: &CtlRequest,
        queued: &TrustedCtlIdentity,
    ) -> Result<TrustedCtlIdentity, String> {
        let live = self
            .ctl_identities
            .resolve(req.caller_token.as_deref())
            .ok_or_else(|| "控制面令牌已失效或已撤销，拒绝执行排队请求".to_string())?;
        ensure!(
            live == *queued,
            "控制面会话身份已变更，拒绝执行过期排队请求"
        );
        if let Some(s) = self.c_sess(&live.session_id) {
            if is_session_inactive(s, self.is_pending_reattach(&s.id)) {
                self.ctl_identities.revoke_session(&s.id);
                return Err("控制面调用所属会话已退出或未活跃，拒绝执行请求".into());
            }
        } else if self
            .ctl_identities
            .is_boot_loaded_token(req.caller_token.as_deref())
        {
            self.ctl_identities.revoke_session(&live.session_id);
            return Err("控制面持久化令牌所属会话未恢复或已关闭，已撤销并拒绝执行请求".into());
        }
        Ok(live)
    }

    fn pop_checked_pending_plan(
        &mut self,
        exp_rid: &str,
        exp_rev: u64,
        prefix: &str,
    ) -> Result<PendingPlanApproval, String> {
        self.pull_from_hub_if_newer();
        let mut q = self.pending_plan_approvals.lock();
        let front = q
            .front()
            .ok_or_else(|| "待审批计划已被其他窗口处理，队列为空".to_string())?;
        ensure!(
            front.run.run_id == exp_rid && front.revision == exp_rev,
            "{prefix}：队首计划已变化（界面显示 {exp_rid} v{exp_rev}，当前队首为 {} v{}），已刷新，请确认最新计划",
            front.run.run_id,
            front.revision
        );
        Ok(q.pop_front().unwrap())
    }

    pub fn approve_pending_plan_checked(
        &mut self,
        expected_run_id: &str,
        expected_revision: u64,
    ) -> Result<String, String> {
        let mut pending =
            self.pop_checked_pending_plan(expected_run_id, expected_revision, "审批已取消")?;
        if pending.reply_tx.is_some() {
            let lead = &pending.run.lead_session_id;
            let exited = self.c_sess(lead).is_some_and(|s| {
                matches!(s.state, SessionState::Stopped(_))
                    || matches!(s.runtime_phase, Phase::Exited(_))
                    || s.live_pty().is_some_and(|p| p.is_exited())
            });
            if !self.ctl_identities.has_active_session(lead) || exited {
                let err = "主控会话已关闭或令牌已撤销，无法批准该计划";
                if let Some(tx) = pending.reply_tx {
                    send_err(&tx, err);
                }
                self.show_toast("主控会话已失效，已移除过期待审批计划");
                self.notify_approval_queue_changed();
                return Err(err.into());
            }
        }
        let (orig_run, prev_rev) = (pending.run.clone(), pending.revision);
        pending.run.approved = true;
        pending.run.state = RunSt::Running;
        pending.run.updated_at = Local::now().timestamp();
        let enabled = pending.run.steps.iter().filter(|s| s.enabled).count();
        let msg = format!(
            "人工审批通过（并发上限 {}，启用 {enabled} 步）",
            pending.run.max_concurrent_workers
        );
        push_board_entry(&mut pending.run, "user", BoardEntryKind::Status, msg);
        let run_id = pending.run.run_id.clone();
        let resp =
            CtlResponse::success(json!({ "approved": true, "run_id": run_id, "run": pending.run }));
        self.orchestration_store.runs.push(pending.run);
        if let Err(err) = self.save_orchestration_store() {
            self.orchestration_store.runs.pop();
            let item = PendingPlanApproval {
                run: orig_run,
                revision: prev_rev,
                reply_tx: pending.reply_tx,
            };
            self.pending_plan_approvals.lock().push_front(item);
            self.notify_approval_queue_changed();
            return Err(err);
        }
        if let Some(tx) = pending.reply_tx {
            let _ = tx.send(resp);
        }
        self.notify_approval_queue_changed();
        Ok(run_id)
    }

    #[cfg(test)]
    pub fn approve_pending_plan(&mut self) -> Option<String> {
        let (run, rev) = self.front_pending_plan_snapshot_with_version()?;
        self.approve_pending_plan_checked(&run.run_id, rev).ok()
    }

    pub fn cancel_pending_plan_checked(
        &mut self,
        expected_run_id: &str,
        expected_revision: u64,
    ) -> Result<String, String> {
        let pending =
            self.pop_checked_pending_plan(expected_run_id, expected_revision, "取消被拒绝")?;
        if let Some(tx) = pending.reply_tx {
            send_err(&tx, "用户取消了本次编排派单审批");
        }
        self.notify_approval_queue_changed();
        Ok(pending.run.run_id)
    }

    #[cfg(test)]
    pub fn cancel_pending_plan(&mut self) {
        if let Some((run, rev)) = self.front_pending_plan_snapshot_with_version() {
            let _ = self.cancel_pending_plan_checked(&run.run_id, rev);
        }
    }

    pub(crate) fn resolve_repo_branch_head_fast(repo_raw: &str) -> (String, String, String) {
        let p = Path::new(repo_raw);
        if let Some(triple) = inspect_git_repo_branch_head_fast(p) {
            return triple;
        }
        if !p.ancestors().take(32).any(|a| a.join(".git").exists()) {
            return (repo_raw.into(), "main".into(), String::new());
        }
        let git_t = |dir: &Path, args: &[&str]| {
            let o = git_probe_output(git_readonly_cmd(dir).args(args)).ok()?;
            o.status
                .success()
                .then(|| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .filter(|s| !s.is_empty())
        };
        let root = git_t(p, &["rev-parse", "--show-toplevel"]).unwrap_or_else(|| repo_raw.into());
        let rp = Path::new(&root);
        let br = git_t(rp, &["symbolic-ref", "--short", "HEAD"]).unwrap_or_else(|| "main".into());
        let head = git_t(rp, &["rev-parse", "HEAD"]).unwrap_or_default();
        (root, br, head)
    }

    fn handle_ctl_context(&self, caller_sid: Option<&str>) -> CtlResponse {
        let (repo_root, base_branch, base_head) =
            Self::resolve_repo_branch_head_fast(&self.session_repo_path(caller_sid));
        let agents: Vec<_> = AgentKind::AI_AGENTS.into_iter().map(|kind| {
            let installed = self.agent_statuses.iter().find(|s| s.kind == kind).is_some_and(|s| s.installed);
            let accounts: Vec<_> = self.settings.agent_accounts.iter().filter(|a| a.agent_kind == kind)
                .map(|a| json!({ "id": a.id, "label": a.label, "alias": a.command_alias })).collect();
            json!({ "agent_kind": kind.id(), "display_name": kind.display_name(), "installed": installed, "accounts": accounts })
        }).collect();
        CtlResponse::success(json!({
            "protocol_version": snaildock_domain::CTL_PROTOCOL_VERSION,
            "repo_root": repo_root, "base_branch": base_branch, "base_head": base_head,
            "max_concurrent_workers": snaildock_domain::DEFAULT_MAX_CONCURRENT_WORKERS,
            "hard_max_concurrent_workers": snaildock_domain::HARD_MAX_CONCURRENT_WORKERS,
            "agents": agents,
        }))
    }

    fn find_open_pr_for_review(
        &self,
        pr_id: &str,
        exp_head: Option<&str>,
        exp_rev: Option<u64>,
        require_pin: bool,
    ) -> Result<(&OrchestrationRun, &LocalPr, &OrchestrationStep), String> {
        let (r, pr) = self
            .orchestration_store
            .runs
            .iter()
            .find_map(|r| r.prs.iter().find(|p| p.pr_id == pr_id).map(|p| (r, p)))
            .ok_or_else(|| format!("未找到本地 PR {pr_id}"))?;
        let st = r
            .steps
            .iter()
            .find(|s| s.step_id == pr.step_id)
            .ok_or_else(|| format!("未找到 PR {pr_id} 关联的步骤 {}", pr.step_id))?;
        ensure!(
            r.state == RunSt::Running,
            "编排 {} 当前状态为 {:?}，不允许评审本地 PR",
            r.run_id,
            r.state
        );
        ensure!(
            pr.state == PrSt::Open,
            "本地 PR {pr_id} 当前状态为 {:?}，仅待审（Open）状态允许评审",
            pr.state
        );
        let exp_h = exp_head.map(str::trim).filter(|s| !s.is_empty());
        ensure!(
            !require_pin || exp_h.is_some() || exp_rev.is_some(),
            "审批被拒绝：approve 操作必须携带评审时的提交 SHA（--head）或不可变 PR 版本号（--revision）"
        );
        if let Some(ev) = exp_rev {
            ensure!(
                ev == pr.revision,
                "审批已过期：评审版本 v{ev} 与当前 PR 最新版本 v{} 不一致，请复审最新变更后再操作",
                pr.revision
            );
        }
        if let Some(es) = exp_h {
            ensure!(
                es == pr.head_commit,
                "审批已过期：评审提交 `{}` 与当前 PR 最新提交 `{}` 不一致，请复审最新变更后再操作",
                &es[..es.len().min(7)],
                &pr.head_commit[..pr.head_commit.len().min(7)]
            );
        }
        Ok((r, pr, st))
    }

    pub fn prepare_pr_approve_job(
        &self,
        pr_id: &str,
        comment: &str,
        strategy: Option<WorktreeMergeMode>,
        expected_head_commit: Option<&str>,
        expected_revision: Option<u64>,
        unsaved_drafts: Vec<String>,
    ) -> Result<PrApproveBgJob, String> {
        let (r, pr, st) =
            self.find_open_pr_for_review(pr_id, expected_head_commit, expected_revision, true)?;
        let dup_err = || format!("本地 PR {pr_id} 正在后台执行合入与清理，请勿重复操作");
        ensure!(
            !self.in_flight_pr_approves.lock().contains(pr_id),
            "{}",
            dup_err()
        );
        let (wt_record, running_companions, listening_ports, drafts) =
            if st.workspace_mode == WsMode::SharedWorktree {
                let wt_id = st.worktree_id.as_deref().ok_or_else(|| {
                    format!(
                        "步骤 {} 属于隔离 Worktree 模式，但缺少关联 Worktree 记录，已拒绝标记合入",
                        pr.step_id
                    )
                })?;
                let (rec, comps, ports, all) =
                    self.collect_worktree_merge_plan_inputs(wt_id, unsaved_drafts)?;
                ensure!(
                    Path::new(&rec.worktree_path).exists(),
                    "Worktree 目录不存在（{}），无法执行真实本地合入",
                    rec.worktree_path
                );
                ensure!(
                    rec.branch_name == pr.branch_name,
                    "分支不匹配：PR 审查分支为 `{}`，Worktree 记录分支为 `{}`",
                    pr.branch_name,
                    rec.branch_name
                );
                (Some(rec), comps, ports, all)
            } else {
                (None, Vec::new(), Vec::new(), unsaved_drafts)
            };
        ensure!(
            self.in_flight_pr_approves.lock().insert(pr_id.into()),
            "{}",
            dup_err()
        );
        Ok(PrApproveBgJob {
            run_id: r.run_id.clone(),
            pr_id: pr_id.into(),
            step_id: pr.step_id.clone(),
            comment: comment.into(),
            strategy,
            workspace_mode: st.workspace_mode,
            worker_sid_opt: st.worker_session_id.clone(),
            base_head: r.base_head.clone(),
            pr_head_commit: pr.head_commit.clone(),
            pr_branch_name: pr.branch_name.clone(),
            pr_title: pr.title.clone(),
            repo_root: r.repo_root.clone(),
            ro_snap_path: st.readonly_snapshot_path.clone(),
            wt_record,
            running_companions,
            listening_ports,
            unsaved_drafts: drafts,
        })
    }

    pub fn apply_pr_approve_git_result(
        &mut self,
        job: &PrApproveBgJob,
        outcome: PrApproveBgOutcome,
    ) -> Result<(String, PrApproveCleanupTask), String> {
        match outcome {
            ApOut::Failed(err) => {
                self.in_flight_pr_approves.lock().remove(&job.pr_id);
                Err(err)
            }
            ApOut::DriftRefreshed {
                err_msg,
                board_msg,
                new_head,
                files,
                stat,
                diff,
            } => {
                self.in_flight_pr_approves.lock().remove(&job.pr_id);
                let storage = Arc::clone(&self.storage);
                if let Ok(run) = self.run_mut(&job.run_id) {
                    if let Some(pr) = run.prs.iter_mut().find(|p| p.pr_id == job.pr_id) {
                        pr.revision = pr.revision.saturating_add(1).max(1);
                        pr.head_commit = new_head;
                        pr.changed_files = files;
                        pr.diff_stat = stat;
                        pr.updated_at = Local::now().timestamp();
                        store_pr_diff(&storage, &run.run_id, pr, diff);
                    }
                    push_board_entry(run, "system", BoardEntryKind::Warning, board_msg);
                }
                let _ = self.save_orchestration_store();
                Err(err_msg)
            }
            ApOut::Merged {
                merged_head,
                updated_wt,
            } => {
                if let Some(ref wsid) = job.worker_sid_opt {
                    self.close_session(wsid);
                }
                let task = match job.workspace_mode {
                    WsMode::SharedWorktree => updated_wt.map_or(CleanTask::None, |wt| {
                        self.apply_updated_worktree_record((*wt).clone(), false);
                        CleanTask::RemoveWorktree { wt }
                    }),
                    WsMode::InheritReadOnly => {
                        job.ro_snap_path.clone().map_or(CleanTask::None, |ro_path| {
                            CleanTask::RemoveReadOnlySnapshot {
                                repo_root: job.repo_root.clone(),
                                ro_path,
                            }
                        })
                    }
                };
                Ok((merged_head, task))
            }
        }
    }

    pub fn finalize_pr_approve_cleanup(
        &mut self,
        run_id: &str,
        pr_id: &str,
        comment: &str,
        merged_head: String,
        wt_id_opt: Option<&str>,
        cleanup_result: Result<(), String>,
    ) -> Result<serde_json::Value, String> {
        self.in_flight_pr_approves.lock().remove(pr_id);
        let warn = match cleanup_result {
            Ok(()) => {
                if let Some(wid) = wt_id_opt {
                    self.worktree_store
                        .worktrees
                        .retain(|w| w.worktree_id != wid);
                    self.save_worktree_store();
                }
                None
            }
            Err(err) => {
                if wt_id_opt.is_some() {
                    self.save_worktree_store();
                }
                Some(err)
            }
        };
        let run = self.run_mut(run_id)?;
        if let Some(ref w) = warn {
            let msg = format!("PR {pr_id} 已合入，但副本安全清理待重试（现场已保留）：{w}");
            push_board_entry(run, "system", BoardEntryKind::Warning, msg);
        }
        let (_, pr) = record_pr_review_comment(run, pr_id, "approve", comment)?;
        self.save_orchestration_store()?;
        Ok(json!({ "pr": pr, "merged_head": merged_head, "cleanup_warning": warn }))
    }

    fn finalize_submit_local_pr(
        &mut self,
        run_id: &str,
        step_id: &str,
        summary: &str,
        verification_passed: bool,
        branch_name: String,
        evidence: (String, Vec<String>, String, String),
    ) -> Result<serde_json::Value, String> {
        let (head, files, stat, diff) = evidence;
        let storage = Arc::clone(&self.storage);
        let pr = self.save_runs_or_rollback(|this| {
            let run = this.run_mut(run_id)?;
            let mut pr = upsert_local_pr(
                run,
                step_id,
                summary,
                verification_passed,
                head,
                branch_name,
                files,
                stat,
                String::new(),
            )?;
            if let Some(p) = run.prs.iter_mut().find(|p| p.pr_id == pr.pr_id) {
                store_pr_diff(&storage, run_id, p, diff);
                pr = p.clone();
            }
            Ok(pr)
        })?;
        Ok(json!({ "pr": pr }))
    }

    pub(crate) fn cleanup_aborted_prepared_spawn_workspace(
        repo_root_opt: Option<String>,
        prepared: PreparedSpawnWorkspace,
    ) {
        let spawn = |f: Box<dyn FnOnce() + Send>| {
            let _ = std::thread::Builder::new()
                .name("snaildock-ctl-spawn-rollback".into())
                .spawn(f);
        };
        match prepared {
            PreparedSpawnWorkspace::SharedWorktree {
                new_record: Some(mut wt),
                ..
            } => {
                spawn(Box::new(move || {
                    let _ = remove_managed_worktree_forced(&mut wt, true);
                }));
            }
            PreparedSpawnWorkspace::ReadOnlySnapshot { ro_path } => {
                if let Some(rr) = repo_root_opt {
                    spawn(Box::new(move || {
                        let _ =
                            remove_readonly_snapshot_worktree(Path::new(&rr), Path::new(&ro_path));
                    }));
                }
            }
            _ => {}
        }
    }

    fn finish_pr_clean(
        &mut self,
        job: &PrApproveBgJob,
        mh: String,
        wid: Option<&str>,
        res: Result<(), String>,
    ) -> Result<serde_json::Value, String> {
        self.finalize_pr_approve_cleanup(&job.run_id, &job.pr_id, &job.comment, mh, wid, res)
    }

    fn check_spawn_guards(
        &self,
        run_id: &str,
        step_id: &str,
        depth: u32,
        in_flight: usize,
    ) -> Result<(OrchestrationRun, OrchestrationStep), String> {
        let live = self.live_orchestration_session_ids();
        self.run(run_id).and_then(|r| {
            let s = evaluate_spawn_guards_with_live_sessions_and_inflight(
                r,
                step_id,
                depth,
                Some(&live),
                in_flight,
            )?;
            Ok((r.clone(), s.clone()))
        })
    }

    fn finalize_spawn_orchestration_step(
        &mut self,
        run_id: &str,
        step_id: &str,
        caller_depth: u32,
        pending_sid: String,
        is_rework: bool,
        prepared: PrepWs,
    ) -> Result<serde_json::Value, String> {
        self.reconcile_orchestration_worker_lifecycle();
        let rb_root = self.run(run_id).ok().map(|r| r.repo_root.clone());
        let (run_s, step_s) = match self.check_spawn_guards(run_id, step_id, caller_depth, 0) {
            Ok(p) => p,
            Err(e) => {
                Self::cleanup_aborted_prepared_spawn_workspace(rb_root, prepared);
                return Err(e);
            }
        };
        let mut envs = vec![
            ("SNAILDOCK_ORCH_RUN_ID".into(), run_s.run_id.clone()),
            ("SNAILDOCK_ORCH_STEP_ID".into(), step_s.step_id.clone()),
        ];
        let (cwd, wt_id, wr_ov, ro_snap) = match prepared {
            PrepWs::SharedWorktree {
                new_record,
                wt_id,
                wt_path,
                alias,
                cargo_dir,
            } => {
                push_wt_envs(&mut envs, &wt_id, &alias, cargo_dir.as_deref());
                if let Some(wt) = new_record {
                    self.worktree_store.worktrees.push(*wt);
                }
                self.save_worktree_store();
                (wt_path.clone(), Some(wt_id), Some(wt_path), None)
            }
            PrepWs::ReadOnlySnapshot { ro_path } => {
                envs.push(("SNAILDOCK_ORCH_READ_ONLY".into(), "1".into()));
                envs.push(("SNAILDOCK_READONLY_SNAPSHOT".into(), ro_path.clone()));
                (ro_path.clone(), None, Some(ro_path.clone()), Some(ro_path))
            }
        };
        let prompt = if is_rework {
            build_worker_rework_recovery_prompt(&run_s, &step_s)
        } else {
            build_worker_task_prompt(&run_s, &step_s)
        };
        let ro_repo =
            (step_s.workspace_mode == WsMode::InheritReadOnly).then(|| run_s.repo_root.clone());
        let opts = RestoreSpawnOptions {
            existing_session_id: Some(pending_sid),
            initial_cwd: Some(cwd),
            initial_prompt: Some(prompt),
            worktree_id: wt_id.clone(),
            work_root_override: wr_ov,
            readonly_repo_root: ro_repo,
            ctl_role_worker: Some((run_s.run_id.clone(), step_s.step_id.clone())),
            extra_envs: envs,
            ..Default::default()
        };
        let title = format!("⚙ [{}] {}", step_s.step_id, step_s.title);
        let badge = format!("Worker · {}", step_s.step_id);
        let sid = self
            .spawn_ctl_sess(
                &run_s.repo_root,
                step_s.final_agent,
                step_s.final_account_id.clone(),
                title,
                badge,
                false,
                opts,
            )
            .map_err(|e| format!("启动 Worker 会话失败：{e}"))?;
        if let Some(sess) = self.sessions.iter_mut().find(|s| s.id == sid) {
            sess.parent_session_id = Some(run_s.lead_session_id);
        }
        if let Ok(run) = self.run_mut(run_id) {
            if let Some(st) = run.steps.iter_mut().find(|s| s.step_id == step_id) {
                st.worker_session_id = Some(sid.clone());
                st.worktree_id = wt_id.clone();
                st.readonly_snapshot_path = ro_snap;
                st.state = StepSt::Running;
            }
            let (t, a) = (&step_s.title, step_s.final_agent.display_name());
            push_board_entry(
                run,
                "lead",
                BoardEntryKind::Status,
                format!("已派发步骤 {step_id} ({t}) 至 {a}"),
            );
        }
        self.save_orchestration_store()?;
        self.persist_workspace();
        let ak = step_s.final_agent.id();
        Ok(
            json!({ "run_id": run_id, "step_id": step_id, "worker_session_id": sid, "worktree_id": wt_id, "agent_kind": ak }),
        )
    }

    fn drain_completed_ctl_bg_ops(&mut self) -> bool {
        let completed = std::mem::take(&mut *self.completed_ctl_bg_ops.lock());
        if completed.is_empty() {
            return false;
        }
        self.pull_from_hub_if_newer();
        for op in completed {
            match op {
                BgOp::PrSubmitReady {
                    run_id,
                    step_id,
                    summary,
                    verification_passed,
                    branch_name,
                    evidence_result,
                    reply_tx,
                } => {
                    let r = evidence_result.and_then(|ev| {
                        self.finalize_submit_local_pr(
                            &run_id,
                            &step_id,
                            &summary,
                            verification_passed,
                            branch_name,
                            ev,
                        )
                    });
                    send_res(&reply_tx, r);
                }
                BgOp::SpawnWorkspaceReady {
                    run_id,
                    step_id,
                    caller_depth,
                    pending_sid,
                    is_rework_recovery,
                    workspace_result,
                    reply_tx,
                } => {
                    self.in_flight_ctl_spawns
                        .lock()
                        .remove(&(run_id.clone(), step_id.clone()));
                    let r = workspace_result.and_then(|p| {
                        self.finalize_spawn_orchestration_step(
                            &run_id,
                            &step_id,
                            caller_depth,
                            pending_sid,
                            is_rework_recovery,
                            p,
                        )
                    });
                    send_res(&reply_tx, r);
                }
                BgOp::PrApproveGitReady {
                    job,
                    outcome,
                    reply_tx,
                } => match self.apply_pr_approve_git_result(&job, outcome) {
                    Err(e) => send_err(&reply_tx, e),
                    Ok((mh, CleanTask::None)) => {
                        let r = self.finish_pr_clean(&job, mh, None, Ok(()));
                        send_res(&reply_tx, r);
                    }
                    Ok((mh, task)) => {
                        let wt_id = cleanup_task_wt_id(&task);
                        let (rid, pid, cmt, mhc, wid) = (
                            job.run_id.clone(),
                            job.pr_id.clone(),
                            job.comment.clone(),
                            mh.clone(),
                            wt_id.clone(),
                        );
                        if let Err((tx, err)) =
                            self.spawn_ctl_bg_job("snaildock-ctl-pr-clean", reply_tx, move |tx| {
                                let cleanup_result = catch_bg(
                                    move || run_pr_approve_cleanup_bg(task),
                                    || Err("后台副本清理线程异常中止".into()),
                                );
                                BgOp::PrApproveCleanupDone {
                                    run_id: rid,
                                    pr_id: pid,
                                    comment: cmt,
                                    merged_head: mhc,
                                    wt_id_opt: wid,
                                    cleanup_result,
                                    reply_tx: tx,
                                }
                            })
                        {
                            let r = self.finish_pr_clean(
                                &job,
                                mh,
                                wt_id.as_deref(),
                                Err(format!("启动后台清理线程失败：{err}")),
                            );
                            send_res(&tx, r);
                        }
                    }
                },
                BgOp::PrApproveCleanupDone {
                    run_id,
                    pr_id,
                    comment,
                    merged_head,
                    wt_id_opt,
                    cleanup_result,
                    reply_tx,
                } => {
                    let r = self.finalize_pr_approve_cleanup(
                        &run_id,
                        &pr_id,
                        &comment,
                        merged_head,
                        wt_id_opt.as_deref(),
                        cleanup_result,
                    );
                    send_res(&reply_tx, r);
                }
                BgOp::FinishCleanupDone {
                    run_id,
                    cleaned_wt_ids,
                    reply_tx,
                } => {
                    if !cleaned_wt_ids.is_empty() {
                        self.worktree_store
                            .worktrees
                            .retain(|w| !cleaned_wt_ids.contains(&w.worktree_id));
                    }
                    self.save_worktree_store();
                    let _ = reply_tx.send(CtlResponse::success(self.finish_json(&run_id)));
                }
            }
        }
        true
    }

    fn handle_ctl_spawn(
        &mut self,
        run_id: String,
        step_id: String,
        depth: u32,
        tx: Sender<CtlResponse>,
    ) -> bool {
        self.reconcile_orchestration_worker_lifecycle();
        let key = (run_id.clone(), step_id.clone());
        let dup_msg = || format!("步骤 {step_id} 正在后台准备工作区，请勿重复派发");
        let (dup, in_flight) = {
            let s = self.in_flight_ctl_spawns.lock();
            (
                s.contains(&key),
                s.iter().filter(|(r, _)| r == &run_id).count(),
            )
        };
        if dup {
            send_err(&tx, dup_msg());
            return false;
        }
        let (run_s, step_s) = match self.check_spawn_guards(&run_id, &step_id, depth, in_flight) {
            Ok(p) => p,
            Err(e) => {
                send_err(&tx, e);
                return false;
            }
        };
        let is_rework = step_s.state == StepSt::ChangesRequested;
        let pending_sid = format!("sess_{}", Uuid::new_v4().simple());
        let reused = is_rework
            .then(|| match step_s.workspace_mode {
                WsMode::SharedWorktree => step_s.worktree_id.as_deref().and_then(|wid| {
                    let w =
                        self.worktree_store.worktrees.iter_mut().find(|w| {
                            w.worktree_id == wid && Path::new(&w.worktree_path).is_dir()
                        })?;
                    w.add_member(&pending_sid);
                    Some(mk_shared_wt(w, false))
                }),
                WsMode::InheritReadOnly => step_s
                    .readonly_snapshot_path
                    .as_deref()
                    .filter(|p| Path::new(p).is_dir())
                    .map(|p| PrepWs::ReadOnlySnapshot { ro_path: p.into() }),
            })
            .flatten();
        if let Some(prepared) = reused {
            let r = self.finalize_spawn_orchestration_step(
                &run_id,
                &step_id,
                depth,
                pending_sid,
                is_rework,
                prepared,
            );
            send_res(&tx, r);
            return true;
        }
        if !self.in_flight_ctl_spawns.lock().insert(key.clone()) {
            send_err(&tx, dup_msg());
            return false;
        }
        let (data_dir, wm) = (self.storage.data_dir().to_path_buf(), step_s.workspace_mode);
        if let Err((tx, err)) = self.spawn_ctl_bg_job("snaildock-ctl-spawn", tx, move |tx| {
            let workspace_result = catch_bg(
                || {
                    let rp = Path::new(&run_s.repo_root);
                    if wm == WsMode::SharedWorktree {
                        let slug = format!("orch-{step_id}");
                        create_managed_worktree(
                            &data_dir,
                            rp,
                            &slug,
                            Some(&run_s.base_branch),
                            &pending_sid,
                        )
                        .map(|wt| mk_shared_wt(&wt, true))
                    } else {
                        create_readonly_snapshot_worktree(&data_dir, rp, &run_s.base_head, &step_id)
                            .map(|p| PrepWs::ReadOnlySnapshot {
                                ro_path: p.to_string_lossy().into_owned(),
                            })
                    }
                },
                || Err("后台准备工作区线程异常中止".into()),
            );
            BgOp::SpawnWorkspaceReady {
                run_id,
                step_id,
                caller_depth: depth,
                pending_sid,
                is_rework_recovery: is_rework,
                workspace_result,
                reply_tx: tx,
            }
        }) {
            self.in_flight_ctl_spawns.lock().remove(&key);
            send_err(&tx, format!("启动后台工作区准备线程失败：{err}"));
        }
        false
    }

    pub fn poll_ctl_requests(&mut self) -> bool {
        let mut changed = self.drain_completed_ctl_bg_ops();
        let mut envelopes = std::mem::take(&mut *self.incoming_ctl.lock());
        if !crate::cored_client::is_tier2_shadow_readonly() {
            if let Some(cored) = crate::cored_client::active_cored_client() {
                if let Ok(deliveries) = cored.poll_ctl_requests() {
                    for d in deliveries {
                        let role = if d.caller.role == "worker" {
                            crate::CtlRole::Worker
                        } else {
                            crate::CtlRole::Lead
                        };
                        let trusted_identity = TrustedCtlIdentity {
                            session_id: d.caller.session_id,
                            role,
                            depth: d.caller.depth,
                            run_id: d.caller.run_id,
                            step_id: d.caller.step_id,
                        };
                        let (tx, rx) = std::sync::mpsc::channel();
                        let cored_reply = Arc::clone(&cored);
                        let delivery_id = d.delivery_id;
                        let _ = std::thread::Builder::new()
                            .name("snaildock-cored-ctl-reply".into())
                            .spawn(move || {
                                if let Ok(resp) = rx.recv() {
                                    let _ = cored_reply.reply_ctl_request(delivery_id, resp);
                                }
                            });
                        envelopes.push(crate::IncomingCtlEnvelope {
                            request: d.request,
                            trusted_identity,
                            reply_tx: tx,
                        });
                    }
                }
            }
        }
        if envelopes.is_empty() {
            return changed;
        }
        self.pull_from_hub_if_newer();
        for env in envelopes {
            let (req, tx) = (env.request, env.reply_tx);
            let id = match self.revalidate_ctl_envelope_identity(&req, &env.trusted_identity) {
                Ok(i) => i,
                Err(e) => {
                    send_err(&tx, e);
                    continue;
                }
            };
            let caller = TrustedCtlCaller::Session(id.clone());
            if let Err(e) = authorize_ctl_command(&caller, &req.command, &self.orchestration_store)
            {
                send_err(&tx, e);
                continue;
            }
            match req.command {
                CtlCommand::Context => {
                    let _ = tx.send(self.handle_ctl_context(Some(&id.session_id)));
                }
                CtlCommand::PlanSubmit { plan } => {
                    if self
                        .pending_plan_approvals
                        .lock()
                        .iter()
                        .any(|p| p.run.lead_session_id == id.session_id)
                    {
                        send_err(
                            &tx,
                            "该主控会话已有待审批的编排计划，请等待用户确认或取消后再提交新计划",
                        );
                        continue;
                    }
                    let repo = self.session_repo_path(Some(&id.session_id));
                    let (root, br, head) = Self::resolve_repo_branch_head_fast(&repo);
                    match build_pending_orchestration_run(id.session_id, root, br, head, &plan) {
                        Ok(run) => {
                            self.pending_plan_approvals
                                .lock()
                                .push_back(PendingPlanApproval {
                                    run,
                                    revision: 1,
                                    reply_tx: Some(tx),
                                });
                            self.notify_approval_queue_changed();
                            changed = true;
                        }
                        Err(e) => send_err(&tx, e),
                    }
                }
                CtlCommand::Spawn { run_id, step_id } => {
                    changed |= self.handle_ctl_spawn(run_id, step_id, id.depth, tx);
                }
                CtlCommand::PrSubmit {
                    run_id,
                    step_id,
                    summary,
                    verification_passed,
                } => {
                    let (bh, wm, dir, br_opt) =
                        match self.prepare_submit_local_pr_target(&run_id, &step_id) {
                            Ok(t) => t,
                            Err(e) => {
                                send_err(&tx, e);
                                continue;
                            }
                        };
                    if let Err((tx, err)) =
                        self.spawn_ctl_bg_job("snaildock-ctl-pr-submit", tx, move |tx| {
                            let (branch_name, evidence_result) = catch_bg(
                                || collect_pr_evidence(wm, &dir, &bh, br_opt),
                                || {
                                    (
                                        "main".into(),
                                        Err("后台采集 PR Git 证据线程异常中止".into()),
                                    )
                                },
                            );
                            BgOp::PrSubmitReady {
                                run_id,
                                step_id,
                                summary,
                                verification_passed,
                                branch_name,
                                evidence_result,
                                reply_tx: tx,
                            }
                        })
                    {
                        send_err(&tx, format!("启动后台 PR 提交线程失败：{err}"));
                    }
                }
                CtlCommand::PrReview {
                    pr_id,
                    decision,
                    comment,
                    strategy,
                    expected_head_commit,
                    expected_revision,
                } if decision.trim().eq_ignore_ascii_case("approve") => {
                    match self.prepare_pr_approve_job(
                        &pr_id,
                        &comment,
                        strategy,
                        expected_head_commit.as_deref(),
                        expected_revision,
                        Vec::new(),
                    ) {
                        Err(e) => send_err(&tx, e),
                        Ok(job) => {
                            let pid = job.pr_id.clone();
                            if let Err((tx, err)) =
                                self.spawn_ctl_bg_job("snaildock-ctl-pr-approve", tx, move |tx| {
                                    let outcome = catch_bg(
                                        || execute_pr_approve_git_bg(&job),
                                        || ApOut::Failed("后台本地合入线程异常中止".into()),
                                    );
                                    BgOp::PrApproveGitReady {
                                        job: Box::new(job),
                                        outcome,
                                        reply_tx: tx,
                                    }
                                })
                            {
                                self.in_flight_pr_approves.lock().remove(&pid);
                                send_err(&tx, format!("启动后台 PR 审批合入线程失败：{err}"));
                            }
                        }
                    }
                }
                CtlCommand::Finish { run_id, summary } => {
                    let (rr, snaps, wts) =
                        match self.begin_finish_orchestration_run(&run_id, &summary) {
                            Ok(t) => t,
                            Err(e) => {
                                send_err(&tx, e);
                                continue;
                            }
                        };
                    changed = true;
                    if snaps.is_empty() && wts.is_empty() {
                        let _ = tx.send(CtlResponse::success(self.finish_json(&run_id)));
                    } else {
                        let rid_e = run_id.clone();
                        if let Err((tx, _)) =
                            self.spawn_ctl_bg_job("snaildock-ctl-finish", tx, move |tx| {
                                let cleaned_wt_ids =
                                    catch_bg(move || run_finish_cleanup(&rr, snaps, wts), Vec::new);
                                BgOp::FinishCleanupDone {
                                    run_id,
                                    cleaned_wt_ids,
                                    reply_tx: tx,
                                }
                            })
                        {
                            let _ = tx.send(CtlResponse::success(self.finish_json(&rid_e)));
                        }
                    }
                }
                other => {
                    let _ = tx.send(self.dispatch_ctl_runtime_command(other, &caller));
                    changed = true;
                }
            }
        }
        changed
    }

    pub(crate) fn mirror_session_input_guard_to_hub(
        session_id: &str,
        input_line_buf: &str,
        ime_composing: bool,
    ) {
        update_session_input_guard_fast(session_id, input_line_buf, ime_composing, None);
    }

    pub fn deliver_worker_instruction_guarded(
        &mut self,
        worker_sid: &str,
        message: &str,
        defer_if_busy: bool,
    ) -> WorkerDeliveryOutcome {
        let (clean, hub_active) = (message.trim(), is_session_input_active_fast(worker_sid));
        let Some(s) = self.sessions.iter_mut().find(|s| s.id == worker_sid) else {
            return Deliv::Unavailable {
                reason: "目标 Worker 会话已关闭".into(),
            };
        };
        let defer = |s: &mut ManagedSession, reason: String| {
            if defer_if_busy {
                s.pending_orchestration_messages.push_back(clean.into());
            }
            Deliv::Deferred { reason }
        };
        if s.is_user_input_active() || hub_active {
            return defer(
                s,
                "user_active: 用户正在该 Worker 终端输入中，请稍后重试".into(),
            );
        }
        if is_busy_for_delivery(&s.state) {
            let r = format!(
                "worker_busy: Worker 当前处于 {:?}，已等待其进入待命态后再投递",
                s.state
            );
            return defer(s, r);
        }
        let Some(pty) = s.live_pty().cloned() else {
            return Deliv::Unavailable {
                reason: "目标 Worker 会话当前处于休眠态（无活跃 PTY）".into(),
            };
        };
        if pty.is_exited() {
            return Deliv::Unavailable {
                reason: "目标 Worker 进程已退出".into(),
            };
        }
        if !s.pending_orchestration_messages.is_empty() {
            return defer(
                s,
                "queued_pending: 已有待投递的编排指令排队中，已按序排队".into(),
            );
        }
        pty.paste_text(clean);
        pty.write_input(b"\r");
        crate::session::update_session_input_guard_fast(
            &s.id,
            "",
            false,
            Some(chrono::Local::now().timestamp()),
        );
        Deliv::Delivered
    }

    pub fn flush_pending_orchestration_messages(&mut self) -> bool {
        let mut flushed = false;
        for s in &mut self.sessions {
            if s.pending_orchestration_messages.is_empty()
                || s.is_user_input_active()
                || is_session_input_active_fast(&s.id)
                || is_busy_for_delivery(&s.state)
            {
                continue;
            }
            let Some(pty) = s.live_pty().cloned() else {
                continue;
            };
            if pty.is_exited() {
                s.pending_orchestration_messages.clear();
                continue;
            }
            if let Some(msg) = s.pending_orchestration_messages.pop_front() {
                pty.paste_text(&msg);
                pty.write_input(b"\r");
                crate::session::update_session_input_guard_fast(
                    &s.id,
                    "",
                    false,
                    Some(chrono::Local::now().timestamp()),
                );
                flushed = true;
            }
        }
        flushed
    }

    pub fn send_to_orchestration_worker(
        &mut self,
        run_id: &str,
        step_id: &str,
        message: &str,
    ) -> Result<serde_json::Value, String> {
        let wsid = self
            .run(run_id)
            .ok()
            .and_then(|r| r.steps.iter().find(|s| s.step_id == step_id))
            .and_then(|s| s.worker_session_id.clone())
            .ok_or_else(|| format!("步骤 {step_id} 尚未关联活跃 Worker 会话"))?;
        let clean = message.trim();
        match self.deliver_worker_instruction_guarded(&wsid, clean, false) {
            WorkerDeliveryOutcome::Delivered => {}
            WorkerDeliveryOutcome::Deferred { reason }
            | WorkerDeliveryOutcome::Unavailable { reason } => return Err(reason),
        }
        self.save_runs_or_rollback(|this| {
            if let Ok(run) = this.run_mut(run_id) {
                push_board_entry(
                    run,
                    "lead",
                    BoardEntryKind::Note,
                    format!("向 {step_id} 发送指令：{clean}"),
                );
            }
            Ok(())
        })?;
        Ok(json!({ "sent": true, "worker_session_id": wsid }))
    }

    fn prepare_submit_local_pr_target(
        &self,
        run_id: &str,
        step_id: &str,
    ) -> Result<(String, WsMode, PathBuf, Option<String>), String> {
        let run = self.run(run_id)?;
        let st = run
            .steps
            .iter()
            .find(|s| s.step_id == step_id)
            .ok_or_else(|| format!("未找到步骤 {step_id}"))?;
        let (work_dir, br_opt) = if st.workspace_mode == WsMode::SharedWorktree {
            let wid = st.worktree_id.as_deref().ok_or_else(|| {
                format!("步骤 {step_id} 为隔离 Worktree 模式但缺少 Worktree 记录")
            })?;
            let wt = self
                .worktree_by_id(wid)
                .ok_or_else(|| format!("未找到步骤 {step_id} 关联的 Worktree 记录 {wid}"))?;
            (
                PathBuf::from(&wt.worktree_path),
                Some(wt.branch_name.clone()),
            )
        } else {
            (PathBuf::from(&run.repo_root), None)
        };
        Ok((run.base_head.clone(), st.workspace_mode, work_dir, br_opt))
    }

    #[cfg(test)]
    pub fn submit_local_pr(
        &mut self,
        run_id: &str,
        step_id: &str,
        summary: &str,
        verification_passed: bool,
    ) -> Result<serde_json::Value, String> {
        let (bh, wm, dir, br_opt) = self.prepare_submit_local_pr_target(run_id, step_id)?;
        let (br, ev) = collect_pr_evidence(wm, &dir, &bh, br_opt);
        self.finalize_submit_local_pr(run_id, step_id, summary, verification_passed, br, ev?)
    }

    pub(crate) fn format_hard_merge_blockers_inner(
        blockers: &[WorktreeMergeBlocker],
    ) -> Option<String> {
        let msgs: Vec<String> = blockers
            .iter()
            .filter_map(|b| match b {
                WorktreeMergeBlocker::MainRepoDirty { dirty_count: n } => {
                    Some(format!("主仓库存在 {n} 处未提交改动"))
                }
                WorktreeMergeBlocker::WorktreeDirty { dirty_count: n } => {
                    Some(format!("Worktree 存在 {n} 处未提交改动"))
                }
                WorktreeMergeBlocker::RunningCompanionSession { title, .. } => {
                    Some(format!("存在运行中会话 `{title}`"))
                }
                WorktreeMergeBlocker::ActiveListeningPorts { ports, .. } => {
                    Some(format!("存在活跃监听端口 {ports:?}"))
                }
                WorktreeMergeBlocker::UnsavedMarkdownDraft { path } => {
                    Some(format!("存在未保存草稿 `{path}`"))
                }
                WorktreeMergeBlocker::TargetBranchDiverged { .. } => None,
            })
            .collect();
        (!msgs.is_empty()).then(|| msgs.join("；"))
    }

    pub fn review_local_pr(
        &mut self,
        pr_id: &str,
        decision: &str,
        comment: &str,
        strategy: Option<WorktreeMergeMode>,
        expected_head_commit: Option<&str>,
        expected_revision: Option<u64>,
    ) -> Result<serde_json::Value, String> {
        self.review_local_pr_with_drafts(
            pr_id,
            decision,
            comment,
            strategy,
            expected_head_commit,
            expected_revision,
            Vec::new(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn review_local_pr_with_drafts(
        &mut self,
        pr_id: &str,
        decision: &str,
        comment: &str,
        strategy: Option<WorktreeMergeMode>,
        expected_head_commit: Option<&str>,
        expected_revision: Option<u64>,
        unsaved_drafts: Vec<String>,
    ) -> Result<serde_json::Value, String> {
        let norm = decision.trim().to_ascii_lowercase();
        if norm == "approve" {
            let job = self.prepare_pr_approve_job(
                pr_id,
                comment,
                strategy,
                expected_head_commit,
                expected_revision,
                unsaved_drafts,
            )?;
            let (mh, task) =
                self.apply_pr_approve_git_result(&job, execute_pr_approve_git_bg(&job))?;
            let wid = cleanup_task_wt_id(&task);
            let res = run_pr_approve_cleanup_bg(task);
            return self.finish_pr_clean(&job, mh, wid.as_deref(), res);
        }
        ensure!(
            !self.in_flight_pr_approves.lock().contains(pr_id),
            "本地 PR {pr_id} 正在后台执行合入审批，暂不允许并发评审"
        );
        let (run_id, step_id, worker_sid) = {
            let (r, pr, st) = self.find_open_pr_for_review(
                pr_id,
                expected_head_commit,
                expected_revision,
                false,
            )?;
            (
                r.run_id.clone(),
                pr.step_id.clone(),
                st.worker_session_id.clone(),
            )
        };
        ensure!(
            norm == "request_changes",
            "无效评审决定 `{decision}`（仅支持 approve 或 request_changes）"
        );
        let (_, pr) =
            record_pr_review_comment(self.run_mut(&run_id)?, pr_id, "request_changes", comment)?;
        self.save_orchestration_store()?;
        let c_line = comment.replace('\n', " ");
        let fb = format!(
            "[主控评审要求修改 · PR {pr_id}] {c_line} | 修正并重新验证后请再次运行 `\"$SNAILDOCK_HOOK_BIN\" ctl pr submit --run {run_id} --step {step_id} --summary \"<修复说明>\" --verification-passed true`"
        );
        let outcome = match worker_sid.as_deref() {
            Some(wsid) => self.deliver_worker_instruction_guarded(wsid, &fb, true),
            None => Deliv::Unavailable {
                reason: "步骤未关联活跃 Worker 会话".into(),
            },
        };
        let (disp, status, note, rec) = match outcome {
            Deliv::Delivered => (true, "delivered", None, false),
            Deliv::Deferred { reason } => (false, "deferred", Some(reason), false),
            Deliv::Unavailable { reason } => (false, "unavailable", Some(reason), true),
        };
        let cmd = rec.then(|| format!("ctl spawn --run {run_id} --step {step_id}"));
        Ok(json!({
            "pr": pr, "rework_dispatched": disp, "rework_delivery": status,
            "rework_delivery_note": note, "rework_recovery_available": rec, "rework_recovery_command": cmd,
        }))
    }

    fn begin_finish_orchestration_run(
        &mut self,
        run_id: &str,
        summary: &str,
    ) -> Result<(String, Vec<String>, Vec<SessionWorktreeRecord>), String> {
        let (rr, wsids, wt_ids, ro_snaps) = {
            let run = self.run(run_id)?;
            validate_finish_orchestration(run)?;
            (
                run.repo_root.clone(),
                run.steps
                    .iter()
                    .filter_map(|s| s.worker_session_id.clone())
                    .collect::<Vec<_>>(),
                run.steps
                    .iter()
                    .filter_map(|s| s.worktree_id.clone())
                    .collect::<Vec<_>>(),
                run.steps
                    .iter()
                    .filter_map(|s| s.readonly_snapshot_path.clone())
                    .collect::<Vec<_>>(),
            )
        };
        self.save_runs_or_rollback(|this| {
            if let Ok(run) = this.run_mut(run_id) {
                run.state = RunSt::Finished;
                run.finish_summary = Some(summary.into());
                run.updated_at = Local::now().timestamp();
                push_board_entry(
                    run,
                    "lead",
                    BoardEntryKind::Status,
                    format!("编排归档完成：{summary}"),
                );
            }
            Ok(())
        })?;
        for wsid in wsids {
            self.close_session(&wsid);
        }
        let merged_wts = wt_ids
            .iter()
            .filter_map(|wid| {
                self.worktree_by_id(wid)
                    .filter(|w| matches!(w.state, WtSt::Merged { .. }))
                    .cloned()
            })
            .collect();
        Ok((rr, ro_snaps, merged_wts))
    }

    #[cfg(test)]
    pub fn finish_orchestration_run(
        &mut self,
        run_id: &str,
        summary: &str,
    ) -> Result<serde_json::Value, String> {
        let (rr, snaps, wts) = self.begin_finish_orchestration_run(run_id, summary)?;
        let cleaned = run_finish_cleanup(&rr, snaps, wts);
        if !cleaned.is_empty() {
            self.worktree_store
                .worktrees
                .retain(|w| !cleaned.contains(&w.worktree_id));
            self.save_worktree_store();
        }
        Ok(self.finish_json(run_id))
    }

    fn dispatch_ctl_runtime_command(
        &mut self,
        cmd: CtlCommand,
        caller: &TrustedCtlCaller,
    ) -> CtlResponse {
        match cmd {
            CtlCommand::PrReview {
                pr_id,
                decision,
                comment,
                strategy,
                expected_head_commit,
                expected_revision,
            } => ctl_res(self.review_local_pr(
                &pr_id,
                &decision,
                &comment,
                strategy,
                expected_head_commit.as_deref(),
                expected_revision,
            )),
            CtlCommand::Send {
                run_id,
                step_id,
                message,
            } => ctl_res(self.send_to_orchestration_worker(&run_id, &step_id, &message)),
            CtlCommand::Status { run_id: Some(rid) } => {
                ctl_res(self.run(&rid).map(|r| json!({ "run": r })))
            }
            CtlCommand::Status { run_id: None } => CtlResponse::success(
                json!({ "runs": visible_runs_for_caller(caller, &self.orchestration_store) }),
            ),
            CtlCommand::Board {
                run_id, post: None, ..
            } => ctl_res(
                self.run(&run_id)
                    .map(|r| json!({ "entries": r.board_entries })),
            ),
            CtlCommand::Board {
                run_id,
                post: Some(msg),
                kind,
            } => ctl_res(self.save_runs_or_rollback(|this| {
                let run = this.run_mut(&run_id)?;
                push_board_entry(
                    run,
                    caller.board_author(),
                    kind.unwrap_or(BoardEntryKind::Note),
                    msg,
                );
                Ok(json!({ "entries": run.board_entries.clone() }))
            })),
            _ => CtlResponse::err("控制命令尚未就绪"),
        }
    }
}
