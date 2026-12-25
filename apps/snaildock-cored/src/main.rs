use std::collections::{HashMap, VecDeque};
use std::env;
use std::fs;
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering::*};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use snaildock_domain::{
    build_ctl_guide_json, CoredCtlIdentityRecord, CoredPendingCtlDelivery, CoredRequest,
    CoredResponse, CoredSequencedHook, CtlCommand, CtlRequest, CtlResponse, HookEnvelope,
    OrchestrationStoreFile, SerializedMediaGrant, Settings, WorktreeStoreFile,
    CORED_HANDOFF_SCHEMA_VERSION, CORED_PROTOCOL_VERSION, CTL_PROTOCOL_VERSION,
};
use snaildock_platform::{HostedMediaServer, MediaViewerMode, PreviewThemeColors};
use snaildock_runtime::OrchestrationWaitHub;
use snaildock_storage::SnailDockStorage;
use snaildock_sys::{
    cored_socket_path, ctl_socket_path, hook_socket_path, monotonic_ms, recv_fds_with_payload,
    send_fds_with_payload, write_atomic_durable,
};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const VER: &str = env!("CARGO_PKG_VERSION");
const MAX_HOOK_RING: usize = 2048;
const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;
const HANDOFF_MAGIC: &[u8; 4] = b"SCRD";

fn cloexec(fd: RawFd) {
    unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
}

fn make_wake_pipe() -> (RawFd, RawFd) {
    let mut fds = [-1i32; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } == 0 {
        for fd in fds {
            cloexec(fd);
            unsafe {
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

fn signal_pipe(wr: RawFd) {
    if wr >= 0 {
        let b = [1u8; 1];
        let _ = unsafe { libc::write(wr, b.as_ptr().cast(), 1) };
    }
}

fn drain_pipe(rd: RawFd) {
    if rd >= 0 {
        let mut buf = [0u8; 64];
        while unsafe { libc::read(rd, buf.as_mut_ptr().cast(), buf.len()) } > 0 {}
    }
}

fn sha256_hex(input: &str) -> String {
    let mut h = Sha256::new();
    h.update(input.as_bytes());
    format!("{:x}", h.finalize())
}

#[derive(Serialize, Deserialize)]
struct CoredHandoffState {
    schema_version: u32,
    data_dir: String,
    rpc_sock: String,
    hook_sock: String,
    ctl_sock: String,
    active_generation: u64,
    active_worker_pid: u32,
    next_hook_seq: u64,
    hook_ring: Vec<CoredSequencedHook>,
    media_secret_token: String,
    media_grants: Vec<SerializedMediaGrant>,
    settings: Settings,
    orchestration_store: OrchestrationStoreFile,
    worktree_store: WorktreeStoreFile,
    ctl_identities: HashMap<String, CoredCtlIdentityRecord>,
    workspace_json: Option<String>,
    #[serde(default)]
    executed_op_ids: Vec<String>,
}

struct PendingCtlSlot {
    delivery: CoredPendingCtlDelivery,
    reply_tx: mpsc::SyncSender<CtlResponse>,
    created_at: Instant,
}

struct CoredState {
    data_dir: PathBuf,
    rpc_sock: PathBuf,
    hook_sock: PathBuf,
    ctl_sock: PathBuf,
    storage: SnailDockStorage,
    media: Arc<HostedMediaServer>,
    wait_hub: Arc<OrchestrationWaitHub>,
    active_generation: AtomicU64,
    active_worker_pid: AtomicU32,
    next_hook_seq: AtomicU64,
    next_ctl_delivery_id: AtomicU64,
    hook_ring: Mutex<VecDeque<CoredSequencedHook>>,
    pending_ctl: Mutex<HashMap<u64, PendingCtlSlot>>,
    settings: Mutex<Settings>,
    orchestration_store: Mutex<OrchestrationStoreFile>,
    worktree_store: Mutex<WorktreeStoreFile>,
    ctl_identities: Mutex<HashMap<String, CoredCtlIdentityRecord>>,
    workspace_json: Mutex<Option<String>>,
    executed_op_ids: Mutex<VecDeque<String>>,
    accept_paused: AtomicBool,
    in_flight_writes: AtomicUsize,
    upgrade_in_progress: AtomicBool,
    shutdown: AtomicBool,
    handed_off: AtomicBool,
    rpc_fd: RawFd,
    hook_fd: RawFd,
    ctl_fd: RawFd,
    wake_pipes: Mutex<Vec<RawFd>>,
}

impl CoredState {
    fn register_wake_wr(&self, wr: RawFd) {
        if wr >= 0 {
            self.wake_pipes.lock().push(wr);
        }
    }

    fn wake_all_acceptors(&self) {
        for &wr in self.wake_pipes.lock().iter() {
            signal_pipe(wr);
        }
    }

    fn pause_all_acceptors(&self) {
        self.accept_paused.store(true, SeqCst);
        self.media.pause_accept();
        self.wake_all_acceptors();
    }

    fn resume_all_acceptors(&self) {
        self.accept_paused.store(false, SeqCst);
        self.media.resume_accept();
        self.wake_all_acceptors();
    }

    fn request_shutdown(&self, handed_off: bool) {
        if handed_off {
            self.handed_off.store(true, SeqCst);
        }
        self.shutdown.store(true, SeqCst);
        self.media.shutdown();
        self.wake_all_acceptors();
    }

    fn verify_write_generation(&self, gen_id: u64) -> Result<(), CoredResponse> {
        let active = self.active_generation.load(Acquire);
        if gen_id == 0 || gen_id != active {
            return Err(CoredResponse::Error {
                code: "stale_generation".into(),
                message: format!(
                    "fenced write rejected: caller generation_id={gen_id}, active_generation={active}"
                ),
            });
        }
        Ok(())
    }

    fn push_hook(&self, env: HookEnvelope) {
        let seq = self.next_hook_seq.fetch_add(1, AcqRel) + 1;
        let mut ring = self.hook_ring.lock();
        if ring.len() >= MAX_HOOK_RING {
            ring.pop_front();
        }
        ring.push_back(CoredSequencedHook { seq, envelope: env });
    }

    fn persist_ctl_identities(&self) {
        let map = self.ctl_identities.lock().clone();
        let file = serde_json::json!({
            "schema_version": 1,
            "entries": map,
        });
        if let Ok(bytes) = serde_json::to_vec_pretty(&file) {
            let path = self.data_dir.join("ctl_identities.json");
            let _ = write_atomic_durable(&path, &bytes);
            let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
        }
    }

    fn resolve_ctl_caller(&self, token: Option<&str>) -> Option<CoredCtlIdentityRecord> {
        let raw = token?.trim();
        if raw.is_empty() {
            return None;
        }
        let hash = sha256_hex(raw);
        let map = self.ctl_identities.lock();
        map.get(&hash).or_else(|| map.get(raw)).cloned()
    }
}

struct WriteGuard<'a>(&'a CoredState);
impl<'a> WriteGuard<'a> {
    fn enter(st: &'a CoredState) -> Self {
        st.in_flight_writes.fetch_add(1, AcqRel);
        Self(st)
    }
}
impl Drop for WriteGuard<'_> {
    fn drop(&mut self) {
        self.0.in_flight_writes.fetch_sub(1, AcqRel);
    }
}

fn load_ctl_identities_from_disk(data_dir: &Path) -> HashMap<String, CoredCtlIdentityRecord> {
    let path = data_dir.join("ctl_identities.json");
    let Ok(raw) = fs::read_to_string(path) else {
        return HashMap::new();
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return HashMap::new();
    };
    serde_json::from_value(v["entries"].clone()).unwrap_or_default()
}

fn load_workspace_json_from_disk(data_dir: &Path) -> Option<String> {
    fs::read_to_string(data_dir.join("workspace_state.json")).ok()
}

fn bind_unix_socket(path: &Path) -> Result<UnixListener> {
    if let Some(p) = path.parent() {
        fs::create_dir_all(p)?;
    }
    let _ = fs::remove_file(path);
    let l = UnixListener::bind(path).with_context(|| format!("bind {}", path.display()))?;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    cloexec(l.as_raw_fd());
    l.set_nonblocking(true)?;
    Ok(l)
}

fn spawn_pausable_unix_acceptor<F>(
    name: &str,
    st: Arc<CoredState>,
    listener: UnixListener,
    handler: F,
) -> io::Result<thread::JoinHandle<()>>
where
    F: Fn(Arc<CoredState>, UnixStream) + Send + Sync + 'static,
{
    let _ = listener.set_nonblocking(true);
    let lfd = listener.as_raw_fd();
    let (wake_rd, wake_wr) = make_wake_pipe();
    st.register_wake_wr(wake_wr);
    let handler = Arc::new(handler);
    thread::Builder::new().name(name.into()).spawn(move || {
        while !st.shutdown.load(Acquire) {
            let paused = st.accept_paused.load(Acquire);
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
                drain_pipe(wake_rd);
                if st.shutdown.load(Acquire) {
                    break;
                }
            }
            if !st.accept_paused.load(Acquire) && (pfds[0].revents & libc::POLLIN) != 0 {
                loop {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            cloexec(stream.as_raw_fd());
                            let stc = Arc::clone(&st);
                            let hc = Arc::clone(&handler);
                            let _ = thread::spawn(move || hc(stc, stream));
                        }
                        Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                        Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
            }
        }
        if wake_rd >= 0 {
            unsafe { libc::close(wake_rd) };
        }
    })
}

fn handle_hook_conn(st: Arc<CoredState>, stream: UnixStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let reader = BufReader::new(stream.take((1024 * 1024 + 1) as u64));
    for line in reader.lines().take(16).map_while(Result::ok) {
        if line.len() > 1024 * 1024 {
            break;
        }
        if let Ok(env) = serde_json::from_str::<HookEnvelope>(line.trim()) {
            st.push_hook(env);
        }
    }
}

fn write_json_line<T: Serialize>(stream: &mut UnixStream, val: &T) {
    if let Ok(mut b) = serde_json::to_vec(val) {
        b.push(b'\n');
        let _ = stream.write_all(&b);
        let _ = stream.flush();
    }
}

fn handle_ctl_conn(st: Arc<CoredState>, mut stream: UnixStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
    let Ok(cloned) = stream.try_clone() else {
        return;
    };
    let mut line = String::new();
    if BufReader::new(cloned.take((MAX_LINE_BYTES + 1) as u64))
        .read_line(&mut line)
        .unwrap_or(0)
        == 0
        || line.len() > MAX_LINE_BYTES
    {
        return;
    }
    let req: CtlRequest = match serde_json::from_str(line.trim()) {
        Ok(r) => r,
        Err(e) => {
            return write_json_line(&mut stream, &CtlResponse::err(format!("无效请求帧：{e}")));
        }
    };
    let resp = match &req.command {
        CtlCommand::Guide => CtlResponse::success(build_ctl_guide_json()),
        CtlCommand::Ping => CtlResponse::success(serde_json::json!({
            "pong": true,
            "protocol_version": CTL_PROTOCOL_VERSION,
            "hosted_by": "snaildock-cored",
            "daemon_pid": std::process::id(),
        })),
        _ => {
            let Some(caller) = st.resolve_ctl_caller(req.caller_token.as_deref()) else {
                return write_json_line(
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
                let secs = timeout_secs.unwrap_or(30).clamp(1, 300);
                st.wait_hub
                    .wait_for_run(run_id, *mode, Duration::from_secs(secs))
            } else {
                let delivery_id = st.next_ctl_delivery_id.fetch_add(1, AcqRel) + 1;
                let (reply_tx, reply_rx) = mpsc::sync_channel(1);
                st.pending_ctl.lock().insert(
                    delivery_id,
                    PendingCtlSlot {
                        delivery: CoredPendingCtlDelivery {
                            delivery_id,
                            request: req,
                            caller,
                        },
                        reply_tx,
                        created_at: Instant::now(),
                    },
                );
                match reply_rx.recv_timeout(Duration::from_secs(25)) {
                    Ok(r) => r,
                    Err(_) => {
                        st.pending_ctl.lock().remove(&delivery_id);
                        CtlResponse::err("控制面请求等待活跃工作台处理超时")
                    }
                }
            }
        }
    };
    write_json_line(&mut stream, &resp);
}

fn preflight_cored_binary(binary: &Path, expected_version: Option<&str>) -> Result<()> {
    ensure!(
        binary.is_file(),
        "cored target binary does not exist: {}",
        binary.display()
    );
    let out = Command::new(binary)
        .arg("--self-check")
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("failed to run --self-check on {}", binary.display()))?;
    ensure!(
        out.status.success(),
        "cored --self-check failed ({}): {}",
        out.status,
        String::from_utf8_lossy(&out.stderr).trim()
    );
    let v: serde_json::Value =
        serde_json::from_slice(&out.stdout).context("invalid cored --self-check JSON")?;
    ensure!(v["ok"] == true, "cored --self-check ok != true");
    ensure!(
        v["protocol_version"].as_u64() == Some(CORED_PROTOCOL_VERSION as u64),
        "cored protocol_version mismatch"
    );
    ensure!(
        v["handoff_schema_version"].as_u64() == Some(CORED_HANDOFF_SCHEMA_VERSION as u64),
        "cored handoff_schema_version mismatch"
    );
    if let Some(exp) = expected_version.filter(|s| !s.trim().is_empty()) {
        let got = v["version"].as_str().unwrap_or("");
        ensure!(
            got == exp,
            "cored version mismatch: expected '{exp}', got '{got}'"
        );
    }
    Ok(())
}

fn encode_handoff(st: &CoredHandoffState) -> Result<Vec<u8>> {
    let raw = serde_json::to_vec(st).context("serialize CoredHandoffState")?;
    let comp = lz4_flex::compress_prepend_size(&raw);
    let mut out = Vec::with_capacity(8 + comp.len());
    out.extend_from_slice(HANDOFF_MAGIC);
    out.extend_from_slice(&CORED_HANDOFF_SCHEMA_VERSION.to_be_bytes());
    out.extend_from_slice(&comp);
    Ok(out)
}

fn decode_handoff(bytes: &[u8]) -> Result<CoredHandoffState> {
    ensure!(bytes.len() >= 12, "cored handoff payload too short");
    ensure!(&bytes[..4] == HANDOFF_MAGIC, "invalid cored handoff magic");
    let ver = u32::from_be_bytes(bytes[4..8].try_into().unwrap());
    ensure!(
        ver == CORED_HANDOFF_SCHEMA_VERSION,
        "unsupported cored handoff schema version {ver}"
    );
    let raw = lz4_flex::decompress_size_prepended(&bytes[8..])
        .context("decompress CoredHandoffState")?;
    let state: CoredHandoffState =
        serde_json::from_slice(&raw).context("deserialize CoredHandoffState")?;
    ensure!(
        state.schema_version == CORED_HANDOFF_SCHEMA_VERSION,
        "inner cored handoff schema mismatch"
    );
    Ok(state)
}

fn execute_blue_green_upgrade(
    st: &Arc<CoredState>,
    target_bin: &Path,
    expected_version: Option<&str>,
) -> Result<CoredResponse> {
    preflight_cored_binary(target_bin, expected_version)?;
    if st
        .upgrade_in_progress
        .compare_exchange(false, true, AcqRel, Acquire)
        .is_err()
    {
        bail!("blue-green upgrade already in progress");
    }

    let handoff_dir = st.data_dir.join("handoff");
    let _ = fs::create_dir_all(&handoff_dir);
    let handoff_sock = handoff_dir.join(format!(
        "cored-handoff-{}-{}.sock",
        std::process::id(),
        monotonic_ms()
    ));
    let _ = fs::remove_file(&handoff_sock);
    let handoff_listener = match UnixListener::bind(&handoff_sock) {
        Ok(l) => l,
        Err(e) => {
            st.upgrade_in_progress.store(false, SeqCst);
            return Err(e.into());
        }
    };
    let _ = fs::set_permissions(&handoff_sock, fs::Permissions::from_mode(0o600));
    let _ = handoff_listener.set_nonblocking(true);

    let mut child = match Command::new(target_bin)
        .arg("--adopt-handoff-sock")
        .arg(&handoff_sock)
        .arg("--data-dir")
        .arg(&st.data_dir)
        .env("SNAILDOCK_DATA_DIR", &st.data_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            let _ = fs::remove_file(&handoff_sock);
            st.upgrade_in_progress.store(false, SeqCst);
            return Err(e.into());
        }
    };

    // Wait up to 4s for v2 to connect to the handoff socket.
    let dl = Instant::now() + Duration::from_secs(4);
    let mut peer_opt = None;
    while Instant::now() < dl {
        match handoff_listener.accept() {
            Ok((s, _)) => {
                let _ = s.set_nonblocking(false);
                peer_opt = Some(s);
                break;
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                if let Ok(Some(status)) = child.try_wait() {
                    let _ = fs::remove_file(&handoff_sock);
                    st.upgrade_in_progress.store(false, SeqCst);
                    bail!("cored v2 exited prematurely before handoff: {status}");
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = fs::remove_file(&handoff_sock);
                st.upgrade_in_progress.store(false, SeqCst);
                return Err(e.into());
            }
        }
    }
    let Some(peer) = peer_opt else {
        let _ = child.kill();
        let _ = child.wait();
        let _ = fs::remove_file(&handoff_sock);
        st.upgrade_in_progress.store(false, SeqCst);
        bail!("timed out waiting for cored v2 to connect for SCM_RIGHTS handoff");
    };
    let _ = peer.set_read_timeout(Some(Duration::from_secs(4)));
    let _ = peer.set_write_timeout(Some(Duration::from_secs(4)));

    // Pause accepting new connections on all 4 listeners so kernel accept queues hold incoming requests cleanly.
    st.pause_all_acceptors();
    let drain_dl = Instant::now() + Duration::from_millis(1500);
    while st.in_flight_writes.load(Acquire) > 0 && Instant::now() < drain_dl {
        thread::sleep(Duration::from_millis(5));
    }
    let remaining_writes = st.in_flight_writes.load(Acquire);
    if remaining_writes > 0 {
        let _ = child.kill();
        let _ = child.wait();
        let _ = fs::remove_file(&handoff_sock);
        st.resume_all_acceptors();
        st.upgrade_in_progress.store(false, SeqCst);
        bail!(
            "timed out waiting for {remaining_writes} in-flight write(s) to drain before blue-green handoff (rolled back to v1)"
        );
    }

    let snapshot = CoredHandoffState {
        schema_version: CORED_HANDOFF_SCHEMA_VERSION,
        data_dir: st.data_dir.to_string_lossy().into_owned(),
        rpc_sock: st.rpc_sock.to_string_lossy().into_owned(),
        hook_sock: st.hook_sock.to_string_lossy().into_owned(),
        ctl_sock: st.ctl_sock.to_string_lossy().into_owned(),
        active_generation: st.active_generation.load(Acquire),
        active_worker_pid: st.active_worker_pid.load(Acquire),
        next_hook_seq: st.next_hook_seq.load(Acquire),
        hook_ring: st.hook_ring.lock().iter().cloned().collect(),
        media_secret_token: st.media.secret_token().to_string(),
        media_grants: st.media.export_grants(),
        settings: st.settings.lock().clone(),
        orchestration_store: st.orchestration_store.lock().clone(),
        worktree_store: st.worktree_store.lock().clone(),
        ctl_identities: st.ctl_identities.lock().clone(),
        workspace_json: st.workspace_json.lock().clone(),
        executed_op_ids: st.executed_op_ids.lock().iter().cloned().collect(),
    };

    let fds = [
        st.rpc_fd,
        st.hook_fd,
        st.ctl_fd,
        st.media.listener_raw_fd(),
    ];
    let send_res = encode_handoff(&snapshot).and_then(|bytes| {
        send_fds_with_payload(&peer, &bytes, &fds).context("send SCM_RIGHTS fds to cored v2")
    });
    if let Err(err) = send_res {
        let _ = child.kill();
        let _ = child.wait();
        let _ = fs::remove_file(&handoff_sock);
        st.resume_all_acceptors();
        st.upgrade_in_progress.store(false, SeqCst);
        return Err(err);
    }

    // Wait for v2 AdoptAck confirming it has started accepting on all 4 FDs.
    let mut ack_line = String::new();
    let ack_ok = BufReader::new(&peer).read_line(&mut ack_line).is_ok() && !ack_line.is_empty();
    let _ = fs::remove_file(&handoff_sock);
    if !ack_ok {
        let _ = child.kill();
        let _ = child.wait();
        st.resume_all_acceptors();
        st.upgrade_in_progress.store(false, SeqCst);
        bail!("cored v2 closed handoff channel without AdoptAck (rolled back to v1)");
    }
    let ack_val: serde_json::Value =
        match serde_json::from_str::<serde_json::Value>(ack_line.trim()) {
            Ok(v) if v["ok"] == true => v,
            other => {
            let _ = child.kill();
            let _ = child.wait();
            st.resume_all_acceptors();
            st.upgrade_in_progress.store(false, SeqCst);
            bail!("cored v2 rejected adoption: {other:?} (rolled back to v1)");
        }
    };
    let new_pid = ack_val["pid"].as_u64().unwrap_or(child.id() as u64) as u32;
    if let Some(exp) = expected_version.filter(|s| !s.trim().is_empty()) {
        if let Some(got_ver) = ack_val["version"].as_str() {
            if got_ver != exp {
                let _ = child.kill();
                let _ = child.wait();
                st.resume_all_acceptors();
                st.upgrade_in_progress.store(false, SeqCst);
                bail!(
                    "cored v2 AdoptAck version mismatch: expected '{exp}', got '{got_ver}' (rolled back to v1)"
                );
            }
        }
    }
    let resp = CoredResponse::UpgradeCommitted {
        old_pid: std::process::id(),
        new_pid,
        media_port: st.media.port(),
        active_generation: st.active_generation.load(Acquire),
    };
    // Schedule clean exit of v1 after returning UpgradeCommitted (do NOT unlink sockets!).
    let st_exit = Arc::clone(st);
    let _ = thread::spawn(move || {
        thread::sleep(Duration::from_millis(120));
        st_exit.request_shutdown(true);
    });
    Ok(resp)
}

fn handle_rpc_conn(st: Arc<CoredState>, mut stream: UnixStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(15)));
    let Ok(cloned) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(cloned);
    let mut line = String::new();
    loop {
        line.clear();
        let n = match reader.read_line(&mut line) {
            Ok(n) => n,
            Err(_) => break,
        };
        if n == 0 || line.len() > MAX_LINE_BYTES {
            break;
        }
        let req: CoredRequest = match serde_json::from_str(line.trim()) {
            Ok(r) => r,
            Err(e) => {
                write_json_line(
                    &mut stream,
                    &CoredResponse::Error {
                        code: "invalid_request".into(),
                        message: e.to_string(),
                    },
                );
                continue;
            }
        };
        let resp = dispatch_rpc(&st, req);
        write_json_line(&mut stream, &resp);
    }
}

fn dispatch_rpc(st: &Arc<CoredState>, req: CoredRequest) -> CoredResponse {
    match req {
        CoredRequest::Ping => CoredResponse::Pong {
            protocol_version: CORED_PROTOCOL_VERSION,
            daemon_version: VER.into(),
            daemon_pid: std::process::id(),
            active_generation: st.active_generation.load(Acquire),
            active_worker_pid: st.active_worker_pid.load(Acquire),
            media_port: st.media.port(),
            media_token_prefix: st.media.secret_token().chars().take(8).collect(),
            hook_seq: st.next_hook_seq.load(Acquire),
            pending_ctl_count: st.pending_ctl.lock().len(),
        },
        CoredRequest::ClaimActiveGeneration { worker_pid } => {
            let next = st.active_generation.fetch_add(1, AcqRel) + 1;
            st.active_worker_pid.store(worker_pid, Release);
            CoredResponse::GenerationClaimed {
                generation_id: next,
                active_worker_pid: worker_pid,
                media_port: st.media.port(),
            }
        }
        CoredRequest::GetStateSnapshot => CoredResponse::StateSnapshot {
            active_generation: st.active_generation.load(Acquire),
            workspace_json: st.workspace_json.lock().clone(),
            settings: Box::new(st.settings.lock().clone()),
            orchestration_store: st.orchestration_store.lock().clone(),
            worktree_store: st.worktree_store.lock().clone(),
            ctl_identities: st.ctl_identities.lock().clone(),
            media_port: st.media.port(),
            hook_seq: st.next_hook_seq.load(Acquire),
        },
        CoredRequest::PersistWorkspace {
            generation_id,
            workspace_json,
        } => {
            if let Err(e) = st.verify_write_generation(generation_id) {
                return e;
            }
            let _wg = WriteGuard::enter(st);
            let path = st.data_dir.join("workspace_state.json");
            if let Err(e) = write_atomic_durable(&path, workspace_json.as_bytes()) {
                return CoredResponse::Error {
                    code: "io_error".into(),
                    message: e.to_string(),
                };
            }
            *st.workspace_json.lock() = Some(workspace_json);
            CoredResponse::Ack
        }
        CoredRequest::SaveSettings {
            generation_id,
            settings,
        } => {
            if let Err(e) = st.verify_write_generation(generation_id) {
                return e;
            }
            let _wg = WriteGuard::enter(st);
            if let Err(e) = st.storage.save_settings(&settings) {
                return CoredResponse::Error {
                    code: "io_error".into(),
                    message: e.to_string(),
                };
            }
            *st.settings.lock() = *settings;
            CoredResponse::Ack
        }
        CoredRequest::PublishOrchestration {
            generation_id,
            store,
        } => {
            if let Err(e) = st.verify_write_generation(generation_id) {
                return e;
            }
            let _wg = WriteGuard::enter(st);
            let _ = st.storage.save_orchestration_runs(&store);
            st.wait_hub.publish_shared(Arc::new(store.clone()));
            *st.orchestration_store.lock() = store;
            CoredResponse::Ack
        }
        CoredRequest::SaveWorktreeStore {
            generation_id,
            store,
        } => {
            if let Err(e) = st.verify_write_generation(generation_id) {
                return e;
            }
            let _wg = WriteGuard::enter(st);
            if let Err(e) = st.storage.save_session_worktrees(&store) {
                return CoredResponse::Error {
                    code: "io_error".into(),
                    message: e.to_string(),
                };
            }
            *st.worktree_store.lock() = store;
            CoredResponse::Ack
        }
        CoredRequest::RegisterCtlIdentity {
            generation_id,
            token_hash,
            identity,
        } => {
            if let Err(e) = st.verify_write_generation(generation_id) {
                return e;
            }
            let _wg = WriteGuard::enter(st);
            st.ctl_identities.lock().insert(token_hash, identity);
            st.persist_ctl_identities();
            CoredResponse::Ack
        }
        CoredRequest::RevokeCtlIdentity {
            generation_id,
            token_hash,
        } => {
            if let Err(e) = st.verify_write_generation(generation_id) {
                return e;
            }
            let _wg = WriteGuard::enter(st);
            st.ctl_identities.lock().remove(&token_hash);
            st.persist_ctl_identities();
            CoredResponse::Ack
        }
        CoredRequest::DrainHooks { since_seq } => {
            let latest_seq = st.next_hook_seq.load(Acquire);
            let hooks = st
                .hook_ring
                .lock()
                .iter()
                .filter(|h| h.seq > since_seq)
                .cloned()
                .collect();
            CoredResponse::HooksDrained { latest_seq, hooks }
        }
        CoredRequest::PollCtlRequests { generation_id } => {
            if let Err(e) = st.verify_write_generation(generation_id) {
                return e;
            }
            let now = Instant::now();
            let mut map = st.pending_ctl.lock();
            map.retain(|_, slot| now.duration_since(slot.created_at) < Duration::from_secs(30));
            let deliveries = map.values().map(|s| s.delivery.clone()).collect();
            CoredResponse::CtlPolled { deliveries }
        }
        CoredRequest::ReplyCtlRequest {
            generation_id,
            delivery_id,
            response,
        } => {
            if let Err(e) = st.verify_write_generation(generation_id) {
                return e;
            }
            if let Some(slot) = st.pending_ctl.lock().remove(&delivery_id) {
                let _ = slot.reply_tx.send(response);
            }
            CoredResponse::Ack
        }
        CoredRequest::GrantMediaPreview {
            generation_id,
            window_id,
            project_root,
            file_path,
            mode,
            colors,
        } => {
            if let Err(e) = st.verify_write_generation(generation_id) {
                return e;
            }
            let url = st.media.build_preview_url(
                window_id,
                project_root.as_deref().map(Path::new),
                Path::new(&file_path),
                MediaViewerMode::from(mode),
                PreviewThemeColors::from(colors),
            );
            CoredResponse::MediaGranted {
                url,
                port: st.media.port(),
            }
        }
        CoredRequest::ReleaseMediaWindow {
            generation_id,
            window_id,
        } => {
            if let Err(e) = st.verify_write_generation(generation_id) {
                return e;
            }
            st.media.release_window(window_id);
            CoredResponse::Ack
        }
        CoredRequest::BlueGreenUpgrade {
            binary_path,
            expected_version,
        } => match execute_blue_green_upgrade(st, Path::new(&binary_path), expected_version.as_deref())
        {
            Ok(resp) => resp,
            Err(e) => CoredResponse::Error {
                code: "upgrade_failed".into(),
                message: e.to_string(),
            },
        },
        CoredRequest::ClaimSideEffectOp {
            generation_id,
            op_id,
        } => {
            if let Err(e) = st.verify_write_generation(generation_id) {
                return e;
            }
            let mut ops = st.executed_op_ids.lock();
            if ops.iter().any(|existing| existing == &op_id) {
                return CoredResponse::SideEffectOpClaimed {
                    op_id,
                    newly_claimed: false,
                };
            }
            if ops.len() >= 1024 {
                ops.pop_front();
            }
            ops.push_back(op_id.clone());
            CoredResponse::SideEffectOpClaimed {
                op_id,
                newly_claimed: true,
            }
        }
        CoredRequest::Shutdown => {
            let st_exit = Arc::clone(st);
            let _ = thread::spawn(move || {
                thread::sleep(Duration::from_millis(20));
                st_exit.request_shutdown(false);
            });
            CoredResponse::Ack
        }
    }
}

fn run_cored_event_loop(
    st: Arc<CoredState>,
    rpc_listener: UnixListener,
    hook_listener: UnixListener,
    ctl_listener: UnixListener,
) -> Result<()> {
    let h_rpc = spawn_pausable_unix_acceptor("cored-rpc", Arc::clone(&st), rpc_listener, handle_rpc_conn)?;
    let h_hook = spawn_pausable_unix_acceptor("cored-hook", Arc::clone(&st), hook_listener, handle_hook_conn)?;
    let h_ctl = spawn_pausable_unix_acceptor("cored-ctl", Arc::clone(&st), ctl_listener, handle_ctl_conn)?;

    while !st.shutdown.load(Acquire) {
        thread::sleep(Duration::from_millis(50));
    }
    let _ = (h_rpc.join(), h_hook.join(), h_ctl.join());

    // Only unlink socket paths on clean shutdown — NEVER when handed off via SCM_RIGHTS to v2!
    if !st.handed_off.load(Acquire) {
        let _ = fs::remove_file(&st.rpc_sock);
        let _ = fs::remove_file(&st.hook_sock);
        let _ = fs::remove_file(&st.ctl_sock);
    }
    Ok(())
}

fn run_adopt(handoff_sock: &Path) -> Result<()> {
    let mut stream = UnixStream::connect(handoff_sock)
        .with_context(|| format!("connect handoff sock {}", handoff_sock.display()))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    let (payload, fds) = recv_fds_with_payload(&stream, 64 << 20)?;
    ensure!(
        fds.len() == 4,
        "expected 4 listener FDs (rpc, hook, ctl, media), got {}",
        fds.len()
    );
    let handoff = decode_handoff(&payload)?;

    let rpc_listener = unsafe { UnixListener::from_raw_fd(fds[0]) };
    let hook_listener = unsafe { UnixListener::from_raw_fd(fds[1]) };
    let ctl_listener = unsafe { UnixListener::from_raw_fd(fds[2]) };
    let media_listener = unsafe { TcpListener::from_raw_fd(fds[3]) };

    let data_dir = PathBuf::from(&handoff.data_dir);
    let storage = SnailDockStorage::open_at(&data_dir)?;
    let media = Arc::new(HostedMediaServer::start_with_listener(
        media_listener,
        handoff.media_secret_token,
        handoff.media_grants,
    )?);
    let wait_hub = Arc::new(OrchestrationWaitHub::new(handoff.orchestration_store.clone()));

    let st = Arc::new(CoredState {
        data_dir,
        rpc_sock: PathBuf::from(&handoff.rpc_sock),
        hook_sock: PathBuf::from(&handoff.hook_sock),
        ctl_sock: PathBuf::from(&handoff.ctl_sock),
        storage,
        media,
        wait_hub,
        active_generation: AtomicU64::new(handoff.active_generation),
        active_worker_pid: AtomicU32::new(handoff.active_worker_pid),
        next_hook_seq: AtomicU64::new(handoff.next_hook_seq),
        next_ctl_delivery_id: AtomicU64::new(1),
        hook_ring: Mutex::new(VecDeque::from(handoff.hook_ring)),
        pending_ctl: Mutex::new(HashMap::new()),
        settings: Mutex::new(handoff.settings),
        orchestration_store: Mutex::new(handoff.orchestration_store),
        worktree_store: Mutex::new(handoff.worktree_store),
        ctl_identities: Mutex::new(handoff.ctl_identities),
        workspace_json: Mutex::new(handoff.workspace_json),
        executed_op_ids: Mutex::new(VecDeque::from(handoff.executed_op_ids)),
        accept_paused: AtomicBool::new(false),
        in_flight_writes: AtomicUsize::new(0),
        upgrade_in_progress: AtomicBool::new(false),
        shutdown: AtomicBool::new(false),
        handed_off: AtomicBool::new(false),
        rpc_fd: rpc_listener.as_raw_fd(),
        hook_fd: hook_listener.as_raw_fd(),
        ctl_fd: ctl_listener.as_raw_fd(),
        wake_pipes: Mutex::new(Vec::new()),
    });

    // Spawn all 3 Unix acceptors BEFORE sending AdoptAck so v2 is already serving!
    let h_rpc = spawn_pausable_unix_acceptor("cored-rpc", Arc::clone(&st), rpc_listener, handle_rpc_conn)?;
    let h_hook = spawn_pausable_unix_acceptor("cored-hook", Arc::clone(&st), hook_listener, handle_hook_conn)?;
    let h_ctl = spawn_pausable_unix_acceptor("cored-ctl", Arc::clone(&st), ctl_listener, handle_ctl_conn)?;

    let ack = serde_json::json!({
        "ok": true,
        "pid": std::process::id(),
        "version": VER,
        "protocol_version": CORED_PROTOCOL_VERSION,
    });
    write_json_line(&mut stream, &ack);
    drop(stream);

    while !st.shutdown.load(Acquire) {
        thread::sleep(Duration::from_millis(50));
    }
    let _ = (h_rpc.join(), h_hook.join(), h_ctl.join());
    if !st.handed_off.load(Acquire) {
        let _ = fs::remove_file(&st.rpc_sock);
        let _ = fs::remove_file(&st.hook_sock);
        let _ = fs::remove_file(&st.ctl_sock);
    }
    Ok(())
}

fn run_fresh(
    data_dir: PathBuf,
    rpc_sock: PathBuf,
    hook_sock: PathBuf,
    ctl_sock: PathBuf,
    daemonize: bool,
) -> Result<()> {
    if daemonize {
        for first in [true, false] {
            let p = unsafe { libc::fork() };
            ensure!(p >= 0, "cored daemonize fork failed");
            if p > 0 {
                std::process::exit(0);
            }
            if first {
                ensure!(unsafe { libc::setsid() } >= 0, "cored setsid failed");
            }
        }
        let _ = env::set_current_dir("/");
        unsafe {
            let dn = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR);
            if dn >= 0 {
                for fd in [0, 1, 2] {
                    libc::dup2(dn, fd);
                }
                if dn > 2 {
                    libc::close(dn);
                }
            }
        }
    }

    fs::create_dir_all(&data_dir)?;
    let storage = SnailDockStorage::open_at(&data_dir)?;
    let settings = storage.load_settings();
    let orchestration_store = storage.load_orchestration_runs_checked().0;
    let worktree_store = storage.load_session_worktrees();
    let ctl_identities = load_ctl_identities_from_disk(&data_dir);
    let workspace_json = load_workspace_json_from_disk(&data_dir);

    let rpc_listener = bind_unix_socket(&rpc_sock)?;
    let hook_listener = bind_unix_socket(&hook_sock)?;
    let ctl_listener = bind_unix_socket(&ctl_sock)?;
    let media = Arc::new(HostedMediaServer::start_fresh()?);
    let wait_hub = Arc::new(OrchestrationWaitHub::new(orchestration_store.clone()));

    let st = Arc::new(CoredState {
        data_dir,
        rpc_sock,
        hook_sock,
        ctl_sock,
        storage,
        media,
        wait_hub,
        active_generation: AtomicU64::new(1),
        active_worker_pid: AtomicU32::new(0),
        next_hook_seq: AtomicU64::new(0),
        next_ctl_delivery_id: AtomicU64::new(1),
        hook_ring: Mutex::new(VecDeque::with_capacity(256)),
        pending_ctl: Mutex::new(HashMap::new()),
        settings: Mutex::new(settings),
        orchestration_store: Mutex::new(orchestration_store),
        worktree_store: Mutex::new(worktree_store),
        ctl_identities: Mutex::new(ctl_identities),
        workspace_json: Mutex::new(workspace_json),
        executed_op_ids: Mutex::new(VecDeque::with_capacity(128)),
        accept_paused: AtomicBool::new(false),
        in_flight_writes: AtomicUsize::new(0),
        upgrade_in_progress: AtomicBool::new(false),
        shutdown: AtomicBool::new(false),
        handed_off: AtomicBool::new(false),
        rpc_fd: rpc_listener.as_raw_fd(),
        hook_fd: hook_listener.as_raw_fd(),
        ctl_fd: ctl_listener.as_raw_fd(),
        wake_pipes: Mutex::new(Vec::new()),
    });

    run_cored_event_loop(st, rpc_listener, hook_listener, ctl_listener)
}

fn main() -> Result<()> {
    let _ = unsafe { [libc::SIGPIPE, libc::SIGHUP].map(|s| libc::signal(s, libc::SIG_IGN)) };
    let args: Vec<String> = env::args().skip(1).collect();
    let has = |f: &str| args.iter().any(|a| a == f);
    if has("--version") || has("-V") {
        println!("snaildock-cored {VER} (protocol v{CORED_PROTOCOL_VERSION})");
        return Ok(());
    }
    if has("--self-check") {
        let out = serde_json::json!({
            "ok": true,
            "version": VER,
            "protocol_version": CORED_PROTOCOL_VERSION,
            "handoff_schema_version": CORED_HANDOFF_SCHEMA_VERSION,
        });
        println!("{out}");
        return Ok(());
    }

    let mut data_dir = None::<PathBuf>;
    let mut rpc_sock = None::<PathBuf>;
    let mut hook_sock = None::<PathBuf>;
    let mut ctl_sock = None::<PathBuf>;
    let mut adopt_sock = None::<PathBuf>;
    let mut daemonize = false;
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "--data-dir" => {
                i += 1;
                data_dir = args.get(i).map(PathBuf::from);
            }
            "--socket" => {
                i += 1;
                rpc_sock = args.get(i).map(PathBuf::from);
            }
            "--hook-socket" => {
                i += 1;
                hook_sock = args.get(i).map(PathBuf::from);
            }
            "--ctl-socket" => {
                i += 1;
                ctl_sock = args.get(i).map(PathBuf::from);
            }
            "--adopt-handoff-sock" => {
                i += 1;
                adopt_sock = args.get(i).map(PathBuf::from);
            }
            "--daemonize" => daemonize = true,
            "--help" | "-h" => {
                println!(
                    "snaildock-cored {VER}\n\nUSAGE:\n  snaildock-cored [--data-dir <DIR>] [--socket <PATH>] [--hook-socket <PATH>] [--ctl-socket <PATH>] [--daemonize]\n  snaildock-cored --adopt-handoff-sock <PATH> [--data-dir <DIR>]\n  snaildock-cored --self-check"
                );
                return Ok(());
            }
            a if a.starts_with("-psn_") => {}
            other => bail!("unknown argument: {other}"),
        }
        i += 1;
    }

    if let Some(dir) = &data_dir {
        unsafe { env::set_var("SNAILDOCK_DATA_DIR", dir) };
    }
    let resolved_dir = data_dir.unwrap_or_else(snaildock_sys::app_data_dir);
    let crash = resolved_dir.join("logs/crash.log");
    snaildock_sys::install_crash_log_panic_hook(crash, "snaildock-cored", None);

    if let Some(hs) = adopt_sock {
        return run_adopt(&hs);
    }
    let rpc = rpc_sock.unwrap_or_else(cored_socket_path);
    let hook = hook_sock.unwrap_or_else(hook_socket_path);
    let ctl = ctl_sock.unwrap_or_else(ctl_socket_path);
    run_fresh(resolved_dir, rpc, hook, ctl, daemonize)
}
