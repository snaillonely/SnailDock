use super::*;
use snaildock_adapters::{HandoffFallbackContext, LiveTranscriptTelemetry, SessionTouchedFiles};
use snaildock_domain::{
    AgentKind as Ak, BoardEntryKind, CtlCommand as Cmd, CtlRequest, CtlResponse, DispatchPlanInput,
    DispatchStepInput, HandoffScope, Language, LocalPr, LocalPrState as PrState, OrchestrationRun,
    OrchestrationRunState as RunState, OrchestrationStep, OrchestrationStepState as StepState,
    OrchestrationWorkspaceMode as WsMode, SessionLifecyclePhase as Phase, SessionState as Ss,
    SessionWorktreeRecord, WorktreeMergeMode as MergeMode,
};
use snaildock_platform::PtyProcessTreeSample;
use snaildock_storage::{
    IndexedFileBundle, IndexedPromptRecord, IndexedUsageEvent, WorkspacePersistState,
};
use serde_json::{json, Value};
use std::ffi::{OsStr, OsString};
use std::io::{BufRead, BufReader, Write};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::process::Command;
use std::sync::mpsc::{channel, Receiver};
use std::thread::sleep;
use snaildock_terminal::mux_protocol::{
    read_frame_into, write_frame_no_flush, MuxEvent, MuxEventEnvelope, MuxRequest,
    MuxRequestEnvelope, FRAME_TAG_EVENT_JSON, FRAME_TAG_REQUEST_JSON, MUX_PROTOCOL_VERSION,
};
use FilePreviewKind as Fpk;
use PrApproveBgOutcome as Pbo;
use PromptLocateResult as Plr;
use ReviewAttributionMode as Ram;
use ReviewSendBackOutcome as Rbo;
use WorkerDeliveryOutcome as Wdo;

static TEST_RUNTIME_HUB_LOCK: Mutex<()> = Mutex::new(());

macro_rules! mk {
    ($($t:ident)::+ => $($f:ident $(: $v:expr)?),* $(,)?) => { $($t)::+ { $($f $(: $v)?,)* } };
    ($($t:ident)::+ => $($f:ident $(: $v:expr)?),* ; ..) => { { #[allow(clippy::needless_update)] $($t)::+ { $($f $(: $v)?,)* ..Default::default() } } };
}
macro_rules! chk {
    ($($e:expr);+ $(;)?) => { $(assert!($e);)+ };
}

fn d<T: Default>() -> T {
    T::default()
}
fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}
fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}
fn scr(l: &[&str]) -> Vec<String> {
    l.iter().map(|s| (*s).into()).collect()
}
fn os<S: AsRef<OsStr> + ?Sized>(s: &S) -> Option<&OsStr> {
    Some(s.as_ref())
}
fn p_s(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}
fn wr(p: &Path, data: impl AsRef<[u8]>) {
    if let Some(par) = p.parent() {
        fs::create_dir_all(par).unwrap();
    }
    fs::write(p, data).unwrap();
}
fn wr_exec(p: &Path, data: &str) {
    wr(p, data);
    #[cfg(unix)]
    fs::set_permissions(p, fs::Permissions::from_mode(0o755)).unwrap();
}
fn poll(n: usize, step_ms: u64, mut f: impl FnMut() -> bool) -> bool {
    for _ in 0..n {
        if f() {
            return true;
        }
        sleep(ms(step_ms));
    }
    false
}
fn pty_w(k: Ak, l: &[&str]) -> bool {
    detect_pty_active_working_signal(k, &scr(l))
}
fn pty_bg(k: Ak, l: &[&str]) -> usize {
    detect_pty_active_bg_task_count(k, &scr(l))
}
fn pty_app(k: Ak, l: &[&str]) -> Option<String> {
    detect_pty_waiting_approval(k, &scr(l))
}
fn set_env(k: &str, v: Option<&OsStr>) {
    unsafe {
        match v {
            Some(val) => std::env::set_var(k, val),
            None => std::env::remove_var(k),
        }
    }
}

struct EnvGuard(Vec<(&'static str, Option<OsString>)>);
impl EnvGuard {
    fn set(pairs: &[(&'static str, Option<&OsStr>)]) -> Self {
        let mut prevs = Vec::with_capacity(pairs.len());
        for &(k, v) in pairs {
            prevs.push((k, std::env::var_os(k)));
            set_env(k, v);
        }
        Self(prevs)
    }
}
impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (k, prev) in self.0.drain(..).rev() {
            set_env(k, prev.as_deref());
        }
    }
}

struct TempTestEnv {
    base: PathBuf,
    repo: PathBuf,
    data_dir: PathBuf,
}
impl TempTestEnv {
    fn new(tag: &str, with_git: bool) -> Self {
        let id = &Uuid::new_v4().simple().to_string()[..8];
        let tmp_root = if cfg!(unix) && Path::new("/tmp").is_dir() {
            PathBuf::from("/tmp")
        } else {
            std::env::temp_dir()
        };
        let base = tmp_root.join(format!("sd-rt-{tag}-{id}"));
        let (repo, data_dir) = (base.join("repo"), base.join("data"));
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&data_dir).unwrap();
        if with_git {
            Self::git(&repo, &["init", "-b", "main"]);
            Self::git(&repo, &["config", "user.email", "rt@snaildock.local"]);
            Self::git(&repo, &["config", "user.name", "Runtime Test"]);
            wr(&repo.join("Cargo.toml"), "[package]\nname = \"demo\"\n");
            wr(&repo.join("lib.rs"), "pub fn val() -> i32 { 1 }\n");
            Self::git(&repo, &["add", "."]);
            Self::git(&repo, &["commit", "-m", "init"]);
        }
        mk!(Self => base, repo, data_dir)
    }
    fn git(dir: &Path, args: &[&str]) {
        let out = Command::new("/usr/bin/git")
            .current_dir(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    fn commit(&self, dir: &Path, rel: &str, body: &str, msg: &str) -> String {
        wr(&dir.join(rel), body);
        Self::git(dir, &["add", rel]);
        Self::git(dir, &["commit", "-m", msg]);
        git_head_oid(dir).unwrap()
    }
    fn r(&self) -> String {
        p_s(&self.repo)
    }
    fn rwr(&self, rel: &str, data: impl AsRef<[u8]>) {
        wr(&self.repo.join(rel), data);
    }
    fn coord(&self) -> SnailDockCoordinator {
        let mut c = new_test_coordinator(self.data_dir.clone());
        c.quota_polling.store(true, Ordering::SeqCst);
        c.usage_syncing.store(true, Ordering::SeqCst);
        c.test_agent_bin_override = Some(PathBuf::from("/bin/cat"));
        c
    }
}
fn shutdown_and_reap_muxd_at(sock: &Path, wait_rotate: bool) {
    if wait_rotate {
        let dl = Instant::now() + secs(4);
        while MUX_ROTATE_IN_FLIGHT.load(Ordering::Acquire) && Instant::now() < dl {
            sleep(ms(15));
        }
    }
    // Gracefully shut down any daemonized `snaildock-muxd` bound to `sock`, wait for it to exit,
    // and escalate to SIGTERM/SIGKILL if a live session or wedged state keeps it alive.
    let mut daemon_pid: Option<u32> = None;
    if let Ok(cl) = MuxClient::connect(sock, env!("CARGO_PKG_VERSION")) {
        let pid = cl.status().daemon_pid;
        if pid > 1 && pid != std::process::id() {
            daemon_pid = Some(pid);
        }
        if let Ok(sessions) = cl.list_sessions() {
            for s in sessions {
                let _ = cl.kill_session(&s.session_id);
            }
        }
        cl.shutdown_if_idle();
    }
    if let Some(pid) = daemon_pid {
        let alive = |p: u32| unsafe { libc::kill(p as i32, 0) == 0 };
        let dl = Instant::now() + secs(2);
        while alive(pid) && Instant::now() < dl {
            sleep(ms(20));
        }
        if alive(pid) {
            unsafe { libc::kill(pid as i32, libc::SIGTERM) };
            let dl2 = Instant::now() + ms(500);
            while alive(pid) && Instant::now() < dl2 {
                sleep(ms(20));
            }
        }
        if alive(pid) {
            unsafe { libc::kill(pid as i32, libc::SIGKILL) };
        }
    }
    let _ = fs::remove_file(sock);
}

struct MuxdSocketCleanupGuard {
    sock: PathBuf,
    wait_rotate: bool,
}

impl MuxdSocketCleanupGuard {
    fn new(sock: PathBuf, wait_rotate: bool) -> Self {
        Self { sock, wait_rotate }
    }
}

impl Drop for MuxdSocketCleanupGuard {
    fn drop(&mut self) {
        shutdown_and_reap_muxd_at(&self.sock, self.wait_rotate);
    }
}

impl Drop for TempTestEnv {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

fn new_test_coordinator(data_dir: PathBuf) -> SnailDockCoordinator {
    fs::create_dir_all(&data_dir).unwrap();
    let storage = Arc::new(SnailDockStorage::open_at(&data_dir).unwrap());
    let (ui_wake_tx, rx) = async_channel::bounded::<()>(8);
    let r = || AtomicU64::new(1);
    mk!(SnailDockCoordinator =>
        window_slot_id: 1, owns_terminal_stage: true, window_scopes: d(),
        local_hub_revision: r(), local_settings_rev: r(), local_workspace_rev: r(),
        local_worktree_rev: r(), local_orchestration_rev: r(), local_agents_rev: r(),
        known_hub_session_ids: d(), known_hub_project_paths: d(),
        storage, settings: d(), projects: d(), recent_projects: d(), sessions: d(),
        active_session_id: None, previous_session_id: None, focus_history: d(),
        closed_sessions: d(), worktree_store: d(), trusted_worktree_configs: d(),
        orchestration_store: d(), orchestration_wait_hub: d(),
        ctl_identities: CtlIdentityRegistry::new(), incoming_ctl: d(), completed_ctl_bg_ops: d(),
        in_flight_ctl_spawns: d(), in_flight_pr_approves: d(), pending_plan_approvals: d(),
        agent_statuses: d(), metrics: SystemMetricsSampler::new(), usage_syncing: d(),
        detected_system_proxy: None, incoming_hooks: d(), quota_cache: d(), quota_polling: d(),
        bg_input: d(), bg_output: d(), ui_wake_tx, ui_wake_rx: Some(rx),
        pending_notifications: d(), last_toast: None, pending_handoff_distill: None,
        handoff_op_seq: 0, handoff_bg_results: d(), last_history_autosave: Instant::now(),
        shell_zdotdir: None, shell_bashrc: None, mux_client: None, reattached_mux_count: 0,
        pending_background_reattaches: d(), background_reattach_in_flight: d(),
        background_reattach_results: d(), background_reattach_failed: d(),
        background_reattach_completed: 0, last_mux_rotate_check: Instant::now(),
        test_ctl_socket_path: None,
        test_agent_bin_override: None
    )
}

fn sp_pty(prog: &str, args: &[String], dir: &Path, cols: u16, seed: &[u8]) -> Arc<PtyTerminal> {
    let h = (!seed.is_empty()).then_some(seed);
    PtyTerminal::spawn_with_waker_and_history(prog, args, dir, &[], 24, cols, None, h, None, false)
        .unwrap()
}
fn spawn_cat() -> Arc<PtyTerminal> {
    sp_pty("/bin/cat", &[], Path::new("/tmp"), 100, b"")
}
fn spawn_seeded(seed: &[u8]) -> Arc<PtyTerminal> {
    sp_pty("/bin/cat", &[], Path::new("/tmp"), 100, seed)
}
fn spawn_alt(dir: &Path) -> Arc<PtyTerminal> {
    let a = ["-c".into(), "printf '\\033[?1049h'; exec /bin/cat".into()];
    let p = sp_pty("/bin/sh", &a, dir, 80, b"");
    poll(40, 10, || p.is_in_alt_screen());
    p
}
fn wait_exited(p: &PtyTerminal) {
    poll(25, 10, || p.is_exited());
}

fn mk_sess(id: &str, proj: &str, kind: Ak, state: Ss) -> ManagedSession {
    mk!(ManagedSession =>
        id: id.into(), surface_id: format!("surf-{id}"), native_session_id: None,
        excluded_native_ids: d(), shell_baseline_mtimes: None, project_path: proj.into(),
        worktree_id: None, work_root_override: None, readonly_repo_root: None, dormant_cwd: None,
        title: id.into(), custom_title: None, agent_kind: kind, dynamic_agent_override: None,
        downgrade_shield_ticks: 0, account_id: None, model: default_model_for_agent(kind),
        model_display_name: None, effort_badge: "HIGH".into(), state,
        pty_driven_running: false, explicit_resume: false, process_started_at: 0,
        runtime_phase: Phase::Running, process_generation: 1, pty: None, prompts: d(),
        listening_ports: d(), input_tokens: 0, output_tokens: 0, cache_read_tokens: 0,
        cache_write_tokens: 0, last_turn_context_tokens: 0, last_turn_cache_read: 0,
        last_turn_output_tokens: 0, context_window_capacity: 200_000,
        context_capacity_authoritative: false, has_l3_context_telemetry: false, cost_microusd: 0,
        quota_5h: None, quota_7d: None, last_measured_tps: 0.0,
        prev_output_tokens_sample: (0, Instant::now()), pending_initial_paste: None,
        pending_initial_submit: None, snoozed_handoff_banner: false, lineage_badge: None,
        handoff_doc_path: None, review_report_doc_path: None, review_parent_id: None,
        review_sent_back_at: None, review_fallback_reason: None, parent_session_id: None,
        parent_native_session_id: None, parent_agent_kind: None, parent_account_id: None,
        parent_title: None, handoff_leg: 1, base_head_oid: None, latest_review_findings: None,
        last_persisted_review_findings: None, manual_unread: false,
        manual_unread_sticky: false, done_reviewed: false, created_at: 100, updated_at: 100,
        input_line_buf: d(), ime_composing: false, last_user_input_at: None,
        pending_orchestration_messages: d()
    )
}
fn mk_rec(id: &str, proj: &str, kind: Ak) -> PersistedSessionRecord {
    mk!(PersistedSessionRecord =>
        id: id.into(), project_path: proj.into(), title: id.into(), agent_kind: kind,
        model: default_model_for_agent(kind), created_at: 100, updated_at: 100, handoff_leg: 1; ..
    )
}
fn mk_step_in(id: &str, mode: WsMode, paths: Vec<String>) -> DispatchStepInput {
    mk!(DispatchStepInput =>
        step_id: id.into(), title: format!("Step {id}"), objective: format!("Objective {id}"),
        recommended_agent: "codex".into(), workspace_mode: mode, depends_on: d(),
        owned_paths: paths, verify_commands: d()
    )
}
fn mk_plan(summary: &str, mode: WsMode) -> DispatchPlanInput {
    mk!(DispatchPlanInput => summary: summary.into(), max_concurrent_workers: 2,
        steps: vec![mk_step_in("s1", mode, vec!["lib.rs".into()])])
}
fn c_plan(s: &str, m: WsMode) -> Cmd {
    mk!(Cmd::PlanSubmit => plan: mk_plan(s, m))
}
fn c_sp(r: &str, s: &str) -> Cmd {
    mk!(Cmd::Spawn => run_id: r.into(), step_id: s.into())
}
fn c_prs(r: &str, s: &str, sum: &str) -> Cmd {
    mk!(Cmd::PrSubmit => run_id: r.into(), step_id: s.into(), summary: sum.into(), verification_passed: true)
}
fn c_prr0(id: &str, dec: &str, cmt: &str) -> Cmd {
    mk!(Cmd::PrReview => pr_id: id.into(), decision: dec.into(), comment: cmt.into(),
        strategy: None, expected_head_commit: None, expected_revision: None)
}
fn c_prr_ok(pr: &LocalPr, cmt: &str, st: Option<MergeMode>) -> Cmd {
    mk!(Cmd::PrReview => pr_id: pr.pr_id.clone(), decision: "approve".into(), comment: cmt.into(),
        strategy: st, expected_head_commit: Some(pr.head_commit.clone()), expected_revision: Some(pr.revision))
}
fn c_fin(r: &str, s: &str) -> Cmd {
    mk!(Cmd::Finish => run_id: r.into(), summary: s.into())
}
fn c_send(r: &str, s: &str, m: &str) -> Cmd {
    mk!(Cmd::Send => run_id: r.into(), step_id: s.into(), message: m.into())
}
fn c_brd(r: &str, p: Option<&str>, k: Option<BoardEntryKind>) -> Cmd {
    mk!(Cmd::Board => run_id: r.into(), post: p.map(Into::into), kind: k)
}
fn mk_q(id: &str, lbl: &str, third: bool, pct: u8, rst: Option<i64>) -> QuotaWindowSample {
    mk!(QuotaWindowSample => bucket_id: id.into(), label: lbl.into(), display_title: id.into(),
        is_third_party: third, used_percent: pct, resets_at_epoch: rst)
}
fn mk_bundle(spec: &str, proj: &str) -> IndexedFileBundle {
    let p: Vec<&str> = spec.split('|').collect();
    mk!(IndexedFileBundle =>
        file_id: p[0].into(), agent_kind: p[1].into(), storage_root: p[2].into(),
        account_label: p[3].into(), native_session_id: p[4].into(), locator: p[5].into(),
        format: "jsonl".into(), origin: "cli".into(), project_path: proj.into(),
        native_created_at_us: Some(1_700_000_000_000_000), byte_offset: 128, file_dev: Some(1),
        file_ino: Some(1), file_size: 128, file_mtime_ns: 100, anchor_sha256: Some("abc".into()); ..
    )
}
fn mk_prompt(seq: u32, ts: i64, proj: &str, snip: &str) -> IndexedPromptRecord {
    mk!(IndexedPromptRecord => prompt_seq: seq, created_at_us: ts, project_path: proj.into(),
        snippet: snip.into(), line_number: 1, byte_len: 64; ..)
}
fn mk_msum(id: &str, cwd: &str, title: &str) -> MuxSessionSummary {
    mk!(MuxSessionSummary => session_id: id.into(), child_pid: std::process::id() as i32,
        rows: 24, cols: 80, cwd: cwd.into(), title: title.into(), exited: false, exit_code: 0,
        created_at_ms: 1_700_000_000_000, generation: 1, seq: 3, owner_client_id: None)
}
fn mk_reattach(id: &str, r: &str, k: Ak, title: &str, clean: Option<&str>) -> PendingMuxReattach {
    mk!(PendingMuxReattach => rec: mk_rec(id, r, k), mux_summary: mk_msum(id, r, title),
        verified_nid: None, clean_title: clean.map(Into::into))
}
fn reg_bl(sid: &str, kind: Ak, pri: &str, sec: Option<String>, excl: &str) {
    let bl = mk!(PendingBaselineCapture => kind, primary_cwd: pri.into(), secondary_cwd: sec,
        account_config_dir: None, max_mtime_exclusive: None, max_birthtime_exclusive: None,
        exclude_specific_id: Some(excl.into()), record_mtimes: true, resolved: d());
    pending_baseline_registry().lock().insert(sid.into(), bl);
}
fn mk_ast(kind: Ak, bin: Option<&str>, cfg: PathBuf, hooked: bool) -> AgentConnectionStatus {
    mk!(AgentConnectionStatus => kind, installed: true, binary_path: bin.map(PathBuf::from),
        config_path: cfg, hook_connected: hooked, backup_paths: d())
}
fn mk_acct(id: &str, kind: Ak, label: &str, dir: PathBuf) -> AgentAccount {
    mk!(AgentAccount => id: id.into(), agent_kind: kind, label: label.into(),
        config_dir: p_s(&dir), command_alias: None, expose_externally: false)
}
fn mk_step(id: &str, wsid: &str, st: StepState) -> OrchestrationStep {
    mk!(OrchestrationStep => step_id: id.into(), title: id.into(),
        workspace_mode: WsMode::InheritReadOnly, state: st, worker_session_id: Some(wsid.into()); ..)
}
fn mk_job(
    base: &str,
    r: &str,
    wt: Option<SessionWorktreeRecord>,
    br: &str,
    hd: &str,
) -> PrApproveBgJob {
    mk!(PrApproveBgJob => run_id: "r1".into(), pr_id: "pr1".into(), step_id: "s1".into(),
        comment: "ok".into(), strategy: None, workspace_mode: WsMode::SharedWorktree,
        worker_sid_opt: None, base_head: base.into(), pr_head_commit: hd.into(),
        pr_branch_name: br.into(), pr_title: "Edge PR".into(), repo_root: r.into(),
        ro_snap_path: None, wt_record: wt, running_companions: d(), listening_ports: d(),
        unsaved_drafts: d())
}
fn mux_ev(w: &mut UnixStream, rid: u64, event: MuxEvent) {
    let b = serde_json::to_vec(&mk!(MuxEventEnvelope => req_id: Some(rid), event)).unwrap();
    let _ = write_frame_no_flush(w, FRAME_TAG_EVENT_JSON, &b);
    let _ = w.flush();
}
fn mux_wel(ver: &str, pid: u32, dgen: &str, bid: &str, caps: &[&str]) -> MuxEvent {
    mk!(MuxEvent::Welcome => protocol_version: MUX_PROTOCOL_VERSION, daemon_version: ver.into(),
        daemon_pid: pid, exec_generation: 0, client_id: 1, sessions: d(), daemon_generation: dgen.into(),
        daemon_build_id: bid.into(), capabilities: scr(caps), last_tx_id: None)
}
fn mux_att(sid: String, pid: i32, cwd: &str, title: &str, own: bool, seed: &[u8]) -> MuxEvent {
    let mut g = snaildock_terminal::HostedGrid::new(24, 80, cwd);
    let _ = g.feed_bytes_collect_replies(seed);
    mk!(MuxEvent::Attached => session_id: sid, child_pid: pid, rows: 24, cols: 80, cwd: cwd.into(),
        title: title.into(), exited: false, exit_code: 0, replay_b64: d(),
        modes: None, generation: 1, seq: 3, owner_claimed: own,
        checkpoint: Some(Box::new(g.export_checkpoint(50))), used_binary_checkpoint: false)
}
fn spawn_mock_mux(
    sock: &Path,
    r_srv: String,
    idle: Option<Arc<AtomicBool>>,
    drop_rx: Option<Receiver<()>>,
) -> std::thread::JoinHandle<()> {
    let _ = fs::remove_file(sock);
    let listener = UnixListener::bind(sock).unwrap();
    std::thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let (mut buf, is_drop) = (Vec::new(), drop_rx.is_some());
        let pid = if is_drop {
            4321
        } else {
            std::process::id() as i32
        };
        while let Ok(Some(tag)) = read_frame_into(&mut s, &mut buf) {
            if tag != FRAME_TAG_REQUEST_JSON {
                continue;
            }
            let Ok(req) = serde_json::from_slice::<MuxRequestEnvelope>(&buf) else {
                continue;
            };
            let live = usize::from(!idle.as_ref().is_some_and(|i| i.load(Ordering::Relaxed))) * 3;
            let mut stop = false;
            let ev = match req.req {
                MuxRequest::Hello { .. } if is_drop => {
                    mux_wel(
                        "0.1.0",
                        9999,
                        "g-drop",
                        "b-drop",
                        snaildock_terminal::MUX_REQUIRED_CAPABILITIES,
                    )
                }
                MuxRequest::Hello { .. } => {
                    mux_wel(
                        "0.0.1-stale",
                        4242,
                        "gen-4242",
                        "b-1",
                        snaildock_terminal::MUX_REQUIRED_CAPABILITIES,
                    )
                }
                MuxRequest::Ping => mk!(MuxEvent::Pong => protocol_version: MUX_PROTOCOL_VERSION,
                    daemon_version: "0.0.1-stale".into(), daemon_pid: 4242, exec_generation: 0,
                    live_sessions: live, total_sessions: live,
                    daemon_generation: "gen-4242".into(), daemon_build_id: "b-1".into(),
                    last_tx_id: None, daemon_exe_sha256: None, daemon_build: None, daemon_code_fp: None),
                MuxRequest::Spawn {
                    session_id,
                    rows,
                    cols,
                    ..
                } => {
                    mk!(MuxEvent::Spawned => session_id, child_pid: pid, rows, cols)
                }
                MuxRequest::ListSessions => mk!(MuxEvent::SessionList => sessions: vec![
                    mk_msum("s-fg", &r_srv, "FG"),
                    mk_msum("s-bg", &r_srv, "BG"),
                    mk_msum("s-orphan", &r_srv, "Orphan Shell"),
                ]),
                MuxRequest::Attach {
                    session_id,
                    claim_input,
                    ..
                } => {
                    stop = is_drop;
                    let (cwd, t, own, seed): (&str, &str, bool, &[u8]) = if is_drop {
                        ("/tmp", "T", true, b"LAST_MUX_OUTPUT_MARKER\r\n")
                    } else {
                        (&r_srv, "MuxAttached", claim_input, b"MUX_LIVE_PROMPT\r\n")
                    };
                    mux_att(session_id, pid, cwd, t, own, seed)
                }
                MuxRequest::ClaimInput { session_id } => mk!(MuxEvent::InputClaimed =>
                    session_id, owner_claimed: true, generation: 1, seq: 3, was_subscribed: true,
                    rows: 24, cols: 80),
                MuxRequest::ShutdownIfIdle => {
                    stop = true;
                    mk!(MuxEvent::Ack => request: "shutdown".into())
                }
                _ => mk!(MuxEvent::Ack => request: "ok".into()),
            };
            mux_ev(&mut s, req.req_id, ev);
            if stop {
                if let Some(rx) = &drop_rx {
                    let _ = rx.recv_timeout(secs(3));
                }
                break;
            }
        }
    })
}
fn with_isolated_hub<F: FnOnce()>(f: F) {
    let _serial = TEST_RUNTIME_HUB_LOCK.lock();
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            *runtime_hub().lock() = GlobalRuntimeState::default();
            clear_all_session_input_guards_fast();
        }
    }
    let _g = Reset;
    *runtime_hub().lock() = GlobalRuntimeState::default();
    clear_all_session_input_guards_fast();
    f();
}

impl SnailDockCoordinator {
    fn ts(&self, id: &str) -> &ManagedSession {
        self.sessions.iter().find(|s| s.id == id).unwrap()
    }
    fn tsm(&mut self, id: &str) -> &mut ManagedSession {
        self.sessions.iter_mut().find(|s| s.id == id).unwrap()
    }
    fn tact(&self) -> Option<&str> {
        self.active_session_id.as_deref()
    }
    fn tproj(&self, p: &str) -> &ProjectEntry {
        self.projects.iter().find(|x| x.path == p).unwrap()
    }
    fn trun(&self, id: &str) -> &OrchestrationRun {
        let rs = &self.orchestration_store.runs;
        rs.iter().find(|r| r.run_id == id).unwrap()
    }
    fn trunm(&mut self, id: &str) -> &mut OrchestrationRun {
        let rs = &mut self.orchestration_store.runs;
        rs.iter_mut().find(|r| r.run_id == id).unwrap()
    }
    fn twsid(&self, rid: &str) -> String {
        self.trun(rid).steps[0].worker_session_id.clone().unwrap()
    }
    fn tpr0(&self, rid: &str) -> LocalPr {
        self.trun(rid).prs[0].clone()
    }
    fn twtm(&mut self, id: &str) -> &mut SessionWorktreeRecord {
        let ws = &mut self.worktree_store.worktrees;
        ws.iter_mut().find(|w| w.worktree_id == id).unwrap()
    }
    fn tadd(&mut self, id: &str, r: &str, k: Ak, st: Ss) -> &mut ManagedSession {
        self.sessions.push(mk_sess(id, r, k, st));
        self.sessions.last_mut().unwrap()
    }
    fn tpty(&mut self, id: &str, r: &str, k: Ak, st: Ss) -> Arc<PtyTerminal> {
        let p = spawn_cat();
        self.tadd(id, r, k, st).pty = Some(Arc::clone(&p));
        p
    }
    fn tseed(&mut self, id: &str, r: &str, k: Ak, seed: &[u8]) -> Arc<PtyTerminal> {
        let p = spawn_seeded(seed);
        self.tadd(id, r, k, Ss::Ready).pty = Some(Arc::clone(&p));
        p
    }
    fn tdone(&self) -> usize {
        self.sessions
            .iter()
            .filter(|s| s.needs_done_review())
            .count()
    }
    fn tclose(&mut self) {
        let ids: Vec<String> = self.sessions.iter().map(|s| s.id.clone()).collect();
        for id in ids {
            self.close_session(&id);
        }
    }
    fn tho(&mut self, id: &str, k: Ak, g: &str) -> Result<Option<String>> {
        self.request_handoff_with_scope(id, k, g, HandoffScope::RecentRecommended)
    }
    fn trev(
        &mut self,
        id: &str,
        d: &str,
        hd: Option<&str>,
        rv: Option<u64>,
    ) -> std::result::Result<Value, String> {
        self.review_local_pr(id, d, "ok", None, hd, rv)
    }
    fn trev_ok(&mut self, pr: &LocalPr) -> std::result::Result<Value, String> {
        let (h, r) = (Some(pr.head_commit.as_str()), Some(pr.revision));
        self.trev(&pr.pr_id, "approve", h, r)
    }
    fn trevd(
        &mut self,
        id: &str,
        d: &str,
        hd: Option<&str>,
        rv: Option<u64>,
    ) -> std::result::Result<Value, String> {
        self.review_local_pr_with_drafts(id, d, "x", None, hd, rv, vec![])
    }
    fn tprep(&self, pr: &LocalPr) -> std::result::Result<PrApproveBgJob, String> {
        let (h, r) = (Some(pr.head_commit.as_str()), Some(pr.revision));
        self.prepare_pr_approve_job(&pr.pr_id, "c", None, h, r, vec![])
    }
    fn tdel(&mut self, id: &str, m: &str, defer: bool) -> Wdo {
        self.deliver_worker_instruction_guarded(id, m, defer)
    }
    fn tfront(&self) -> (String, u64) {
        let (x, v) = self.front_pending_plan_snapshot_with_version().unwrap();
        (x.run_id, v)
    }
    fn tsearch(&self, q: &str, p: Option<&str>, lim: usize, cancel: bool) -> usize {
        let j = self.prompt_search_job(q.into(), p.map(Into::into), lim);
        j(Box::new(move || cancel)).hits.len()
    }
    fn tctl(&self, tok: &str, command: Cmd) -> Receiver<CtlResponse> {
        let id = self.ctl_identities.resolve(Some(tok)).unwrap_or_else(|| {
            mk!(TrustedCtlIdentity => session_id: "revoked".into(), role: CtlRole::Lead,
                depth: 0, run_id: None, step_id: None)
        });
        let (tx, rx) = channel();
        let request = mk!(CtlRequest => caller_token: Some(tok.into()), command);
        self.incoming_ctl.lock().push(mk!(IncomingCtlEnvelope =>
            request, trusted_identity: id, reply_tx: tx));
        rx
    }
    fn tuntil(&mut self, mut pred: impl FnMut(&Self) -> bool) {
        let ok = poll(300, 15, || {
            self.poll_ctl_requests();
            pred(self)
        });
        assert!(ok, "tuntil timed out");
    }
    fn twait(&mut self, rx: &Receiver<CtlResponse>) {
        let ok = poll(80, 15, || {
            self.poll_ctl_requests();
            rx.try_recv().is_ok_and(|r| {
                assert!(r.ok, "ctl failed: {:?}", r.error);
                true
            })
        });
        assert!(ok, "ctl response timed out");
    }
    fn tpump(&mut self) {
        let ok = poll(80, 10, || {
            self.poll_pending_handoff_distill();
            self.pending_handoff_distill.is_none()
        });
        assert!(ok, "pending_handoff_distill timed out");
    }
    fn tbl(&mut self) {
        poll(40, 10, || {
            self.poll_pending_handoff_distill();
            self.pending_handoff_distill
                .as_ref()
                .is_some_and(|p| p.baseline_ready)
        });
    }
    fn tspawn_ctl(&mut self, tok: &str, rid: &str) -> String {
        let rx = self.tctl(tok, c_sp(rid, "s1"));
        self.tuntil(|x| x.trun(rid).steps[0].worker_session_id.is_some());
        assert!(rx.recv().unwrap().ok);
        self.twsid(rid)
    }
    fn tctl_ok(&mut self, tok: &str, cmd: Cmd) {
        let rx = self.tctl(tok, cmd);
        self.poll_ctl_requests();
        assert!(rx.recv().unwrap().ok);
    }
    fn ttel(&self, sid: &str, t: LiveTranscriptTelemetry) {
        let m = HashMap::from([(sid.into(), t)]);
        *self.bg_output.lock() = Some(mk!(BgProbeOutput => telemetry_by_session: m; ..));
    }
    fn tproc(&self, pid: i32, p: PtyProcessTreeSample) {
        let m = HashMap::from([(pid, p)]);
        *self.bg_output.lock() = Some(mk!(BgProbeOutput => proc_trees: m; ..));
    }
    fn tsync(&self) {
        self.sync_settings_to_hub();
        self.sync_workspace_to_hub();
        self.sync_worktrees_to_hub();
        self.sync_orchestration_to_hub();
        self.sync_agents_to_hub();
    }
    fn tseed_hub(&self) {
        let mut h = runtime_hub().lock();
        h.revision = self.local_hub_revision.load(Ordering::Relaxed);
        h.settings_rev = self.local_settings_rev.load(Ordering::Relaxed);
        h.workspace_rev = self.local_workspace_rev.load(Ordering::Relaxed);
        h.worktree_rev = self.local_worktree_rev.load(Ordering::Relaxed);
        h.orchestration_rev = self.local_orchestration_rev.load(Ordering::Relaxed);
        h.agents_rev = self.local_agents_rev.load(Ordering::Relaxed);
        h.resources = Some(InitializedHubResources {
            storage: Arc::clone(&self.storage),
            orchestration_wait_hub: Arc::clone(&self.orchestration_wait_hub),
            ctl_identities: self.ctl_identities.clone(),
            incoming_ctl: Arc::clone(&self.incoming_ctl),
            completed_ctl_bg_ops: Arc::clone(&self.completed_ctl_bg_ops),
            in_flight_ctl_spawns: Arc::clone(&self.in_flight_ctl_spawns),
            in_flight_pr_approves: Arc::clone(&self.in_flight_pr_approves),
            pending_plan_approvals: Arc::clone(&self.pending_plan_approvals),
            usage_syncing: Arc::clone(&self.usage_syncing),
            incoming_hooks: Arc::clone(&self.incoming_hooks),
            quota_cache: Arc::clone(&self.quota_cache),
            quota_polling: Arc::clone(&self.quota_polling),
        });
    }
    fn thooks(&mut self, sid: &str, nid: &str, m: (Option<&str>, &str, Option<&str>), sp: &str) {
        for item in sp.split(';') {
            let (ev, body) = item.split_once('|').unwrap_or((item, "{}"));
            let h = mk!(HookEnvelope => event_id: String::new(), agent_kind: "claude".into(), event_name: ev.into(),
                native_session_id: Some(nid.into()), managed_session_id: Some(sid.into()),
                surface_id: m.0.map(Into::into), account_id: None, tty_name: None,
                cwd: Some(m.1.into()), model: Some("claude-opus-4-6".into()),
                model_display_name: m.2.map(Into::into), payload: serde_json::from_str(body).unwrap(),
                sent_at_ms: 1_700_000_000_000);
            self.incoming_hooks.lock().push(h);
            self.tick(false);
        }
    }
}

#[test]
fn session_telemetry_input_tracking_and_global_helpers() {
    let t0 = Instant::now();
    let mut prev = (100u64, t0);
    let t1 = update_measured_tps(0.0, &mut prev, 200, 0.5, t0 + secs(2));
    let ti = update_measured_tps(t1, &mut prev, 200, 0.5, t0 + secs(10));
    chk!((t1 - 50.0).abs() < 0.01; (ti - 50.0).abs() < 0.01);
    let mut s = mk_sess("s1", "/tmp/proj", Ak::Claude, Ss::Ready);
    assert_eq!(s.cache_hit_pct(), 0.0);
    (s.input_tokens, s.cache_read_tokens, s.output_tokens) = (1_000, 3_000, 500);
    chk!(s.total_tokens() == 4_500; (s.cache_hit_pct() - 75.0).abs() < 0.01; s.context_banner_thresholds() == (65.0, 80.0));
    s.apply_l2_context_telemetry(50_000, 0, 0, 200_000, false);
    assert!((s.context_fill_pct() - 25.0).abs() < 0.1);
    s.apply_l3_context_window(Some(1_000_000), Some(88.0));
    chk!(s.context_capacity_authoritative; s.is_context_near_limit(); s.context_banner_thresholds() == (50.0, 75.0));
    s.apply_l2_context_telemetry(60_000, 0, 0, 200_000, false);
    assert_eq!(s.context_window_capacity, 1_000_000);
    let upd = s.apply_model_update(Some("Opus 4.6 (1M context)"), None, Ak::Claude, false);
    chk!(upd; s.display_model_name().contains("Opus"));
    let sh = mk_sess("sh", "/tmp/proj", Ak::Shell, Ss::Ready);
    chk!(!sh.display_model_name().is_empty(); sh.is_generation_current(1); !sh.is_generation_current(2));
    s.track_user_input_bytes(b"hello world  \x17");
    assert_eq!(s.input_line_buf, "hello ");
    s.track_user_input_bytes(b"again\x1b\x7f");
    assert_eq!(s.input_line_buf, "hello ");
    s.track_user_input_bytes(b"\x1bOA\x1b[13;2u");
    assert!(s.is_user_input_active());
    s.track_user_input_bytes(b"\x1b[200~pasted_cmd\x1b[201~");
    assert!(s.input_line_buf.contains("pasted_cmd"));
    s.track_user_input_bytes(b"a\xffb\x03");
    assert!(s.input_line_buf.is_empty());
    s.track_user_paste_text("first line\nsecond", true);
    assert!(!s.input_line_buf.is_empty());
    s.track_user_input_bytes(b"\r");
    assert!(s.input_line_buf.is_empty());
    update_session_input_guard_fast("g-1", "typing", true, Some(777));
    chk!(is_session_input_active_fast("g-1"); read_session_input_guard_fast("g-1") == Some(("typing".into(), true)); last_session_user_submit_epoch("g-1") == 777);
    update_session_input_guard_fast("g-1", "", false, None);
    assert!(!is_session_input_active_fast("g-1"));
    remove_session_input_guard_fast("g-1");
    let e = TempTestEnv::new("helpers", false);
    let q = mk_q("3p-5h", "5h", true, 42, Some(1_900_000_000));
    let qm = QuotaCacheMap::from([((Ak::Agy, d()), (vec![q], Instant::now()))]);
    save_persisted_quota_cache(&e.data_dir, &qm);
    assert_eq!(
        load_persisted_quota_cache(&e.data_dir)[&(Ak::Agy, d())].0[0].used_percent,
        42
    );
    let raw = b"\x1b]0;Title\x07\x1b]8;;file:///a\x1b\\\x1b[32mHello\x1b[0m\x1b]8;;\x1b\\\r\nWorld";
    let st = strip_ansi_for_handoff_excerpt(raw, 50);
    chk!(st.contains("Hello"); st.contains("World"); !st.contains('\x1b'); truncate_inline_budget("abcdefghij", 5).len() <= 16);
    let pty = spawn_seeded(b"\xe2\x80\xa2 Working (5s \xe2\x80\xa2 esc to interrupt)\r\n");
    let s1 = inspect_pty_screen_signals_cached("sig-s1", Ak::Codex, &pty);
    let s2 = inspect_pty_screen_signals_cached("sig-s1", Ak::Codex, &pty);
    chk!(s1.actively_working; s2.actively_working);
    pty.terminate();
}

#[test]
fn handoff_markdown_titles_and_pty_screen_signal_tables() {
    for p in [
        DISTILL_PROMPT_ZH,
        DISTILL_PROMPT_EN,
        COMPACT_DISTILL_PROMPT_ZH,
        COMPACT_DISTILL_PROMPT_EN,
    ] {
        assert!(!p.contains('\n'));
    }
    chk!(
        default_handoff_child_title("重构终端 · 接棒 #2 · 第 3 棒", 4, "") == "重构终端 · 第 4 棒";
        default_handoff_child_title("Refactor · Handoff #2", 3, "Ship Release") == "Ship Release";
    );
    let e = TempTestEnv::new("ho-md", false);
    let doc = e.base.join("ho.md");
    let md1 = "# Phase Handoff · Auth Flow (Leg #2)\n- Source: Claude Code (claude-opus-4-6)\n- Source Session ID: `sess-abc-123`\n";
    wr(&doc, md1);
    let (n1, k1, t1) = parse_parent_info_from_handoff_doc(&p_s(&doc));
    let md2 = "# 阶段交接单 · 内核优化 (第 2 棒)\n- 原会话日志：`/Users/u/.gemini/antigravity-cli/brain/1111-2222/.system_generated/logs/transcript.jsonl`\n";
    let (n2, k2, t2) = parse_parent_info_from_handoff_markdown(md2);
    chk!(
        (n1.as_deref(), k1, t1.as_deref()) == (Some("sess-abc-123"), Some(Ak::Claude), Some("Auth Flow"));
        (n2.as_deref(), k2, t2.as_deref()) == (Some("1111-2222"), Some(Ak::Agy), Some("内核优化"));
    );
    for (lbl, exp) in [
        ("Antigravity", Some(Ak::Agy)),
        ("Claude Code", Some(Ak::Claude)),
        ("Codex CLI", Some(Ak::Codex)),
        ("CodeBuddy", Some(Ak::CodeBuddy)),
        ("Grok", Some(Ak::Grok)),
        ("Shell", Some(Ak::Shell)),
        ("Unknown", None),
    ] {
        assert_eq!(parse_agent_kind_label(lbl), exp);
    }
    let sub = scr(&["❯ ", "  2 local agents · ↓ to view"]);
    chk!(
        !pty_w(Ak::Shell, &["• Working (5s • esc to interrupt)"]);
        pty_w(Ak::Codex, &["• Working (12s • esc to interrupt)", "› "]);
        pty_w(Ak::Claude, &["✻ Thinking… (4s · esc to interrupt)"]);
        !pty_w(Ak::Codex, &["All done.", "› Ask Codex"]);
        detect_pty_active_subagent_count(Ak::Claude, &sub) == 2;
        pty_bg(Ak::Codex, &["› ", "  3 background terminals running"]) == 3;
    );
    for row in [
        "cx|shell|Would you like to run the following command?\n$ rm -rf target/tmp\n› 1. Yes, proceed (y)\n  3. No, and tell Codex what to do differently (esc)",
        "cx|apply_patch|Would you like to make the following edits?\n› 1. Yes, proceed (y)\n  2. No (esc)",
        "cl|approval|Do you want to proceed?\n❯ 1. Yes\n  2. Yes, and don't ask again\n  Esc to cancel",
        "cl|input|Pick target:\n❯ 1. Option A\nEnter to select · ↑/↓ to navigate · Esc to cancel",
        "cx||Would you like to run the following command?\n› 1. Yes, proceed\n› Ask Codex...",
    ] {
        let p: Vec<&str> = row.splitn(3, '|').collect();
        let k = if p[0] == "cx" { Ak::Codex } else { Ak::Claude };
        let exp = (!p[1].is_empty()).then_some(p[1]);
        let lines: Vec<String> = p[2].split('\n').map(str::to_string).collect();
        assert_eq!(detect_pty_waiting_approval(k, &lines).as_deref(), exp);
    }
}

#[test]
fn navigation_focus_history_projects_unread_and_window_scopes() {
    let e = TempTestEnv::new("nav", false);
    let mut c = e.coord();
    let (pa, pb) = (e.base.join("proj-a"), e.base.join("proj-b"));
    fs::create_dir_all(&pa).unwrap();
    fs::create_dir_all(&pb).unwrap();
    c.ensure_project(&p_s(&pa));
    c.ensure_project(&p_s(&pb));
    let (pa_s, pb_s) = (c.projects[0].path.clone(), c.projects[1].path.clone());
    c.reorder_project(&pb_s, &pa_s);
    assert_eq!(c.projects[0].path, pb_s);
    c.toggle_pin_project(&pa_s);
    assert_eq!(c.projects[0].path, pa_s);
    c.toggle_collapse_project(&pb_s);
    assert!(c.tproj(&pb_s).collapsed);
    c.tadd("s-run", &pa_s, Ak::Agy, Ss::Thinking);
    c.tadd("s-done-1", &pa_s, Ak::Agy, Ss::Done);
    c.tadd("s-done-2", &pb_s, Ak::Agy, Ss::Done);
    let sw = Ss::WaitingApproval("shell".into());
    c.tadd("s-wait", &pb_s, Ak::Agy, sw);
    c.active_session_id = Some("s-run".into());
    c.focus_history.record("s-run");
    chk!(c.jump_next_attention(); c.tact() == Some("s-wait"); !c.tproj(&pb_s).collapsed);
    chk!(c.tdone() == 2; c.jump_next_done(); c.tact() == Some("s-done-1"); c.tdone() == 1);
    chk!(c.jump_next_done(); c.tact() == Some("s-done-2"); c.tdone() == 0; !c.jump_next_done());
    assert_eq!(c.sessions[1].state, Ss::Done);
    c.handle_session_state_transition("s-done-1", "Done 1", Ak::Agy, &Ss::Done, Some("s-done-2"));
    assert_eq!(c.tdone(), 1);
    c.handle_session_state_transition("s-done-2", "Done 2", Ak::Agy, &Ss::Done, Some("s-done-2"));
    assert_eq!(c.tdone(), 1);
    c.sessions[2].done_reviewed = false;
    c.select_session("s-done-2");
    chk!(!c.sessions[2].needs_done_review(); c.jump_next_done(); c.tact() == Some("s-done-1"); c.tdone() == 0);
    chk!(c.jump_next_running(); c.tact() == Some("s-run"));
    c.select_session("s-done-1");
    c.select_session("s-done-2");
    chk!(c.navigate_focus_back(); c.tact() == Some("s-done-1"); c.navigate_focus_forward(); c.tact() == Some("s-done-2"));
    // Same-project Files <-> Agent toggle target resolution:
    // Active is `s-done-2` (project B); project A's most recently focused session is `s-done-1`.
    assert_eq!(
        c.preferred_visible_session_for_project(&pb_s).as_deref(),
        Some("s-done-2")
    );
    assert_eq!(
        c.preferred_visible_session_for_project(&pa_s).as_deref(),
        Some("s-done-1")
    );
    let pc_empty = e.base.join("empty-proj");
    fs::create_dir_all(&pc_empty).unwrap();
    let pc_s = pc_empty.to_string_lossy().into_owned();
    c.ensure_project(&pc_s);
    assert_eq!(c.preferred_visible_session_for_project(&pc_s), None);
    c.ping_pong_previous_session();
    c.cycle_session(1);
    c.cycle_session(-1);
    c.rename_session("s-done-1", "Custom Name");
    chk!(c.sessions[1].display_title() == "Custom Name"; c.mark_session_manual_unread("s-done-1"));
    c.disarm_manual_unread_on_leave("s-done-1");
    c.clear_unread_on_enter_if_not_sticky("s-done-1");
    chk!(!c.sessions[1].manual_unread; c.reorder_project_task(&pa_s, "s-done-1", "s-run"));
    // Cmd+1..9 ordering matches sidebar visual order (custom order + parent-child lineage + worktree).
    assert_eq!(
        c.ordered_visible_session_ids_for_project(&pa_s),
        vec!["s-done-1".to_string(), "s-run".to_string()]
    );
    assert_eq!(
        c.ordered_visible_session_ids_for_project(&format!("{pa_s}/")),
        vec!["s-done-1".to_string(), "s-run".to_string()]
    );
    assert!(c.ordered_visible_session_ids_for_project(&pc_s).is_empty());
    c.tadd("s-child", &pa_s, Ak::Agy, Ss::Ready);
    c.tsm("s-child").parent_session_id = Some("s-done-1".into());
    c.tsm("s-child").work_root_override = Some(format!("{pa_s}-wt"));
    assert_eq!(
        c.ordered_visible_session_ids_for_project(&pa_s),
        vec![
            "s-done-1".to_string(),
            "s-child".to_string(),
            "s-run".to_string()
        ]
    );
    assert_eq!(
        c.ordered_visible_session_ids_for_project(&format!("{pa_s}-wt")),
        vec![
            "s-done-1".to_string(),
            "s-child".to_string(),
            "s-run".to_string()
        ]
    );
    assert_eq!(
        c.ordered_visible_session_ids_for_project(&pb_s),
        vec!["s-done-2".to_string(), "s-wait".to_string()]
    );
    detach_session_in_scopes(&mut c.window_scopes, 2, "s-wait", &pb_s, &c.sessions);
    assert!(!c.is_session_visible("s-wait"));
    assert_eq!(
        c.ordered_visible_session_ids_for_project(&pb_s),
        vec!["s-done-2".to_string()]
    );
    c.window_slot_id = 2;
    chk!(c.is_isolated_window(); c.isolated_session_id().as_deref() == Some("s-wait"); c.visible_sessions().len() == 1; c.visible_projects().len() == 1);
    // Isolated window 2 only owns `s-wait` in project B, so project A has no visible sessions here.
    assert_eq!(c.preferred_visible_session_for_project(&pa_s), None);
    assert!(c.ordered_visible_session_ids_for_project(&pa_s).is_empty());
    assert_eq!(
        c.ordered_visible_session_ids_for_project(&pb_s),
        vec!["s-wait".to_string()]
    );
    assert_eq!(
        c.preferred_visible_session_for_project(&pb_s).as_deref(),
        Some("s-wait")
    );
}

#[test]
fn project_files_git_diff_gutter_porcelain_cache_and_classifier() {
    let e = TempTestEnv::new("git-files", true);
    let base_oid = inspect_git_head_oid(&e.repo).unwrap();
    e.rwr("src/nested/mod.rs", "pub mod a;\n");
    e.rwr(".hidden", "secret\n");
    let root = list_project_files_in_subdir(&e.repo, None, &["src".into()], false);
    let hid = list_project_files_in_subdir(&e.repo, None, &[], true);
    let sub = list_project_files_in_subdir(&e.repo, Some("src/nested"), &[], false);
    let trav = list_project_files_in_subdir(&e.repo, Some("../outside"), &[], false);
    chk!(
        root.iter().any(|i| i.rel_path == "src/nested");
        !root.iter().any(|i| i.name == ".hidden");
        hid.iter().any(|i| i.name == ".hidden");
        (sub[0].depth, sub[0].rel_path.as_str()) == (0, "src/nested/mod.rs");
        trav.iter().any(|i| i.name == "lib.rs");
    );
    for (p, exp) in [
        ("a.md", Fpk::Markdown),
        ("a.json", Fpk::Json),
        ("a.csv", Fpk::Csv),
        ("a.html", Fpk::Html),
        ("a.svg", Fpk::Svg),
        ("a.png", Fpk::Image),
        ("a.mp4", Fpk::Video),
        ("a.mp3", Fpk::Audio),
        ("a.pdf", Fpk::Pdf),
        ("a.sqlite", Fpk::Binary),
        ("a.rs", Fpk::Code),
    ] {
        assert_eq!(classify_file(Path::new(p)), exp);
    }
    let unborn = e.base.join("unborn");
    fs::create_dir_all(&unborn).unwrap();
    TempTestEnv::git(&unborn, &["init", "-b", "main"]);
    assert!(inspect_git_head_oid(&unborn).is_none());
    e.commit(&e.repo, "multi.txt", "l1\nl2\nl3\n", "add multi");
    assert_eq!(list_stage_commits(&e.repo, Some(&base_oid)).len(), 1);
    e.rwr("multi.txt", "l1\nl2_mod\nnew_a\nnew_b\n");
    e.rwr("bin.dat", b"\x00\x01\x02binary");
    assert!(list_git_changes(&e.repo).len() >= 3);
    for (f, n) in [
        ("multi.txt", "+l2_mod"),
        ("src/nested/mod.rs", "+pub mod a;"),
        ("bin.dat", "Binary file"),
        ("missing.xyz", "No textual diff"),
    ] {
        assert!(read_git_diff(&e.repo, f).contains(n));
    }
    let (s1, s2) = (
        inspect_git_summary_full(&e.repo),
        inspect_git_summary_full(&e.repo),
    );
    chk!(
        !inspect_git_line_gutter_marks(&e.repo, "multi.txt").is_empty();
        (s1.0.as_deref(), s1.1, s1.2, s1.3) == (Some("main"), s2.1, s2.2, s2.3);
    );
    update_git_window_activity(77, false, false);
    let _ = current_git_window_activity();
    remove_git_window_activity(77);
}

#[test]
fn prompt_search_busy_reasons_and_worktree_probe_roots() {
    let e = TempTestEnv::new("search-busy", true);
    let (mut c, r) = (e.coord(), e.r());
    for br in [
        BusyReason::Running,
        BusyReason::WaitingApproval,
        BusyReason::BackgroundTask,
        BusyReason::ListeningPorts(vec![3000, 8080]),
        BusyReason::UnsavedMarkdown,
        BusyReason::MarkdownConflict,
    ] {
        chk!(!br.label(Language::ZhHans).is_empty(); !br.label(Language::En).is_empty());
    }
    let wt_dir = e.base.join("wt-probe");
    fs::create_dir_all(&wt_dir).unwrap();
    let pty = c.tpty("s-live", &r, Ak::Codex, Ss::Thinking);
    let s = c.tsm("s-live");
    s.listening_ports = vec![5173];
    s.prompts = vec![(200, "Fix Dashboard quota layout".into())];
    s.work_root_override = Some(p_s(&wt_dir));
    c.push_bg_probe_input();
    chk!(
        c.busy_reasons_for_session_id("s-live").len() == 2;
        c.busy_sessions_snapshot(Some((Path::new("/tmp/draft.md"), true))).len() == 2;
        c.bg_input.lock().sessions[0].project_path == p_s(&wt_dir);
        c.tsearch("Dashboard", None, 20, true) == 0;
        c.tsearch("Dashboard", Some(&r), 20, false) == 1;
    );
    let mut b = mk_bundle(
        "f1|claude|/tmp/.claude|.claude|nid-idx-1|/tmp/.claude/nid-idx-1.jsonl",
        &r,
    );
    b.title = Some("Indexed Session".into());
    b.prompts = vec![mk_prompt(
        1,
        1_700_000_000_000_000,
        &r,
        "Indexed Dashboard token breakdown optimization",
    )];
    c.storage.ingest_indexed_files(&[b]).unwrap();
    assert_eq!(c.tsearch("Dashboard", None, 20, false), 2);
    pty.terminate();
}

#[test]
fn cross_review_attribution_final_report_and_all_send_back_outcomes() {
    let e = TempTestEnv::new("xreview", true);
    let (mut c, r) = (e.coord(), e.r());
    e.rwr("lib.rs", "pub fn val() -> i32 { 99 }\n");
    e.rwr("other.rs", "pub fn o() {}\n");
    let all = list_git_changes(&e.repo);
    let ts = mk!(SessionTouchedFiles => transcript_available: true, truncated_8mb: true,
        structured_paths: HashSet::from(["lib.rs".into()]); ..);
    let a1 = attribute_review_git_changes(&all, &ts);
    let tsh = mk!(SessionTouchedFiles => transcript_available: true,
        shell_hint_paths: HashSet::from(["other.rs".into()]); ..);
    let a2 = attribute_review_git_changes(&all, &tsh);
    chk!(
        matches!(a1.mode, Ram::SessionScoped { excluded_unrelated: 1 });
        a1.disclosure_note().unwrap().contains("8 MiB");
        !a1.heading().is_empty();
        matches!(a2.mode, Ram::ShellHeuristic { excluded_unrelated: 1 });
        attribute_review_git_changes(&all, &d()).fallback_reason().is_some();
    );
    let psid = c.spawn_session(&r, Ak::Codex, None).unwrap();
    let rsid = c
        .start_cross_review(&psid, Ak::Claude, "check concurrency locks")
        .unwrap();
    let orig_p = PathBuf::from(c.ts(&rsid).handoff_doc_path.clone().unwrap());
    let orig = fs::read_to_string(&orig_p).unwrap();
    let rev = c.tsm(&rsid);
    rev.state = Ss::Reviewing;
    rev.latest_review_findings = Some("### Findings\n- P1: missing guard".into());
    let sb = |x: &mut SnailDockCoordinator| x.send_review_back_to_parent_checked(&rsid);
    chk!(c.persist_final_review_report_if_ready(&rsid).is_none(); sb(&mut c) == Rbo::ReviewInProgress);
    c.tsm(&rsid).state = Ss::Done;
    chk!(c.reconcile_finalized_review_reports(); fs::read_to_string(&orig_p).unwrap() == orig; c.ts(&rsid).review_report_doc_path.is_some());
    c.tsm(&psid).state = Ss::Thinking;
    assert!(matches!(sb(&mut c), Rbo::ParentBusyCopied { .. }));
    c.tsm(&psid).state = Ss::Ready;
    assert!(matches!(sb(&mut c), Rbo::InjectedToParent { .. }));
    if let Some(p) = c.tsm(&psid).pty.take() {
        p.terminate();
    }
    assert!(matches!(sb(&mut c), Rbo::ParentNotReadyCopied { .. }));
    c.sessions.retain(|s| s.id != psid);
    assert!(matches!(sb(&mut c), Rbo::ParentDeletedCopied { .. }));
    c.tsm(&rsid).review_parent_id = None;
    assert_eq!(sb(&mut c), Rbo::ParentNotFound);
    c.close_session(&rsid);
}

#[test]
fn coordinator_tick_all_phases_and_shell_integration() {
    let e = TempTestEnv::new("tick", true);
    let (zdir, bashrc) = prepare_shell_integration_dir(&e.data_dir).unwrap();
    chk!(zdir.join(".zshrc").is_file(); zdir.join(".zshenv").is_file(); bashrc.is_file());
    let mut c = e.coord();
    c.settings.notifications_enabled = true;
    c.ensure_project(&e.r());
    let canon = c.projects[0].path.clone();
    let psh = c.tseed(
        "s-sh",
        &canon,
        Ak::Shell,
        b"\x1b]7;file://localhost/tmp\x07hi\r\n",
    );
    let sh_pid = psh.child_pid();
    c.tsm("s-sh").pending_initial_paste = Some(("echo hi".into(), Instant::now() - secs(3)));
    let pai = c.tpty("s-ai", &canon, Ak::Agy, Ss::Ready);
    c.active_session_id = Some("s-sh".into());
    let qs = vec![
        mk_q("3p-5h", "5h", true, 33, None),
        mk_q("3p-weekly", "7d", true, 44, None),
    ];
    c.quota_cache
        .lock()
        .insert((Ak::Agy, d()), (qs, Instant::now()));
    let now = Local::now().timestamp();
    let pt1 = mk!(PtyProcessTreeSample => detected_agent: Some(Ak::Codex),
        agent_pid: Some(sh_pid + 1), agent_cwd: Some(canon.clone()),
        agent_started_epoch: Some(123), agent_resume_id: Some("nid-resumed".into()),
        listening_ports: vec![8080]);
    let t1 = mk!(LiveTranscriptTelemetry => native_session_id: "conv-1".into(),
        agent_kind: Some(Ak::Agy), model: Some("claude-sonnet-4-6".into()),
        title: Some("Telemetry Bound Title".into()), prompt_count: 1,
        user_prompts: vec![(150, "First prompt".into())], input_tokens: 4_000, output_tokens: 600,
        cache_read_tokens: 2_000, last_turn_context_tokens: 6_000, context_window_capacity: 200_000,
        last_tool_name: Some("invoke_subagent".into()), subagent_running_count: 2,
        async_subagents_pending: true, updated_at_epoch: now; ..);
    let bg = mk!(BgProbeOutput =>
        git_by_project: HashMap::from([(canon.clone(), (Some("main".into()), 2, 15, 3))]),
        proc_trees: HashMap::from([(sh_pid, pt1)]),
        telemetry_by_session: HashMap::from([("s-ai".into(), t1)]); ..);
    *c.bg_output.lock() = Some(bg);
    chk!(
        c.tick(false); c.projects[0].git_dirty_count == 2;
        c.sessions[0].dynamic_agent_override == Some(Ak::Codex);
        c.sessions[1].native_session_id.as_deref() == Some("conv-1");
        c.sessions[1].quota_5h.as_ref().unwrap().used_percent == 33;
        c.sessions[1].state == Ss::SubagentRunning(2);
    );
    c.sessions[0].pending_initial_submit = Some(Instant::now() - ms(20));
    let t2 = mk!(LiveTranscriptTelemetry => native_session_id: "conv-1".into(),
        agent_kind: Some(Ak::Agy), last_event_is_done: true,
        latest_assistant_reply: Some("All tasks finished cleanly.".into()), updated_at_epoch: now; ..);
    c.ttel("s-ai", t2);
    c.tick(false);
    chk!(c.sessions[1].state == Ss::Done; !c.pending_notifications.is_empty());
    for i in 0..4 {
        let mut tm = HashMap::new();
        if i == 0 {
            let t3 = mk!(LiveTranscriptTelemetry => native_session_id: "conv-2".into(),
                agent_kind: Some(Ak::Agy), prompt_count: 1, updated_at_epoch: now; ..);
            tm.insert("s-ai".into(), t3);
        }
        let pt = HashMap::from([(sh_pid, d())]);
        *c.bg_output.lock() =
            Some(mk!(BgProbeOutput => proc_trees: pt, telemetry_by_session: tm; ..));
        c.tick(false);
    }
    chk!(c.sessions[0].dynamic_agent_override.is_none(); c.sessions[1].native_session_id.as_deref() == Some("conv-2"));
    let spec = concat!(
        r#"UserPromptSubmit|{"prompt":"Hook user prompt","context_window":{"total_input_tokens":1200,"total_output_tokens":300,"context_window_size":200000,"used_percentage":14.0},"cost":{"total_cost_usd":0.05}};"#,
        r#"PreToolUse|{"tool_name":"Bash"};PreToolUse|{"tool_name":"Task"};PostToolUse;"#,
        r#"PermissionRequest|{"tool_name":"Bash"};AuthRequired;RateLimited;Blocked;Interrupt;"#,
        r#"Notification|{"notification_type":"permission_prompt"};Notification|{"notification_type":"auth_success"};"#,
        r#"Notification|{"notification_type":"idle_prompt"};Stop;StopFailure|{"reason":"boom"}"#,
    );
    c.thooks(
        "s-ai",
        "conv-hook",
        (Some("surf-s-ai"), &canon, Some("Claude Opus 4.6")),
        spec,
    );
    assert!(c.sessions[1].has_l3_context_telemetry);
    c.show_toast("fresh");
    assert_eq!(c.active_toast().map(|(m, _)| m), Some("fresh"));
    assert!(!c.expire_toast_if_needed());
    c.last_toast = Some(("expired".into(), Instant::now() - secs(5)));
    assert!(c.active_toast().is_none());
    c.last_history_autosave = Instant::now() - secs(15);
    c.tick(true);
    assert!(c.last_toast.is_none());
    let tok = c.ctl_identities.issue_lead_token("s-ai");
    pai.terminate();
    wait_exited(&pai);
    c.tick(false);
    chk!(matches!(c.sessions[1].state, Ss::Stopped(_)); c.ctl_identities.resolve(Some(&tok)).is_none());
    psh.terminate();
}

#[test]
fn handoff_distill_fallbacks_skip_cancel_and_lineage() {
    let e = TempTestEnv::new("handoff", true);
    let (mut c, r) = (e.coord(), e.r());
    e.commit(&e.repo, "step1.rs", "pub fn s1() {}\n", "step 1");
    e.rwr("wip.rs", "pub fn wip() {}\n");
    let s1 = c.spawn_session(&r, Ak::Agy, None).unwrap();
    let ss = c.tsm(&s1);
    ss.native_session_id = Some("nid-leg-1".into());
    ss.prompts = vec![(100, "Initial leg 1 goal".into())];
    ss.apply_l3_context_window(Some(100_000), Some(92.0));
    c.request_handoff_with_scope(&s1, Ak::Codex, "Leg 2 Goal", HandoffScope::FullSession)
        .unwrap();
    c.tpump();
    let s2 = c.active_session_id.clone().unwrap();
    chk!(s2 != s1; c.ts(&s2).handoff_leg == 2);
    c.settings.language = Language::En;
    c.tsm(&s2).state = Ss::Stopped(0);
    c.tho(&s2, Ak::Agy, "Leg 3 Goal").unwrap();
    c.tpump();
    let s3 = c.active_session_id.clone().unwrap();
    c.settings.language = Language::ZhHans;
    chk!(
        c.ts(&s3).handoff_leg == 3; c.handoff_lineage_chain(&s3).len() == 3;
        c.parent_display_title(&s2).unwrap().1; c.can_jump_or_resume_parent_session(&s2);
        c.jump_or_resume_parent_session(&s2).as_deref() == Some(s1.as_str());
    );
    c.close_session(&s1);
    chk!(!c.parent_display_title(&s2).unwrap().1; c.jump_or_resume_parent_session(&s2).unwrap() != s1);
    let ast = mk_ast(
        Ak::Claude,
        Some("/bin/cat"),
        e.base.join("claude-settings.json"),
        true,
    );
    c.agent_statuses.push(ast);
    c.tsm(&s3).state = Ss::Ready;
    c.tho(&s3, Ak::Claude, "Cancel Me").unwrap();
    assert_eq!(c.tho(&s3, Ak::Claude, "Dup").unwrap(), None);
    c.cancel_pending_handoff_distill();
    assert!(c.pending_handoff_distill.is_none());
    c.tho(&s3, Ak::Claude, "Skip Me").unwrap();
    c.skip_pending_handoff_distill();
    c.tpump();
    c.tho(&s3, Ak::Claude, "Distill Me").unwrap();
    c.tbl();
    let op_id = {
        let p = c.pending_handoff_distill.as_mut().unwrap();
        p.pending_enter_at = Some(Instant::now() - ms(10));
        p.op_id
    };
    c.poll_pending_handoff_distill();
    let dist = Some("1. 目标：验收通过\n2. 决策：表驱动合并\n3. 下一步：覆盖率 >= 90%".into());
    let ev = mk!(HandoffBgEvent::DistillProbeResult => op_id, distilled: dist);
    c.handoff_bg_results.lock().push(ev);
    c.tpump();
    c.tclose();
}

#[test]
fn cold_workspace_restore_wake_dormant_reopen_locate_and_accounts() {
    let e = TempTestEnv::new("cold-accts", true);
    let r = e.r();
    {
        let mut ec = e.coord();
        ec.restore_or_bootstrap_workspace();
        ec.tclose();
    }
    let mut c = e.coord();
    c.storage
        .save_terminal_history("s-fg", b"historical terminal output\r\n")
        .unwrap();
    let mut r1 = mk_rec("s-fg", &r, Ak::Shell);
    r1.dynamic_agent_override = Some(Ak::Codex);
    let ws = mk!(WorkspacePersistState => projects: vec![r.clone()],
        active_session_id: Some("s-fg".into()), sessions: vec![r1, mk_rec("s-bg", &r, Ak::Codex)]; ..);
    c.storage.save_workspace_state(&ws).unwrap();
    c.restore_or_bootstrap_workspace();
    chk!(
        c.sessions.len() == 2; c.ts("s-fg").live_pty().is_some(); c.ts("s-bg").is_dormant();
        c.locate_prompt_in_terminal("s-bg", "anything") == Plr::SessionNotLive;
        c.wake_dormant_session("s-bg").unwrap();
    );
    let seeded = spawn_seeded(b"\xE2\x9D\xAF UniquePromptTarget42\r\n");
    if let Some(old) = c.tsm("s-bg").pty.replace(seeded) {
        old.terminate();
    }
    chk!(
        matches!(c.locate_prompt_in_terminal("s-bg", "UniquePromptTarget42"), Plr::JumpedToLine(_));
        c.locate_prompt_in_terminal("s-bg", "MissingPrompt999") == Plr::ScrollbackEvicted;
    );
    if let Some(old) = c.tsm("s-bg").pty.replace(spawn_alt(Path::new("/tmp"))) {
        old.terminate();
    }
    assert_eq!(
        c.locate_prompt_in_terminal("s-bg", "UniquePromptTarget42"),
        Plr::AltScreenActive
    );
    c.select_session("s-fg");
    c.send_input_to_active_keep_scroll(b"ls\r");
    c.paste_text_to_active("echo ok", true);
    c.paste_text_to_session("s-bg", "echo bg");
    let fs_in = [
        PathBuf::from("/tmp/path with spaces.rs"),
        PathBuf::from("/tmp/plain.rs"),
    ];
    assert_eq!(c.feed_files_to_session("s-fg", &fs_in), 2);
    for rng in [None, Some((12, 12)), Some((30, 10))] {
        assert!(c.throw_citation_to_active("src/lib.rs", rng).is_some());
    }
    c.close_session("s-bg");
    let reopened = c.reopen_last_closed_session().unwrap();
    let resumed = c
        .resume_native_session(&r, "nid-resume-99", Ak::Claude, Some("Resumed".into()))
        .unwrap();
    let cx_d = p_s(&e.base.join("acct-codex"));
    let cl_d = p_s(&e.base.join("acct-claude"));
    let (a1, a2) = (Some("cx-work".into()), Some("cx-work2".into()));
    c.add_agent_account(Ak::Codex, "Work".into(), cx_d.clone(), a1, false)
        .unwrap();
    c.add_agent_account(Ak::Claude, "Team".into(), cl_d, None, false)
        .unwrap();
    let cx_id = c.settings.agent_accounts[0].id.clone();
    let cl_id = c.settings.agent_accounts[1].id.clone();
    c.update_agent_account(&cx_id, "WorkUpdated".into(), cx_d, a2, false)
        .unwrap();
    c.set_default_agent_account(Ak::Codex, Some(cx_id.clone()));
    c.set_default_agent_account(Ak::Codex, None);
    let login_sid = c.launch_account_login_session(&cl_id).unwrap();
    assert!(c.ts(&login_sid).pending_initial_paste.is_some());
    c.settings.proxy.custom_url = "http://127.0.0.1:7890".into();
    c.detected_system_proxy = Some("http://127.0.0.1:1080".into());
    for (mode, exp) in [
        (ProxyMode::Off, None),
        (ProxyMode::Custom, Some("http://127.0.0.1:7890")),
        (ProxyMode::System, Some("http://127.0.0.1:1080")),
    ] {
        c.settings.proxy.mode = mode;
        assert_eq!(c.effective_proxy_url().as_deref(), exp);
    }
    c.save_settings_sync();
    c.record_milestone("first_handoff");
    let _ = c.all_cached_account_quotas();
    c.apply_rechecked_agents(vec![], Some("http://127.0.0.1:7890".into()));
    let acs = c.settings.agent_accounts.clone();
    let snap = SnailDockCoordinator::probe_settings_snapshot_bg(acs, Some(r.clone()));
    chk!(snap.loaded; snap.account_auth_states.len() == 2);
    c.remove_agent_account(&cx_id);
    c.remove_agent_account(&cl_id);
    e.rwr(".snaildock/worktree.toml", "setup = [\"echo ok\"]\n");
    let tc = &c.trusted_worktree_configs;
    let (psid, wt_rec, untrusted, _) =
        prepare_new_worktree_in_background(&e.data_dir, &r, "bg-wt", Some("main"), tc).unwrap();
    let manifest = untrusted.expect("untrusted manifest surfaced");
    let wt_id = wt_rec.worktree_id.clone();
    let ws1 = c
        .attach_prepared_worktree_session(psid, wt_rec, Ak::Shell, None, true)
        .unwrap();
    chk!(
        c.is_last_live_member_of_active_worktree(&ws1).is_some();
        c.mark_worktree_config_trusted(&wt_id, &manifest).unwrap().is_dir();
    );
    let ws2 = c
        .spawn_session_in_worktree(&wt_id, Ak::Codex, None, None, true)
        .unwrap();
    assert!(c.is_last_live_member_of_active_worktree(&ws1).is_none());
    let _ = c
        .collect_worktree_merge_plan_inputs(&wt_id, vec!["draft.md".into()])
        .unwrap();
    let cloned = c.clone_worktree_record(&wt_id).unwrap();
    c.retain_session_worktree(&wt_id);
    c.apply_updated_worktree_record(cloned, true);
    for sid in ["s-fg", &reopened, &resumed, &login_sid, &ws1, &ws2] {
        c.close_session(sid);
    }
}

#[test]
fn orchestration_local_pr_review_guards_drift_and_fail_closed() {
    let e = TempTestEnv::new("pr-guards", true);
    let (mut c, r) = (e.coord(), e.r());
    let base = git_head_oid(&e.repo).unwrap();
    let ld = |inl, p| load_local_pr_diff_from_data_dir_checked(&e.data_dir, inl, p);
    wr(
        &e.data_dir.join("orchestration_diffs/bad_utf8.diff"),
        b"\xff\xfe\xfd",
    );
    chk!(
        ld("inline", None).ok().as_deref() == Some("inline");
        ld("", None).ok().as_deref() == Some("");
        ld("", Some("orchestration_diffs/bad_utf8.diff")).is_err();
    );
    let wt = create_managed_worktree(&e.data_dir, &e.repo, "orch-s1", Some("main"), "w-1").unwrap();
    let (wt_id, wt_dir) = (wt.worktree_id.clone(), PathBuf::from(&wt.worktree_path));
    c.worktree_store.worktrees.push(wt);
    let plan = mk_plan("PR Guards", WsMode::SharedWorktree);
    let mut run =
        build_pending_orchestration_run("lead-1".into(), r, "main".into(), base, &plan).unwrap();
    (run.approved, run.state) = (true, RunState::Running);
    run.steps[0].state = StepState::Running;
    run.steps[0].worktree_id = Some(wt_id.clone());
    run.steps[0].worker_session_id = Some("w-1".into());
    let rid = run.run_id.clone();
    c.orchestration_store.runs.push(run);
    let h1 = e.commit(&wt_dir, "lib.rs", "pub fn val() -> i32 { 2 }\n", "v1");
    let sub = c.submit_local_pr(&rid, "s1", "v1", true).unwrap();
    let pr_id = sub["pr"]["pr_id"].as_str().unwrap().to_string();
    for (hd, rv) in [(None, Some(99)), (Some("bad_sha"), Some(1))] {
        assert!(c.trev(&pr_id, "approve", hd, rv).is_err());
    }
    let draft_p = wt_dir.join("notes.md");
    assert!(c
        .review_local_pr_with_drafts(
            &pr_id,
            "approve",
            "ok",
            None,
            Some(&h1),
            Some(1),
            vec![draft_p.to_string_lossy().into_owned()],
        )
        .is_err());
    c.in_flight_pr_approves.lock().insert(pr_id.clone());
    assert!(c.trev(&pr_id, "approve", Some(&h1), Some(1)).is_err());
    c.in_flight_pr_approves.lock().remove(&pr_id);
    let h2 = e.commit(&wt_dir, "lib.rs", "pub fn val() -> i32 { 3 }\n", "v2 drift");
    assert!(c.trev(&pr_id, "approve", Some(&h1), Some(1)).is_err());
    let pr = &c.orchestration_store.runs[0].prs[0];
    assert_eq!((pr.revision, pr.head_commit.as_str()), (2, h2.as_str()));
    let ref_lock = e.repo.join(".git/refs/heads/main.lock");
    wr(&ref_lock, "locked");
    assert!(c.trev(&pr_id, "approve", Some(&h2), Some(2)).is_err());
    fs::remove_file(&ref_lock).unwrap();
    assert_eq!(c.orchestration_store.runs[0].prs[0].state, PrState::Open);
    let fin = c
        .finalize_pr_approve_cleanup(&rid, &pr_id, "LGTM", h2, Some(&wt_id), Err("EBUSY".into()))
        .unwrap();
    assert_eq!(fin["cleanup_warning"].as_str(), Some("EBUSY"));
}

#[test]
fn ctl_identity_persistence_revocation_and_plan_approval_queue() {
    let e = TempTestEnv::new("ctl-queue", true);
    let (mut c, r) = (e.coord(), e.r());
    for id in ["lead-1", "lead-2"] {
        c.tpty(id, &r, Ak::Claude, Ss::Ready);
    }
    c.tadd("lead-dormant", &r, Ak::Claude, Ss::Ready)
        .runtime_phase = Phase::Dormant;
    let id_file = e.data_dir.join("ctl_identities.json");
    let boot = CtlIdentityRegistry::load_or_new(id_file.clone());
    let l1 = boot.issue_lead_token("lead-1");
    let l2 = boot.issue_lead_token("lead-2");
    let dorm = boot.issue_lead_token("lead-dormant");
    flush_ctl_identity_writes();
    assert!(!fs::read_to_string(&id_file).unwrap().contains(&l1));
    c.ctl_identities = CtlIdentityRegistry::load_or_new(id_file);
    let rx_d = c.tctl(&dorm, Cmd::Context);
    c.poll_ctl_requests();
    chk!(!rx_d.recv_timeout(secs(1)).unwrap().ok; c.ctl_identities.resolve(Some(&dorm)).is_none());
    let rx_ctx = c.tctl(&l1, Cmd::Context);
    let _rx_pa = c.tctl(&l1, c_plan("Plan A", WsMode::SharedWorktree));
    let rx_dup = c.tctl(&l1, c_plan("Plan A", WsMode::SharedWorktree));
    let _rx_pb = c.tctl(&l2, c_plan("Plan B", WsMode::InheritReadOnly));
    c.poll_ctl_requests();
    chk!(rx_ctx.recv().unwrap().ok; !rx_dup.recv().unwrap().ok; c.pending_plan_approval_count() == 2);
    let (ra, v0) = c.tfront();
    let v1 = c
        .mutate_pending_plan_checked(&ra, v0, |x| x.max_concurrent_workers = 3)
        .unwrap();
    assert!(c.approve_pending_plan_checked(&ra, v0).is_err());
    let rf = e.data_dir.join("orchestration_runs.json");
    wr(&rf, r#"{"schema_version":99,"runs":[]}"#);
    assert!(c.approve_pending_plan_checked(&ra, v1).is_err());
    fs::remove_file(&rf).unwrap();
    let (fid, fv) = c.tfront();
    let aid = c.approve_pending_plan_checked(&fid, fv).unwrap();
    assert_eq!(aid, ra);
    let brd = c_brd(&aid, Some("Kickoff note"), Some(BoardEntryKind::Note));
    let rx_b = c.tctl(&l1, brd);
    let rx_s = c.tctl(&l1, Cmd::Status { run_id: None });
    c.poll_ctl_requests();
    chk!(rx_b.recv().unwrap().ok; rx_s.recv().unwrap().ok);
    c.close_session("lead-1");
    c.close_session("lead-2");
}

#[test]
fn worker_lifecycle_slot_release_and_readonly_restore_isolation() {
    let e = TempTestEnv::new("worker-ro", true);
    let (mut c, r) = (e.coord(), e.r());
    let base = git_head_oid(&e.repo).unwrap();
    let mut plan = mk_plan("Worker Lifecycle", WsMode::InheritReadOnly);
    plan.max_concurrent_workers = 1;
    plan.steps
        .push(mk_step_in("s2", WsMode::InheritReadOnly, vec![]));
    let mut run =
        build_pending_orchestration_run("l1".into(), r.clone(), "main".into(), base.clone(), &plan)
            .unwrap();
    (run.approved, run.state) = (true, RunState::Running);
    run.steps[0].state = StepState::Running;
    run.steps[0].worker_session_id = Some("w-fail".into());
    c.orchestration_store.runs.push(run);
    c.tadd("w-fail", &r, Ak::Codex, Ss::Stopped(1));
    chk!(c.reconcile_orchestration_worker_lifecycle(); c.orchestration_store.runs[0].steps[0].state == StepState::Failed);
    c.orchestration_store.runs[0].steps[0].state = StepState::PrOpen;
    (c.sessions[0].state, c.sessions[0].runtime_phase) = (Ss::Ready, Phase::Dormant);
    let live = c.live_orchestration_session_ids();
    chk!(evaluate_spawn_guards_with_live_sessions(
        &c.orchestration_store.runs[0],
        "s2",
        0,
        Some(&live)
    )
    .is_ok());
    let ro = create_readonly_snapshot_worktree(&e.data_dir, &e.repo, &base, "ro-wake").unwrap();
    let ro_s = p_s(&ro);
    let s = c.tadd("w-ro", &r, Ak::Codex, Ss::Ready);
    s.runtime_phase = Phase::Dormant;
    s.work_root_override = Some(ro_s.clone());
    s.readonly_repo_root = Some(r.clone());
    chk!(
        c.resolve_session_restore_cwd(Ak::Codex, Some(&r), None, Some(&ro_s))
            .unwrap()
            == ro_s
    );
    remove_readonly_snapshot_worktree(&e.repo, &ro).unwrap();
    assert!(c.wake_dormant_session("w-ro").is_err());
    c.close_session("w-ro");
    assert!(c.reopen_last_closed_session().is_none());
}

#[test]
fn terminal_input_guard_and_deferred_rework_delivery() {
    let e = TempTestEnv::new("input-guard", false);
    let mut c = e.coord();
    let pty = c.tpty("w-cat", "/tmp", Ak::Codex, Ss::Done);
    c.active_session_id = Some("w-cat".into());
    chk!(!c.sessions[0].is_blocking_hot_update_input(false); !c.sessions[0].is_blocking_hot_update_input(true));
    c.send_input_to_active(b"partial user typing");
    chk!(!c.sessions[0].is_blocking_hot_update_input(false); c.sessions[0].is_blocking_hot_update_input(true));
    for m in ["Rework v1", "Rework v2"] {
        assert!(matches!(c.tdel("w-cat", m, true), Wdo::Deferred { .. }));
    }
    assert_eq!(c.sessions[0].pending_orchestration_messages.len(), 2);
    c.send_input_to_active(b"\x15");
    c.set_active_session_ime_composing(true);
    assert!(!c.flush_pending_orchestration_messages());
    c.set_active_session_ime_composing(false);
    chk!(c.flush_pending_orchestration_messages(); c.sessions[0].pending_orchestration_messages.len() == 1);
    c.sessions[0].state = Ss::Done;
    chk!(c.flush_pending_orchestration_messages(); c.sessions[0].pending_orchestration_messages.is_empty());
    pty.terminate();
}

#[test]
fn multi_window_hub_domain_sync_init_and_hot_handoff_lifecycle() {
    with_isolated_hub(|| {
        let e = TempTestEnv::new("hub-hot", true);
        let (mut w1, r) = (e.coord(), e.r());
        let sid = w1.spawn_session(&r, Ak::Shell, None).unwrap();
        w1.tseed_hub();
        w1.tsync();
        let mut w2 = SnailDockCoordinator::initialize().unwrap();
        assert_eq!(w2.sessions.len(), 1);
        w2.settings.font_size = 17.0;
        w2.save_settings();
        chk!(w1.pull_from_hub_if_newer(); w1.settings.font_size == 17.0);
        let mut wd = SnailDockCoordinator::initialize_detached_session(&sid).unwrap();
        chk!(
            wd.is_isolated_window(); w1.other_window_owning_session(&sid).is_some();
            !w1.other_windows_active_sessions_snapshot().is_empty();
        );
        w1.claim_session_to_this_window(&sid);
        wd.set_owns_terminal_stage(false);
        wd.release_window_slot();
        flush_all_sessions_to_disk();
        prepare_hot_detach_all("unit-test", 5);
        let bp =
            mk!(MuxPreflightProbe => has_client: true, error: Some("mux unreachable".into()); ..);
        assert!(!w1.preflight_hot_update_with_probe(Some(bp)).ok);
        w1.close_session(&sid);
        assert!(w1.preflight_hot_update_local_only().ok);
        let op = mk!(MuxPreflightProbe => has_client: true, daemon_pid: 4242,
            daemon_version: "0.1.0".into(), protocol_version: MUX_PROTOCOL_VERSION,
            live_session_count: 1, error: None);
        chk!(w1.preflight_hot_update_with_probe(Some(op)).mux_daemon_pid == 4242);
        w1.tadd("bg-1", &r, Ak::Codex, Ss::Ready).runtime_phase = Phase::Dormant;
        let re = mk_reattach("bg-1", &r, Ak::Codex, "bg-1", Some("bg-1"));
        w1.pending_background_reattaches.push_back(re);
        chk!(w1.drain_pending_background_reattaches(2) == 0; w1.background_reattach_failed.contains_key("bg-1"));
        let cat = spawn_cat();
        w1.background_reattach_in_flight.insert("bg-1".into());
        w1.background_reattach_results
            .lock()
            .push(("bg-1".into(), Ok(Arc::clone(&cat))));
        let _ = w1.drain_pending_background_reattaches(2);
        cat.terminate();
        let hsock = PathBuf::from(format!("/tmp/snaildock-hk-{}.sock", std::process::id()));
        let hq = Arc::new(Mutex::new(Vec::new()));
        let hsrv = start_hook_socket_server(&hsock, Arc::clone(&hq)).unwrap();
        {
            let mut cl = UnixStream::connect(&hsock).unwrap();
            let h = mk!(HookEnvelope => event_id: String::new(), agent_kind: "codex".into(), event_name: "Stop".into(),
                native_session_id: Some("n1".into()), managed_session_id: None, surface_id: None,
                account_id: None, tty_name: None, cwd: None, model: None,
                model_display_name: None, payload: json!({}), sent_at_ms: 1);
            writeln!(cl, "{}", serde_json::to_string(&h).unwrap()).unwrap();
            cl.flush().unwrap();
        }
        poll(30, 10, || !hq.lock().is_empty());
        assert_eq!(hq.lock().len(), 1);
        hsrv.stop_and_release();
        shutdown_all_sessions_and_muxd();
        w2.set_owns_terminal_stage(false);
        w1.set_owns_terminal_stage(false);
    });
}

#[test]
fn full_ipc_to_coordinator_orchestration_e2e_pipeline() {
    let e = TempTestEnv::new("e2e", true);
    let worker_py = e.base.join("worker_mock.py");
    let py = concat!(
        "#!/usr/bin/env python3\nimport json,os,socket,subprocess,sys\n",
        "def ctl(cmd):\n",
        "    req={'protocol_version':1,'caller_token':os.environ['SNAILDOCK_CTL_TOKEN'],'caller_depth':0,'command':cmd}\n",
        "    with socket.socket(socket.AF_UNIX,socket.SOCK_STREAM) as s:\n",
        "        s.connect(os.environ['SNAILDOCK_CTL_IPC']);s.sendall((json.dumps(req)+'\\n').encode());return json.loads(s.makefile().readline())\n",
        "r,st=os.environ['SNAILDOCK_ORCH_RUN_ID'],os.environ['SNAILDOCK_ORCH_STEP_ID']\n",
        "assert not ctl({'cmd':'context'})['ok'] and not ctl({'cmd':'finish','run_id':r,'summary':'spoof'})['ok']\n",
        "def cpr(code,m,sm):\n",
        "    open('lib.rs','w').write(code);subprocess.check_call(['/usr/bin/git','add','lib.rs']);subprocess.check_call(['/usr/bin/git','commit','-m',m])\n",
        "    assert ctl({'cmd':'pr_submit','run_id':r,'step_id':st,'summary':sm,'verification_passed':True})['ok']\n",
        "cpr('pub fn val() -> i32 { 2 }\\n','v1','v1')\n",
        "for l in sys.stdin:\n",
        "    if '返工' in l or 'doc' in l: cpr('/// v2\\npub fn val() -> i32 { 2 }\\n','v2','v2');break\n",
        "for _ in sys.stdin: pass\n",
    );
    wr_exec(&worker_py, py);
    let uid = &Uuid::new_v4().simple().to_string()[..8];
    let sock = PathBuf::from(format!("/tmp/snaildock-e2e-{uid}.sock"));
    let mut c = e.coord();
    c.test_ctl_socket_path = Some(sock.clone());
    c.test_agent_bin_override = Some(worker_py);
    let ic = Arc::clone(&c.incoming_ctl);
    let wh = Arc::clone(&c.orchestration_wait_hub);
    let srv = start_ctl_ipc_server(
        sock.clone(),
        ic,
        wh,
        c.ctl_identities.clone(),
        c.ui_wake_tx.clone(),
    )
    .unwrap();
    c.tpty("lead-e2e", &e.r(), Ak::Claude, Ss::Ready);
    let tok = c.ctl_identities.issue_lead_token("lead-e2e");
    let send_ipc = |t: &str, command: Cmd| -> std::thread::JoinHandle<CtlResponse> {
        let sp = sock.clone();
        let req = mk!(CtlRequest => caller_token: Some(t.into()), command);
        std::thread::spawn(move || {
            let mut s = UnixStream::connect(&sp).unwrap();
            writeln!(s, "{}", serde_json::to_string(&req).unwrap()).unwrap();
            s.flush().unwrap();
            let mut line = String::new();
            BufReader::new(s).read_line(&mut line).unwrap();
            serde_json::from_str(line.trim()).unwrap()
        })
    };
    let hp = send_ipc(&tok, c_plan("E2E Run", WsMode::SharedWorktree));
    c.tuntil(|x| x.pending_plan_approval_count() == 1);
    let rid = c.approve_pending_plan().unwrap();
    assert!(hp.join().unwrap().ok);
    let hs = send_ipc(&tok, c_sp(&rid, "s1"));
    c.tuntil(|x| x.trun(&rid).steps[0].worker_session_id.is_some());
    assert!(hs.join().unwrap().ok);
    c.tuntil(|x| !x.trun(&rid).prs.is_empty());
    let wsid = c.twsid(&rid);
    c.tsm(&wsid).state = Ss::Done;
    let prid = c.tpr0(&rid).pr_id;
    let hr = send_ipc(&tok, c_prr0(&prid, "request_changes", "add doc comment"));
    c.tuntil(|x| x.trun(&rid).prs[0].state == PrState::ChangesRequested);
    assert!(hr.join().unwrap().ok);
    c.tuntil(|x| x.trun(&rid).prs[0].revision >= 2);
    let pv2 = c.tpr0(&rid);
    let ha = send_ipc(&tok, c_prr_ok(&pv2, "LGTM", Some(MergeMode::FastForward)));
    c.tuntil(|x| x.trun(&rid).prs[0].state == PrState::ApprovedMerged);
    chk!(ha.join().unwrap().ok; fs::read_to_string(e.repo.join("lib.rs")).unwrap().contains("/// v2"));
    let hf = send_ipc(&tok, c_fin(&rid, "Shipped"));
    c.tuntil(|x| x.trun(&rid).state == RunState::Finished);
    assert!(hf.join().unwrap().ok);
    srv.stop_and_release();
    c.close_session("lead-e2e");
}

#[test]
fn full_initialize_bg_workers_hub_pull_and_fast_git_paths() {
    with_isolated_hub(|| {
        let e = TempTestEnv::new("init-bg", true);
        let (r, fh) = (e.r(), e.base.join("home"));
        fs::create_dir_all(&fh).unwrap();
        let _outer = EnvGuard::set(&[
            ("SNAILDOCK_DATA_DIR", os(&e.data_dir)),
            ("HOME", os(&fh)),
            ("SNAILDOCK_DISABLE_MUXD", os("1")),
        ]);
        let q = mk_q("5h", "5h", false, 25, None);
        let qm = QuotaCacheMap::from([((Ak::Codex, d()), (vec![q], Instant::now()))]);
        save_persisted_quota_cache(&e.data_dir, &qm);
        assert_eq!(load_persisted_quota_cache(&e.data_dir).len(), 1);
        update_git_window_activity(1, true, true);
        runtime_hub().lock().resources = None;
        let sock = PathBuf::from(format!("/tmp/isn-init-mux-{}.sock", std::process::id()));
        let _ = fs::remove_file(&sock);
        let _mux_guard = MuxdSocketCleanupGuard::new(sock.clone(), false);
        let cov = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/debug/snaildock-muxd");
        let mut w1 = {
            let mut vars: Vec<(&'static str, Option<&OsStr>)> = vec![
                ("SNAILDOCK_DISABLE_MUXD", None),
                ("SNAILDOCK_MUX_SOCK", os(&sock)),
            ];
            if cov.is_file() {
                vars.push(("SNAILDOCK_MUXD_BIN", os(&cov)));
            }
            let _ig = EnvGuard::set(&vars);
            SnailDockCoordinator::initialize().unwrap()
        };
        w1.ensure_project(&r);
        assert!(pty_w(Ak::Claude, &["esc to interrupt ·"]));
        for tp in ["/.claude/s.jsonl", "/.codex/s.jsonl", "/.codebuddy/s.jsonl"] {
            let md = format!("- Source transcript: `{tp}`\n");
            let _ = parse_parent_info_from_handoff_markdown(&md);
        }
        let _ = w1.tsearch("", None, 10, false);
        let wp = w1.tpty("pty-work-1", &r, Ak::Claude, Ss::Ready);
        wp.write_input(b"Working (esc to interrupt)\n");
        sleep(ms(60));
        reg_bl("pty-work-1", Ak::Claude, &r, None, "old-nid");
        let t_pw = mk!(LiveTranscriptTelemetry => native_session_id: "nid-pw-1".into(),
            last_tool_name: Some("Task".into()), subagent_running_count: 1; ..);
        w1.ttel("pty-work-1", t_pw);
        let _ = w1.tick(false);
        w1.tsm("pty-work-1").state = Ss::Ready;
        let t_pw2 = mk!(LiveTranscriptTelemetry => native_session_id: "nid-pw-1".into(); ..);
        w1.ttel("pty-work-1", t_pw2);
        let _ = w1.tick(false);
        if let Some(mc) = w1.mux_client.clone() {
            let mp = PtyTerminal::spawn_via_mux(
                mc,
                "mux-fg",
                "/bin/cat",
                &[],
                &e.repo,
                &[],
                12,
                80,
                None,
                None,
                None,
                false,
            );
            if let Ok(mpty) = mp {
                w1.tsm("pty-work-1").pty = Some(Arc::clone(&mpty));
                assert!(mpty.is_mux_backed());
                mpty.terminate();
            }
        }
        wp.terminate();
        w1.sessions.retain(|s| s.id != "pty-work-1");
        let na = w1.tadd("nav-a", &r, Ak::Claude, Ss::WaitingApproval("bash".into()));
        (na.custom_title, na.native_session_id) = (Some("Parent A".into()), Some("nid-pa".into()));
        w1.tadd("nav-b", &r, Ak::Claude, Ss::Ready).parent_title = Some("Offline Parent".into());
        chk!(w1.parent_display_title("nav-b") == Some(("Offline Parent".into(), false)));
        w1.tsm("nav-b").parent_session_id = Some("nav-a".into());
        chk!(w1.parent_display_title("nav-b") == Some(("Parent A".into(), true)));
        w1.select_session("nav-a");
        w1.select_session("nav-b");
        chk!(w1.navigate_focus_back(); w1.navigate_focus_forward(); w1.jump_next_attention());
        w1.sessions.retain(|s| s.id != "nav-a" && s.id != "nav-b");
        w1.active_session_id = None;
        w1.previous_session_id = None;
        w1.focus_history = d();
        let wc = TrustedCtlCaller::Session(mk!(TrustedCtlIdentity => session_id: "w".into(),
            role: CtlRole::Worker, depth: 1, run_id: Some("r1".into()), step_id: Some("s1".into())));
        let os_ref = &w1.orchestration_store;
        chk!(
            extract_positive_count_before_phrases("found 3 errors and 12 warnings", &["errors", "warnings"]) == 12;
            authorize_ctl_command(&wc, &Cmd::Ping, os_ref).is_ok();
            authorize_ctl_command(&TrustedCtlCaller::UserUi, &Cmd::Context, os_ref).is_ok();
        );
        for bad in [
            c_sp("r1", "s1"),
            c_prs("r2", "s2", ""),
            c_prs("r1", "s1", ""),
            c_send("r1", "s1", "hi"),
        ] {
            assert!(authorize_ctl_command(&wc, &bad, os_ref).is_err());
        }
        let bg_cat = w1.tpty("bg-cl-1", &r, Ak::Claude, Ss::Ready);
        reg_bl("bg-cl-1", Ak::Claude, &r, Some(p_s(&fh)), "excl-1");
        w1.push_bg_probe_input();
        let _ = w1.tho("bg-cl-1", Ak::Codex, "continue");
        w1.pending_handoff_distill = None;
        let mut w2 = SnailDockCoordinator::initialize().unwrap();
        sleep(ms(660));
        if let Ok(c) = MuxClient::connect(&sock, env!("CARGO_PKG_VERSION")) {
            c.shutdown_if_idle();
        }
        w1.mux_client = None;
        w2.mux_client = None;
        runtime_hub().lock().mux_client = None;
        bg_cat.terminate();
        if let Some(fsid) = w2.sessions.first().map(|s| s.id.clone()) {
            update_session_input_guard_fast(&fsid, "draft cmd", true, Some(1234));
            w2.sessions[0]
                .pending_orchestration_messages
                .push_back("queued-local".into());
        }
        w1.settings.ui_scale = 1.15;
        w1.tsync();
        chk!(w2.pull_from_hub_if_newer(); (w2.settings.ui_scale - 1.15).abs() < 1e-4);
        let cl_a = mk_acct("acc-cl", Ak::Claude, "Work", fh.join(".claude-work"));
        w1.settings.agent_accounts.push(cl_a);
        w1.tadd("live-cl", &r, Ak::Claude, Ss::Ready)
            .prompts
            .push((1_700_000_000, "Searchable live prompt".into()));
        w1.tadd("empty-cl", &r, Ak::Codex, Ss::Ready);
        assert_eq!(w1.tsearch("Searchable", None, 20, true), 0);
        let cf = fh.join(".claude-work/projects/test/nid-cold-1.jsonl");
        let cl_line = format!(
            "{{\"type\":\"user\",\"sessionId\":\"nid-cold-1\",\"cwd\":\"{r}\",\"timestamp\":\"2026-12-20T10:00:00Z\",\"message\":{{\"role\":\"user\",\"content\":\"Searchable cold transcript prompt\"}}}}\n"
        );
        wr(&cf, cl_line);
        let spec_c = format!(
            "f-cold|claude|{}|Work|nid-cold-1|{}",
            p_s(&fh.join(".claude-work")),
            p_s(&cf)
        );
        let mut bc = mk_bundle(&spec_c, &r);
        bc.title = Some("Cold Session".into());
        bc.native_created_at_us = Some(1_700_000_100_000_000);
        bc.events = vec![mk!(IndexedUsageEvent => record_key: "rk-cold".into(),
            usage_at_us: 1_700_000_100_000_000, day: "2026-12-20".into(),
            model: "claude-sonnet-4-6".into(), project_path: r.clone(), input_tokens: 80,
            output_tokens: 20, cache_read_tokens: 0, cache_write_tokens: 0, total_tokens: 100,
            cost_microusd: 50, price_fallback: false)];
        w1.storage.ingest_indexed_files(&[bc]).unwrap();
        let db = p_s(&e.data_dir.join("usage-index.db"));
        let _ = Command::new("sqlite3")
            .args([&db, "UPDATE usage_index_files SET parser_version = 1;"])
            .status();
        assert!(w1.tsearch("Searchable", Some(&r), 20, false) > 0);
        let mut bv3 = mk_bundle(
            "f-v3|codex|/tmp/.codex|.codex|nid-v3-99|/tmp/v3-indexed.jsonl",
            &r,
        );
        (bv3.file_dev, bv3.file_ino, bv3.file_mtime_ns) = (Some(2), Some(2), 200);
        bv3.anchor_sha256 = Some("def".into());
        bv3.native_created_at_us = Some(1_700_000_500_000_000);
        let mut pv3 = mk_prompt(0, 1_700_000_500_000_000, &r, "Searchable indexed v3 prompt");
        (pv3.byte_offset, pv3.byte_len, pv3.line_number) = (10, 42, 2);
        bv3.prompts = vec![pv3];
        w1.storage.ingest_indexed_files(&[bv3]).unwrap();
        assert!(w1.tsearch("Searchable", None, 20, false) >= 2);
        let _ = w1.connect_l3_hook(Ak::Claude);
        let _ = w1.disconnect_l3_hook(Ak::Claude);
        w1.refresh_usage_index();
        w1.projects.push(mk!(ProjectEntry => path: r.clone(), name: "repo".into(), git_branch: Some("main".into()); ..));
        assert!(!w1.visible_projects().is_empty());
        w1.sync_workspace_to_hub();
        let wi1 = SnailDockCoordinator::initialize_detached_session("live-cl").unwrap();
        assert!(!wi1.visible_projects().is_empty());
        let mut wi2 = SnailDockCoordinator::initialize_detached_session("live-cl").unwrap();
        wi2.register_project_in_current_scope(&r);
        wi2.register_session_in_current_scope("empty-cl", &r);
        assert!(w1.pull_from_hub_if_newer());
        wi1.release_window_slot();
        wi2.release_window_slot();
        let rtd = e.base.join("rt_nonfast");
        fs::create_dir_all(rtd.join(".git/reftable")).unwrap();
        chk!(!SnailDockCoordinator::resolve_repo_branch_head_fast(&p_s(&rtd)).1.is_empty(););
        let _ = inspect_git_head_oid(&rtd);
        e.rwr("huge_untracked.txt", "中\n".repeat(280_000));
        assert!(read_git_diff(&e.repo, "huge_untracked.txt").starts_with("--- /dev/null"));
        let _ = fs::remove_file(e.repo.join("huge_untracked.txt"));
        let now = Local::now().timestamp();
        let rl = format!(
            "{{\"timestamp\":\"2026-12-20T12:00:00Z\",\"type\":\"event_msg\",\"payload\":{{\"type\":\"token_count\",\"rate_limits\":{{\"primary\":{{\"used_percent\":15.0,\"window_minutes\":300,\"resets_at\":{}}},\"secondary\":{{\"used_percent\":30.0,\"window_minutes\":10080,\"resets_at\":{}}}}}}}}}\n",
            now + 3600,
            now + 86400
        );
        wr(&fh.join(".codex/sessions/2026/12/20/rollout-2026-12-20T12-00-00-019f3333-3333-7333-8333-333333333333.jsonl"), rl);
        w1.agent_statuses
            .push(mk_ast(Ak::Codex, None, fh.join(".codex"), false));
        let cx_a = mk_acct("acc-cx", Ak::Codex, "CxWork", fh.join(".codex"));
        w1.settings.agent_accounts.push(cx_a);
        let sh_pid = w1.tpty("sh-dyn", &r, Ak::Shell, Ss::Ready).child_pid();
        let agy_b = "⠋ Running subagents...\r\n".as_bytes();
        w1.tseed("agy-3p", &r, Ak::Agy, agy_b);
        w1.tsm("agy-3p").model = "claude-sonnet-4-6".into();
        let qs = vec![
            mk_q("3p-5h", "5h", true, 40, None),
            mk_q("3p-7d", "7d", true, 55, None),
        ];
        w1.quota_cache
            .lock()
            .insert((Ak::Agy, d()), (qs, Instant::now()));
        w1.quota_polling.store(false, Ordering::SeqCst);
        let pt_a = mk!(PtyProcessTreeSample => detected_agent: Some(Ak::Claude), agent_pid: Some(sh_pid),
            agent_started_epoch: Some(now), agent_cwd: Some(r.clone()); ..);
        let tel_a = mk!(LiveTranscriptTelemetry => native_session_id: "nid-agy-3p".into(),
            last_tool_name: Some("invoke_subagent".into()), subagent_running_count: 2,
            updated_at_epoch: now, prompt_count: 1, input_tokens: 500, output_tokens: 100; ..);
        let bg_a = mk!(BgProbeOutput => proc_trees: HashMap::from([(sh_pid, pt_a)]),
            telemetry_by_session: HashMap::from([("agy-3p".into(), tel_a)]); ..);
        *w1.bg_output.lock() = Some(bg_a);
        w1.tick(true);
        poll(40, 10, || !w1.quota_polling.load(Ordering::SeqCst));
        let pt_b = mk!(PtyProcessTreeSample => detected_agent: Some(Ak::Claude), agent_pid: Some(sh_pid),
            agent_started_epoch: Some(now), agent_resume_id: Some("nid-res-9".into()),
            agent_cwd: Some(r.clone()); ..);
        w1.tproc(sh_pid, pt_b);
        w1.tick(true);
        for _ in 0..4 {
            w1.tproc(sh_pid, d());
            w1.tick(true);
        }
        w1.set_window_activity_state(true, true);
        let _ = w1.pr_approve_lock_handle();
        let _ = (w1.take_ui_wake_receiver(), w1.ui_wake_sender());
        let _ = (w1.all_recent_native_sessions(5), w1.active_work_root());
        let _ = w1.discovered_account_dirs();
        chk!(
            !w1.focus_history.can_go_back(); !w1.focus_history.can_go_forward();
            w1.mux_client_clone().is_none(); w1.storage_data_dir() == e.data_dir.as_path();
            probe_mux_for_preflight(None).daemon_pid == 0;
        );
        let hdoc = e.base.join("parent-doc.md");
        let hmd = "# Phase Handoff · Offline Parent Title (Leg #1)\n- Source: Claude\n- Source Session ID: `nid-doc-parent`\n";
        wr(&hdoc, hmd);
        let hs = p_s(&hdoc);
        let sm = w1.tadd("lin-mid", &r, Ak::Claude, Ss::Ready);
        (sm.handoff_leg, sm.parent_title) = (2, Some("Offline Ancestor".into()));
        sm.handoff_doc_path = Some(hs.clone());
        let sc = w1.tadd("lin-child", &r, Ak::Codex, Ss::Ready);
        (sc.handoff_leg, sc.parent_session_id) = (3, Some("lin-mid".into()));
        let sr = w1.tadd("lin-rev", &r, Ak::Codex, Ss::Ready);
        (sr.review_parent_id, sr.handoff_doc_path) = (Some("lin-mid".into()), Some(hs.clone()));
        chk!(
            w1.handoff_lineage_chain("lin-mid").len() == 3;
            w1.handoff_lineage_chain("missing").is_empty();
            w1.handoff_lineage_chain("lin-rev").is_empty();
            w1.parent_display_title("lin-rev").is_some();
            w1.can_jump_or_resume_parent_session("lin-child");
            w1.can_jump_or_resume_parent_session("lin-mid");
            !w1.can_jump_or_resume_parent_session("missing");
            w1.jump_or_resume_parent_session("lin-child").as_deref() == Some("lin-mid");
            !w1.jump_or_resume_parent_session("lin-mid").unwrap().is_empty();
        );
        let mut wsd = mk!(WorkspacePersistState => active_session_id: Some("div-sh-1".into()); ..);
        for (i, dk) in [
            (1, Ak::Claude),
            (2, Ak::Codex),
            (3, Ak::CodeBuddy),
            (4, Ak::Agy),
        ] {
            let id = format!("div-sh-{i}");
            w1.storage
                .save_terminal_history(&id, b"prior shell output\n")
                .unwrap();
            let mut rec = mk_rec(&id, &r, Ak::Shell);
            rec.dynamic_agent_override = Some(dk);
            rec.native_session_id = Some(format!("nid-d-{i}"));
            rec.handoff_doc_path = Some(hs.clone());
            rec.model = "GPT-5.4 (High)".into();
            if i == 1 {
                rec.readonly_repo_root = Some(r.clone());
                rec.work_root_override = Some(r.clone());
            }
            wsd.sessions.push(rec);
        }
        w1.storage.save_workspace_state(&wsd).unwrap();
        let mut cdiv = e.coord();
        cdiv.restore_or_bootstrap_workspace();
        cdiv.shutdown_all_sessions_for_full_quit();
        let mk_ppa = |rid: &str, ld: &str, rev: u64| {
            let run = mk!(OrchestrationRun => run_id: rid.into(), lead_session_id: ld.into(),
                repo_root: r.clone(), base_branch: "main".into(); ..);
            mk!(PendingPlanApproval => run, revision: rev, reply_tx: Some(channel().0))
        };
        chk!(w1.approve_pending_plan_checked("none", 1).is_err(); w1.cancel_pending_plan_checked("none", 1).is_err());
        w1.pending_plan_approvals
            .lock()
            .push_back(mk_ppa("r-chk", "dead-lead", 7));
        chk!(
            w1.front_pending_plan_snapshot().is_some();
            w1.approve_pending_plan_checked("wrong", 7).is_err();
            w1.cancel_pending_plan_checked("wrong", 7).is_err();
            w1.approve_pending_plan_checked("r-chk", 7).is_err();
        );
        w1.pending_plan_approvals
            .lock()
            .push_back(mk_ppa("r-can", "live-cl", 8));
        w1.cancel_pending_plan();
        w1.tadd("wk-err", &r, Ak::Codex, Ss::Error("boom".into()));
        w1.tadd("wk-fail", &r, Ak::Codex, Ss::Ready).runtime_phase =
            Phase::Failed("spawn err".into());
        w1.tadd("wk-dorm", &r, Ak::Codex, Ss::Ready).runtime_phase = Phase::Dormant;
        w1.tadd("wk-run", &r, Ak::Codex, Ss::Thinking);
        let rec_run = mk!(OrchestrationRun => run_id: "r-rec".into(), lead_session_id: "live-cl".into(),
            repo_root: r.clone(), base_branch: "main".into(), max_concurrent_workers: 4,
            approved: true, state: RunState::Running, steps: vec![
                mk_step("s1", "wk-err", StepState::Running),
                mk_step("s2", "wk-fail", StepState::PrOpen),
                mk_step("s3", "wk-dorm", StepState::StandingBy),
                mk_step("s4", "wk-run", StepState::StandingBy),
            ]; ..);
        w1.orchestration_store.runs.push(rec_run);
        assert!(w1.reconcile_orchestration_worker_lifecycle());
        let app_s: Vec<&str> = "Do you want to proceed?\n  $ cargo test\n▸ 1. Yes, allow\n  2. No\nEnter to confirm · Esc to cancel · ↑/↓ to navigate".split('\n').collect();
        chk!(pty_app(Ak::Claude, &app_s).is_some(); pty_app(Ak::Claude, &["────────", "plain output", "────────"]).is_none());
        for ln in [
            "⠋ Running tests...",
            "Compacting (45%)",
            "Thinking (3s)",
            "12s • generating",
        ] {
            let _ = (pty_w(Ak::Claude, &[ln]), pty_w(Ak::Codex, &[ln]));
        }
        let mut trk = mk_sess("trk", &r, Ak::Shell, Ss::Ready);
        trk.track_user_input_bytes(b"\x1b[200~hi\xe4\xb8\xad\x1b[201~\x1b\rword1 word2\x1b\x7f\x1b[13;2u\x1bOA\x1bZab\x7f\x17\x01");
        trk.track_user_input_bytes(b"\x1b[200~\xff\x1b[201~ok\xff");
        chk!(trk.input_line_buf.contains("hi中"); trk.input_line_buf.ends_with("ok"));
        trk.pty = Some(spawn_alt(&e.repo));
        trk.track_user_input_bytes(b"vim_keys");
        assert!(trk.input_line_buf.is_empty());
        let mb = e.base.join("mock_bins");
        for bn in ["codex", "agy", "codebuddy", "claude"] {
            wr_exec(&mb.join(bn), "#!/bin/sh\nexit 0\n");
        }
        {
            let mp = format!("{}:/usr/bin:/bin", mb.display());
            let envs = [
                ("PATH", os(&mp)),
                ("SHELL", os("/bin/bash")),
                ("SNAILDOCK_MUXD_BIN", os("/nonexistent/muxd")),
            ];
            let _g = EnvGuard::set(&envs);
            for (k, rs, ip) in [
                (Ak::Shell, None, "echo hi"),
                (Ak::Codex, Some("rs-cx"), "do work"),
                (Ak::Agy, Some("rs-ag"), "do agy"),
                (Ak::CodeBuddy, Some("rs-cb"), "do cb"),
                (Ak::Grok, None, "fallback paste"),
            ] {
                let mut o = mk!(RestoreSpawnOptions => initial_prompt: Some(ip.into()); ..);
                o.extra_envs
                    .push(("SNAILDOCK_CTL_TOKEN".into(), "ignored".into()));
                let rs = rs.map(Into::into);
                let _ = w1.spawn_session_internal(
                    &r,
                    k,
                    None,
                    None,
                    None,
                    None,
                    None,
                    rs,
                    false,
                    Some(o),
                );
            }
        }
        w1.tpty("hk-s1", &r, Ak::Claude, Ss::Ready);
        let osc = format!("\x1b]7;file://localhost{r}\x07");
        w1.tseed("osc-sh", &r, Ak::Shell, osc.as_bytes());
        let hspec = concat!(
            r#"UserPromptSubmit|{"prompt":"Implement quota bars","model":{"displayName":"Claude Opus 4.6"},"context_window":{"total_input_tokens":2500,"total_output_tokens":600,"context_window_size":200000,"used_percentage":15.0},"cost":{"total_cost_usd":0.12}};"#,
            r#"PreToolUse|{"tool_name":"Task"};PreToolUse|{"tool_name":"Bash"};PostToolUse;"#,
            r#"PermissionRequest|{"command":"git status"};AuthRequired;RateLimited;Blocked;Interrupt;"#,
            r#"Notification|{"notification_type":"permission_prompt"};Notification|{"notification_type":"auth_login"};"#,
            r#"Notification|{"notification_type":"rate_limit"};Notification|{"notification_type":"idle"};StopFailure;Stop"#,
        );
        w1.thooks("hk-s1", "nid-hk-1", (None, &r, None), hspec);
        w1.tpty("p3-s", &r, Ak::Claude, Ss::WaitingApproval("Bash".into()));
        w1.tick(true);
        let p3 = w1.tsm("p3-s");
        p3.state = Ss::BackgroundRunning(2);
        p3.pty = Some(spawn_seeded(b"1 background task running\r\n"));
        w1.tick(true);
        w1.tsm("p3-s").pty = Some(spawn_seeded(b"all clear\r\n"));
        w1.tick(true);
        chk!(!w1.wake_dormant_session("missing-dormant").unwrap(); !w1.wake_dormant_session("hk-s1").unwrap());
        if let Some(lc) = w1.sessions.iter_mut().find(|s| s.id == "live-cl") {
            (lc.account_id, lc.native_session_id) =
                (Some("acc-cl".into()), Some("nid-cold-1".into()));
        }
        let _ = w1.start_cross_review_with_scope(
            "live-cl",
            Ak::Codex,
            "Audit security",
            HandoffScope::FullSession,
        );
        assert!(w1.tho("missing-src", Ak::Codex, "").is_err());
        let entries = vec![
            mk!(PromptSearchEntry => session_key: "s1".into(), is_live: true, agent_kind: Ak::Claude,
                project_path: r.clone(), session_title: "Quota Bar".into(), timestamp: 10,
                turn_index: 1, prompt_text: "Fix dashboard layout".into(), locator: None),
            mk!(PromptSearchEntry => session_key: "s2".into(), is_live: false, agent_kind: Ak::Codex,
                project_path: "/tmp/other".into(), session_title: "Other".into(), timestamp: 5,
                turn_index: 1, prompt_text: "Unrelated".into(), locator: None),
        ];
        chk!(
            filter_global_prompt_entries(&entries, "", Some(&r), 10).hits.len() == 1;
            filter_global_prompt_entries(&entries, "quota", None, 1).hits.len() == 1;
        );
        let ps = vec![
            ("a".into(), None),
            ("a1".into(), Some("a".into())),
            ("b".into(), None),
            ("c".into(), None),
        ];
        for (ord, src, dst) in [
            (vec!["a".into()], "a", "a"),
            (vec![], "a", "z"),
            (vec![], "a", "a1"),
        ] {
            assert!(reorder_project_task_order(&ps, &ord, src, dst).is_none());
        }
        let dn = reorder_project_task_order(&ps, &["a".into(), "a1".into()], "a", "c").unwrap();
        chk!(dn == ["b", "c", "a", "a1"]; reorder_project_task_order(&ps, &dn, "a", "b").unwrap() == ["a", "a1", "b", "c"]);
        let chg = vec![
            mk!(GitChangeItem => status: "M".into(), rel_path: "src/a.rs".into(), full_path: e.repo.join("src/a.rs")),
            mk!(GitChangeItem => status: "M".into(), rel_path: "src/b.rs".into(), full_path: e.repo.join("src/b.rs")),
        ];
        let tst = mk!(SessionTouchedFiles => transcript_available: true, truncated_8mb: true,
            structured_paths: HashSet::from(["src/a.rs".into()]); ..);
        let tsh = mk!(SessionTouchedFiles => transcript_available: true,
            shell_hint_paths: HashSet::from(["src/b.rs".into()]); ..);
        let fba = attribute_review_git_changes(&chg, &d());
        chk!(
            attribute_review_git_changes(&[], &d()).changes.is_empty();
            attribute_review_git_changes(&chg, &tst).disclosure_note().unwrap().contains("8 MiB");
            attribute_review_git_changes(&chg, &tsh).disclosure_note().unwrap().contains("Shell-attributed");
            fba.disclosure_note().is_some(); fba.fallback_reason().is_some();
        );
        for lang in [Language::En, Language::ZhHans] {
            for rp in [Some("/tmp/r.md"), None] {
                chk!(!build_review_send_back_prompt("Codex", rp, Some("Finding 1"), lang).is_empty(););
            }
        }
        for md in [
            "# 阶段交接单 · 中文标题 (第 2 棒)\n- 来源：Codex ( CLI )\n- 原会话日志：`/Users/x/.gemini/antigravity/brain/u1/t.jsonl`\n",
            "# Phase Handoff · T\n- Source transcript: `/Users/x/.gemini/antigravity/brain/u2/t.jsonl`\n",
        ] {
            let _ = parse_parent_info_from_handoff_markdown(md);
        }
        e.rwr("lib.rs", "pub fn init() {}\npub fn added() {}\n");
        assert!(!inspect_git_line_gutter_marks(&e.repo, "lib.rs").is_empty());
        TempTestEnv::git(&e.repo, &["checkout", "--", "lib.rs"]);
        w1.set_owns_terminal_stage(true);
        let _ = w1.all_cached_account_quotas();
        for aid in ["missing", "acc-cl", "acc-cx"] {
            let _ = w1.launch_account_login_session(aid);
        }
        if let Some(s) = w1.sessions.first_mut() {
            s.manual_unread = true;
        }
        let _ = (w1.jump_next_attention(), w1.navigate_focus_back());
        let _ = SnailDockCoordinator::probe_agents_and_proxy_bg();
        w1.shutdown_all_sessions_for_full_quit();
        w2.shutdown_all_sessions_for_full_quit();
        assert!(inspect_git_head_oid_fast(&e.repo).is_some());
        let (wf, gf) = (e.base.join("wt_packed"), e.base.join("fake_gitdir"));
        let gwr = |n, b: &str| wr(&gf.join(n), b);
        wr(&wf.join(".git"), format!("gitdir: {}\n", gf.display()));
        gwr("commondir", ".\n");
        gwr("HEAD", "ref: refs/heads/feat\n");
        assert_eq!(inspect_git_repo_branch_head_fast(&wf).unwrap().2, "");
        gwr(
            "packed-refs",
            "# pack-refs\n0123456789abcdef0123456789abcdef01234567 refs/heads/feat\n",
        );
        chk!(inspect_git_head_oid_fast(&wf).as_deref() == Some("0123456789ab"));
        gwr("HEAD", "fedcba9876543210fedcba9876543210fedcba98\n");
        assert_eq!(inspect_git_repo_branch_head_fast(&wf).unwrap().1, "HEAD");
        let tray: Vec<&str> = "output above\n❯ \n────────────────────\n● [13:14:28] cargo test\n  --workspace running\n● [13:14:00] old job done\n2 background tasks · ctrl+c".split('\n').collect();
        chk!(
            pty_bg(Ak::Agy, &tray) == 1; pty_w(Ak::Agy, &tray);
            pty_bg(Ak::Claude, &["❯ ", "3 bashes running"]) == 3;
            pty_w(Ak::Claude, &["✻ Thinking… (12s · esc to interrupt)"]);
            pty_w(Ak::Codex, &["⠋ Working (9s)"]);
        );
        w1.tclose();
        w2.set_owns_terminal_stage(false);
        w1.set_owns_terminal_stage(false);
        remove_git_window_activity(1);
    });
}

#[test]
fn mux_backed_reattach_orphan_adoption_bg_drain_and_stale_rotation() {
    let _hub_lock = TEST_RUNTIME_HUB_LOCK.lock();
    let e = TempTestEnv::new("mux-rt", false);
    let r = e.r();
    let uid = &Uuid::new_v4().simple().to_string()[..8];
    let sock = PathBuf::from(format!("/tmp/snaildock-rtmux-{uid}.sock"));
    let _mux_guard = MuxdSocketCleanupGuard::new(sock.clone(), true);
    let idle = Arc::new(AtomicBool::new(false));
    let server = spawn_mock_mux(&sock, r.clone(), Some(Arc::clone(&idle)), None);
    let client = MuxClient::connect(&sock, env!("CARGO_PKG_VERSION")).unwrap();
    let pf = probe_mux_for_preflight(Some(Arc::clone(&client)));
    chk!(is_mux_daemon_stale(&client); pf.has_client; pf.daemon_pid == 4242; pf.live_session_count == 3);
    let ho = e.data_dir.join("ho-parent.md");
    let hmd =
        "# 阶段交接单 · ParentTitle (第 2 棒)\n- 来源：Claude\n- 原会话 Session ID：`nid-p-1`\n";
    wr(&ho, hmd);
    let mut rec_fg = mk_rec("s-fg", &r, Ak::Codex);
    rec_fg.handoff_doc_path = Some(p_s(&ho));
    rec_fg.prompts = vec![(100, "First mux prompt".into())];
    let mut c = e.coord();
    let ws = mk!(WorkspacePersistState => projects: vec![r.clone()], recent_projects: vec![r.clone()],
        sessions: vec![rec_fg, mk_rec("s-bg", &r, Ak::Shell)], active_session_id: Some("s-fg".into()); ..);
    c.storage.save_workspace_state(&ws).unwrap();
    c.mux_client = Some(Arc::clone(&client));
    c.restore_or_bootstrap_workspace();
    chk!(
        c.sessions.len() == 3;
        c.reattached_mux_count == 3;
        c.muxd_status().is_some();
    );
    // Explicitly exercise async background reattach drain on a dormant mux session.
    c.tadd("s-bg-drain", &r, Ak::Shell, Ss::Ready).runtime_phase = Phase::Dormant;
    c.pending_background_reattaches.push_back(mk_reattach(
        "s-bg-drain",
        &r,
        Ak::Shell,
        "BGDrain",
        None,
    ));
    assert_eq!(c.drain_pending_background_reattaches(2), 0);
    poll(40, 15, || c.drain_pending_background_reattaches(2) > 0);
    assert!(c.pending_background_reattaches.is_empty());
    c.mark_all_mux_sessions_for_resync();
    c.tick(false);
    sleep(ms(80));
    let _ = c.spawn_session(&r, Ak::Shell, None).unwrap();
    c.tadd("s-dormant-mux", &r, Ak::Shell, Ss::Ready)
        .runtime_phase = Phase::Dormant;
    let re = mk_reattach("s-dormant-mux", &r, Ak::Shell, "DMux", None);
    c.pending_background_reattaches.push_back(re);
    assert!(c.wake_dormant_session("s-dormant-mux").unwrap());
    idle.store(true, Ordering::Relaxed);
    c.sessions.clear();
    c.last_mux_rotate_check = Instant::now() - secs(20);
    {
        let _g = EnvGuard::set(&[("SNAILDOCK_MUX_SOCK", os(&sock))]);
        c.maybe_rotate_stale_idle_mux_daemon_async();
        let _ = server.join();
        shutdown_and_reap_muxd_at(&sock, true);
    }
    chk!(probe_mux_for_preflight(Some(Arc::clone(&client))).error.is_some(););
}

#[test]
fn deep_handoff_distill_tick_reconciliation_and_pr_approve_edges() {
    let e = TempTestEnv::new("deep-edges", true);
    let (mut c, r) = (e.coord(), e.r());
    let ssh = c.spawn_session(&r, Ak::Shell, None).unwrap();
    c.tho(&ssh, Ak::Shell, "From shell").unwrap();
    c.tpump();
    let sai = c.spawn_session(&r, Ak::Claude, None).unwrap();
    c.tsm(&sai).state = Ss::Thinking;
    c.tho(&sai, Ak::Codex, "Busy parent").unwrap();
    c.tpump();
    let s = c.tsm(&sai);
    (s.state, s.native_session_id) = (Ss::Ready, Some("nid-distill-1".into()));
    s.latest_review_findings = Some("baseline-old".into());
    c.tho(&sai, Ak::Codex, "Cached fast distill").unwrap();
    c.tbl();
    c.tsm(&sai).state = Ss::Thinking;
    c.poll_pending_handoff_distill();
    let s = c.tsm(&sai);
    s.state = Ss::Done;
    s.latest_review_findings = Some("Fresh distilled summary from cached telemetry!".into());
    c.pending_handoff_distill.as_mut().unwrap().idle_since = Some(Instant::now() - secs(5));
    c.tpump();
    let s = c.tsm(&sai);
    (s.state, s.latest_review_findings) = (Ss::Ready, None);
    c.tho(&sai, Ak::Codex, "Timeout distill").unwrap();
    c.tbl();
    c.pending_handoff_distill.as_mut().unwrap().started_at = Instant::now() - secs(120);
    c.tpump();
    let pe = c.tpty("s-mid-exit", &r, Ak::Codex, Ss::Ready);
    c.tho("s-mid-exit", Ak::Codex, "Mid exit").unwrap();
    pe.terminate();
    wait_exited(&pe);
    c.tpump();
    let psk = c.tpty("s-skip-live", &r, Ak::Codex, Ss::Ready);
    c.tho("s-skip-live", Ak::Codex, "Skip live").unwrap();
    c.skip_pending_handoff_distill();
    c.tpump();
    psk.terminate();
    for lang in [Language::ZhHans, Language::En] {
        c.settings.language = lang;
        let req = mk!(HandoffFinalizeRequest => from_session_id: sai.clone(), target_agent: Ak::Codex,
            next_goal: "Continue with fallback anchor".into(), scope: HandoffScope::FullSession,
            distilled_summary: None, fallback_reason: Some("manual".into()), in_place: false);
        let fb = mk!(HandoffFallbackContext => initial_goal_anchor: Some("Ship workspace handoff improvements".into()),
            total_user_prompts: 5, recent_user_prompts: vec![(5, "Trim redundant tests".into())],
            latest_assistant_reply: Some("Coverage >= 90%".into()), transcript_path: None);
        let ctx = mk!(HandoffBgContext => transcript_path: Some(e.data_dir.join("orig.jsonl")),
            fallback_ctx: fb, changes: d(), branch_disp: "main".into(),
            stage_commits: vec!["abc1234 feat: step".into()]);
        let _ = c.complete_handoff_session_with_context(req, ctx);
    }
    c.settings.language = Language::ZhHans;
    let ex_b = b"\x1b[32mRecent terminal log line for handoff excerpt\x1b[0m\r\n";
    let ps = c.tseed("s-nonid", &r, Ak::Codex, ex_b);
    let _pc = c.tpty("s-compact", &r, Ak::Codex, Ss::Thinking);
    let sc = c.tsm("s-compact");
    sc.custom_title = Some("My Active Task".into());
    sc.native_session_id = Some("old-bloated-conv".into());
    sc.context_window_capacity = 200_000;
    sc.last_turn_context_tokens = 180_000;
    sc.snoozed_handoff_banner = true;
    let nb = c.sessions.len();
    let rec_sc = HandoffScope::RecentRecommended;
    c.request_in_place_context_compact("s-compact", rec_sc)
        .unwrap();
    chk!(c.pending_handoff_distill.is_none(); c.sessions.len() == nb; c.ts("s-compact").state == Ss::Thinking);
    c.tsm("s-compact").state = Ss::Ready;
    c.active_session_id = Some("s-compact".into());
    c.request_in_place_context_compact("s-compact", rec_sc)
        .unwrap();
    c.tpump();
    let cmp = c.ts("s-compact");
    let doc = cmp.handoff_doc_path.clone().expect("compact doc attached");
    chk!(
        c.sessions.len() == nb; c.tact() == Some("s-compact");
        !c.can_jump_or_resume_parent_session("s-compact");
        c.handoff_lineage_chain("s-compact").len() == 1;
        cmp.custom_title.as_deref() == Some("My Active Task"); cmp.last_turn_context_tokens == 0;
        !cmp.snoozed_handoff_banner; cmp.native_session_id.is_none(); cmp.parent_native_session_id.is_none();
        cmp.excluded_native_ids.contains("old-bloated-conv");
        Path::new(&doc).file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("compact-"));
        fs::read_to_string(&doc).unwrap().starts_with("# 会话上下文压缩摘要 · ");
        parse_parent_info_from_handoff_doc(&doc) == (None, None, None);
    );
    if let Some(p) = cmp.live_pty() {
        p.terminate();
    }
    c.tho("s-nonid", Ak::Codex, "No-nid post-idle").unwrap();
    let p = c.pending_handoff_distill.as_mut().unwrap();
    let past = Instant::now() - secs(10);
    (p.saw_busy, p.idle_since, p.started_at) = (true, Some(past), past);
    c.tpump();
    ps.terminate();
    let pcx = c.tpty("s-cx-rich", &r, Ak::Codex, Ss::Thinking);
    let now = Local::now().timestamp();
    for (sp, bp, tool, done) in [
        (true, false, None, false),
        (false, true, None, false),
        (false, false, Some("mcp.spawn_agent"), false),
        (false, false, Some("Bash"), false),
        (false, false, None, true),
    ] {
        let t = mk!(LiveTranscriptTelemetry => native_session_id: "cx-nid-9".into(),
            agent_kind: Some(Ak::Codex), model: Some("gpt-5.4".into()), title: Some("Rich Codex Title".into()),
            input_tokens: 4_000, output_tokens: 1_200, cache_read_tokens: 1_000,
            last_turn_context_tokens: 5_000, context_window_capacity: 272_000,
            context_window_capacity_explicit: true, prompt_count: 2,
            subagent_running_count: usize::from(sp || tool.is_some()), async_subagents_pending: sp,
            background_task_running_count: usize::from(bp), async_tasks_pending: bp,
            last_tool_name: tool.map(Into::into), last_event_is_done: done,
            quota_5h: Some(mk_q("5h", "5h", false, 40, Some(now - 10))),
            quota_7d: Some(mk_q("7d", "7d", false, 15, Some(now + 3600))),
            user_prompts: vec![(now, "Prompt A".into())], latest_assistant_reply: Some("Reply A".into()),
            measured_turn_tps: 48.5, updated_at_epoch: now; ..);
        c.ttel("s-cx-rich", t);
        c.tick(false);
    }
    pcx.terminate();
    assert!(c.cancel_pending_plan_checked("none", 1).is_err());
    let tok0 = c.ctl_identities.issue_lead_token(&sai);
    let _ = c.tctl(&tok0, c_plan("CancelCheck", WsMode::SharedWorktree));
    c.poll_ctl_requests();
    let frid = c.tfront().0;
    chk!(c.cancel_pending_plan_checked("wrong-id", 99).is_err(); c.cancel_pending_plan_checked(&frid, 1).is_ok());
    let tc = &c.trusted_worktree_configs;
    let (_, mut wt, _, _) =
        prepare_new_worktree_in_background(&e.data_dir, &r, "pr-edges", Some("main"), tc).unwrap();
    let bh = git_head_oid(&e.repo).unwrap();
    let job = |w: Option<SessionWorktreeRecord>, b: &str, h: &str| mk_job(&bh, &r, w, b, h);
    let wtj = |b: &str, h: &str| job(Some(wt.clone()), b, h);
    for bad in [
        job(None, "x", &bh),
        wtj("wrong-branch", &bh),
        wtj(&wt.branch_name, &bh),
    ] {
        assert!(matches!(execute_pr_approve_git_bg(&bad), Pbo::Failed(_)));
    }
    let wtp = PathBuf::from(&wt.worktree_path);
    let wth = e.commit(&wtp, "edge.rs", "pub fn e() {}\n", "edge commit");
    chk!(matches!(execute_pr_approve_git_bg(&wtj(&wt.branch_name, &bh)), Pbo::DriftRefreshed { .. }););
    let mut dirty = wtj(&wt.branch_name, &wth);
    dirty.unsaved_drafts = vec![p_s(&wtp.join("edge.rs"))];
    assert!(matches!(execute_pr_approve_git_bg(&dirty), Pbo::Failed(_)));
    e.commit(&e.repo, "main_extra.rs", "pub fn m() {}\n", "main advance");
    let Pbo::DriftRefreshed { new_head, .. } =
        execute_pr_approve_git_bg(&wtj(&wt.branch_name, &wth))
    else {
        panic!("expected DriftRefreshed after rebase");
    };
    chk!(matches!(execute_pr_approve_git_bg(&wtj(&wt.branch_name, &new_head)), Pbo::Merged { .. }););
    let _ = remove_managed_worktree_forced(&mut wt, true);
    let tok1 = c.ctl_identities.issue_lead_token(&sai);
    let _ = c.tctl(&tok1, c_plan("SyncOrch", WsMode::InheritReadOnly));
    c.poll_ctl_requests();
    let rid = c.approve_pending_plan().unwrap();
    let head = git_head_oid(&e.repo).unwrap();
    let ros = create_readonly_snapshot_worktree(&e.data_dir, &e.repo, &head, "s1").unwrap();
    let wp = c.tpty("w-sync-1", &r, Ak::Codex, Ss::Ready);
    let stp = &mut c.trunm(&rid).steps[0];
    (stp.state, stp.worker_session_id) = (StepState::Running, Some("w-sync-1".into()));
    stp.readonly_snapshot_path = Some(p_s(&ros));
    chk!(c.send_to_orchestration_worker(&rid, "s1", "Run audit").is_ok(););
    c.submit_local_pr(&rid, "s1", "Audit ready", true).unwrap();
    let pr0 = c.tpr0(&rid);
    for (dec, hd, rv) in [
        ("bogus", None, None),
        ("request_changes", None, Some(99)),
        ("request_changes", Some("deadbeef"), None),
        ("approve", Some("deadbeef"), Some(pr0.revision)),
    ] {
        assert!(c.trevd(&pr0.pr_id, dec, hd, rv).is_err());
    }
    chk!(
        c.trevd(&pr0.pr_id, "approve", Some(&pr0.head_commit), Some(pr0.revision)).is_ok();
        c.finish_orchestration_run(&rid, "Done").is_ok();
    );
    wp.terminate();
    let ab = mk!(PreparedSpawnWorkspace::ReadOnlySnapshot => ro_path: p_s(&e.base.join("nonexistent-ro")));
    SnailDockCoordinator::cleanup_aborted_prepared_spawn_workspace(Some(r.clone()), ab);
    let bscr = b"\r\n\xe2\x9d\xaf \r\n2 background tasks\r\n";
    let pscr = c.tseed("s-blk", &r, Ak::Claude, bscr);
    let sb = c.tsm("s-blk");
    sb.input_line_buf = "typing".into();
    sb.pending_orchestration_messages.push_back("msg".into());
    assert!(!c.preflight_hot_update_local_only_for(true).ok);
    c.tsm("s-blk").ime_composing = true;
    assert!(!c.preflight_hot_update_local_only_for(false).ok);
    c.tick(true);
    pscr.terminate();
    chk!(matches!(c.tdel("missing-w", "hi", false), Wdo::Unavailable { .. }););
    c.tadd("w-dorm", &r, Ak::Codex, Ss::Thinking).runtime_phase = Phase::Dormant;
    assert!(matches!(c.tdel("w-dorm", "hi", true), Wdo::Deferred { .. }));
    c.tsm("w-dorm").state = Ss::Ready;
    chk!(matches!(c.tdel("w-dorm", "hi", false), Wdo::Unavailable { .. }););
    let ltok = c.ctl_identities.issue_lead_token(&sai);
    let _ = (c.tctl(&ltok, Cmd::Context), c.tctl(&ltok, Cmd::Ping));
    let _ = c.tctl(&ltok, c_plan("RO-E2E", WsMode::InheritReadOnly));
    let rx_dup = c.tctl(&ltok, c_plan("DupPlan", WsMode::InheritReadOnly));
    c.poll_ctl_requests();
    chk!(!rx_dup.recv().unwrap().ok; !c.preflight_hot_update_local_only().ok);
    let ro_rid = c.approve_pending_plan().unwrap();
    assert!(c.orchestration_run_for_session(&sai).is_some());
    let _ = c.tctl(&ltok, mk!(Cmd::Status => run_id: Some(ro_rid.clone())));
    let b_st = c_brd(&ro_rid, Some("Kickoff"), Some(BoardEntryKind::Status));
    let _ = (
        c.tctl(&ltok, b_st),
        c.tctl(&ltok, c_brd(&ro_rid, None, None)),
    );
    let rw1 = c.tspawn_ctl(&ltok, &ro_rid);
    assert!(c.orchestration_run_for_session(&rw1).is_some());
    let _ = c.tctl(&ltok, c_send(&ro_rid, "s1", "Audit"));
    c.poll_ctl_requests();
    let wtok = c.ctl_identities.issue_worker_token(&rw1, &ro_rid, "s1");
    let rx_prs = c.tctl(&wtok, c_prs(&ro_rid, "s1", "RO findings"));
    c.tuntil(|x| !x.trun(&ro_rid).prs.is_empty());
    assert!(rx_prs.recv().unwrap().ok);
    let ro_pr = c.tpr0(&ro_rid);
    c.trev(&ro_pr.pr_id, "request_changes", None, None).unwrap();
    c.sessions.retain(|s| s.id != rw1);
    assert!(c.reconcile_orchestration_worker_lifecycle());
    c.tctl_ok(&ltok, c_sp(&ro_rid, "s1"));
    let rw2 = c.twsid(&ro_rid);
    let wtok2 = c.ctl_identities.issue_worker_token(&rw2, &ro_rid, "s1");
    let _ = c.tctl(&wtok2, c_prs(&ro_rid, "s1", "RO v2"));
    c.tuntil(|x| x.trun(&ro_rid).prs[0].revision >= 2);
    let rp2 = c.tpr0(&ro_rid);
    let rx_app = c.tctl(&ltok, c_prr_ok(&rp2, "Approved RO", None));
    c.tuntil(|x| x.trun(&ro_rid).steps[0].state == StepState::Completed);
    assert!(rx_app.recv().unwrap().ok);
    let rx_fin = c.tctl(&ltok, c_fin(&ro_rid, "RO Done"));
    c.twait(&rx_fin);
    let ((tx1, rx1), (tx2, rx2), (tx3, rx3)) = (channel(), channel(), channel());
    c.completed_ctl_bg_ops.lock().extend([
        mk!(CompletedCtlBgOp::SpawnWorkspaceReady => run_id: ro_rid.clone(), step_id: "s1".into(),
            caller_depth: 0, pending_sid: "ps1".into(), is_rework_recovery: false,
            workspace_result: Err("git worktree add failed".into()), reply_tx: tx1),
        mk!(CompletedCtlBgOp::PrSubmitReady => run_id: ro_rid.clone(), step_id: "s1".into(),
            summary: "bad".into(), verification_passed: false, branch_name: "main".into(),
            evidence_result: Err("git diff failed".into()), reply_tx: tx2),
        mk!(CompletedCtlBgOp::PrApproveCleanupDone => run_id: ro_rid.clone(), pr_id: "pr-missing".into(),
            comment: "c".into(), merged_head: "abc".into(), wt_id_opt: Some("wt-1".into()),
            cleanup_result: Err("ebusy".into()), reply_tx: tx3),
    ]);
    let rx_bpr = c.tctl(&ltok, c_prr0("nonexistent-pr", "approve", "c"));
    let rx_bfin = c.tctl(&ltok, c_fin(&ro_rid, "already finished"));
    c.poll_ctl_requests();
    for rx in [rx1, rx2, rx3, rx_bpr, rx_bfin] {
        assert!(!rx.recv().unwrap().ok);
    }
    let _ = c.tctl(&ltok, c_plan("WT Rework Run", WsMode::SharedWorktree));
    c.poll_ctl_requests();
    let wrid = c.approve_pending_plan().unwrap();
    let sp_key = (wrid.clone(), "s1".into());
    c.in_flight_ctl_spawns.lock().insert(sp_key);
    let rx_inf = c.tctl(&ltok, c_sp(&wrid, "s1"));
    let rx_norun = c.tctl(&ltok, c_sp("no-run", "s1"));
    c.poll_ctl_requests();
    chk!(!rx_inf.recv().unwrap().ok; !rx_norun.recv().unwrap().ok);
    c.in_flight_ctl_spawns.lock().clear();
    let ww1 = c.tspawn_ctl(&ltok, &wrid);
    let wid = c.trun(&wrid).steps[0].worktree_id.clone().unwrap();
    c.tsm(&ww1).pty = Some(spawn_cat());
    let wdir = PathBuf::from(&c.worktree_by_id(&wid).unwrap().worktree_path);
    e.commit(&wdir, "lib.rs", "pub fn v1() {}\n", "wt v1");
    let wtok = c.ctl_identities.issue_worker_token(&ww1, &wrid, "s1");
    let rx_wprs = c.tctl(&wtok, c_prs(&wrid, "s1", "WT v1"));
    c.twait(&rx_wprs);
    let wpr = c.tpr0(&wrid);
    chk!(c.prepare_pr_approve_job(&wpr.pr_id, "c", None, None, None, vec![]).is_err(););
    c.in_flight_pr_approves.lock().insert(wpr.pr_id.clone());
    chk!(c.tprep(&wpr).is_err(); c.trevd(&wpr.pr_id, "request_changes", None, None).is_err());
    c.in_flight_pr_approves.lock().clear();
    let orig_br = c.worktree_by_id(&wid).unwrap().branch_name.clone();
    let orig_wp = c.worktree_by_id(&wid).unwrap().worktree_path.clone();
    c.twtm(&wid).branch_name = "mismatch-br".into();
    assert!(c.tprep(&wpr).is_err());
    c.twtm(&wid).branch_name = orig_br;
    c.twtm(&wid).worktree_path = "/nonexistent/wt-dir".into();
    assert!(c.tprep(&wpr).is_err());
    c.twtm(&wid).worktree_path = orig_wp;
    c.sessions.retain(|s| s.id != ww1);
    chk!(
        c.reconcile_orchestration_worker_lifecycle();
        c.trev(&wpr.pr_id, "invalid_decision", None, None).is_err();
        c.trevd(&wpr.pr_id, "request_changes", None, None).unwrap()["rework_delivery"] == "unavailable";
        c.trevd(&wpr.pr_id, "request_changes", None, None).is_err();
        c.tprep(&wpr).is_err();
    );
    c.tctl_ok(&ltok, c_sp(&wrid, "s1"));
    let ww2 = c.twsid(&wrid);
    c.tsm(&ww2).pty = Some(spawn_cat());
    let wtok2 = c.ctl_identities.issue_worker_token(&ww2, &wrid, "s1");
    let _ = c.tctl(&wtok2, c_prs(&wrid, "s1", "WT v2"));
    c.tuntil(|x| x.trun(&wrid).prs[0].revision >= 2);
    let wpr2 = c.tpr0(&wrid);
    assert!(c.trev_ok(&wpr2).is_err());
    c.tsm(&ww2).state = Ss::Done;
    c.trev_ok(&wpr2).unwrap();
    let rx_wf = c.tctl(&ltok, c_fin(&wrid, "WT Done"));
    c.twait(&rx_wf);
    c.tclose();
}

#[test]
fn muxd_disconnect_marks_stopped_and_wake_preserves_context_and_history() {
    let _hub_lock = TEST_RUNTIME_HUB_LOCK.lock();
    let e = TempTestEnv::new("mux-drop-resume", true);
    let sock = e.data_dir.join("drop-mux.sock");
    let _mux_guard = MuxdSocketCleanupGuard::new(sock.clone(), true);
    let (drop_tx, drop_rx) = channel::<()>();
    let server = spawn_mock_mux(&sock, d(), None, Some(drop_rx));
    let client = MuxClient::connect(&sock, env!("CARGO_PKG_VERSION")).unwrap();
    let mpty = PtyTerminal::attach_via_mux_with_options(
        Arc::clone(&client),
        "s-drop-1",
        true,
        false,
        None,
    )
    .unwrap();
    let mut c = e.coord();
    c.mux_client = Some(Arc::clone(&client));
    let s = c.tadd("s-drop-1", &e.r(), Ak::Shell, Ss::Ready);
    s.custom_title = Some("Keep My Title".into());
    s.native_session_id = Some("nid-keep-42".into());
    s.prompts = vec![(100, "Original Prompt".into())];
    s.pty = Some(Arc::clone(&mpty));
    c.active_session_id = Some("s-drop-1".into());
    let _ = drop_tx.send(());
    server.join().unwrap();
    let dl = Instant::now() + secs(2);
    while (!mpty.is_exited() || client.is_connected()) && Instant::now() < dl {
        sleep(ms(10));
    }
    chk!(mpty.is_exited(); mpty.exit_code() == -1);
    c.tick(false);
    let st = c.ts("s-drop-1");
    chk!(st.state == Ss::Stopped(-1); st.runtime_phase == Phase::Exited(-1); c.wake_dormant_session("s-drop-1").unwrap());
    let res = c.ts("s-drop-1");
    let saved = c.storage.load_terminal_history("s-drop-1").unwrap();
    chk!(
        res.custom_title.as_deref() == Some("Keep My Title");
        res.native_session_id.as_deref() == Some("nid-keep-42");
        (res.prompts.len(), res.process_generation) == (1, 2);
        String::from_utf8_lossy(&saved).contains("LAST_MUX_OUTPUT_MARKER");
    );
    c.close_session("s-drop-1");
}

#[test]
fn multi_window_hub_optimistic_merge_preserves_concurrent_sessions_and_deletions() {
    let _g = TEST_RUNTIME_HUB_LOCK.lock();
    let e = TempTestEnv::new("hub-merge", false);
    let mut w1 = e.coord();
    let p1 = e.r();
    let p2 = p_s(&e.base.join("repo2"));
    fs::create_dir_all(&p2).unwrap();
    w1.tadd("s1", &p1, Ak::Shell, Ss::Ready);
    w1.tseed_hub();
    w1.tsync();

    let mut w2 = SnailDockCoordinator::initialize().unwrap();
    assert_eq!(w2.sessions.len(), 1);

    // Window 2 spawns s2 in p2 and publishes to Hub (workspace_rev advances)
    w2.tadd("s2", &p2, Ak::Codex, Ss::Ready);
    w2.tsm("s1")
        .pending_orchestration_messages
        .push_back("from-w2".into());
    w2.sync_workspace_to_hub();

    // Window 1 is stale (has NOT pulled w2's changes yet), spawns s3, and syncs!
    w1.tadd("s3", &p1, Ak::Claude, Ss::Ready);
    w1.sync_workspace_to_hub();

    // Hub must contain s1, s3, AND w2's s2, plus w2's pending message on s1
    assert!(w1.pull_from_hub_if_newer());
    assert!(w2.pull_from_hub_if_newer());
    let ids1: HashSet<_> = w1.sessions.iter().map(|s| s.id.as_str()).collect();
    let ids2: HashSet<_> = w2.sessions.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids1, HashSet::from(["s1", "s2", "s3"]));
    assert_eq!(ids2, HashSet::from(["s1", "s2", "s3"]));
    assert!(w1
        .ts("s1")
        .pending_orchestration_messages
        .iter()
        .any(|m| m == "from-w2"));

    // Now w1 deletes s1 while w2 concurrently adds s4 — s1 must stay deleted & s4 must survive!
    w2.tadd("s4", &p2, Ak::Grok, Ss::Ready);
    w2.sync_workspace_to_hub();
    w1.sessions.retain(|s| s.id != "s1");
    w1.sync_workspace_to_hub();
    assert!(w1.pull_from_hub_if_newer());
    assert!(w2.pull_from_hub_if_newer());
    let final_ids: HashSet<_> = w1.sessions.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(final_ids, HashSet::from(["s2", "s3", "s4"]));

    // Verify wake_dormant_session clears stale background_reattach_failed on fresh spawn
    w1.tsm("s2").pty = None;
    w1.tsm("s2").runtime_phase = Phase::Dormant;
    w1.background_reattach_failed
        .insert("s2".into(), "stale timeout".into());
    assert!(w1.wake_dormant_session("s2").unwrap());
    assert!(!w1.background_reattach_failed.contains_key("s2"));

    w1.close_session("s2");
    w1.close_session("s3");
    w1.close_session("s4");
    w2.release_window_slot();
    w1.release_window_slot();
    runtime_hub().lock().resources = None;
}

#[test]
fn close_active_session_prefers_adjacent_session_in_same_project_and_falls_back_cleanly() {
    let _g = TEST_RUNTIME_HUB_LOCK.lock();
    let e = TempTestEnv::new("close-same-proj", false);
    let mut c = e.coord();
    let pb = e.r();
    let pa = p_s(&e.base.join("proj-a"));
    fs::create_dir_all(&pa).unwrap();
    c.projects
        .push(mk!(ProjectEntry => path: pa.clone(), name: "proj-a".into(); ..));
    // Project B has the globally oldest session `b1`; Project A has `a1`, `a2`, `a3`.
    c.tadd("b1", &pb, Ak::Claude, Ss::Ready);
    c.tadd("a1", &pa, Ak::Claude, Ss::Ready);
    c.tadd("a2", &pa, Ak::Codex, Ss::Ready);
    c.tadd("a3", &pa, Ak::Grok, Ss::Ready);
    c.tseed_hub();
    c.tsync();

    // 1) Closing middle active session `a2` in Project A must switch to next adjacent `a3` (NOT `b1`).
    c.select_session("a2");
    c.close_session("a2");
    assert_eq!(c.active_session_id.as_deref(), Some("a3"));

    // 2) Closing last active session `a3` in Project A must switch to previous adjacent `a1` (NOT `b1`).
    c.close_session("a3");
    assert_eq!(c.active_session_id.as_deref(), Some("a1"));

    // 3) Custom sidebar order (`a5`, `a1`, `a4`): closing `a1` picks visual next `a4`,
    //    and closing visual last `a4` picks visual previous `a5`.
    c.tadd("a4", &pa, Ak::Claude, Ss::Ready);
    c.tadd("a5", &pa, Ak::Codex, Ss::Ready);
    c.settings.task_order_by_project.insert(
        pa.clone(),
        vec!["a5".into(), "a1".into(), "a4".into()],
    );
    c.select_session("a1");
    // Closing a non-active background session in Project B must leave active `a1` untouched.
    c.tadd("b2", &pb, Ak::Shell, Ss::Ready);
    c.close_session("b2");
    assert_eq!(c.active_session_id.as_deref(), Some("a1"));

    c.close_session("a1");
    assert_eq!(c.active_session_id.as_deref(), Some("a4"));
    c.close_session("a4");
    assert_eq!(c.active_session_id.as_deref(), Some("a5"));

    // 4) Closing the very last session in Project A falls back to Project B (`b1`).
    c.close_session("a5");
    assert_eq!(c.active_session_id.as_deref(), Some("b1"));

    // 5) Multi-window hub pull: when Window 2 closes Window 1's active session `m2` in Project A,
    //    Window 1 stays in Project A (`m3`) instead of jumping to `b1`.
    c.tadd("m1", &pa, Ak::Claude, Ss::Ready);
    c.tadd("m2", &pa, Ak::Codex, Ss::Ready);
    c.tadd("m3", &pa, Ak::Grok, Ss::Ready);
    c.select_session("m2");
    c.sync_workspace_to_hub();
    let mut w2 = SnailDockCoordinator::initialize().unwrap();
    w2.close_session("m2");
    assert!(c.pull_from_hub_if_newer());
    assert_eq!(c.active_session_id.as_deref(), Some("m3"));

    // 6) Closing all remaining sessions clears active_session_id cleanly.
    for sid in ["m3", "m1", "b1"] {
        c.close_session(sid);
    }
    assert_eq!(c.active_session_id, None);
    w2.release_window_slot();
    c.release_window_slot();
    runtime_hub().lock().resources = None;
}

#[test]
fn idle_unsubmitted_and_resumed_agy_sessions_do_not_falsely_show_running() {
    let _g = TEST_RUNTIME_HUB_LOCK.lock();
    clear_all_session_input_guards_fast();
    let e = TempTestEnv::new("idle-not-running", false);
    let fh = e.base.join("home");
    fs::create_dir_all(&fh).unwrap();
    let _env = EnvGuard::set(&[
        ("HOME", os(&fh)),
        ("SNAILDOCK_DISABLE_MUXD", os("1")),
    ]);
    let mut c = e.coord();
    let r = e.r();
    let now = Local::now().timestamp();
    let iso_now = chrono::DateTime::from_timestamp(now, 0)
        .unwrap()
        .to_rfc3339();
    let iso_prev = chrono::DateTime::from_timestamp(now - 15, 0)
        .unwrap()
        .to_rfc3339();
    let agy_brain = fh.join(".gemini/antigravity-cli/brain");
    let write_agy = |cid: &str, body: &str| {
        let p = agy_brain
            .join(cid)
            .join(".system_generated/logs/transcript_full.jsonl");
        wr(&p, body);
        p
    };

    // 1) Active parent session `Bug 修复` bound to `parent-conv` with an active subagent `sub-conv`,
    //    plus an unrelated active conversation `ext-conv` created right after `s_idle` spawns.
    let parent_cid = "aaaa1111-1111-1111-1111-111111111111";
    let sub_cid = "bbbb2222-2222-2222-2222-222222222222";
    let ext_cid = "cccc3333-3333-3333-3333-333333333333";
    write_agy(
        parent_cid,
        &format!(
            concat!(
                "{{\"step_index\":0,\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"created_at\":\"{0}\",\"content\":\"<USER_REQUEST>\\nBug 修复\\n</USER_REQUEST>\"}}\n",
                "{{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"{0}\",\"model\":\"gemini-4-carbon-high\",\"tool_calls\":[{{\"name\":\"invoke_subagent\",\"args\":{{}}}}]}}\n",
                "{{\"step_index\":2,\"type\":\"GENERIC\",\"status\":\"DONE\",\"created_at\":\"{0}\",\"content\":\"Created the following subagent:\\n{{\\\"conversationId\\\": \\\"{1}\\\"}}\"}}\n"
            ),
            iso_prev, sub_cid
        ),
    );
    let _p_parent = c.tpty("s-parent", &r, Ak::Agy, Ss::SubagentRunning(1));
    c.tsm("s-parent").native_session_id = Some(parent_cid.into());
    c.tsm("s-parent").explicit_resume = true;
    c.tsm("s-parent").prompts.push((now - 15, "Bug 修复".into()));

    // Spawn a brand-new idle Antigravity session (welcome prompt only, zero commands executed).
    let idle_sid = c.spawn_session(&r, Ak::Agy, None).unwrap();
    c.tsm(&idle_sid).pty = Some(spawn_seeded(
        b"Antigravity CLI 1.5.31\r\n> Auto mode: edits & safe commands auto-approved (shift+tab to cycle)\r\n",
    ));
    assert_eq!(c.ts(&idle_sid).state, Ss::Ready);

    // Subagent and external transcripts write new in-flight tool steps AFTER `idle_sid` spawned.
    write_agy(
        sub_cid,
        &format!(
            concat!(
                "{{\"step_index\":0,\"type\":\"SYSTEM_MESSAGE\",\"created_at\":\"{0}\",\"content\":\"[Message] sender={1} content=Audit status\"}}\n",
                "{{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"{0}\",\"model\":\"gemini-4-carbon-high\",\"tool_calls\":[{{\"name\":\"run_command\",\"args\":{{}}}}]}}\n"
            ),
            iso_now, parent_cid
        ),
    );
    write_agy(
        ext_cid,
        &format!(
            concat!(
                "{{\"step_index\":0,\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"created_at\":\"{0}\",\"content\":\"External CLI task\"}}\n",
                "{{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"{0}\",\"model\":\"gemini-4-carbon-high\",\"tool_calls\":[{{\"name\":\"run_command\",\"args\":{{}}}}]}}\n"
            ),
            iso_now
        ),
    );

    c.select_session(&idle_sid);
    // Shift+Enter (`\x1b\r`) and multiline bracketed paste do NOT submit a command.
    c.send_input_to_active(b"draft\x1b\rline2");
    c.send_input_to_active(b"\x1b[200~pasted\nblock\x1b[201~");
    assert_eq!(last_session_user_submit_epoch(&idle_sid), 0);

    c.push_bg_probe_input();
    let sampled = git_files::sample_bg_telemetry(&c.bg_input.lock());
    *c.bg_output.lock() = Some(sampled);
    c.tick(true);

    // Idle session MUST remain Ready and unbound!
    assert_eq!(c.ts(&idle_sid).native_session_id, None);
    assert_eq!(c.ts(&idle_sid).state, Ss::Ready);

    // 2) Self-heal a previously poisoned promptless session bound to `sub_cid`.
    c.tsm(&idle_sid).native_session_id = Some(sub_cid.into());
    c.tsm(&idle_sid).explicit_resume = false;
    c.tsm(&idle_sid).state = Ss::Thinking;
    c.push_bg_probe_input();
    let sampled_heal = git_files::sample_bg_telemetry(&c.bg_input.lock());
    assert!(sampled_heal.invalidated_session_ids.contains(&idle_sid));
    *c.bg_output.lock() = Some(sampled_heal);
    c.tick(true);
    assert_eq!(c.ts(&idle_sid).native_session_id, None);
    assert_eq!(c.ts(&idle_sid).state, Ss::Ready);
    assert!(!snaildock_adapters::is_valid_restored_native_id(
        Ak::Agy, &r, None, sub_cid, now,
    ));
    assert!(snaildock_adapters::is_valid_restored_native_id(
        Ak::Agy, &r, None, parent_cid, now,
    ));

    // 3) Freshly `--resume`d session whose old transcript ended mid-turn 15s BEFORE spawn must
    //    stay Ready while idle, not jump to Thinking/ToolUse.
    let stale_cid = "dddd4444-4444-4444-4444-444444444444";
    let stale_p = write_agy(
        stale_cid,
        &format!(
            concat!(
                "{{\"step_index\":0,\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"created_at\":\"{0}\",\"content\":\"Old interrupted prompt\"}}\n",
                "{{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"{0}\",\"model\":\"gemini-4-carbon-high\",\"input_tokens\":500,\"output_tokens\":50,\"tool_calls\":[{{\"name\":\"run_command\",\"args\":{{}}}}]}}\n"
            ),
            iso_prev
        ),
    );
    fs::File::options()
        .write(true)
        .open(&stale_p)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - secs(15))
        .unwrap();
    let resumed_sid = c
        .resume_native_session(&r, stale_cid, Ak::Agy, Some("Resumed Task".into()))
        .unwrap();
    c.tsm(&resumed_sid).pty = Some(spawn_seeded(
        b"Antigravity CLI 1.5.31\r\n> Auto mode: edits & safe commands auto-approved (shift+tab to cycle)\r\n",
    ));
    c.push_bg_probe_input();
    let sampled_res = git_files::sample_bg_telemetry(&c.bg_input.lock());
    *c.bg_output.lock() = Some(sampled_res);
    c.tick(true);
    assert_eq!(c.ts(&resumed_sid).state, Ss::Ready);
    assert_eq!(c.ts(&resumed_sid).input_tokens, 500);

    // 4) L1 PTY working signals — including Antigravity 1.5.31 Braille step spinner + checklist
    //    (`⣷ 1/6 steps · Reading file...`) without `"esc to interrupt"` — must promote even a
    //    `Done` session to `Thinking`, and ignore quoted braille lines in completed markdown prose.
    assert!(pty_w(Ak::Agy, &["Press esc to interrupt generation."]));
    let agy_step_screen = [
        "> 清理已经退役的子系统",
        "○ Thought for 3m 17s (Embedded font registration)",
        "● Ran 3 commands, checked 1 task",
        "● Explored 6 files (text_system.rs, settings.rs, snaildock-cored)",
        "⣷ 1/6 steps · Reading file...",
        "  └ ✓ 移除重复守护进程副本并更新查找校验",
        "    ● 梳理退役子系统、v1清单、依赖与",
        "      静态资源文件",
        "    ○ 清理退役子系统与旧版写盘链路",
        "    ○ 清理v1更新清单并复用发布清单生",
        "      成逻辑",
        "    ○ 清理未使用的Cargo依赖与静态资",
        "      源",
        "    ○ 运行测试套件并验证打包产物与签名",
        "────────────────────────────────────────",
        "> ",
        "────────────────────────────────────────",
    ];
    assert!(pty_w(Ak::Agy, &agy_step_screen));
    let completed_screen_with_quoted_braille = [
        "> 检查侧边栏状态",
        "○ Thought for 24s, 1.5k tokens",
        "● Edited 2 files (pty_signals.rs, tick.rs)",
        "已完成修复：",
        "⠋ Thinking... 示例旧输出",
        "1. 空闲会话保持就绪；",
        "2. 侧边栏不再误显 ⠿ 运行中 · Gemini Carbon (High)；",
        "3. 执行中会话不再误显为完成。",
        "────────────────────────────────────────",
        "> ",
        "────────────────────────────────────────",
    ];
    assert!(!pty_w(Ak::Agy, &completed_screen_with_quoted_braille));

    c.tsm(&idle_sid).state = Ss::Done;
    c.tsm(&idle_sid).pty = Some(spawn_seeded(
        agy_step_screen.join("\r\n").as_bytes(),
    ));
    c.tick(true);
    assert_eq!(c.ts(&idle_sid).state, Ss::Thinking);
    c.tsm(&idle_sid).pty = Some(spawn_seeded(
        b"> Auto mode: edits & safe commands auto-approved (shift+tab to cycle)\r\n",
    ));
    c.tick(true);
    assert_eq!(c.ts(&idle_sid).state, Ss::Ready);

    // 5) Previously poisoned session bound to a FINISHED subagent (`Done`) where the user has
    //    already submitted real prompts (`sub_ep > 0`) must unbind from the finished subagent,
    //    atomically rebind to its real conversation, and enter Running instead of staying `Done`.
    write_agy(
        sub_cid,
        &format!(
            concat!(
                "{{\"step_index\":0,\"type\":\"SYSTEM_MESSAGE\",\"created_at\":\"{0}\",\"content\":\"[Message] sender={1} content=Audit status\"}}\n",
                "{{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"{0}\",\"model\":\"gemini-4-carbon-high\",\"content\":\"Subagent done\"}}\n"
            ),
            iso_now, parent_cid
        ),
    );
    c.select_session(&idle_sid);
    c.send_input_to_active(b"Fix status bug\r");
    assert!(last_session_user_submit_epoch(&idle_sid) >= now);
    c.tsm(&idle_sid).native_session_id = Some(sub_cid.into());
    c.tsm(&idle_sid).explicit_resume = false;
    c.tsm(&idle_sid).state = Ss::Done;
    let own_cid = "eeee5555-5555-5555-5555-555555555555";
    write_agy(
        own_cid,
        &format!(
            concat!(
                "{{\"step_index\":0,\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"created_at\":\"{0}\",\"content\":\"<USER_REQUEST>\\nFix status bug\\n</USER_REQUEST>\"}}\n",
                "{{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"{0}\",\"model\":\"gemini-4-carbon-high\",\"tool_calls\":[{{\"name\":\"read_file\",\"args\":{{}}}}]}}\n"
            ),
            iso_now
        ),
    );
    Arc::make_mut(&mut c.tsm(&idle_sid).excluded_native_ids).insert(ext_cid.into());
    c.push_bg_probe_input();
    let sampled_own = git_files::sample_bg_telemetry(&c.bg_input.lock());
    *c.bg_output.lock() = Some(sampled_own);
    c.tick(true);
    assert_eq!(c.ts(&idle_sid).native_session_id.as_deref(), Some(own_cid));
    assert!(c.ts(&idle_sid).state.is_running());

    c.close_session(&idle_sid);
    c.close_session(&resumed_sid);
    c.close_session("s-parent");
    clear_all_session_input_guards_fast();
}
