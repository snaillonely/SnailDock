use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use chrono::Utc;
use snaildock_domain::{
    build_ctl_guide_json, validate_dispatch_plan, AgentKind, BoardEntry, BoardEntryKind,
    CtlCommand, CtlRequest, CtlResponse, LocalPr, LocalPrReviewComment, LocalPrState,
    OrchestrationRun, OrchestrationRunState, OrchestrationStep, OrchestrationStepState,
    OrchestrationStoreFile, OrchestrationWorkspaceMode, WaitMode, HARD_MAX_CONCURRENT_WORKERS,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use LocalPrState as PrSt;
use OrchestrationRunState as RunSt;
use OrchestrationStepState as StepSt;
use OrchestrationWorkspaceMode as WsMode;

macro_rules! ensure {
    ($cond:expr, $($arg:tt)*) => {
        if !$cond {
            return Err(format!($($arg)*));
        }
    };
}

fn uid(n: usize) -> String {
    Uuid::new_v4().simple().to_string()[..n].into()
}

fn step_done(s: StepSt) -> bool {
    matches!(
        s,
        StepSt::Merged | StepSt::Completed | StepSt::Failed | StepSt::Disabled
    )
}

fn find_run<'a>(
    store: &'a OrchestrationStoreFile,
    rid: &str,
) -> Result<&'a OrchestrationRun, String> {
    store
        .runs
        .iter()
        .find(|r| r.run_id == rid)
        .ok_or_else(|| format!("未找到编排运行 {rid}"))
}

fn find_step<'a>(run: &'a OrchestrationRun, sid: &str) -> Result<&'a OrchestrationStep, String> {
    run.steps
        .iter()
        .find(|s| s.step_id == sid)
        .ok_or_else(|| format!("未找到步骤 {sid}"))
}

struct WaitHubInner {
    run_revisions: HashMap<String, u64>,
    store: Arc<OrchestrationStoreFile>,
    handoff_draining: bool,
}

/// Zero-polling Condvar wait hub with per-run revision isolation (`P2-02`).
pub struct OrchestrationWaitHub {
    state: Mutex<WaitHubInner>,
    cv: Condvar,
}

impl Default for OrchestrationWaitHub {
    fn default() -> Self {
        Self::new(OrchestrationStoreFile::default())
    }
}

impl OrchestrationWaitHub {
    pub fn new(initial: OrchestrationStoreFile) -> Self {
        let run_revisions = initial.runs.iter().map(|r| (r.run_id.clone(), 0)).collect();
        let inner = WaitHubInner {
            run_revisions,
            store: Arc::new(initial),
            handoff_draining: false,
        };
        Self {
            state: Mutex::new(inner),
            cv: Condvar::new(),
        }
    }

    #[cfg(test)]
    pub fn publish(&self, store: &OrchestrationStoreFile) {
        self.publish_shared(Arc::new(store.clone()));
    }

    pub fn publish_shared(&self, store: Arc<OrchestrationStoreFile>) {
        let Ok(mut g) = self.state.lock() else { return };
        let mut changed = g.store.runs.len() != store.runs.len();
        for run in &store.runs {
            if g.store.runs.iter().find(|r| r.run_id == run.run_id) != Some(run) {
                let rev = g.run_revisions.entry(run.run_id.clone()).or_insert(0);
                *rev = rev.wrapping_add(1);
                changed = true;
            }
        }
        g.store = store;
        if changed {
            self.cv.notify_all();
        }
    }

    pub fn snapshot(&self) -> Arc<OrchestrationStoreFile> {
        self.state
            .lock()
            .map(|g| Arc::clone(&g.store))
            .unwrap_or_default()
    }

    pub fn set_handoff_draining(&self, draining: bool) {
        if let Ok(mut g) = self.state.lock() {
            g.handoff_draining = draining;
            self.cv.notify_all();
        }
    }

    pub fn wait_for_run(&self, run_id: &str, mode: WaitMode, timeout: Duration) -> CtlResponse {
        let deadline = Instant::now() + timeout;
        let Ok(mut g) = self.state.lock() else {
            return CtlResponse::err("内部等待锁异常");
        };
        let init_rev = g.run_revisions.get(run_id).copied().unwrap_or(0);
        loop {
            if g.handoff_draining {
                return CtlResponse {
                    ok: false,
                    error: Some("handoff_retry".into()),
                    data: json!({
                        "handoff_retry": true,
                        "run_id": run_id,
                    }),
                };
            }
            let cur_rev = g.run_revisions.get(run_id).copied().unwrap_or(0);
            let Ok(run) = find_run(&g.store, run_id) else {
                return CtlResponse::err(format!("未找到编排运行 {run_id}"));
            };
            if let Some(reason) = check_wait_condition(run, mode, cur_rev != init_rev) {
                let open_prs: Vec<_> = run.prs.iter().filter(|p| p.state == PrSt::Open).collect();
                let is_attn = |st| {
                    matches!(
                        st,
                        StepSt::PrOpen
                            | StepSt::StandingBy
                            | StepSt::Failed
                            | StepSt::ChangesRequested
                    )
                };
                let attn: Vec<_> = run
                    .steps
                    .iter()
                    .filter(|s| is_attn(s.state))
                    .map(|s| s.step_id.as_str())
                    .collect();
                return CtlResponse::success(json!({
                    "run_id": run.run_id, "event_reason": reason, "run_state": run.state,
                    "open_prs": open_prs, "attention_steps": attn, "steps": run.steps,
                }));
            }
            let now = Instant::now();
            if now >= deadline {
                return CtlResponse::success(
                    json!({ "run_id": run_id, "event_reason": "timeout" }),
                );
            }
            let Ok((next, _)) = self
                .cv
                .wait_timeout(g, deadline.saturating_duration_since(now))
            else {
                return CtlResponse::err("等待被中断");
            };
            g = next;
        }
    }
}

pub fn check_wait_condition(
    run: &OrchestrationRun,
    mode: WaitMode,
    state_changed: bool,
) -> Option<&'static str> {
    if matches!(run.state, RunSt::Finished | RunSt::Cancelled) {
        return Some("run_completed");
    }
    let has_pr = run.prs.iter().any(|p| p.state == PrSt::Open);
    let all_done = run
        .steps
        .iter()
        .filter(|s| s.enabled)
        .all(|s| step_done(s.state));
    match mode {
        WaitMode::AnyPr | WaitMode::AnyEvent if has_pr => Some("pr_open"),
        WaitMode::AnyPr | WaitMode::All | WaitMode::AnyEvent if all_done => Some("all_steps_done"),
        WaitMode::AnyEvent if state_changed => Some("state_changed"),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CtlRole {
    Lead,
    Worker,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustedCtlIdentity {
    pub session_id: String,
    pub role: CtlRole,
    pub depth: u32,
    pub run_id: Option<String>,
    pub step_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrustedCtlCaller {
    UserUi,
    Session(TrustedCtlIdentity),
}

impl TrustedCtlCaller {
    pub fn board_author(&self) -> String {
        match self {
            Self::UserUi => "user".into(),
            Self::Session(id) if id.role == CtlRole::Lead => "lead".into(),
            Self::Session(id) => id
                .step_id
                .clone()
                .unwrap_or_else(|| format!("worker:{}", id.session_id)),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct CtlIdentitiesFile {
    #[serde(default)]
    schema_version: u32,
    #[serde(default)]
    entries: HashMap<String, TrustedCtlIdentity>,
}

enum CtlPersistCmd {
    Write(PathBuf, Vec<u8>),
    Flush(mpsc::Sender<()>),
}

fn ctl_persist_tx() -> &'static mpsc::Sender<CtlPersistCmd> {
    static TX: OnceLock<mpsc::Sender<CtlPersistCmd>> = OnceLock::new();
    TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<CtlPersistCmd>();
        let _ = std::thread::Builder::new()
            .name("snaildock-ctl-writer".into())
            .spawn(move || {
                let flush = |pend: &mut Vec<(PathBuf, Vec<u8>)>| {
                    for (p, b) in pend.drain(..) {
                        if let Err(e) = snaildock_platform::write_atomic_durable(&p, &b) {
                            eprintln!(
                                "[snaildock-runtime] persist ctl_identities {} failed: {e}",
                                p.display()
                            );
                        }
                    }
                };
                let handle = |cmd: CtlPersistCmd, pend: &mut Vec<(PathBuf, Vec<u8>)>| match cmd {
                    CtlPersistCmd::Write(p, b) => match pend.iter().position(|(ep, _)| *ep == p) {
                        Some(i) => pend[i].1 = b,
                        None => pend.push((p, b)),
                    },
                    CtlPersistCmd::Flush(ack) => {
                        flush(pend);
                        let _ = ack.send(());
                    }
                };
                while let Ok(first) = rx.recv() {
                    let mut pend = Vec::new();
                    handle(first, &mut pend);
                    while let Ok(next) = rx.try_recv() {
                        handle(next, &mut pend);
                    }
                    flush(&mut pend);
                }
            });
        tx
    })
}

pub fn flush_ctl_identity_writes() {
    let (tx, rx) = mpsc::channel();
    if ctl_persist_tx().send(CtlPersistCmd::Flush(tx)).is_ok() {
        let _ = rx.recv();
    }
}

#[derive(Debug, Clone, Default)]
pub struct CtlIdentityRegistry {
    token_hashes: Arc<parking_lot::RwLock<HashMap<String, TrustedCtlIdentity>>>,
    boot_loaded_hashes: Arc<parking_lot::RwLock<HashSet<String>>>,
    persist_path: Arc<Option<PathBuf>>,
}

impl CtlIdentityRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn load_or_new(path: PathBuf) -> Self {
        flush_ctl_identity_writes();
        if !path.exists() && !snaildock_storage::is_storage_standby_readonly() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                if let Some(p) = path.parent() {
                    let _ = fs::create_dir_all(p);
                }
                if let Ok(mut f) = fs::OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .mode(0o600)
                    .open(&path)
                {
                    let _ = f.write_all(b"{\"schema_version\":1,\"entries\":{}}\n");
                }
            }
        }
        let loaded = fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str::<CtlIdentitiesFile>(&s).ok())
            .map(|f| f.entries)
            .unwrap_or_default();
        let boot = loaded.keys().cloned().collect();
        Self {
            token_hashes: Arc::new(parking_lot::RwLock::new(loaded)),
            boot_loaded_hashes: Arc::new(parking_lot::RwLock::new(boot)),
            persist_path: Arc::new(Some(path)),
        }
    }

    fn hash(raw: &str) -> String {
        snaildock_domain::sha256_hex_bytes(raw.as_bytes())
    }

    fn enqueue_persist(&self, snap: Option<HashMap<String, TrustedCtlIdentity>>) {
        if snaildock_storage::is_storage_standby_readonly() {
            return;
        }
        if let (Some(entries), Some(path)) = (snap, (*self.persist_path).as_ref()) {
            let file = CtlIdentitiesFile {
                schema_version: 1,
                entries,
            };
            if let Ok(bytes) = serde_json::to_vec_pretty(&file) {
                let _ = ctl_persist_tx().send(CtlPersistCmd::Write(path.clone(), bytes));
            }
        }
    }

    pub fn reload_from_disk(&self) {
        let Some(path) = (*self.persist_path).as_ref() else {
            return;
        };
        let loaded = fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str::<CtlIdentitiesFile>(&s).ok())
            .map(|f| f.entries)
            .unwrap_or_default();
        let boot = loaded.keys().cloned().collect();
        *self.token_hashes.write() = loaded;
        *self.boot_loaded_hashes.write() = boot;
    }

    fn issue(&self, id: TrustedCtlIdentity) -> String {
        let tok = format!("ctl_{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let hash = Self::hash(&tok);
        let cored_rec = snaildock_domain::CoredCtlIdentityRecord {
            session_id: id.session_id.clone(),
            role: match id.role {
                CtlRole::Lead => "lead".to_string(),
                CtlRole::Worker => "worker".to_string(),
            },
            depth: id.depth,
            run_id: id.run_id.clone(),
            step_id: id.step_id.clone(),
        };
        let snap = {
            let mut map = self.token_hashes.write();
            map.retain(|_, v| v.session_id != id.session_id);
            map.insert(hash.clone(), id);
            self.persist_path.is_some().then(|| map.clone())
        };
        if let Some(cored) = crate::cored_client::active_cored_client() {
            if !crate::cored_client::is_tier2_shadow_readonly() {
                let _ = cored.register_ctl_identity(hash, cored_rec);
            }
        } else {
            self.enqueue_persist(snap);
        }
        tok
    }

    pub fn issue_lead_token(&self, sid: impl Into<String>) -> String {
        self.issue(TrustedCtlIdentity {
            session_id: sid.into(),
            role: CtlRole::Lead,
            depth: 0,
            run_id: None,
            step_id: None,
        })
    }

    pub fn issue_worker_token(
        &self,
        sid: impl Into<String>,
        rid: impl Into<String>,
        step: impl Into<String>,
    ) -> String {
        self.issue(TrustedCtlIdentity {
            session_id: sid.into(),
            role: CtlRole::Worker,
            depth: 1,
            run_id: Some(rid.into()),
            step_id: Some(step.into()),
        })
    }

    pub fn resolve(&self, token: Option<&str>) -> Option<TrustedCtlIdentity> {
        let raw = token?.trim();
        (!raw.is_empty())
            .then(|| self.token_hashes.read().get(&Self::hash(raw)).cloned())
            .flatten()
    }

    pub fn is_boot_loaded_token(&self, token: Option<&str>) -> bool {
        token
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .is_some_and(|r| self.boot_loaded_hashes.read().contains(&Self::hash(r)))
    }

    pub fn revoke_session(&self, session_id: &str) {
        self.retain_entries(|v| v.session_id != session_id);
    }

    pub fn prune_to_sessions(&self, keep: &HashSet<String>) -> usize {
        self.retain_entries(|v| keep.contains(&v.session_id))
    }

    fn retain_entries(&self, mut pred: impl FnMut(&TrustedCtlIdentity) -> bool) -> usize {
        let (removed, snap) = {
            let mut map = self.token_hashes.write();
            let before = map.len();
            map.retain(|_, v| pred(v));
            let rem = before.saturating_sub(map.len());
            let snap = (rem > 0)
                .then(|| {
                    self.boot_loaded_hashes
                        .write()
                        .retain(|h| map.contains_key(h));
                    self.persist_path.is_some().then(|| map.clone())
                })
                .flatten();
            (rem, snap)
        };
        self.enqueue_persist(snap);
        removed
    }

    pub fn has_active_session(&self, session_id: &str) -> bool {
        self.token_hashes
            .read()
            .values()
            .any(|v| v.session_id == session_id)
    }
}

fn is_member(id: &TrustedCtlIdentity, run: &OrchestrationRun) -> bool {
    match id.role {
        CtlRole::Lead => run.lead_session_id == id.session_id,
        CtlRole::Worker => {
            id.run_id.as_deref() == Some(&run.run_id)
                && run.steps.iter().any(|s| {
                    s.worker_session_id.as_deref() == Some(&id.session_id)
                        && id.step_id.as_deref() == Some(&s.step_id)
                })
        }
    }
}

pub fn authorize_ctl_command(
    caller: &TrustedCtlCaller,
    cmd: &CtlCommand,
    store: &OrchestrationStoreFile,
) -> Result<(), String> {
    use CtlCommand as C;
    if matches!(cmd, C::Guide | C::Ping) {
        return Ok(());
    }
    let TrustedCtlCaller::Session(id) = caller else {
        return Ok(());
    };
    let is_lead = id.role == CtlRole::Lead && id.depth == 0;
    let lead_err =
        |m: &str| -> Result<(), String> { is_lead.then_some(()).ok_or_else(|| m.into()) };
    match cmd {
        C::Guide | C::Ping | C::Status { run_id: None } => Ok(()),
        C::Context => lead_err("权限拒绝：仅主控会话（depth=0）允许查询编排上下文（Context）"),
        C::PlanSubmit { .. } => {
            lead_err("权限拒绝：仅主控会话（depth=0）允许提交编排派单计划，Worker 禁止递归派单")
        }
        C::Spawn { run_id, .. }
        | C::Send { run_id, .. }
        | C::Finish { run_id, .. }
        | C::Wait { run_id, .. } => {
            let (rm, om) = match cmd {
                C::Spawn { .. } => (
                    "权限拒绝：仅主控会话（depth=0）允许派发 Worker",
                    format!("权限拒绝：当前会话并非编排 {run_id} 的所属主控"),
                ),
                C::Send { .. } => (
                    "权限拒绝：仅所属主控会话允许向 Worker 发送控制指令",
                    format!("权限拒绝：当前会话无权向编排 {run_id} 的 Worker 发送消息"),
                ),
                C::Finish { .. } => (
                    "权限拒绝：仅所属主控会话允许归档编排",
                    format!("权限拒绝：当前会话并非编排 {run_id} 的所属主控，禁止归档"),
                ),
                _ => (
                    "权限拒绝：仅主控会话（depth=0）允许阻塞等待编排事件（Wait）",
                    format!("权限拒绝：当前会话并非编排 {run_id} 的所属主控，无权等待该编排"),
                ),
            };
            lead_err(rm)?;
            (find_run(store, run_id)?.lead_session_id == id.session_id)
                .then_some(())
                .ok_or(om)
        }
        C::PrReview { pr_id, .. } => {
            lead_err("权限拒绝：仅所属主控会话允许评审或合入本地 PR")?;
            let run = store
                .runs
                .iter()
                .find(|r| r.prs.iter().any(|p| p.pr_id == *pr_id))
                .ok_or_else(|| format!("未找到本地 PR {pr_id}"))?;
            ensure!(
                run.lead_session_id == id.session_id,
                "权限拒绝：当前会话并非 PR {pr_id} 所属编排 {} 的主控",
                run.run_id
            );
            Ok(())
        }
        C::PrSubmit {
            run_id, step_id, ..
        } => {
            ensure!(
                id.role == CtlRole::Worker && id.depth > 0,
                "权限拒绝：仅对应步骤的 Worker 会话允许提交本地 PR"
            );
            ensure!(
                id.run_id.as_deref() == Some(run_id.as_str())
                    && id.step_id.as_deref() == Some(step_id.as_str()),
                "权限拒绝：Worker 仅允许提交自身绑定步骤的 PR（无权操作 {run_id} / {step_id}）"
            );
            let step = find_step(find_run(store, run_id)?, step_id)?;
            ensure!(
                step.worker_session_id.as_deref() == Some(id.session_id.as_str()),
                "权限拒绝：步骤 {step_id} 当前绑定 Worker 与调用会话不匹配"
            );
            Ok(())
        }
        C::Board { run_id, .. }
        | C::Status {
            run_id: Some(run_id),
        } => {
            let v = if matches!(cmd, CtlCommand::Board { .. }) {
                "不属于"
            } else {
                "无权查询"
            };
            ensure!(
                is_member(id, find_run(store, run_id)?),
                "权限拒绝：当前会话{v}编排 {run_id}"
            );
            Ok(())
        }
    }
}

pub fn visible_runs_for_caller<'a>(
    caller: &TrustedCtlCaller,
    store: &'a OrchestrationStoreFile,
) -> Vec<&'a OrchestrationRun> {
    match caller {
        TrustedCtlCaller::UserUi => store.runs.iter().collect(),
        TrustedCtlCaller::Session(id) => store.runs.iter().filter(|r| is_member(id, r)).collect(),
    }
}

pub struct PendingPlanApproval {
    pub run: OrchestrationRun,
    pub revision: u64,
    pub reply_tx: Option<mpsc::Sender<CtlResponse>>,
}

pub struct IncomingCtlEnvelope {
    pub request: CtlRequest,
    pub trusted_identity: TrustedCtlIdentity,
    pub reply_tx: mpsc::Sender<CtlResponse>,
}

#[derive(Debug)]
struct WakePipeFd(std::os::unix::io::RawFd);

impl Drop for WakePipeFd {
    fn drop(&mut self) {
        if self.0 >= 0 {
            unsafe { libc::close(self.0) };
        }
    }
}

fn make_ipc_wake_pipe() -> (std::os::unix::io::RawFd, std::os::unix::io::RawFd) {
    let mut fds = [-1i32; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } == 0 {
        for fd in fds {
            unsafe {
                libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                let fl = libc::fcntl(fd, libc::F_GETFL, 0);
                if fl >= 0 {
                    libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK);
                }
            }
        }
        (fds[0], fds[1])
    } else {
        (-1, -1)
    }
}

fn signal_ipc_wake(fd: std::os::unix::io::RawFd) {
    if fd >= 0 {
        let b = [1u8; 1];
        let _ = unsafe { libc::write(fd, b.as_ptr().cast(), 1) };
    }
}

fn drain_ipc_wake(fd: std::os::unix::io::RawFd) {
    if fd >= 0 {
        let mut buf = [0u8; 64];
        while unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) } > 0 {}
    }
}

#[derive(Debug, Clone)]
pub struct IpcServerHandle {
    stop: Arc<AtomicBool>,
    accept_paused: Arc<AtomicBool>,
    active_clients: Arc<AtomicUsize>,
    listener_fd: std::os::unix::io::RawFd,
    wake_wr: Arc<WakePipeFd>,
    socket_path: PathBuf,
    bound_ino: u64,
}

impl IpcServerHandle {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        stop: Arc<AtomicBool>,
        accept_paused: Arc<AtomicBool>,
        active_clients: Arc<AtomicUsize>,
        listener_fd: std::os::unix::io::RawFd,
        wake_wr: std::os::unix::io::RawFd,
        socket_path: PathBuf,
        bound_ino: u64,
    ) -> Self {
        Self {
            stop,
            accept_paused,
            active_clients,
            listener_fd,
            wake_wr: Arc::new(WakePipeFd(wake_wr)),
            socket_path,
            bound_ino,
        }
    }

    pub fn listener_raw_fd(&self) -> std::os::unix::io::RawFd {
        self.listener_fd
    }

    pub fn pause_accept(&self) {
        self.accept_paused.store(true, Ordering::SeqCst);
        signal_ipc_wake(self.wake_wr.0);
    }

    pub fn resume_accept(&self) {
        self.accept_paused.store(false, Ordering::SeqCst);
        signal_ipc_wake(self.wake_wr.0);
    }

    pub fn active_in_flight(&self) -> usize {
        self.active_clients.load(Ordering::Acquire)
    }

    pub fn wait_in_flight_drain(&self, timeout: Duration) -> bool {
        let dl = Instant::now() + timeout;
        while self.active_in_flight() > 0 {
            if Instant::now() >= dl {
                return false;
            }
            std::thread::sleep(Duration::from_millis(3));
        }
        true
    }

    /// Stop the accept loop in Old App A after `SCM_RIGHTS` FD handover WITHOUT unlinking the
    /// bound filesystem socket path so New App B continues serving the exact same inode.
    pub fn stop_without_unlinking(&self) {
        self.stop.store(true, Ordering::SeqCst);
        signal_ipc_wake(self.wake_wr.0);
    }

    pub fn stop_and_release(&self) {
        self.stop.store(true, Ordering::SeqCst);
        signal_ipc_wake(self.wake_wr.0);
        if self.bound_ino != 0
            && fs::symlink_metadata(&self.socket_path).is_ok_and(|m| m.ino() == self.bound_ino)
        {
            let _ = UnixStream::connect(&self.socket_path);
            let _ = fs::remove_file(&self.socket_path);
        }
    }
}

pub(crate) fn spawn_unix_ipc_server<F>(
    name: &str,
    socket_path: PathBuf,
    max_clients: usize,
    handler: F,
) -> std::io::Result<IpcServerHandle>
where
    F: Fn(UnixStream) + Send + Sync + 'static,
{
    if let Some(p) = socket_path.parent() {
        let _ = fs::create_dir_all(p);
    }
    let _ = fs::remove_file(&socket_path);
    let listener = UnixListener::bind(&socket_path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600));
    }
    spawn_unix_ipc_server_with_listener(name, listener, socket_path, max_clients, false, handler)
}

pub(crate) fn spawn_unix_ipc_server_with_listener<F>(
    name: &str,
    listener: UnixListener,
    socket_path: PathBuf,
    max_clients: usize,
    start_paused: bool,
    handler: F,
) -> std::io::Result<IpcServerHandle>
where
    F: Fn(UnixStream) + Send + Sync + 'static,
{
    use std::os::unix::io::AsRawFd;

    listener.set_nonblocking(true)?;
    let lfd = listener.as_raw_fd();
    unsafe { libc::fcntl(lfd, libc::F_SETFD, libc::FD_CLOEXEC) };
    let bound_ino = fs::symlink_metadata(&socket_path)
        .map(|m| m.ino())
        .unwrap_or(0);
    let (wake_rd, wake_wr) = make_ipc_wake_pipe();
    let stop = Arc::new(AtomicBool::new(false));
    let accept_paused = Arc::new(AtomicBool::new(start_paused));
    let active = Arc::new(AtomicUsize::new(0));
    let (stop_bg, paused_bg, active_bg, handler) = (
        Arc::clone(&stop),
        Arc::clone(&accept_paused),
        Arc::clone(&active),
        Arc::new(handler),
    );
    std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            while !stop_bg.load(Ordering::Acquire) {
                let paused = paused_bg.load(Ordering::Acquire);
                let mut pfds = [
                    libc::pollfd {
                        fd: if paused { -1 } else { lfd },
                        events: libc::POLLIN,
                        revents: 0,
                    },
                    libc::pollfd {
                        fd: wake_rd,
                        events: libc::POLLIN,
                        revents: 0,
                    },
                ];
                let nfds: libc::nfds_t = if wake_rd >= 0 { 2 } else { 1 };
                let rc = unsafe { libc::poll(pfds.as_mut_ptr(), nfds, 100) };
                if rc <= 0 {
                    continue;
                }
                if nfds == 2 && (pfds[1].revents & libc::POLLIN) != 0 {
                    drain_ipc_wake(wake_rd);
                    if stop_bg.load(Ordering::Acquire) {
                        break;
                    }
                }
                if !paused_bg.load(Ordering::Acquire) && (pfds[0].revents & libc::POLLIN) != 0 {
                    loop {
                        match listener.accept() {
                            Ok((stream, _)) => {
                                if stop_bg.load(Ordering::Acquire) {
                                    break;
                                }
                                if active_bg.fetch_add(1, Ordering::AcqRel) >= max_clients {
                                    active_bg.fetch_sub(1, Ordering::AcqRel);
                                    continue;
                                }
                                let _ = stream.set_nonblocking(false);
                                let (h, act) = (Arc::clone(&handler), Arc::clone(&active_bg));
                                if std::thread::Builder::new()
                                    .spawn(move || {
                                        h(stream);
                                        act.fetch_sub(1, Ordering::AcqRel);
                                    })
                                    .is_err()
                                {
                                    active_bg.fetch_sub(1, Ordering::AcqRel);
                                }
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                            Err(_) if stop_bg.load(Ordering::Acquire) => break,
                            Err(_) => break,
                        }
                    }
                }
            }
            if wake_rd >= 0 {
                unsafe { libc::close(wake_rd) };
            }
        })?;
    Ok(IpcServerHandle::new(
        stop,
        accept_paused,
        active,
        lfd,
        wake_wr,
        socket_path,
        bound_ino,
    ))
}

pub fn start_ctl_ipc_server(
    socket_path: PathBuf,
    incoming_queue: Arc<parking_lot::Mutex<Vec<IncomingCtlEnvelope>>>,
    wait_hub: Arc<OrchestrationWaitHub>,
    identity_registry: CtlIdentityRegistry,
    ui_wake_tx: async_channel::Sender<()>,
) -> std::io::Result<IpcServerHandle> {
    spawn_unix_ipc_server("snaildock-ctl-ipc", socket_path, 48, move |s| {
        handle_ctl_client(
            s,
            Arc::clone(&incoming_queue),
            Arc::clone(&wait_hub),
            identity_registry.clone(),
            ui_wake_tx.clone(),
        );
    })
}

pub fn start_ctl_ipc_server_with_listener(
    listener: UnixListener,
    socket_path: PathBuf,
    start_paused: bool,
    incoming_queue: Arc<parking_lot::Mutex<Vec<IncomingCtlEnvelope>>>,
    wait_hub: Arc<OrchestrationWaitHub>,
    identity_registry: CtlIdentityRegistry,
    ui_wake_tx: async_channel::Sender<()>,
) -> std::io::Result<IpcServerHandle> {
    spawn_unix_ipc_server_with_listener(
        "snaildock-ctl-ipc",
        listener,
        socket_path,
        48,
        start_paused,
        move |s| {
            handle_ctl_client(
                s,
                Arc::clone(&incoming_queue),
                Arc::clone(&wait_hub),
                identity_registry.clone(),
                ui_wake_tx.clone(),
            );
        },
    )
}

pub(crate) fn handle_ctl_client(
    mut stream: UnixStream,
    incoming_queue: Arc<parking_lot::Mutex<Vec<IncomingCtlEnvelope>>>,
    wait_hub: Arc<OrchestrationWaitHub>,
    identity_registry: CtlIdentityRegistry,
    ui_wake_tx: async_channel::Sender<()>,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
    let Ok(cloned) = stream.try_clone() else {
        return;
    };
    let mut line = String::new();
    const MAX: usize = 4 * 1024 * 1024;
    if BufReader::new(std::io::Read::take(cloned, (MAX + 1) as u64))
        .read_line(&mut line)
        .unwrap_or(0)
        == 0
        || line.len() > MAX
    {
        return;
    }
    let reply = |s: &mut UnixStream, resp: &CtlResponse| {
        let mut b = serde_json::to_vec(resp).unwrap_or_else(|_| b"{\"ok\":false}".to_vec());
        b.push(b'\n');
        let _ = s.write_all(&b).and_then(|_| s.flush());
    };
    let req: CtlRequest = match serde_json::from_str(line.trim()) {
        Ok(r) => r,
        Err(e) => return reply(&mut stream, &CtlResponse::err(format!("无效请求帧：{e}"))),
    };
    let resp = match &req.command {
        CtlCommand::Guide => CtlResponse::success(build_ctl_guide_json()),
        CtlCommand::Ping => CtlResponse::success(
            json!({ "pong": true, "protocol_version": snaildock_domain::CTL_PROTOCOL_VERSION }),
        ),
        _ => {
            let Some(trusted) = identity_registry.resolve(req.caller_token.as_deref()) else {
                return reply(
                    &mut stream,
                    &CtlResponse::err(
                        "未认证的控制面调用：缺少或无效的 SNAILDOCK_CTL_TOKEN（请在受管会话中调用）",
                    ),
                );
            };
            if let CtlCommand::Wait {
                run_id,
                mode,
                timeout_secs,
            } = &req.command
            {
                let snap = wait_hub.snapshot();
                if let Err(err) =
                    authorize_ctl_command(&TrustedCtlCaller::Session(trusted), &req.command, &snap)
                {
                    CtlResponse::err(err)
                } else {
                    static WAITERS: AtomicUsize = AtomicUsize::new(0);
                    let dur = Duration::from_secs(timeout_secs.unwrap_or(600).clamp(1, 3600));
                    match snaildock_platform::ConnectionPermit::acquire(&WAITERS, 32) {
                        Some(_p) => wait_hub.wait_for_run(run_id, *mode, dur),
                        None => CtlResponse::err("并发等待请求过多，请稍后重试"),
                    }
                }
            } else {
                let (tx, rx) = mpsc::channel();
                incoming_queue.lock().push(IncomingCtlEnvelope {
                    request: req,
                    trusted_identity: trusted,
                    reply_tx: tx,
                });
                let _ = ui_wake_tx.try_send(());
                rx.recv_timeout(Duration::from_secs(1800))
                    .unwrap_or_else(|_| CtlResponse::err("等待主控响应超时"))
            }
        }
    };
    reply(&mut stream, &resp);
}

pub fn build_pending_orchestration_run(
    lead_session_id: String,
    repo_root: String,
    base_branch: String,
    base_head: String,
    plan: &snaildock_domain::DispatchPlanInput,
) -> Result<OrchestrationRun, String> {
    let (max_concurrent_workers, steps) = validate_dispatch_plan(plan)?;
    let (now, summary) = (Utc::now().timestamp(), plan.summary.trim().to_string());
    let entry = BoardEntry {
        id: format!("b_{}", uid(6)),
        author: "system".into(),
        kind: BoardEntryKind::Status,
        message: format!("收到派单计划：{summary}（等待人工审批）"),
        created_at: now,
    };
    Ok(OrchestrationRun {
        run_id: format!("orch_{}", uid(8)),
        lead_session_id,
        repo_root,
        base_branch,
        base_head,
        summary,
        max_concurrent_workers,
        approved: false,
        state: RunSt::AwaitingApproval,
        steps,
        prs: Vec::new(),
        board_entries: vec![entry],
        created_at: now,
        updated_at: now,
        finish_summary: None,
    })
}

pub fn collect_local_pr_git_evidence(
    worktree_dir: &Path,
    base_head: &str,
) -> Result<(String, Vec<String>, String, String), String> {
    let git_raw = |args: &[&str]| -> Result<String, String> {
        let out = crate::worktree::git_output(worktree_dir, args)?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        } else {
            Err(String::from_utf8_lossy(&out.stderr).trim().into())
        }
    };
    let head = git_raw(&["rev-parse", "HEAD"])?.trim().to_string();
    let b = base_head.trim();
    ensure!(
        !b.starts_with('-') && !b.chars().any(|c| c.is_control() || c.is_whitespace()),
        "无效的基准提交标识：`{b}`"
    );
    let range = if b.is_empty() {
        "HEAD~1..HEAD".into()
    } else {
        format!("{b}...{head}")
    };
    let raw_files = git_raw(&["diff", "--name-only", &range, "--"])
        .map_err(|e| format!("采集 PR 变更文件列表失败（{range}）：{e}"))?;
    let files: Vec<String> = raw_files
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(Into::into)
        .collect();
    let stat = git_raw(&["diff", "--stat", &range, "--"])
        .map_err(|e| format!("采集 PR diffstat 失败（{range}）：{e}"))?
        .trim()
        .to_string();
    let mut diff = git_raw(&["diff", &range, "--"])
        .map_err(|e| format!("采集 PR diff 内容失败（{range}）：{e}"))?;
    const CAP: usize = 256 * 1024;
    if diff.len() > CAP {
        diff.truncate(diff.floor_char_boundary(CAP));
        diff.push_str("\n... [diff truncated at 256 KiB]\n");
    }
    Ok((head, files, stat, diff))
}

pub fn push_board_entry(
    run: &mut OrchestrationRun,
    author: impl Into<String>,
    kind: BoardEntryKind,
    message: impl Into<String>,
) {
    let now = Utc::now().timestamp();
    run.board_entries.push(BoardEntry {
        id: format!("b_{}", uid(6)),
        author: author.into(),
        kind,
        message: message.into(),
        created_at: now,
    });
    run.updated_at = now;
}

#[allow(clippy::too_many_arguments)]
pub fn upsert_local_pr(
    run: &mut OrchestrationRun,
    step_id: &str,
    summary: &str,
    verification_passed: bool,
    head_commit: String,
    branch_name: String,
    changed_files: Vec<String>,
    diff_stat: String,
    diff_text: String,
) -> Result<LocalPr, String> {
    ensure!(
        run.approved && run.state == RunSt::Running,
        "编排 {} 当前状态为 {:?}，不允许提交本地 PR",
        run.run_id,
        run.state
    );
    let step = run
        .steps
        .iter_mut()
        .find(|s| s.step_id == step_id)
        .ok_or_else(|| format!("未找到步骤 {step_id}"))?;
    ensure!(step.enabled, "步骤 {step_id} 已禁用，禁止提交本地 PR");
    ensure!(
        matches!(
            step.state,
            StepSt::Running | StepSt::StandingBy | StepSt::ChangesRequested | StepSt::PrOpen
        ),
        "步骤 {step_id} 当前状态为 {:?}（尚未派发或已终结），禁止提交本地 PR",
        step.state
    );
    let now = Utc::now().timestamp();
    step.state = StepSt::PrOpen;
    step.last_note = Some(summary.into());
    let title = format!("[{}] {}", step.step_id, step.title);
    let pr = if let Some(ex) = run.prs.iter_mut().find(|p| p.step_id == step_id) {
        ex.summary = summary.into();
        ex.revision = ex.revision.saturating_add(1).max(1);
        ex.head_commit = head_commit;
        ex.branch_name = branch_name;
        ex.changed_files = changed_files;
        ex.diff_stat = diff_stat;
        ex.diff_text = diff_text;
        ex.diff_artifact_path = None;
        ex.verification_passed = verification_passed;
        ex.state = PrSt::Open;
        ex.updated_at = now;
        ex.clone()
    } else {
        let created = LocalPr {
            pr_id: format!("pr_{}", uid(8)),
            run_id: run.run_id.clone(),
            step_id: step_id.into(),
            title,
            summary: summary.into(),
            revision: 1,
            head_commit,
            base_head: run.base_head.clone(),
            branch_name,
            changed_files,
            diff_stat,
            diff_text,
            diff_artifact_path: None,
            verification_passed,
            state: PrSt::Open,
            comments: Vec::new(),
            created_at: now,
            updated_at: now,
        };
        run.prs.push(created.clone());
        created
    };
    let v = if verification_passed {
        "通过"
    } else {
        "未通过/未跑"
    };
    push_board_entry(
        run,
        step_id,
        BoardEntryKind::Status,
        format!(
            "提交本地 PR {}（{} 个文件变更，自检：{v}）",
            pr.pr_id,
            pr.changed_files.len()
        ),
    );
    Ok(pr)
}

pub fn step_occupies_live_concurrency_slot(
    step: &OrchestrationStep,
    live: Option<&HashSet<&str>>,
) -> bool {
    match (step.state, step.worker_session_id.as_deref(), live) {
        (
            StepSt::Running | StepSt::StandingBy | StepSt::PrOpen | StepSt::ChangesRequested,
            Some(w),
            Some(l),
        ) => l.contains(w),
        (StepSt::Running | StepSt::StandingBy, _, _) => true,
        (StepSt::PrOpen | StepSt::ChangesRequested, Some(_), None) => true,
        _ => false,
    }
}

#[cfg(test)]
pub fn evaluate_spawn_guards<'a>(
    run: &'a OrchestrationRun,
    step_id: &str,
    depth: u32,
) -> Result<&'a OrchestrationStep, String> {
    evaluate_spawn_guards_with_live_sessions_and_inflight(run, step_id, depth, None, 0)
}

pub fn evaluate_spawn_guards_with_live_sessions<'a>(
    run: &'a OrchestrationRun,
    step_id: &str,
    depth: u32,
    live: Option<&HashSet<&str>>,
) -> Result<&'a OrchestrationStep, String> {
    evaluate_spawn_guards_with_live_sessions_and_inflight(run, step_id, depth, live, 0)
}

pub fn evaluate_spawn_guards_with_live_sessions_and_inflight<'a>(
    run: &'a OrchestrationRun,
    step_id: &str,
    caller_depth: u32,
    live: Option<&HashSet<&str>>,
    in_flight: usize,
) -> Result<&'a OrchestrationStep, String> {
    ensure!(
        caller_depth == 0,
        "仅主控会话（SNAILDOCK_ORCH_DEPTH=0）允许 spawn Worker，禁止嵌套派单"
    );
    ensure!(
        run.approved && run.state == RunSt::Running,
        "编排计划尚未经人工审批通过或已结束，禁止 spawn"
    );
    let step = run
        .steps
        .iter()
        .find(|s| s.step_id == step_id)
        .ok_or_else(|| format!("编排运行 {} 中不存在步骤 {step_id}", run.run_id))?;
    ensure!(
        step.enabled && step.state != StepSt::Disabled,
        "步骤 {step_id} 已被用户在审批中禁用"
    );
    let rework =
        step.state == StepSt::ChangesRequested && !step_occupies_live_concurrency_slot(step, live);
    ensure!(
        step.state == StepSt::Pending || rework,
        "步骤 {step_id} 当前状态为 {:?}，不可重复 spawn",
        step.state
    );
    ensure!(
        AgentKind::AI_AGENTS.contains(&step.final_agent),
        "步骤 {step_id} 指定的 Agent {:?} 不在现有 5 AI Agent 范围内",
        step.final_agent
    );
    for dep_id in &step.depends_on {
        let dep = run
            .steps
            .iter()
            .find(|s| &s.step_id == dep_id)
            .ok_or_else(|| format!("步骤 {step_id} 的前置依赖 {dep_id} 不存在"))?;
        ensure!(
            matches!(
                dep.state,
                StepSt::Merged | StepSt::Completed | StepSt::Disabled
            ),
            "步骤 {step_id} 依赖的前置步骤 {dep_id} 尚未合入完成（当前 {:?}）",
            dep.state
        );
    }
    let limit = run
        .max_concurrent_workers
        .clamp(1, HARD_MAX_CONCURRENT_WORKERS);
    let active = run
        .steps
        .iter()
        .filter(|s| step_occupies_live_concurrency_slot(s, live))
        .count()
        .saturating_add(in_flight);
    ensure!(
        active < limit,
        "当前活跃 Worker 数（{active}）已达本次编排并发上限（{limit}）"
    );
    Ok(step)
}

pub fn validate_finish_orchestration(run: &OrchestrationRun) -> Result<(), String> {
    ensure!(
        run.state == RunSt::Running,
        "编排 {} 当前状态为 {:?}，仅运行中（Running）的编排允许归档",
        run.run_id,
        run.state
    );
    let open: Vec<_> = run
        .prs
        .iter()
        .filter(|p| matches!(p.state, PrSt::Open | PrSt::ChangesRequested))
        .map(|p| p.pr_id.as_str())
        .collect();
    ensure!(
        open.is_empty(),
        "尚有未完成评审/合入的本地 PR {open:?}，请全部处理后再归档"
    );
    let unfin: Vec<_> = run
        .steps
        .iter()
        .filter(|s| s.enabled && !step_done(s.state))
        .map(|s| format!("{}({:?})", s.step_id, s.state))
        .collect();
    ensure!(
        unfin.is_empty(),
        "尚有未终结的启用步骤 [{}]，不允许提前归档编排",
        unfin.join(", ")
    );
    Ok(())
}

pub fn build_worker_task_prompt(run: &OrchestrationRun, step: &OrchestrationStep) -> String {
    let owned = if step.owned_paths.is_empty() {
        "(未限定)".into()
    } else {
        step.owned_paths.join(", ")
    };
    let verify = if step.verify_commands.is_empty() {
        "按需运行相关测试".into()
    } else {
        step.verify_commands.join(" && ")
    };
    let hint = match step.workspace_mode {
        WsMode::SharedWorktree => {
            "你当前运行在独立隔离的 Git Worktree 分支中；请先本地 git commit，严禁 git push。"
        }
        WsMode::InheritReadOnly => {
            "你当前处于只读继承模式，请勿修改仓库文件，仅做调研/审查并汇报结论。"
        }
    };
    let (r, s, t, o) = (
        &run.run_id,
        &step.step_id,
        &step.title,
        step.objective.replace('\n', " "),
    );
    format!(
        "[编排任务 {r} / {s}] {t} | 目标：{o} | 负责路径：{owned} | 自检：{verify} | 约束：{hint} | 完成后请执行：\"$SNAILDOCK_HOOK_BIN\" ctl pr submit --run {r} --step {s} --summary \"<简明交付总结>\" --verification-passed true"
    )
}

pub fn build_worker_rework_recovery_prompt(
    run: &OrchestrationRun,
    step: &OrchestrationStep,
) -> String {
    let fb = run
        .prs
        .iter()
        .find(|p| p.step_id == step.step_id)
        .and_then(|p| {
            p.comments
                .iter()
                .rev()
                .find(|c| c.decision == "request_changes")
                .map(|c| c.comment.as_str())
        })
        .or(step.last_note.as_deref())
        .unwrap_or("请按评审意见完成返工修改");
    let (r, s, t, fb) = (
        &run.run_id,
        &step.step_id,
        &step.title,
        fb.replace('\n', " "),
    );
    format!(
        "[编排返工恢复 {r} / {s}] {t} | 原 Worker 已离线，现复用既有工作区继续返工 | 最新评审意见：{fb} | 修改并本地 git commit、完成自检后请再次执行：\"$SNAILDOCK_HOOK_BIN\" ctl pr submit --run {r} --step {s} --summary \"<返工修复说明>\" --verification-passed true"
    )
}

pub fn record_pr_review_comment(
    run: &mut OrchestrationRun,
    pr_id: &str,
    decision: &str,
    comment: &str,
) -> Result<(String, LocalPr), String> {
    let now = Utc::now().timestamp();
    let step_id = {
        let pr = run
            .prs
            .iter()
            .find(|p| p.pr_id == pr_id)
            .ok_or_else(|| format!("未找到本地 PR {pr_id}"))?;
        ensure!(
            pr.state == PrSt::Open,
            "本地 PR {pr_id} 当前状态为 {:?}，仅待审（Open）状态允许评审",
            pr.state
        );
        pr.step_id.clone()
    };
    let ro = run
        .steps
        .iter()
        .find(|s| s.step_id == step_id)
        .is_some_and(|s| s.workspace_mode == WsMode::InheritReadOnly);
    let (pr_st, st_st, kind) = match decision {
        "approve" if ro => (
            PrSt::ApprovedCompleted,
            StepSt::Completed,
            BoardEntryKind::Status,
        ),
        "approve" => (PrSt::ApprovedMerged, StepSt::Merged, BoardEntryKind::Status),
        "request_changes" => (
            PrSt::ChangesRequested,
            StepSt::ChangesRequested,
            BoardEntryKind::Warning,
        ),
        _ => {
            return Err(format!(
                "无效评审决定 `{decision}`（仅支持 approve 或 request_changes）"
            ));
        }
    };
    let pr = run.prs.iter_mut().find(|p| p.pr_id == pr_id).unwrap();
    pr.state = pr_st;
    pr.updated_at = now;
    pr.comments.push(LocalPrReviewComment {
        author: "lead".into(),
        decision: decision.into(),
        comment: comment.into(),
        created_at: now,
    });
    let pr_clone = pr.clone();
    if let Some(st) = run.steps.iter_mut().find(|s| s.step_id == step_id) {
        st.state = st_st;
        st.last_note = Some(comment.into());
    }
    push_board_entry(
        run,
        "lead",
        kind,
        format!("评审 PR {pr_id} [{decision}]: {comment}"),
    );
    Ok((step_id, pr_clone))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worktree::{
        create_managed_worktree, execute_local_worktree_merge_verified, git_cmd, git_head_oid,
        remove_managed_worktree,
    };
    use snaildock_domain::{
        DispatchPlanInput, DispatchStepInput, WorktreeMergeMode,
    };

    fn mk_step(id: &str, mode: WsMode, deps: &[&str], path: &str) -> DispatchStepInput {
        DispatchStepInput {
            step_id: id.into(),
            title: format!("Title {id}"),
            objective: format!("Objective {id}"),
            recommended_agent: "codex".into(),
            workspace_mode: mode,
            depends_on: deps.iter().map(|s| (*s).into()).collect(),
            owned_paths: (!path.is_empty())
                .then(|| path.to_string())
                .into_iter()
                .collect(),
            verify_commands: vec!["cargo test".into()],
        }
    }

    fn mk_plan(s: &str, max: usize, steps: Vec<DispatchStepInput>) -> DispatchPlanInput {
        DispatchPlanInput {
            summary: s.into(),
            max_concurrent_workers: max,
            steps,
        }
    }

    fn mk_run(lead: &str, repo: &str, base: &str, plan: &DispatchPlanInput) -> OrchestrationRun {
        build_pending_orchestration_run(lead.into(), repo.into(), "main".into(), base.into(), plan)
            .unwrap()
    }

    fn up0(
        r: &mut OrchestrationRun,
        s: &str,
        m: &str,
        h: &str,
        b: &str,
    ) -> Result<LocalPr, String> {
        upsert_local_pr(
            r,
            s,
            m,
            true,
            h.into(),
            b.into(),
            vec![],
            "".into(),
            "".into(),
        )
    }

    fn up_ev(
        r: &mut OrchestrationRun,
        s: &str,
        m: &str,
        b: &str,
        ev: (String, Vec<String>, String, String),
    ) -> LocalPr {
        upsert_local_pr(r, s, m, true, ev.0, b.into(), ev.1, ev.2, ev.3).unwrap()
    }

    fn rev_st(r: &mut OrchestrationRun, id: &str, dec: &str, c: &str) -> Result<PrSt, String> {
        record_pr_review_comment(r, id, dec, c).map(|(_, p)| p.state)
    }

    fn w_reason(hub: &OrchestrationWaitHub, rid: &str, m: WaitMode, ms: u64) -> serde_json::Value {
        hub.wait_for_run(rid, m, Duration::from_millis(ms)).data["event_reason"].clone()
    }

    fn pub_runs(hub: &OrchestrationWaitHub, runs: Vec<OrchestrationRun>) {
        hub.publish(&OrchestrationStoreFile {
            runs,
            ..Default::default()
        });
    }

    struct CtlCtx {
        q: Arc<parking_lot::Mutex<Vec<IncomingCtlEnvelope>>>,
        hub: Arc<OrchestrationWaitHub>,
        ids: CtlIdentityRegistry,
        tx: async_channel::Sender<()>,
    }
    impl CtlCtx {
        fn send_raw(&self, raw: &str) -> CtlResponse {
            let (mut c, s) = UnixStream::pair().unwrap();
            let (q, h, i, w) = (
                Arc::clone(&self.q),
                Arc::clone(&self.hub),
                self.ids.clone(),
                self.tx.clone(),
            );
            let th = std::thread::spawn(move || handle_ctl_client(s, q, h, i, w));
            c.write_all(format!("{raw}\n").as_bytes()).unwrap();
            let mut out = String::new();
            BufReader::new(c).read_line(&mut out).unwrap();
            th.join().unwrap();
            serde_json::from_str(out.trim()).unwrap()
        }
        fn send(&self, tok: Option<&str>, command: CtlCommand) -> CtlResponse {
            let req = CtlRequest {
                caller_token: tok.map(Into::into),
                command,
            };
            self.send_raw(&serde_json::to_string(&req).unwrap())
        }
        fn pub_runs(&self, runs: Vec<OrchestrationRun>) {
            pub_runs(&self.hub, runs);
        }
    }

    #[test]
    fn ipc_wait_hub_and_identity_persistence() {
        let tmp = std::env::temp_dir().join(format!("snaildock-orch-ipc-{}", std::process::id()));
        fs::create_dir_all(&tmp).unwrap();
        let id_path = tmp.join("ctl_identities.json");
        let ids = CtlIdentityRegistry::load_or_new(id_path.clone());
        let (lead_tok, w_tok) = (
            ids.issue_lead_token("lead-1"),
            ids.issue_worker_token("w-1", "r-x", "s1"),
        );
        flush_ctl_identity_writes();
        let rel = CtlIdentityRegistry::load_or_new(id_path);
        assert!(rel.is_boot_loaded_token(Some(&lead_tok)) && !rel.is_boot_loaded_token(Some("")));
        assert!(rel.has_active_session("w-1"));
        assert_eq!(rel.prune_to_sessions(&HashSet::from(["lead-1".into()])), 1);
        assert!(!rel.has_active_session("w-1") && rel.resolve(Some(&w_tok)).is_none());

        let (tx, _rx) = async_channel::bounded(4);
        let ctx = CtlCtx {
            q: Default::default(),
            hub: Default::default(),
            ids,
            tx,
        };
        assert!(!ctx.send_raw("{bad").ok && ctx.send(None, CtlCommand::Guide).ok);
        assert_eq!(ctx.send(None, CtlCommand::Ping).data["pong"], true);
        let wait_cmd = |r: &str, s| CtlCommand::Wait {
            run_id: r.into(),
            mode: WaitMode::AnyPr,
            timeout_secs: Some(s),
        };
        assert!(!ctx.send(Some("forged"), wait_cmd("r1", 1)).ok);
        assert!(
            !ctx.hub
                .wait_for_run("missing", WaitMode::All, Duration::from_millis(10))
                .ok
        );

        let plan = mk_plan(
            "Run",
            2,
            vec![mk_step("s1", WsMode::SharedWorktree, &[], "a.rs")],
        );
        let mut ra = mk_run("lead-1", "/tmp/a", "111", &plan);
        (ra.approved, ra.state, ra.steps[0].state) = (true, RunSt::Running, StepSt::Running);
        let mut rb = mk_run("lead-b", "/tmp/b", "222", &plan);
        (rb.approved, rb.state) = (true, RunSt::Running);
        let rid = ra.run_id.clone();
        ctx.pub_runs(vec![ra.clone(), rb.clone()]);

        let (hb, ra_c, mut rb_c) = (Arc::clone(&ctx.hub), ra.clone(), rb.clone());
        let t1 = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(25));
            push_board_entry(&mut rb_c, "lead", BoardEntryKind::Note, "n");
            pub_runs(&hb, vec![ra_c, rb_c]);
        });
        assert_eq!(w_reason(&ctx.hub, &rid, WaitMode::AnyEvent, 100), "timeout");
        t1.join().unwrap();

        let (hb2, mut ra_p) = (Arc::clone(&ctx.hub), ra.clone());
        let t2 = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            up_ev(
                &mut ra_p,
                "s1",
                "ok",
                "wt/s1",
                ("def".into(), vec!["a.rs".into()], "+1".into(), "+a".into()),
            );
            pub_runs(&hb2, vec![ra_p]);
        });
        let wr = ctx.send(Some(&lead_tok), wait_cmd(&rid, 3));
        t2.join().unwrap();
        assert_eq!(wr.data["event_reason"], "pr_open");

        ra.steps[0].state = StepSt::Merged;
        ctx.pub_runs(vec![ra.clone()]);
        assert_eq!(
            w_reason(&ctx.hub, &rid, WaitMode::All, 50),
            "all_steps_done"
        );
        ra.state = RunSt::Finished;
        ctx.pub_runs(vec![ra]);
        assert_eq!(
            w_reason(&ctx.hub, &rid, WaitMode::AnyPr, 50),
            "run_completed"
        );

        let sock = PathBuf::from(format!("/tmp/isn-ctl-{}.sock", std::process::id()));
        let srv = start_ctl_ipc_server(sock.clone(), ctx.q, ctx.hub, ctx.ids, ctx.tx).unwrap();
        assert!(sock.exists());
        srv.stop_and_release();
        assert!(!sock.exists());
        fs::write(&sock, b"other").unwrap();
        srv.stop_and_release();
        assert!(sock.exists());
        let _ = fs::remove_file(&sock);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn authorization_spawn_guards_and_prompts_table() {
        let g = evaluate_spawn_guards;
        let steps = vec![
            mk_step("s1", WsMode::SharedWorktree, &[], "src/a.rs"),
            mk_step("s2", WsMode::InheritReadOnly, &["s1"], ""),
        ];
        let plan = mk_plan("Authz", 1, steps);
        let mut run = mk_run("lead-A", "/tmp/r", "abc", &plan);
        assert!(g(&run, "s1", 0).is_err());
        (run.approved, run.state) = (true, RunSt::Running);
        assert!(g(&run, "s1", 1).is_err() && g(&run, "missing", 0).is_err());
        assert!(g(&run, "s2", 0).is_err() && g(&run, "s1", 0).is_ok());
        (run.steps[0].state, run.steps[0].worker_session_id) =
            (StepSt::Running, Some("w-1".into()));
        run.steps[1].depends_on.clear();
        assert!(g(&run, "s2", 0).is_err());
        run.steps[0].state = StepSt::PrOpen;
        assert!(g(&run, "s2", 0).is_err());
        run.steps[0].worker_session_id = None;
        assert!(g(&run, "s2", 0).is_ok());
        assert!(
            evaluate_spawn_guards_with_live_sessions_and_inflight(&run, "s2", 0, None, 1).is_err()
        );
        assert!(build_worker_task_prompt(&run, &run.steps[0]).contains("Worktree"));
        assert!(build_worker_task_prompt(&run, &run.steps[1]).contains("只读"));
        assert!(build_worker_rework_recovery_prompt(&run, &run.steps[0]).contains("返工"));

        (run.steps[1].state, run.steps[1].worker_session_id) =
            (StepSt::Running, Some("w-2".into()));
        let rid = run.run_id.clone();
        let pr = upsert_local_pr(
            &mut run,
            "s1",
            "ok",
            false,
            "deadbeef".into(),
            "wt/s1".into(),
            vec!["src/a.rs".into()],
            "1".into(),
            "+x".into(),
        )
        .unwrap();
        assert!(validate_finish_orchestration(&run).is_err());
        let store = OrchestrationStoreFile {
            runs: vec![run],
            ..Default::default()
        };

        let ids = CtlIdentityRegistry::new();
        let mk_l =
            |s| TrustedCtlCaller::Session(ids.resolve(Some(&ids.issue_lead_token(s))).unwrap());
        let mk_w = |w, s| {
            TrustedCtlCaller::Session(
                ids.resolve(Some(&ids.issue_worker_token(w, &rid, s)))
                    .unwrap(),
            )
        };
        let (ui, la, lb) = (TrustedCtlCaller::UserUi, mk_l("lead-A"), mk_l("lead-B"));
        let (w1, w2) = (mk_w("w-1", "s1"), mk_w("w-2", "s2"));
        assert_eq!(
            (ui.board_author(), la.board_author(), w2.board_author()),
            ("user".into(), "lead".into(), "s2".into())
        );
        assert_eq!(visible_runs_for_caller(&ui, &store).len(), 1);
        assert_eq!(visible_runs_for_caller(&lb, &store).len(), 0);

        use CtlCommand as C;
        let rev = C::PrReview {
            pr_id: pr.pr_id.clone(),
            decision: "approve".into(),
            comment: "ok".into(),
            strategy: None,
            expected_head_commit: Some(pr.head_commit.clone()),
            expected_revision: Some(pr.revision),
        };
        let sp = |s: &str| C::Spawn {
            run_id: rid.clone(),
            step_id: s.into(),
        };
        let sn = |s: &str, m: &str| C::Send {
            run_id: rid.clone(),
            step_id: s.into(),
            message: m.into(),
        };
        let fin = |m: &str| C::Finish {
            run_id: rid.clone(),
            summary: m.into(),
        };
        let bd = || C::Board {
            run_id: rid.clone(),
            post: None,
            kind: None,
        };
        let st = || C::Status {
            run_id: Some(rid.clone()),
        };
        let wt = || C::Wait {
            run_id: rid.clone(),
            mode: WaitMode::AnyEvent,
            timeout_secs: Some(1),
        };
        let sub = |s: &str| C::PrSubmit {
            run_id: rid.clone(),
            step_id: s.into(),
            summary: "x".into(),
            verification_passed: true,
        };
        for (c, cmd, ok) in [
            (&ui, fin("ok"), true),
            (&la, C::Context, true),
            (&la, sp("s2"), true),
            (&la, rev.clone(), true),
            (&la, sn("s2", "hi"), true),
            (&la, fin("ok"), true),
            (&la, sub("s1"), false),
            (&lb, sp("s1"), false),
            (&lb, rev.clone(), false),
            (&lb, sn("s1", "x"), false),
            (&lb, fin("x"), false),
            (&lb, bd(), false),
            (&lb, st(), false),
            (&w2, sub("s2"), true),
            (&w2, bd(), true),
            (&w2, st(), true),
            (&w2, C::Context, false),
            (&w2, wt(), false),
            (&w1, sub("s1"), false),
            (&w2, C::PlanSubmit { plan }, false),
            (&w2, rev, false),
        ] {
            assert_eq!(authorize_ctl_command(c, &cmd, &store).is_ok(), ok);
        }
    }

    #[test]
    fn local_pr_git_evidence_truncation_rework_and_merge() {
        let repo = std::env::temp_dir().join(format!("snaildock-orch-pr-{}", std::process::id()));
        let data = repo.with_extension("data");
        let _ = fs::remove_dir_all(&repo);
        let _ = fs::remove_dir_all(&data);
        fs::create_dir_all(&repo).unwrap();
        for a in [
            &["init", "-b", "main"][..],
            &["config", "user.email", "o@i.local"],
            &["config", "user.name", "O"],
        ] {
            git_cmd(&repo, a).unwrap();
        }
        let wt_commit = |dir: &Path, body: &str, msg: &str| {
            fs::write(dir.join("lib.rs"), body).unwrap();
            git_cmd(dir, &["add", "lib.rs"]).unwrap();
            git_cmd(dir, &["commit", "-m", msg]).unwrap();
        };
        wt_commit(&repo, "pub fn v() -> u32 { 1 }\n", "init");

        let base = git_head_oid(&repo).unwrap();
        let mut wt = create_managed_worktree(&data, &repo, "s1", Some("main"), "w1").unwrap();
        let steps = vec![
            mk_step("s1", WsMode::SharedWorktree, &[], "lib.rs"),
            mk_step("s2", WsMode::InheritReadOnly, &[], ""),
        ];
        let plan = mk_plan("PR", 2, steps);
        let mut run = mk_run("lead-1", &repo.to_string_lossy(), &base, &plan);
        assert!(up0(&mut run, "s1", "u", "h", "b").is_err());
        (run.approved, run.state) = (true, RunSt::Running);
        assert!(up0(&mut run, "s1", "p", "h", "b").is_err());
        run.steps[0].state = StepSt::Running;
        run.steps[0].worktree_id = Some(wt.worktree_id.clone());
        run.steps[1].state = StepSt::Running;

        let wtd = Path::new(&wt.worktree_path);
        wt_commit(
            wtd,
            &format!("pub fn v() -> u32 {{ 2 }}\n// {}\n", "中".repeat(95_000)),
            "v1",
        );
        let ev1 = collect_local_pr_git_evidence(wtd, "").unwrap();
        assert_eq!(ev1.1, vec!["lib.rs"]);
        assert!(ev1.3.contains("[diff truncated at 256 KiB]"));

        let pr = up_ev(&mut run, "s1", "v1", &wt.branch_name, ev1);
        assert!(rev_st(&mut run, &pr.pr_id, "bad", "x").is_err());
        assert_eq!(
            rev_st(&mut run, &pr.pr_id, "request_changes", "trim").unwrap(),
            PrSt::ChangesRequested
        );
        assert!(rev_st(&mut run, &pr.pr_id, "approve", "early").is_err());

        wt_commit(wtd, "/// v2\npub fn v() -> u32 { 2 }\n", "v2");
        let ev2 = collect_local_pr_git_evidence(wtd, &base).unwrap();
        let h2 = ev2.0.clone();
        let pr2 = up_ev(&mut run, "s1", "v2", &wt.branch_name, ev2);
        assert_eq!(pr2.revision, 2);
        execute_local_worktree_merge_verified(
            &mut wt,
            WorktreeMergeMode::FastForward,
            "",
            Some(&h2),
        )
        .unwrap();
        assert_eq!(
            rev_st(&mut run, &pr2.pr_id, "approve", "LGTM").unwrap(),
            PrSt::ApprovedMerged
        );

        let ro_pr = up0(&mut run, "s2", "ok", &base, "main").unwrap();
        assert_eq!(
            rev_st(&mut run, &ro_pr.pr_id, "approve", "ok").unwrap(),
            PrSt::ApprovedCompleted
        );
        assert!(validate_finish_orchestration(&run).is_ok());

        remove_managed_worktree(&mut wt, true).unwrap();
        let _ = fs::remove_dir_all(&repo);
        let _ = fs::remove_dir_all(&data);
    }
}
