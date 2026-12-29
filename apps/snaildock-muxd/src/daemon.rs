use std::ffi::CString;
use std::io::{self, BufReader, BufWriter, ErrorKind, Read, Seek, SeekFrom, Write};
use std::os::unix::{fs::OpenOptionsExt, fs::PermissionsExt, io::*, net::*};
use std::panic::{catch_unwind, AssertUnwindSafe as AUW};
use std::sync::atomic::{Ordering::*, *};
use std::sync::mpsc::{self, TrySendError::*};
use std::{
    collections::{HashMap, VecDeque},
    env, fs,
    path::*,
    ptr::*,
    sync::Arc,
    thread,
    time::Instant,
};

use anyhow::{bail, ensure, Context, Result};
use snaildock_sys::{
    clear_fd_cloexec as clear_cloexec, daemonize_double_fork, decode_lz4_handoff_postcard,
    drain_wake_pipe as drain_pipe, encode_lz4_handoff_postcard, file_build_signature,
    format_muxd_build_id, make_wake_pipe, preflight_daemon_self_check, set_fd_cloexec as cloexec,
    signal_wake_pipe as signal_pipe, try_flock_exclusive,
};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use snaildock_terminal::mux_protocol::{
    encode_sequenced_session_bytes as enc_seq, encode_session_bytes as enc_raw,
    FRAME_TAG_ATTACHED_BIN as T_BIN, FRAME_TAG_EVENT_JSON as T_EV, FRAME_TAG_PTY_OUTPUT as T_RAW,
    FRAME_TAG_PTY_OUTPUT_SEQ as T_SEQ, FRAME_TAG_REQUEST_JSON as T_REQ,
    FRAME_TAG_WRITE_INPUT as T_IN, *,
};
use snaildock_terminal::{
    MuxEvent as E, MuxRequest as R, CAP_BINARY_CHECKPOINT as C_BIN, CAP_CLAIM_INPUT as C_CLM,
    CAP_GRID_CHECKPOINT as C_GRID, CAP_HOT_EXEC_UPGRADE as C_EXEC,
    CAP_IDEMPOTENT_WRITE_OP as C_WOP, CAP_INPUT_OWNERSHIP as C_OWN, CAP_SEQUENCED_OUTPUT as C_SEQ,
    CAP_STRICT_READONLY_ATTACH as C_SRO, CAP_TRANSFER_OWNERS as C_XFER, *,
};

use crate::{ms, secs, ver};

pub(crate) const EXEC_STATE_SCHEMA_VERSION: u32 = 1;
const EXEC_STATE_MAGIC: &[u8; 4] = b"SMUX";
const EXEC_CHECKPOINT_SB: usize = 5000;
const CHECKPOINT_SB: usize = 1200;
const EXITED_TTL: u64 = 600;
const MAX_CLI_BYTES: usize = 12 << 20;
const MAX_ALL_BYTES: usize = 64 << 20;
const MAX_CLIENTS: usize = 64;
const SAFE_CAP: usize = MAX_FRAME_LEN - 65_536;
const CAP_SEQ: u8 = 1;
const CAP_BIN: u8 = 2;
const CAP_GRID: u8 = 4;

type AU = Arc<AtomicUsize>;
type AI = Arc<AtomicI32>;
type AB = Arc<AtomicBool>;
type I32 = AtomicI32;
type Piw = PtyInputWriter;
type OI = Option<Instant>;
type Subs = HashMap<u64, ClientHandle>;
type JH = io::Result<thread::JoinHandle<()>>;

fn spawn_t(n: impl Into<String>, f: impl FnOnce() + Send + 'static) -> JH {
    thread::Builder::new().name(n.into()).spawn(f)
}
#[derive(Serialize, Deserialize)]
struct AdoptedMuxSession {
    id: String,
    child_pid: i32,
    master_fd: i32,
    exited: bool,
    exit_code: i32,
    created_at_ms: i64,
    seq: u64,
    checkpoint: GridCheckpoint,
}
#[derive(Serialize, Deserialize)]
struct MuxExecHandoffState {
    schema_version: u32,
    sock_path: String,
    listener_fd: i32,
    lock_fd: i32,
    idle_secs: u64,
    watchdog_pid: Option<u32>,
    daemon_generation: String,
    sessions: Vec<AdoptedMuxSession>,
}
struct PendingExecUpgrade {
    binary_path: PathBuf,
    target_identity: String,
    tx_id: Option<String>,
    expected_exec_generation: Option<u64>,
}
struct ReservedBytes {
    client_bytes: AU,
    global_bytes: AU,
    amount: usize,
}
impl Drop for ReservedBytes {
    fn drop(&mut self) {
        release_bytes(&self.client_bytes, &self.global_bytes, self.amount);
    }
}
enum Item {
    Raw(u8, Arc<[u8]>, Option<ReservedBytes>),
    Ev(Option<u64>, Box<E>, Option<ReservedBytes>),
}
fn add_cap(a: &AtomicUsize, n: usize, cap: usize) -> bool {
    let ok = |v: usize| (v.saturating_add(n) <= cap).then_some(v + n);
    n == 0 || a.try_update(AcqRel, Acquire, ok).is_ok()
}
fn try_reserve_bytes(cb: &AtomicUsize, gb: &AtomicUsize, n: usize) -> bool {
    let ok = add_cap(cb, n, MAX_CLI_BYTES);
    ok && (add_cap(gb, n, MAX_ALL_BYTES) || (cb.fetch_sub(n, AcqRel), false).1)
}
fn release_bytes(cb: &AtomicUsize, gb: &AtomicUsize, n: usize) {
    if n > 0 {
        cb.fetch_sub(n, AcqRel);
        gb.fetch_sub(n, AcqRel);
    }
}
#[derive(Clone)]
struct ClientHandle(mpsc::SyncSender<Item>, AU, AU, Arc<AtomicU8>, AB);
impl ClientHandle {
    fn is_standby_readonly(&self) -> bool {
        self.4.load(Acquire)
    }
    fn set_standby_readonly(&self, v: bool) {
        self.4.store(v, Release);
    }
    fn cap(&self, bit: u8) -> bool {
        self.3.load(Acquire) & bit != 0
    }
    fn set_caps(&self, c: &[String]) {
        let f = |k| u8::from(c.iter().any(|s| s == k));
        self.3
            .store(f(C_SEQ) | (f(C_BIN) << 1) | (f(C_GRID) << 2), Release);
    }
    fn reserve(&self, n: usize) -> Option<ReservedBytes> {
        if n == 0 {
            return None;
        }
        try_reserve_bytes(&self.1, &self.2, n).then(|| ReservedBytes {
            client_bytes: self.1.clone(),
            global_bytes: self.2.clone(),
            amount: n,
        })
    }
    fn try_enq_raw(&self, tag: u8, data: Arc<[u8]>) -> Result<(), bool> {
        let n = data.len();
        let res = if n > 0 {
            Some(self.reserve(n).ok_or(false)?)
        } else {
            None
        };
        self.0
            .try_send(Item::Raw(tag, data, res))
            .map_err(|e| matches!(e, Disconnected(_)))
    }
    fn try_enq_ev(&self, id: Option<u64>, ev: E, est: usize) -> Result<(), bool> {
        let res = if est > 0 {
            Some(self.reserve(est).ok_or(false)?)
        } else {
            None
        };
        self.0
            .try_send(Item::Ev(id, Box::new(ev), res))
            .map_err(|e| matches!(e, Disconnected(_)))
    }
    fn notice(&self, id: Option<u64>, ev: E) -> bool {
        self.0.try_send(Item::Ev(id, Box::new(ev), None)).is_ok()
    }
    fn send_ctrl(&self, id: Option<u64>, ev: E) -> bool {
        let Some(res) = self.reserve(512) else {
            return self.notice(id, ev);
        };
        self.0.send(Item::Ev(id, Box::new(ev), Some(res))).is_ok()
    }
    fn ack(&self, id: u64, r: &str) {
        self.send_ctrl(Some(id), E::Ack { request: r.into() });
    }
    fn err(&self, id: u64, r: &str, m: impl Into<String>) {
        let (request, message) = (r.into(), m.into());
        self.send_ctrl(Some(id), E::Error { request, message });
    }
    fn resync(&self, sid: &str, r: &str, seq: u64) {
        let ev = E::ResyncRequired {
            session_id: sid.into(),
            reason: r.into(),
            current_seq: seq,
        };
        let _ = self.notice(None, ev);
    }
}
const MAX_EXECUTED_WRITE_OPS: usize = 2048;
const MAX_MUX_TX_LEDGER: usize = 256;

/// Control-plane exec handoff transaction receipt strictly separated from PTY business
/// `executed_write_ops` (R08).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct MuxTxReceipt {
    tx_id: String,
    action: String,
    target_identity: String,
    expected_epoch: Option<u64>,
    resulting_exec_generation: u64,
    target_binary: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct MuxTransferReceipt {
    tx_id: String,
    from_client_id: u64,
    target_client_id: u64,
    allow_recovery_reclaim: bool,
    request_spec: Vec<MuxOwnerTransferItem>,
    transferred: Vec<MuxTransferredSession>,
}

#[derive(Serialize, Deserialize, Default)]
struct AdoptedSessionExtra {
    input_generation: u64,
    executed_write_ops: Vec<(String, usize)>,
}

#[derive(Serialize, Deserialize, Default)]
struct MuxExecSidecarState {
    sessions: HashMap<String, AdoptedSessionExtra>,
    #[serde(default)]
    tx_ledger: Vec<MuxTxReceipt>,
    #[serde(default)]
    transfer_ledger: Vec<MuxTransferReceipt>,
}

fn write_all_pty_fd_complete(fd: RawFd, data: &[u8], timeout: std::time::Duration) -> io::Result<usize> {
    if fd < 0 {
        return Err(io::Error::new(io::ErrorKind::BrokenPipe, "pty master fd closed"));
    }
    let dl = Instant::now() + timeout;
    let mut off = 0usize;
    while off < data.len() {
        let rem_ms = dl
            .saturating_duration_since(Instant::now())
            .as_millis()
            .min(i32::MAX as u128) as i32;
        if rem_ms <= 0 {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("timed out writing PTY input ({off}/{} bytes)", data.len()),
            ));
        }
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLOUT,
            revents: 0,
        };
        let prc = unsafe { libc::poll(&mut pfd, 1, rem_ms.min(50)) };
        if prc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if prc == 0 {
            continue;
        }
        if (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "pty master hung up"));
        }
        let n = unsafe {
            libc::write(
                fd,
                data[off..].as_ptr().cast(),
                data.len().saturating_sub(off),
            )
        };
        if n > 0 {
            off = off.saturating_add(n as usize);
        } else if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == ErrorKind::Interrupted || err.kind() == ErrorKind::WouldBlock {
                continue;
            }
            return Err(err);
        } else {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "zero-byte pty write"));
        }
    }
    Ok(off)
}

struct SessionInner {
    grid: HostedGrid,
    created_at_ms: i64,
    exited_at: OI,
    seq: u64,
    input_generation: u64,
    owner_client_id: Option<u64>,
    subscribers: Subs,
    executed_write_ops: VecDeque<(String, usize)>,
}
struct ManagedMuxSession {
    id: String,
    child_pid: i32,
    master_fd: AI,
    exited: AB,
    exit_code: I32,
    input_writer: Piw,
    inner: Mutex<SessionInner>,
}
impl ManagedMuxSession {
    fn summary(&self) -> MuxSessionSummary {
        let i = self.inner.lock();
        let exited = self.exited.load(Acquire);
        let exit_code = self.exit_code.load(Acquire);
        MuxSessionSummary {
            session_id: self.id.clone(),
            child_pid: self.child_pid,
            rows: i.grid.rows(),
            cols: i.grid.cols(),
            cwd: i.grid.cwd().into(),
            title: i.grid.title().into(),
            exited,
            exit_code,
            created_at_ms: i.created_at_ms,
            generation: i.input_generation.max(1),
            seq: i.seq,
            owner_client_id: i.owner_client_id,
        }
    }
    fn write_pty(&self, cid: u64, tx: &ClientHandle, d: &[u8]) {
        if tx.is_standby_readonly() {
            return;
        }
        let ok = !self.exited.load(Acquire) && !d.is_empty();
        if ok && self.inner.lock().owner_client_id == Some(cid) {
            self.input_writer.write(d);
        }
    }
    fn resize_if_owner(&self, cid: u64, tx: &ClientHandle, rows: u16, cols: u16) {
        if tx.is_standby_readonly() {
            return;
        }
        let (r, c) = (rows.max(6), cols.max(20));
        let mut i = self.inner.lock();
        if i.owner_client_id != Some(cid) || (i.grid.rows(), i.grid.cols()) == (r, c) {
            return;
        }
        i.grid.resize(r as usize, c as usize);
        drop(i);
        let fd = self.master_fd.load(Acquire);
        if fd >= 0 {
            let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
            (ws.ws_row, ws.ws_col) = (r, c);
            unsafe { libc::ioctl(fd, libc::TIOCSWINSZ, &ws) };
        }
    }
    fn set_palette_if_owner(&self, cid: u64, tx: &ClientHandle, pal: TerminalColorPalette) {
        if tx.is_standby_readonly() {
            return;
        }
        let mut i = self.inner.lock();
        if i.owner_client_id == Some(cid) {
            i.grid.set_palette(pal);
        }
    }
    fn remove_sub(&self, cid: u64) {
        let mut i = self.inner.lock();
        i.subscribers.remove(&cid);
        i.owner_client_id.take_if(|o| *o == cid);
    }
    fn kill(&self) {
        self.input_writer.close();
        let p = self.child_pid;
        if !self.exited.load(Acquire) {
            unsafe {
                libc::kill(-p, libc::SIGHUP);
                libc::kill(p, libc::SIGTERM);
            }
        }
    }
    fn try_attach(
        &self,
        cid: u64,
        tx: &ClientHandle,
        id: u64,
        cl: bool,
        prefer_checkpoint: bool,
        strict_readonly: bool,
    ) -> Result<(u64, bool, bool, bool), bool> {
        let mut i = self.inner.lock();
        let effective_ro = strict_readonly || tx.is_standby_readonly();
        let will = !effective_ro && (cl || i.owner_client_id.is_none());
        let own = !effective_ro && (will || i.owner_client_id == Some(cid));
        if will && i.owner_client_id.is_some_and(|prev| prev != cid) {
            // Bump session input generation on ownership transfer via attach(claim_input=true) so
            // stale owners are fenced immediately (R08).
            i.input_generation = i.input_generation.saturating_add(1).max(1);
        }
        let bin = prefer_checkpoint && tx.cap(CAP_BIN);
        let grid_cp = prefer_checkpoint && tx.cap(CAP_GRID);
        let ex = self.exited.load(Acquire);
        let ec = self.exit_code.load(Acquire);
        if bin {
            let (f, mut sb) = (HostedGrid::encode_binary_attached_frame, CHECKPOINT_SB);
            let b = loop {
                match f(
                    &i.grid,
                    Some(id),
                    &self.id,
                    self.child_pid,
                    ex,
                    ec,
                    i.input_generation.max(1),
                    i.seq,
                    own,
                    sb,
                ) {
                    Ok(b) if b.len() <= SAFE_CAP || sb == 0 => break b,
                    Ok(_) => sb /= 2,
                    Err(_) => return Err(false),
                }
            };
            let b = (b.len() <= MAX_FRAME_LEN).then_some(b).ok_or(false)?;
            tx.try_enq_raw(T_BIN, b.into())?;
        } else {
            let (cp, replay_b64, modes, est) = if grid_cp {
                let cp = i.grid.export_checkpoint(CHECKPOINT_SB);
                let (r, c) = (cp.meta.rows + cp.scrollback.len(), cp.meta.cols * 16);
                (
                    Some(Box::new(cp)),
                    String::new(),
                    None,
                    r.saturating_mul(c).min(4 << 20),
                )
            } else {
                let r = b64_encode(&i.grid.snapshot_history_flat(5000).encode_ansi());
                let est = r.len().saturating_add(1024);
                (None, r, Some(i.grid.terminal_modes()), est)
            };
            let ev = E::Attached {
                session_id: self.id.clone(),
                child_pid: self.child_pid,
                rows: i.grid.rows(),
                cols: i.grid.cols(),
                cwd: i.grid.cwd().into(),
                title: i.grid.title().into(),
                exited: ex,
                exit_code: ec,
                seed_history_b64: None,
                seed_divider: None,
                seed_scrollback_only: false,
                replay_b64,
                used_raw_only: false,
                modes,
                generation: i.input_generation.max(1),
                seq: i.seq,
                owner_claimed: own,
                checkpoint: cp,
                used_binary_checkpoint: false,
            };
            tx.try_enq_ev(Some(id), ev, est)?;
        }
        i.owner_client_id = if will { Some(cid) } else { i.owner_client_id };
        i.subscribers.insert(cid, tx.clone());
        Ok((i.seq, bin || grid_cp, bin, own))
    }
}
#[derive(Default)]
struct DaemonTiming {
    detach_grace_until: OI,
    idle_since: OI,
}
struct DaemonState {
    sock: PathBuf,
    gen: String,
    exec_generation: u64,
    last_tx_id: Option<String>,
    tx_ledger: Mutex<VecDeque<MuxTxReceipt>>,
    transfer_lock: Mutex<()>,
    transfer_ledger: Mutex<VecDeque<MuxTransferReceipt>>,
    clients: Mutex<HashMap<u64, ClientHandle>>,
    build_id: String,
    startup_exe_sha256: Option<String>,
    startup_build: Option<u64>,
    startup_bin: Option<(PathBuf, String)>,
    sessions: Mutex<HashMap<String, Arc<ManagedMuxSession>>>,
    permits: AtomicUsize,
    next_cid: AtomicU64,
    global_bytes: AU,
    timing: Mutex<DaemonTiming>,
    shutdown: AtomicBool,
    handing_off: AtomicBool,
    exec_in_progress: AtomicBool,
    active_pty_readers: AtomicUsize,
    pending_exec: Mutex<Option<PendingExecUpgrade>>,
    quiesce_pipe: (RawFd, RawFd),
    accept_wake_pipe: (RawFd, RawFd),
}
impl Drop for DaemonState {
    fn drop(&mut self) {
        for fd in [
            self.quiesce_pipe.0,
            self.quiesce_pipe.1,
            self.accept_wake_pipe.0,
            self.accept_wake_pipe.1,
        ] {
            if fd >= 0 {
                unsafe { libc::close(fd) };
            }
        }
    }
}
struct Permit(Arc<DaemonState>);
impl Drop for Permit {
    fn drop(&mut self) {
        self.0.permits.fetch_sub(1, AcqRel);
        self.0.mark_idle();
    }
}
impl DaemonState {
    fn new(sock: PathBuf) -> Self {
        Self::new_with_generation(sock, None, 0, None)
    }
    fn new_with_generation(
        sock: PathBuf,
        preserved_gen: Option<String>,
        exec_generation: u64,
        last_tx_id: Option<String>,
    ) -> Self {
        let exe = env::current_exe().ok();
        let v = ver();
        let f = |p: &Path| format_muxd_build_id(v, p);
        let build_id = exe.as_deref().map_or_else(|| v.into(), f);
        let startup_exe_sha256 = exe
            .as_deref()
            .and_then(|p| snaildock_sys::sha256_file_hex(p).ok());
        let startup_build = exe
            .as_deref()
            .and_then(|p| p.parent()?.parent()?.parent())
            .filter(|b| b.extension().and_then(|e| e.to_str()) == Some("app"))
            .and_then(snaildock_sys::read_app_bundle_build)
            .or_else(|| Some(snaildock_domain::compiled_build_number()).filter(|&b| b > 0));
        let startup_bin = exe.and_then(|p| file_build_signature(&p).map(|s| (p, s)));
        let ts = chrono::Utc::now().timestamp_millis();
        let gen = preserved_gen
            .filter(|g| !g.trim().is_empty())
            .unwrap_or_else(|| format!("mux-{}-{ts}", std::process::id()));
        Self {
            sock,
            gen,
            exec_generation,
            last_tx_id,
            tx_ledger: Mutex::new(VecDeque::with_capacity(64)),
            transfer_lock: Mutex::new(()),
            transfer_ledger: Mutex::new(VecDeque::with_capacity(64)),
            clients: Mutex::new(HashMap::new()),
            build_id,
            startup_exe_sha256,
            startup_build,
            startup_bin,
            sessions: Mutex::new(HashMap::new()),
            permits: AtomicUsize::new(0),
            next_cid: AtomicU64::new(0),
            global_bytes: AU::default(),
            timing: Mutex::new(DaemonTiming {
                detach_grace_until: Some(Instant::now() + secs(15)),
                idle_since: None,
            }),
            shutdown: AtomicBool::new(false),
            handing_off: AtomicBool::new(false),
            exec_in_progress: AtomicBool::new(false),
            active_pty_readers: AtomicUsize::new(0),
            pending_exec: Mutex::new(None),
            quiesce_pipe: make_wake_pipe(),
            accept_wake_pipe: make_wake_pipe(),
        }
    }
    fn permit(self: &Arc<Self>) -> Option<Permit> {
        add_cap(&self.permits, 1, MAX_CLIENTS).then(|| Permit(self.clone()))
    }
    fn session(&self, id: &str) -> Option<Arc<ManagedMuxSession>> {
        self.sessions.lock().get(id).cloned()
    }
    fn snapshot(&self) -> Vec<Arc<ManagedMuxSession>> {
        self.sessions.lock().values().cloned().collect()
    }
    fn bin_changed(&self) -> bool {
        let chk = |(p, o): &(PathBuf, String)| file_build_signature(p).is_some_and(|c| c != *o);
        self.startup_bin.as_ref().is_some_and(chk)
    }
    fn live_and_total(&self) -> (usize, usize) {
        let m = self.sessions.lock();
        (
            m.values().filter(|s| !s.exited.load(Relaxed)).count(),
            m.len(),
        )
    }
    fn request_shutdown(&self) {
        self.shutdown.store(true, SeqCst);
        signal_pipe(self.accept_wake_pipe.1);
        let _ = UnixStream::connect(&self.sock);
    }
    fn mark_idle(&self) {
        let idle = self.live_and_total().0 == 0 && self.permits.load(Acquire) == 0;
        if idle {
            self.timing
                .lock()
                .idle_since
                .get_or_insert_with(Instant::now);
        }
    }
    fn reap_old_exited(&self) {
        let (now, exp) = (Instant::now(), secs(EXITED_TTL));
        self.sessions.lock().retain(|_, s| {
            !s.exited.load(Relaxed) || {
                let i = s.inner.lock();
                !i.subscribers.is_empty() || i.exited_at.is_none_or(|t| now.duration_since(t) < exp)
            }
        });
    }
}
fn acquire_socket_lock(sock: &Path) -> Result<Option<fs::File>> {
    sock.parent().map(fs::create_dir_all).transpose()?;
    let n = sock.file_name().and_then(|s| s.to_str());
    let lp = sock.with_file_name(format!("{}.lock", n.unwrap_or("snaildock-muxd.sock")));
    let mut oo = fs::OpenOptions::new();
    let f = oo.create(true).read(true).write(true).open(&lp);
    let f = f.with_context(|| format!("open muxd lock file {}", lp.display()))?;
    cloexec(f.as_raw_fd());
    Ok(try_flock_exclusive(&f)?.then_some(f))
}
fn serialize_event_bounded(req_id: Option<u64>, mut event: E) -> Option<Vec<u8>> {
    loop {
        let env = MuxEventEnvelope { req_id, event };
        let buf = serde_json::to_vec(&env).ok()?;
        if buf.len() <= SAFE_CAP {
            return Some(buf);
        }
        event = env.event;
        match &mut event {
            E::Attached {
                checkpoint: Some(cp),
                ..
            } if !cp.scrollback.is_empty() => {
                let n = (cp.scrollback.len() / 2).max(1);
                cp.scrollback.drain(..n);
                cp.meta.evicted_lines = cp.meta.evicted_lines.saturating_add(n);
                cp.scrollback_truncated = true;
            }
            _ => return (buf.len() <= MAX_FRAME_LEN).then_some(buf),
        }
    }
}
struct PtyGuard {
    state: Arc<DaemonState>,
    session: Arc<ManagedMuxSession>,
    normal_eof: bool,
    handed_off: bool,
}
impl Drop for PtyGuard {
    fn drop(&mut self) {
        self.state.active_pty_readers.fetch_sub(1, AcqRel);
        if self.handed_off {
            return;
        }
        let (st, s, ok) = (&self.state, &self.session, self.normal_eof);
        s.input_writer.close();
        let fd = s.master_fd.swap(-1, AcqRel);
        if fd >= 0 {
            unsafe { libc::close(fd) };
        }
        let mut sw = 0;
        let code = unsafe {
            if !ok {
                let (sn, pid) = (&s.id, s.child_pid);
                muxlog!("CRITICAL: mux-pty unwound session={sn} pid={pid}; closed fd");
                libc::kill(-pid, libc::SIGHUP);
            }
            let rc = if ok {
                loop {
                    let r = libc::waitpid(s.child_pid, &mut sw, 0);
                    if r < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR)
                    {
                        continue;
                    }
                    break r;
                }
            } else {
                libc::waitpid(s.child_pid, &mut sw, libc::WNOHANG)
            };
            if rc > 0 && libc::WIFEXITED(sw) {
                libc::WEXITSTATUS(sw)
            } else {
                1
            }
        };
        s.exit_code.store(code, Release);
        s.exited.store(true, Release);
        let mut i = s.inner.lock();
        i.exited_at = Some(Instant::now());
        for h in i.subscribers.values() {
            let ev = E::Exited {
                session_id: s.id.clone(),
                exit_code: code,
            };
            let _ = h.notice(None, ev);
        }
        drop(i);
        st.mark_idle();
    }
}
fn feed_pty_chunk(s: &ManagedMuxSession, chunk: &[u8]) {
    let mut i = s.inner.lock();
    let res = catch_unwind(AUW(|| i.grid.feed_bytes_collect_replies(chunk)));
    i.seq = i.seq.saturating_add(1);
    let seq = i.seq;
    let Ok(replies) = res else {
        i.grid.recover_after_parse_panic();
        let drained: Vec<_> = i.subscribers.drain().map(|(_, h)| h).collect();
        drop(i);
        let (sn, pid, len) = (&s.id, s.child_pid, chunk.len());
        muxlog!("ERROR: VT panic session={sn} pid={pid} len={len}; resync");
        let msg = "daemon recovered from VT parser panic";
        drained.iter().for_each(|h| h.resync(sn, msg, seq));
        return;
    };
    let (sn, c) = (&s.id, chunk);
    let (mut sq, mut lg) = (None::<Arc<[u8]>>, None::<Arc<[u8]>>);
    let get = |m: &mut Option<Arc<[u8]>>, f: &dyn Fn() -> Vec<u8>| -> Arc<[u8]> {
        m.get_or_insert_with(|| f().into()).clone()
    };
    i.subscribers.retain(|_, h| {
        let (tag, payload) = if h.cap(CAP_SEQ) {
            (T_SEQ, get(&mut sq, &|| enc_seq(sn, seq, c)))
        } else {
            (T_RAW, get(&mut lg, &|| enc_raw(sn, c)))
        };
        let ok = h.try_enq_raw(tag, payload).is_ok();
        if !ok {
            h.resync(sn, "subscriber backpressure cap exceeded", seq);
        }
        ok
    });
    drop(i);
    if !replies.is_empty() {
        s.input_writer.write(&replies);
    }
}
fn handle_client(st: Arc<DaemonState>, stream: UnixStream, _permit: Permit) {
    let Ok(ws) = stream.try_clone() else { return };
    let cid = st.next_cid.fetch_add(1, Relaxed) + 1;
    st.timing.lock().idle_since = None;
    let t = Some(secs(5));
    let _ = (stream.set_read_timeout(t), ws.set_write_timeout(t));
    let (tx, rx) = mpsc::sync_channel::<Item>(2048);
    let (qb, gb) = (AU::default(), st.global_bytes.clone());
    let handle = ClientHandle(tx, qb, gb, Arc::default(), AB::default());
    st.clients.lock().insert(cid, handle.clone());
    let writer = spawn_t(format!("mux-writer-{cid}"), move || {
        let mut w = BufWriter::with_capacity(64 << 10, ws);
        let send = |w: &mut BufWriter<UnixStream>, it: Item| {
            let mut wf = |t, b: &[u8]| write_frame_no_flush(w, t, b).is_ok();
            match it {
                Item::Raw(t, a, _res) => wf(t, &a),
                Item::Ev(id, ev, _res) => {
                    serialize_event_bounded(id, *ev).is_none_or(|p| wf(T_EV, &p))
                }
            }
        };
        while let Ok(first) = rx.recv() {
            let mut batch = std::iter::once(first).chain((0..64).map_while(|_| rx.try_recv().ok()));
            if !batch.all(|it| send(&mut w, it)) || w.flush().is_err() {
                break;
            }
        }
    });
    let mut rd = BufReader::with_capacity(64 << 10, stream);
    let (mut buf, mut hello) = (Vec::with_capacity(16 << 10), false);
    while let Ok(Some(tag)) = read_frame_into(&mut rd, &mut buf) {
        if tag == T_IN {
            let f = |(s, d)| st.session(s).map(|x| x.write_pty(cid, &handle, d));
            let _ = decode_session_bytes(&buf).and_then(f);
        } else if tag == T_REQ {
            if let Ok(env) = serde_json::from_slice::<MuxRequestEnvelope>(&buf) {
                let is_h = matches!(env.req, R::Hello { .. });
                handle_rpc(&st, cid, &handle, env.req_id, env.req);
                if is_h && !hello {
                    hello = true;
                    let _ = rd.get_ref().set_read_timeout(None);
                }
            }
        }
    }
    st.clients.lock().remove(&cid);
    st.snapshot().iter().for_each(|s| s.remove_sub(cid));
    drop(handle);
    let _ = writer.ok().map(thread::JoinHandle::join);
}
fn handle_rpc(st: &Arc<DaemonState>, cid: u64, tx: &ClientHandle, id: u64, req: R) {
    let send = |ev| tx.send_ctrl(Some(id), ev);
    let miss = |r, s| tx.err(id, r, format!("session '{s}' not found"));
    match req {
        R::Hello {
            protocol_version: pv,
            client_version: cv,
            client_pid: pid,
            capabilities: caps,
            standby_readonly,
        } => {
            if pv != MUX_PROTOCOL_VERSION {
                let m = format!("protocol mismatch: daemon v{MUX_PROTOCOL_VERSION}, client v{pv}");
                return tx.err(id, "hello", m);
            }
            tx.set_caps(&caps);
            tx.set_standby_readonly(standby_readonly);
            st.clients.lock().insert(cid, tx.clone());
            muxlog!("client connected: id={cid} pid={pid} version={cv} standby_ro={standby_readonly} caps={caps:?}");
            let sessions = st.snapshot().iter().map(|s| s.summary()).collect();
            let capabilities = [
                C_GRID, C_BIN, C_SEQ, C_OWN, C_CLM, C_EXEC, C_WOP, C_SRO, C_XFER,
            ]
            .map(Into::into)
            .into();
            send(E::Welcome {
                protocol_version: MUX_PROTOCOL_VERSION,
                daemon_version: ver().into(),
                daemon_pid: std::process::id(),
                sessions,
                daemon_generation: st.gen.clone(),
                daemon_build_id: st.build_id.clone(),
                capabilities,
                exec_generation: st.exec_generation,
                last_tx_id: st.last_tx_id.clone(),
                client_id: cid,
            });
        }
        R::Ping => {
            let (live_sessions, total_sessions) = st.live_and_total();
            send(E::Pong {
                protocol_version: MUX_PROTOCOL_VERSION,
                daemon_version: ver().into(),
                daemon_pid: std::process::id(),
                live_sessions,
                total_sessions,
                daemon_generation: st.gen.clone(),
                daemon_build_id: st.build_id.clone(),
                exec_generation: st.exec_generation,
                last_tx_id: st.last_tx_id.clone(),
                daemon_exe_sha256: st.startup_exe_sha256.clone(),
                daemon_build: st.startup_build,
            });
        }
        R::ListSessions => {
            let sessions = st.snapshot().iter().map(|s| s.summary()).collect();
            send(E::SessionList { sessions });
        }
        R::Spawn {
            session_id: sid,
            program,
            args,
            cwd,
            envs,
            rows,
            cols,
            initial_history_b64: hist,
            divider_label: div,
            seed_to_scrollback_only: sb_only,
        } => {
            if tx.is_standby_readonly() {
                return tx.err(id, "spawn", "standby_readonly_forbidden");
            }
            if st.session(&sid).is_some_and(|e| !e.exited.load(Relaxed)) {
                return tx.err(id, "spawn", format!("session '{sid}' already alive"));
            }
            let (rows, cols) = (rows.max(10), cols.max(30));
            let res = spawn_posix_pty(&program, &args, Path::new(&cwd), &envs, rows, cols);
            let Ok((fd, pid)) = res else {
                return tx.err(id, "spawn", res.unwrap_err().to_string());
            };
            let mut grid = HostedGrid::new(rows as usize, cols as usize, &cwd);
            let sb = hist.as_deref().map(b64_decode).unwrap_or_default();
            if !sb.is_empty() {
                grid.seed_history_ansi(&sb, div.as_deref(), sb_only);
            }
            let (sfd, sex) = (AI::new(fd.into()), AB::default());
            let ts = chrono::Utc::now().timestamp_millis();
            let subs = HashMap::from([(cid, tx.clone())]);
            let inn = Mutex::new(SessionInner {
                grid,
                created_at_ms: ts,
                exited_at: None,
                seq: 0,
                input_generation: 1,
                owner_client_id: Some(cid),
                subscribers: subs,
                executed_write_ops: VecDeque::new(),
            });
            let wr = PtyInputWriter::new(sfd.clone(), sex.clone());
            let s = Arc::new(ManagedMuxSession {
                id: sid.clone(),
                child_pid: pid,
                master_fd: sfd,
                exited: sex,
                exit_code: 0.into(),
                input_writer: wr,
                inner: inn,
            });
            st.sessions.lock().insert(sid.clone(), s.clone());
            st.timing.lock().idle_since = None;
            let stc = st.clone();
            let s_th = s.clone();
            if let Err(e) = spawn_pty_reader_thread(&stc, &s_th, fd) {
                st.sessions.lock().remove(&sid);
                s.kill();
                let cur_fd = s.master_fd.swap(-1, AcqRel);
                if cur_fd >= 0 {
                    unsafe { libc::close(cur_fd) };
                }
                let mut sw = 0;
                unsafe { libc::waitpid(pid, &mut sw, libc::WNOHANG) };
                st.mark_idle();
                return tx.err(
                    id,
                    "spawn",
                    format!("failed to spawn PTY reader thread: {e}"),
                );
            }
            muxlog!("spawned session={sid} pid={pid} cmd={program} cwd={cwd}");
            send(E::Spawned {
                session_id: sid,
                child_pid: pid,
                rows,
                cols,
            });
        }
        R::Attach {
            session_id: sid,
            claim_input,
            prefer_checkpoint,
            strict_readonly,
        } => {
            let Some(s) = st.session(&sid) else {
                return miss("attach", &sid);
            };
            for _ in 0..100 {
                match s.try_attach(cid, tx, id, claim_input, prefer_checkpoint, strict_readonly) {
                    Ok((seq, used_cp, bin, own)) => {
                        muxlog!(
                            "attached client={cid} to session={} pid={} seq={seq} checkpoint={used_cp} bin={bin} owner={own} ro={}",
                            s.id,
                            s.child_pid,
                            strict_readonly || tx.is_standby_readonly()
                        );
                        return;
                    }
                    Err(true) => break,
                    Err(false) => thread::sleep(ms(15)),
                }
            }
            tx.err(id, "attach", "client outbound queue saturated");
        }
        R::ClaimInput { session_id: sid } => {
            if tx.is_standby_readonly() {
                return tx.err(id, "claim_input", "standby_readonly_forbidden");
            }
            let Some(s) = st.session(&sid) else {
                return miss("claim_input", &sid);
            };
            let mut i = s.inner.lock();
            let was = i.subscribers.contains_key(&cid);
            i.owner_client_id = Some(cid);
            i.input_generation = i.input_generation.saturating_add(1).max(1);
            let cur_gen = i.input_generation;
            i.subscribers.entry(cid).or_insert_with(|| tx.clone());
            let mk = |ws| E::InputClaimed {
                session_id: s.id.clone(),
                owner_claimed: true,
                generation: cur_gen,
                seq: i.seq,
                was_subscribed: ws,
                rows: i.grid.rows(),
                cols: i.grid.cols(),
            };
            let seq = i.seq;
            let full = tx.try_enq_ev(Some(id), mk(was), 256) == Err(false);
            let fb = full.then(|| mk(false));
            drop(i);
            let _ = fb.map(send);
            let (sn, pid) = (&s.id, s.child_pid);
            muxlog!("claimed input c={cid} s={sn} pid={pid} gen={cur_gen} seq={seq} sub={was}");
        }
        R::TransferOwners {
            tx_id,
            target_client_id,
            sessions,
            allow_recovery_reclaim,
        } => {
            if tx.is_standby_readonly() {
                return tx.err(id, "transfer_owners", "standby_readonly_forbidden");
            }
            let tx_id = tx_id.trim().to_string();
            if tx_id.is_empty() {
                return tx.err(id, "transfer_owners", "tx_id must be non-empty");
            }
            if allow_recovery_reclaim && target_client_id != cid {
                return tx.err(
                    id,
                    "transfer_owners",
                    "recovery reclaim must target the caller client",
                );
            }

            let mut norm_spec = sessions;
            norm_spec.sort_by(|a, b| a.session_id.cmp(&b.session_id));
            for pair in norm_spec.windows(2) {
                if pair[0].session_id == pair[1].session_id
                    && pair[0].expected_generation != pair[1].expected_generation
                {
                    return tx.err(
                        id,
                        "transfer_owners",
                        format!(
                            "conflicting duplicate session '{}' in transfer_owners",
                            pair[0].session_id
                        ),
                    );
                }
            }
            norm_spec.dedup_by(|a, b| a.session_id == b.session_id);

            let _xfer_guard = st.transfer_lock.lock();
            {
                let ledger = st.transfer_ledger.lock();
                if let Some(existing) = ledger.iter().find(|r| r.tx_id == tx_id) {
                    if existing.target_client_id == target_client_id
                        && existing.allow_recovery_reclaim == allow_recovery_reclaim
                        && existing.request_spec == norm_spec
                    {
                        let out = existing.transferred.clone();
                        drop(ledger);
                        if let Some(th) = st.clients.lock().get(&target_client_id).cloned() {
                            th.set_standby_readonly(false);
                        }
                        send(E::OwnersTransferred {
                            tx_id,
                            target_client_id,
                            sessions: out,
                        });
                        return;
                    }
                    let msg = format!(
                        "tx_id_conflict: transfer tx_id '{tx_id}' already committed for target={} spec={:?}",
                        existing.target_client_id, existing.request_spec
                    );
                    drop(ledger);
                    return tx.err(id, "transfer_owners", msg);
                }
            }

            let (target_handle, live_client_ids) = {
                let clients = st.clients.lock();
                let th = clients.get(&target_client_id).cloned();
                let live: std::collections::HashSet<u64> = clients.keys().copied().collect();
                (th, live)
            };
            let Some(target_handle) = target_handle else {
                return tx.err(
                    id,
                    "transfer_owners",
                    format!("target_client_not_connected: client_id={target_client_id}"),
                );
            };

            let mut resolved = Vec::with_capacity(norm_spec.len());
            {
                let map = st.sessions.lock();
                for item in &norm_spec {
                    let Some(sess) = map.get(&item.session_id).cloned() else {
                        return tx.err(
                            id,
                            "transfer_owners",
                            format!("session_not_found: '{}'", item.session_id),
                        );
                    };
                    resolved.push((item.clone(), sess));
                }
            }

            // Lock all target SessionInners in deterministic sorted `session_id` order (all-or-nothing!).
            let mut guards = Vec::with_capacity(resolved.len());
            for (_, sess) in &resolved {
                guards.push(sess.inner.lock());
            }

            // Phase 1: Validate EVERY session's owner and expected_generation before mutating any!
            for ((item, sess), g) in resolved.iter().zip(guards.iter()) {
                let cur_gen = g.input_generation.max(1);
                if cur_gen != item.expected_generation {
                    return tx.err(
                        id,
                        "transfer_owners",
                        format!(
                            "generation_mismatch: session '{}' expected {}, actual {}",
                            item.session_id, item.expected_generation, cur_gen
                        ),
                    );
                }
                let is_exited = sess.exited.load(Acquire);
                let owner_ok = if allow_recovery_reclaim {
                    match g.owner_client_id {
                        None => true,
                        Some(o) if o == cid => true,
                        Some(o) => !live_client_ids.contains(&o),
                    }
                } else {
                    g.owner_client_id == Some(cid) || (is_exited && g.owner_client_id.is_none())
                };
                if !owner_ok {
                    return tx.err(
                        id,
                        "transfer_owners",
                        format!(
                            "not_input_owner: session '{}' owner={:?}, caller={cid}",
                            item.session_id, g.owner_client_id
                        ),
                    );
                }
            }

            // Phase 2: Commit atomic batch ownership transfer & bump generation on every session!
            let mut transferred = Vec::with_capacity(resolved.len());
            for ((item, sess), g) in resolved.iter().zip(guards.iter_mut()) {
                let next_gen = g.input_generation.max(1).saturating_add(1);
                g.input_generation = next_gen;
                g.owner_client_id = Some(target_client_id);
                g.subscribers
                    .entry(target_client_id)
                    .or_insert_with(|| target_handle.clone());
                transferred.push(MuxTransferredSession {
                    session_id: item.session_id.clone(),
                    generation: next_gen,
                    seq: g.seq,
                    exited: sess.exited.load(Acquire),
                });
            }
            drop(guards);

            target_handle.set_standby_readonly(false);
            {
                let mut ledger = st.transfer_ledger.lock();
                if ledger.len() >= MAX_MUX_TX_LEDGER {
                    ledger.pop_front();
                }
                ledger.push_back(MuxTransferReceipt {
                    tx_id: tx_id.clone(),
                    from_client_id: cid,
                    target_client_id,
                    allow_recovery_reclaim,
                    request_spec: norm_spec,
                    transferred: transferred.clone(),
                });
            }
            muxlog!(
                "transferred owners tx={tx_id} from={cid} to={target_client_id} count={} reclaim={allow_recovery_reclaim}",
                transferred.len()
            );
            if target_client_id != cid {
                let _ = target_handle.notice(
                    None,
                    E::OwnersTransferred {
                        tx_id: tx_id.clone(),
                        target_client_id,
                        sessions: transferred.clone(),
                    },
                );
            }
            send(E::OwnersTransferred {
                tx_id,
                target_client_id,
                sessions: transferred,
            });
        }
        R::QueryTransfer { tx_id, session_ids } => {
            let receipt = st
                .transfer_ledger
                .lock()
                .iter()
                .find(|r| r.tx_id == tx_id)
                .cloned();
            let mut target_sids: Vec<String> = if !session_ids.is_empty() {
                session_ids
            } else if let Some(ref r) = receipt {
                r.transferred.iter().map(|t| t.session_id.clone()).collect()
            } else {
                st.sessions.lock().keys().cloned().collect()
            };
            target_sids.sort();
            target_sids.dedup();
            let mut statuses = Vec::with_capacity(target_sids.len());
            for sid in target_sids {
                if let Some(sess) = st.session(&sid) {
                    let i = sess.inner.lock();
                    statuses.push(MuxSessionOwnerStatus {
                        session_id: sid,
                        owner_client_id: i.owner_client_id,
                        generation: i.input_generation.max(1),
                        seq: i.seq,
                        exited: sess.exited.load(Acquire),
                    });
                }
            }
            send(E::TransferStatus {
                tx_id,
                committed: receipt.is_some(),
                target_client_id: receipt.map(|r| r.target_client_id),
                sessions: statuses,
            });
        }
        R::WriteInputOp {
            session_id: sid,
            op_id,
            data_b64,
            expected_generation,
        } => {
            if tx.is_standby_readonly() {
                return tx.err(id, "write_input_op", "standby_readonly_forbidden");
            }
            let Some(s) = st.session(&sid) else {
                return miss("write_input_op", &sid);
            };
            if op_id.trim().is_empty() {
                return tx.err(id, "write_input_op", "op_id must be non-empty");
            }
            if s.exited.load(Acquire) {
                return tx.err(id, "write_input_op", "session_exited");
            }
            let data = b64_decode(&data_b64);
            let cur_gen = {
                let i = s.inner.lock();
                if i.owner_client_id != Some(cid) {
                    return tx.err(id, "write_input_op", "not_input_owner");
                }
                let g = i.input_generation.max(1);
                if let Some(exp) = expected_generation {
                    if exp != g {
                        return tx.err(
                            id,
                            "write_input_op",
                            format!("stale_generation: expected {exp}, actual {g}"),
                        );
                    }
                }
                if let Some(&(_, prev_bytes)) =
                    i.executed_write_ops.iter().find(|(k, _)| k == &op_id)
                {
                    drop(i);
                    send(E::WriteInputAck {
                        session_id: sid,
                        op_id,
                        accepted: true,
                        deduplicated: true,
                        bytes_written: prev_bytes,
                        generation: g,
                    });
                    return;
                }
                g
            };
            if data.is_empty() {
                let mut i = s.inner.lock();
                if i.executed_write_ops.len() >= MAX_EXECUTED_WRITE_OPS {
                    i.executed_write_ops.pop_front();
                }
                i.executed_write_ops.push_back((op_id.clone(), 0));
                drop(i);
                send(E::WriteInputAck {
                    session_id: sid,
                    op_id,
                    accepted: true,
                    deduplicated: false,
                    bytes_written: 0,
                    generation: cur_gen,
                });
                return;
            }
            let fd = s.master_fd.load(Acquire);
            match write_all_pty_fd_complete(fd, &data, secs(5)) {
                Ok(written) => {
                    let mut i = s.inner.lock();
                    if i.executed_write_ops.len() >= MAX_EXECUTED_WRITE_OPS {
                        i.executed_write_ops.pop_front();
                    }
                    i.executed_write_ops.push_back((op_id.clone(), written));
                    let g = i.input_generation.max(1);
                    drop(i);
                    send(E::WriteInputAck {
                        session_id: sid,
                        op_id,
                        accepted: true,
                        deduplicated: false,
                        bytes_written: written,
                        generation: g,
                    });
                }
                Err(err) => {
                    tx.err(id, "write_input_op", format!("pty_write_failed: {err}"));
                }
            }
        }
        R::QueryWriteOp {
            session_id: sid,
            op_id,
        } => {
            let Some(s) = st.session(&sid) else {
                return miss("query_write_op", &sid);
            };
            let found = s
                .inner
                .lock()
                .executed_write_ops
                .iter()
                .find(|(k, _)| k == &op_id)
                .map(|(_, b)| *b);
            send(E::WriteOpStatus {
                session_id: sid,
                op_id,
                committed: found.is_some(),
                bytes_written: found.unwrap_or(0),
            });
        }
        R::DetachSession { session_id: sid } => {
            let _ = st.session(&sid).map(|s| s.remove_sub(cid));
            tx.ack(id, "detach_session");
        }
        R::Resize {
            session_id: sid,
            rows,
            cols,
        } => {
            let _ = st.session(&sid).map(|s| s.resize_if_owner(cid, tx, rows, cols));
        }
        R::SetPalette {
            session_id: sid,
            fg,
            bg,
            cursor,
        } => {
            let pal = TerminalColorPalette { fg, bg, cursor };
            let _ = st
                .session(&sid)
                .map(|s| s.set_palette_if_owner(cid, tx, pal));
        }
        R::Kill { session_id: sid } => {
            if tx.is_standby_readonly() {
                return tx.err(id, "kill", "standby_readonly_forbidden");
            }
            if let Some(s) = st.sessions.lock().remove(&sid) {
                muxlog!("killing session={sid} pid={}", s.child_pid);
                s.kill();
            }
            tx.ack(id, "kill");
        }
        R::ClientDetach { reason, grace_secs } => {
            let c = grace_secs.clamp(5, 3600);
            let until = Instant::now() + secs(c);
            let g = &mut st.timing.lock().detach_grace_until;
            *g = Some(g.map_or(until, |t| t.max(until)));
            muxlog!("client={cid} detaching reason='{reason}' grace={c}s");
            tx.ack(id, "client_detach");
        }
        R::ShutdownIfIdle => {
            if tx.is_standby_readonly() {
                return tx.err(id, "shutdown_if_idle", "standby_readonly_forbidden");
            }
            let live = st.live_and_total().0;
            let a = ["shutdown_if_idle_busy", "shutdown_if_idle"][(live == 0) as usize];
            muxlog!("ShutdownIfIdle {a} ({live} live sessions)");
            tx.ack(id, a);
            let _ = (live == 0).then(|| st.request_shutdown());
        }
        R::HotExecUpgrade {
            binary_path,
            expected_version,
            tx_id,
            expected_exec_generation,
        } => {
            if tx.is_standby_readonly() {
                return tx.err(id, "hot_exec_upgrade", "standby_readonly_forbidden");
            }
            let target = PathBuf::from(&binary_path);
            let target_identity = snaildock_sys::sha256_file_hex(&target)
                .unwrap_or_else(|_| binary_path.clone());

            // Strict `(tx_id, action, target_identity, expected_epoch)` idempotency & conflict check (R08):
            // - Exact match returns the stored result idempotently WITHOUT a second execv.
            // - Reusing `tx_id` with a conflicting binary or expected_exec_generation is REJECTED.
            if let Some(ref tid) = tx_id {
                let ledger = st.tx_ledger.lock();
                if let Some(existing) = ledger.iter().find(|r| r.tx_id == *tid) {
                    if existing.action == "hot_exec_upgrade"
                        && existing.target_identity == target_identity
                        && existing.expected_epoch == expected_exec_generation
                    {
                        let target_binary = existing.target_binary.clone();
                        drop(ledger);
                        let session_count = st.sessions.lock().len();
                        send(E::HotExecScheduled {
                            pid: std::process::id(),
                            target_binary,
                            session_count,
                        });
                        return;
                    }
                    let msg = format!(
                        "tx_id_conflict: tx_id '{tid}' already committed for target='{}' expected_epoch={:?} (conflicting target='{target_identity}' expected_epoch={expected_exec_generation:?})",
                        existing.target_identity, existing.expected_epoch
                    );
                    drop(ledger);
                    return tx.err(id, "hot_exec_upgrade", msg);
                }
            }
            if let Some(exp_gen) = expected_exec_generation {
                if st.exec_generation != exp_gen {
                    return tx.err(
                        id,
                        "hot_exec_upgrade",
                        format!(
                            "exec_generation fence mismatch: expected {exp_gen}, actual {}",
                            st.exec_generation
                        ),
                    );
                }
            }
            if let Err(err) = preflight_exec_binary(&target, expected_version.as_deref()) {
                return tx.err(id, "hot_exec_upgrade", err.to_string());
            }
            if st
                .exec_in_progress
                .compare_exchange(false, true, AcqRel, Acquire)
                .is_err()
            {
                return tx.err(
                    id,
                    "hot_exec_upgrade",
                    "hot exec upgrade already in progress",
                );
            }
            let session_count = st.sessions.lock().len();
            *st.pending_exec.lock() = Some(PendingExecUpgrade {
                binary_path: target,
                target_identity,
                tx_id,
                expected_exec_generation,
            });
            muxlog!(
                "scheduled in-place hot exec upgrade pid={} target={} sessions={session_count}",
                std::process::id(),
                binary_path
            );
            send(E::HotExecScheduled {
                pid: std::process::id(),
                target_binary: binary_path,
                session_count,
            });
            let st_wake = st.clone();
            // Immediately wake accept loop so v1 stops accepting new clients; incoming
            // connections stay buffered in the kernel accept queue until v2 adopts listener_fd.
            signal_pipe(st.accept_wake_pipe.1);
            let _ = spawn_t("mux-exec-trigger", move || {
                // Give the writer thread a brief window to flush HotExecScheduled to the caller.
                thread::sleep(ms(30));
                st_wake.handing_off.store(true, SeqCst);
                signal_pipe(st_wake.quiesce_pipe.1);
                signal_pipe(st_wake.accept_wake_pipe.1);
            });
        }
    }
}
fn spawn_pty_reader_thread(st: &Arc<DaemonState>, s: &Arc<ManagedMuxSession>, fd: RawFd) -> JH {
    let stc = st.clone();
    let s_th = s.clone();
    let pid = s.child_pid;
    let qrd = st.quiesce_pipe.0;
    st.active_pty_readers.fetch_add(1, AcqRel);
    match spawn_t(format!("mux-pty-{pid}"), move || {
        let mut g = PtyGuard {
            state: stc.clone(),
            session: s_th.clone(),
            normal_eof: false,
            handed_off: false,
        };
        let mut buf = [0u8; 16384];
        loop {
            if stc.handing_off.load(Acquire) {
                g.handed_off = true;
                return;
            }
            let mut pfds = [
                libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: qrd,
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let nfds: libc::nfds_t = if qrd >= 0 { 2 } else { 1 };
            let prc = unsafe { libc::poll(pfds.as_mut_ptr(), nfds, 100) };
            if stc.handing_off.load(Acquire) {
                g.handed_off = true;
                return;
            }
            if prc < 0 {
                if io::Error::last_os_error().kind() == ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            if prc == 0 {
                continue;
            }
            if (pfds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL))
                != 0
            {
                let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
                if n > 0 {
                    feed_pty_chunk(&s_th, &buf[..n as usize]);
                } else if n >= 0 || io::Error::last_os_error().kind() != ErrorKind::Interrupted {
                    break;
                }
            }
        }
        g.normal_eof = true;
    }) {
        Ok(h) => Ok(h),
        Err(e) => {
            st.active_pty_readers.fetch_sub(1, AcqRel);
            Err(e)
        }
    }
}
fn preflight_exec_binary(binary: &Path, expected_version: Option<&str>) -> Result<()> {
    preflight_daemon_self_check(
        "muxd",
        binary,
        MUX_PROTOCOL_VERSION,
        "state_schema_version",
        EXEC_STATE_SCHEMA_VERSION,
        expected_version,
    )
}
fn encode_exec_state(state: &MuxExecHandoffState) -> Result<Vec<u8>> {
    encode_lz4_handoff_postcard(EXEC_STATE_MAGIC, EXEC_STATE_SCHEMA_VERSION, state)
}
fn decode_exec_state(bytes: &[u8]) -> Result<MuxExecHandoffState> {
    let st: MuxExecHandoffState =
        decode_lz4_handoff_postcard("muxd", EXEC_STATE_MAGIC, EXEC_STATE_SCHEMA_VERSION, bytes)?;
    ensure!(
        st.schema_version == EXEC_STATE_SCHEMA_VERSION,
        "inner exec state schema mismatch"
    );
    Ok(st)
}
fn write_anonymous_state_fd(bytes: &[u8]) -> Result<fs::File> {
    let dir = crate::default_app_data_dir().join("handoff");
    let _ = fs::create_dir_all(&dir);
    let path = dir.join(format!(
        ".mux-exec-state-{}-{}.bin",
        std::process::id(),
        snaildock_sys::monotonic_ms()
    ));
    let mut f = fs::OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(&path)
        .with_context(|| format!("create anonymous exec state file {}", path.display()))?;
    // Immediately unlink so the kernel reclaims the inode automatically on close/exit.
    let _ = fs::remove_file(&path);
    f.write_all(bytes).context("write exec state bytes")?;
    f.seek(SeekFrom::Start(0)).context("rewind exec state fd")?;
    Ok(f)
}
fn perform_in_place_exec(
    st: &Arc<DaemonState>,
    listener: &UnixListener,
    lock_file: &fs::File,
    idle_secs: u64,
    wd: Option<u32>,
    target_bin: &Path,
    target_identity: &str,
    tx_id: Option<&str>,
    expected_exec_generation: Option<u64>,
) -> Result<()> {
    // 1. Wait briefly for all PTY reader threads to park (kernel TTY buffer absorbs output).
    signal_pipe(st.quiesce_pipe.1);
    let dl = Instant::now() + ms(600);
    while st.active_pty_readers.load(Acquire) > 0 && Instant::now() < dl {
        thread::sleep(ms(2));
    }
    let remaining = st.active_pty_readers.load(Acquire);
    if remaining > 0 {
        bail!("timed out waiting for {remaining} PTY reader threads to quiesce");
    }

    // 2. Snapshot all live/exited sessions and their raw master FDs.
    let snap = st.snapshot();
    let mut adopted_sessions = Vec::with_capacity(snap.len());
    let mut sidecar = MuxExecSidecarState::default();
    let mut keep_fds = vec![listener.as_raw_fd(), lock_file.as_raw_fd()];
    for s in &snap {
        let mfd = s.master_fd.load(Acquire);
        let ex = s.exited.load(Acquire);
        let ec = s.exit_code.load(Acquire);
        let i = s.inner.lock();
        let cp = i.grid.export_checkpoint(EXEC_CHECKPOINT_SB);
        if !ex && mfd >= 0 {
            keep_fds.push(mfd);
        }
        sidecar.sessions.insert(
            s.id.clone(),
            AdoptedSessionExtra {
                input_generation: i.input_generation.max(1),
                executed_write_ops: i.executed_write_ops.iter().cloned().collect(),
            },
        );
        adopted_sessions.push(AdoptedMuxSession {
            id: s.id.clone(),
            child_pid: s.child_pid,
            master_fd: if ex { -1 } else { mfd },
            exited: ex,
            exit_code: ec,
            created_at_ms: i.created_at_ms,
            seq: i.seq,
            checkpoint: cp,
        });
    }

    let handoff = MuxExecHandoffState {
        schema_version: EXEC_STATE_SCHEMA_VERSION,
        sock_path: st.sock.to_string_lossy().into_owned(),
        listener_fd: listener.as_raw_fd(),
        lock_fd: lock_file.as_raw_fd(),
        idle_secs,
        watchdog_pid: wd,
        daemon_generation: st.gen.clone(),
        sessions: adopted_sessions,
    };
    let encoded = encode_exec_state(&handoff)?;
    let state_file = write_anonymous_state_fd(&encoded)?;
    let state_fd = state_file.as_raw_fd();
    keep_fds.push(state_fd);

    let next_exec_gen = st.exec_generation.saturating_add(1);
    sidecar.tx_ledger = st.tx_ledger.lock().iter().cloned().collect();
    sidecar.transfer_ledger = st.transfer_ledger.lock().iter().cloned().collect();
    if let Some(tid) = tx_id {
        if sidecar.tx_ledger.len() >= MAX_MUX_TX_LEDGER {
            sidecar.tx_ledger.remove(0);
        }
        sidecar.tx_ledger.push(MuxTxReceipt {
            tx_id: tid.to_string(),
            action: "hot_exec_upgrade".into(),
            target_identity: target_identity.to_string(),
            expected_epoch: expected_exec_generation,
            resulting_exec_generation: next_exec_gen,
            target_binary: target_bin.to_string_lossy().into_owned(),
        });
    }

    let sidecar_bytes = serde_json::to_vec(&sidecar).context("serialize muxd op sidecar")?;
    let sidecar_file = write_anonymous_state_fd(&sidecar_bytes)?;
    let sidecar_fd = sidecar_file.as_raw_fd();
    keep_fds.push(sidecar_fd);

    // Preserve exec generation counter and op/tx dedupe sidecar across execv without breaking
    // the postcard schema v1 `MuxExecHandoffState` wire layout.
    let prev_env_exec_gen = env::var("SNAILDOCK_MUX_EXEC_GEN").ok();
    let prev_env_last_tx = env::var("SNAILDOCK_MUX_LAST_TX_ID").ok();
    unsafe {
        env::set_var("SNAILDOCK_MUX_EXEC_GEN", next_exec_gen.to_string());
        env::set_var("SNAILDOCK_MUX_OPS_FD", sidecar_fd.to_string());
        if let Some(tid) = tx_id {
            env::set_var("SNAILDOCK_MUX_LAST_TX_ID", tid);
        } else {
            env::remove_var("SNAILDOCK_MUX_LAST_TX_ID");
        }
    }

    // 3. Clear FD_CLOEXEC strictly on the FDs handed across execv.
    for &fd in &keep_fds {
        clear_cloexec(fd);
    }

    let bin_c = CString::new(target_bin.to_string_lossy().as_bytes())
        .context("target binary path contains NUL")?;
    let flag_c = CString::new("--adopt-state-fd").unwrap();
    let fd_c = CString::new(state_fd.to_string()).unwrap();
    let argv = [bin_c.as_ptr(), flag_c.as_ptr(), fd_c.as_ptr(), null()];

    muxlog!(
        "executing in-place execv -> {} (pid={}, sessions={}, state_bytes={})",
        target_bin.display(),
        std::process::id(),
        handoff.sessions.len(),
        encoded.len()
    );
    unsafe { libc::execv(bin_c.as_ptr(), argv.as_ptr()) };

    // Only reached if execv failed: restore FD_CLOEXEC and previous env vars cleanly (v1 keeps serving!).
    let err = io::Error::last_os_error();
    for &fd in &keep_fds {
        cloexec(fd);
    }
    unsafe {
        env::remove_var("SNAILDOCK_MUX_OPS_FD");
        match prev_env_exec_gen {
            Some(v) => env::set_var("SNAILDOCK_MUX_EXEC_GEN", v),
            None => env::remove_var("SNAILDOCK_MUX_EXEC_GEN"),
        }
        match prev_env_last_tx {
            Some(v) => env::set_var("SNAILDOCK_MUX_LAST_TX_ID", v),
            None => env::remove_var("SNAILDOCK_MUX_LAST_TX_ID"),
        }
    }
    drop(sidecar_file);
    drop(state_file);
    Err(anyhow::anyhow!("libc::execv failed: {err}"))
}
fn pid_gone(pid: u32) -> bool {
    let dead = unsafe { libc::kill(pid as i32, 0) != 0 };
    dead && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}
fn wait_for_parent_exit(pid: u32) -> bool {
    #[cfg(target_os = "macos")]
    unsafe {
        use libc::*;
        let kq = kqueue();
        if kq >= 0 {
            cloexec(kq);
            let (mut chg, mut out): (kevent, kevent) = std::mem::zeroed();
            let fl = EV_ADD | EV_ENABLE | EV_ONESHOT;
            (chg.ident, chg.filter, chg.flags, chg.fflags) = (pid as _, EVFILT_PROC, fl, NOTE_EXIT);
            let ok = kevent(kq, &chg, 1, null_mut(), 0, null()) >= 0;
            let gone = if !ok {
                io::Error::last_os_error().raw_os_error() == Some(ESRCH)
            } else {
                while !pid_gone(pid) {
                    let n = kevent(kq, null(), 0, &mut out, 1, null());
                    let intr = io::Error::last_os_error().kind() == ErrorKind::Interrupted;
                    if n > 0 || (n < 0 && !intr) {
                        break;
                    }
                }
                true
            };
            close(kq);
            return gone;
        }
    }
    while !pid_gone(pid) {
        thread::sleep(secs(1));
    }
    true
}
pub fn run_daemon_adopt(state_fd: RawFd) -> Result<()> {
    let _ = unsafe { [libc::SIGPIPE, libc::SIGHUP].map(|s| libc::signal(s, libc::SIG_IGN)) };
    let mut state_file = unsafe { fs::File::from_raw_fd(state_fd) };
    let mut buf = Vec::new();
    state_file
        .seek(SeekFrom::Start(0))
        .context("seek adopt state fd")?;
    state_file
        .read_to_end(&mut buf)
        .context("read adopt state fd")?;
    drop(state_file);
    let handoff = decode_exec_state(&buf)?;

    let listener = unsafe { UnixListener::from_raw_fd(handoff.listener_fd) };
    let lock_file = unsafe { fs::File::from_raw_fd(handoff.lock_fd) };
    cloexec(listener.as_raw_fd());
    cloexec(lock_file.as_raw_fd());

    let exec_gen = env::var("SNAILDOCK_MUX_EXEC_GEN")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(1);
    let last_tx_id = env::var("SNAILDOCK_MUX_LAST_TX_ID")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let mut sidecar = env::var("SNAILDOCK_MUX_OPS_FD")
        .ok()
        .and_then(|s| s.trim().parse::<RawFd>().ok())
        .filter(|&fd| fd >= 0)
        .and_then(|fd| {
            let mut f = unsafe { fs::File::from_raw_fd(fd) };
            let mut raw = Vec::new();
            let _ = f.seek(SeekFrom::Start(0));
            let ok = f.read_to_end(&mut raw).is_ok();
            drop(f);
            ok.then(|| serde_json::from_slice::<MuxExecSidecarState>(&raw).ok())
                .flatten()
        })
        .unwrap_or_default();
    unsafe {
        env::remove_var("SNAILDOCK_MUX_OPS_FD");
    }

    let sock = PathBuf::from(&handoff.sock_path);
    let st = Arc::new(DaemonState::new_with_generation(
        sock.clone(),
        Some(handoff.daemon_generation),
        exec_gen,
        last_tx_id,
    ));
    *st.tx_ledger.lock() = VecDeque::from(std::mem::take(&mut sidecar.tx_ledger));
    *st.transfer_ledger.lock() = VecDeque::from(std::mem::take(&mut sidecar.transfer_ledger));

    let mut adopted_live = 0usize;
    for s in handoff.sessions {
        if s.master_fd >= 0 {
            cloexec(s.master_fd);
        }
        let extra = sidecar.sessions.remove(&s.id).unwrap_or_default();
        let grid = HostedGrid::from_checkpoint(s.checkpoint);
        let sfd = AI::new(s.master_fd.into());
        let sex = AB::new(s.exited.into());
        let wr = PtyInputWriter::new(sfd.clone(), sex.clone());
        let sess = Arc::new(ManagedMuxSession {
            id: s.id.clone(),
            child_pid: s.child_pid,
            master_fd: sfd,
            exited: sex,
            exit_code: s.exit_code.into(),
            input_writer: wr,
            inner: Mutex::new(SessionInner {
                grid,
                created_at_ms: s.created_at_ms,
                exited_at: s.exited.then(Instant::now),
                seq: s.seq,
                input_generation: extra.input_generation.max(1),
                owner_client_id: None,
                subscribers: HashMap::new(),
                executed_write_ops: VecDeque::from(extra.executed_write_ops),
            }),
        });
        st.sessions.lock().insert(s.id.clone(), sess.clone());
        if !s.exited && s.master_fd >= 0 {
            if let Err(e) = spawn_pty_reader_thread(&st, &sess, s.master_fd) {
                muxlog!("ERROR: failed to respawn adopted PTY reader {}: {e}", s.id);
            } else {
                adopted_live += 1;
            }
        }
    }
    let v = ver();
    muxlog!(
        "adopted in-place exec snaildock-muxd v{v} (pid={}, build={}, live_sessions={adopted_live}) on {}",
        std::process::id(),
        st.build_id,
        sock.display()
    );
    run_daemon_loop(st, listener, lock_file, handoff.idle_secs, handoff.watchdog_pid)
}

pub fn run_daemon(sock: PathBuf, dmz: bool, idle_secs: u64, wd: Option<u32>) -> Result<()> {
    let _ = unsafe { [libc::SIGPIPE, libc::SIGHUP].map(|s| libc::signal(s, libc::SIG_IGN)) };
    if dmz {
        daemonize_double_fork("muxd")?;
    }
    let sd = sock.display();
    let Some(lock_file) = acquire_socket_lock(&sock)? else {
        muxlog!("another snaildock-muxd holds lock for {sd}, exiting");
        return Ok(());
    };
    let _ = fs::remove_file(&sock);
    let listener = UnixListener::bind(&sock).with_context(|| format!("bind muxd socket {sd}"))?;
    let _ = fs::set_permissions(&sock, fs::Permissions::from_mode(0o600));
    cloexec(listener.as_raw_fd());
    let st = Arc::new(DaemonState::new(sock.clone()));
    let b = &st.build_id;
    let v = ver();
    muxlog!("started snaildock-muxd v{v} (protocol v{MUX_PROTOCOL_VERSION}, build={b}) on {sd}");
    run_daemon_loop(st, listener, lock_file, idle_secs, wd)
}

fn run_daemon_loop(
    st: Arc<DaemonState>,
    listener: UnixListener,
    _lock_file: fs::File,
    idle_secs: u64,
    wd: Option<u32>,
) -> Result<()> {
    let _ = listener.set_nonblocking(true);
    if let Some(ppid) = wd {
        let wd = st.clone();
        let _ = spawn_t("mux-parent-watchdog", move || {
            if wait_for_parent_exit(ppid)
                && !wd.shutdown.load(SeqCst)
                && !wd.handing_off.load(SeqCst)
            {
                muxlog!("parent watchdog pid={ppid} exited; terminating hosted sessions");
                wd.snapshot().iter().for_each(|s| s.kill());
                wd.request_shutdown();
            }
        });
    }
    let rp = st.clone();
    spawn_t("mux-reaper", move || loop {
        thread::sleep(secs(2));
        if rp.shutdown.load(SeqCst) || rp.handing_off.load(SeqCst) {
            break;
        }
        rp.reap_old_exited();
        let (now, mut tm) = (Instant::now(), rp.timing.lock());
        let busy = rp.live_and_total().0 != 0 || rp.permits.load(Acquire) != 0;
        if busy || tm.detach_grace_until.is_some_and(|t| now < t) {
            tm.idle_since = None;
            continue;
        }
        let started = *tm.idle_since.get_or_insert(now);
        drop(tm);
        let chg = rp.bin_changed();
        if chg || (idle_secs > 0 && now.duration_since(started) >= secs(idle_secs)) {
            let (a, b) = ("idle timeout; shutting down", "updated binary; rotating");
            muxlog!("{} (idle={idle_secs}s)", [a, b][chg as usize]);
            rp.request_shutdown();
            break;
        }
    })?;

    let lfd = listener.as_raw_fd();
    let wrd = st.accept_wake_pipe.0;
    while !st.shutdown.load(SeqCst) {
        if st.handing_off.load(Acquire) {
            if let Some(req) = st.pending_exec.lock().take() {
                if let Err(err) = perform_in_place_exec(
                    &st,
                    &listener,
                    &_lock_file,
                    idle_secs,
                    wd,
                    &req.binary_path,
                    &req.target_identity,
                    req.tx_id.as_deref(),
                    req.expected_exec_generation,
                ) {
                    muxlog!("ERROR: in-place exec upgrade failed (continuing): {err}");
                    st.handing_off.store(false, SeqCst);
                    st.exec_in_progress.store(false, SeqCst);
                    drain_pipe(st.quiesce_pipe.0);
                    drain_pipe(st.accept_wake_pipe.0);
                    for s in st.snapshot() {
                        let mfd = s.master_fd.load(Acquire);
                        if !s.exited.load(Acquire) && mfd >= 0 {
                            let _ = spawn_pty_reader_thread(&st, &s, mfd);
                        }
                    }
                }
            }
        }
        let accept_paused = st.exec_in_progress.load(Acquire);
        let mut pfds = [
            libc::pollfd {
                fd: if accept_paused { -1 } else { lfd },
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wrd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let nfds: libc::nfds_t = if wrd >= 0 { 2 } else { 1 };
        let prc = unsafe { libc::poll(pfds.as_mut_ptr(), nfds, 200) };
        if prc <= 0 {
            continue;
        }
        if nfds == 2 && (pfds[1].revents & libc::POLLIN) != 0 {
            drain_pipe(wrd);
            if st.shutdown.load(SeqCst) || st.handing_off.load(Acquire) {
                continue;
            }
        }
        if (pfds[0].revents & libc::POLLIN) != 0 {
            loop {
                match listener.accept() {
                    Ok((s, _)) => {
                        let _ = s.set_nonblocking(false);
                        cloexec(s.as_raw_fd());
                        let sc = st.clone();
                        match st.permit() {
                            Some(p) => drop(spawn_t("mux-client", move || handle_client(sc, s, p))),
                            None => muxlog!("rejecting mux client: cap ({MAX_CLIENTS}) reached"),
                        }
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(e) => {
                        muxlog!("accept error: {e}");
                        thread::sleep(ms(50));
                        break;
                    }
                }
            }
        }
    }
    let _ = fs::remove_file(&st.sock);
    muxlog!("snaildock-muxd exited cleanly");
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{from_str as fs_j, from_value as fv, json, to_value as tv};

    fn mk_c(cap: usize, caps: &[&str]) -> (ClientHandle, mpsc::Receiver<Item>) {
        let (tx, rx) = mpsc::sync_channel(cap);
        let h = ClientHandle(tx, AU::default(), AU::default(), Arc::default(), AB::default());
        h.set_caps(&caps.iter().map(|s| (*s).into()).collect::<Vec<_>>());
        (h, rx)
    }
    fn tmp_dir(tag: &str) -> PathBuf {
        let d = env::temp_dir().join(format!("snaildock-muxd-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }
    #[test]
    fn byte_accounting_permits_reaper_lock_and_bounded_event_json() {
        let (cb, gb) = (AtomicUsize::new(0), AtomicUsize::new(0));
        assert!(try_reserve_bytes(&cb, &gb, 0) && !try_reserve_bytes(&cb, &gb, MAX_CLI_BYTES + 1));
        release_bytes(&cb, &gb, 0);
        gb.store(MAX_ALL_BYTES - 10, Release);
        assert!(!try_reserve_bytes(&cb, &gb, 100) && cb.load(Acquire) == 0);
        let (ch, rx) = mk_c(1, &[C_SEQ, C_BIN]);
        let ack = |s: &str| E::Ack { request: s.into() };
        let one = || Arc::from(&b"x"[..]);
        let enq_e = |id, s, n| ch.try_enq_ev(id, ack(s), n);
        assert!(ch.cap(CAP_SEQ) && ch.cap(CAP_BIN));
        assert_eq!(ch.try_enq_raw(1, Arc::from(&b"ab"[..])), Ok(()));
        assert!(ch.try_enq_raw(1, one()) == Err(false));
        {
            let got = rx.try_recv().unwrap();
            assert!(matches!(got, Item::Raw(..)));
            assert_eq!(ch.1.load(Acquire), 2);
        }
        assert_eq!(ch.1.load(Acquire), 0);
        ch.1.store(MAX_CLI_BYTES, Release);
        assert!(ch.try_enq_raw(1, one()) == Err(false) && enq_e(Some(1), "a", 64) == Err(false));
        assert!(ch.send_ctrl(Some(1), ack("ctrl")));
        assert!(matches!(rx.try_recv().unwrap(), Item::Ev(_, _, None)));
        ch.1.store(0, Release);
        drop(rx);
        assert!(ch.try_enq_raw(1, one()) == Err(true) && enq_e(None, "d", 16) == Err(true));
        assert!(!ch.send_ctrl(None, ack("d")));
        assert_eq!(ch.1.load(Acquire), 0);
        assert_eq!(ch.2.load(Acquire), 0);
        let dir = tmp_dir("u");
        let (exe, sock) = (dir.join("fake-muxd"), dir.join("d.sock"));
        fs::write(&exe, b"v1").unwrap();
        let mut raw = DaemonState::new(sock.clone());
        raw.startup_bin = file_build_signature(&exe).map(|s| (exe.clone(), s));
        let st = Arc::new(raw);
        assert!(!st.bin_changed() && fs::write(&exe, b"v2-longer").is_ok() && st.bin_changed());
        assert!(fs::remove_file(&exe).is_ok() && !st.bin_changed());
        st.permits.store(MAX_CLIENTS, Release);
        assert!(st.permit().is_none());
        st.permits.store(MAX_CLIENTS - 1, Release);
        assert!(st.permit().is_some() && st.permits.load(Acquire) == MAX_CLIENTS - 1);
        let l1 = acquire_socket_lock(&sock).unwrap();
        assert!(l1.is_some() && acquire_socket_lock(&sock).unwrap().is_none());
        drop(l1);
        let mut cp = HostedGrid::new(24, 120, "/tmp").export_checkpoint(10);
        let cj = r#"{"ch":"蜗","fg":{"Rgb":[123,200,250]},"bg":{"Rgb":[10,20,30]},"hyperlink_id":99,"flags":0}"#;
        cp.meta.cols = 220;
        let (cells, wrapped) = (vec![fs_j::<TermCell>(cj).unwrap(); 220], true);
        cp.scrollback = vec![GridRow { cells, wrapped }; 1600];
        let v = json!({"type":"attached","session_id":"big","child_pid":1,"rows":24,"cols":220,"cwd":"/tmp","title":"","exited":false,"exit_code":0,"owner_claimed":true,"checkpoint":cp});
        let bytes = serialize_event_bounded(Some(1), fv(v).unwrap()).unwrap();
        let dec: MuxEventEnvelope = serde_json::from_slice(&bytes).unwrap();
        let tr = tv(&dec.event).unwrap()["checkpoint"]["scrollback_truncated"] == true;
        assert!(bytes.len() <= SAFE_CAP && tr);
        let _ = fs::remove_dir_all(&dir);
    }
    #[test]
    fn handle_rpc_wire_modes_reaper_and_multi_subscriber_backpressure() {
        let dir = tmp_dir("rpc");
        let st = Arc::new(DaemonState::new(dir.join("rpc.sock")));
        let nid = AtomicU64::new(0);
        let rpc = |cid, c: &ClientHandle, j: &str| {
            handle_rpc(&st, cid, c, nid.fetch_add(1, Relaxed) + 1, fs_j(j).unwrap());
        };
        let ev = |rx: &mpsc::Receiver<Item>| match rx.try_recv().unwrap() {
            Item::Ev(_, e, _) => tv(*e).unwrap(),
            _ => panic!("ev"),
        };
        let is_err = |r| ev(r)["type"] == "error";
        let is_att = |r| ev(r)["checkpoint"].is_object();
        let is_leg = |r| {
            let v = ev(r);
            v["checkpoint"].is_null() && v["modes"].is_object()
        };
        let c = [&[C_BIN, C_SEQ][..], &[C_GRID], &[], &[C_SEQ]].map(|k| mk_c(32, k));
        let (vs, h64) = (MUX_PROTOCOL_VERSION.to_string(), b64_encode(b"seeded\r\n"));
        let run = |s: &str| {
            for l in s.lines().filter(|l| !l.trim().is_empty()) {
                let (k, j) = l.split_once('|').unwrap();
                let j = j.replace("{V}", &vs).replace("{B}", C_BIN);
                let j = j.replace("{Q}", C_SEQ).replace("{H}", &h64);
                let i: usize = k.trim().parse().unwrap();
                rpc([1, 2, 3, 5][i], &c[i].0, &j);
            }
        };
        run(r#"0|{"type":"hello","protocol_version":99,"client_version":"0.1","client_pid":1}"#);
        assert!(is_err(&c[0].1));
        run(r#"0|{"type":"claim_input","session_id":"missing"}
0|{"type":"attach","session_id":"missing","claim_input":false,"prefer_checkpoint":true}
0|{"type":"hello","protocol_version":{V},"client_version":"0.1","client_pid":1,"capabilities":["{B}","{Q}"]}
0|{"type":"spawn","session_id":"s1","program":"/bin/cat","args":[],"cwd":"/tmp","envs":[],"rows":12,"cols":40,"initial_history_b64":"{H}","divider_label":"d","seed_to_scrollback_only":true}
0|{"type":"spawn","session_id":"s1","program":"/bin/cat","args":[],"cwd":"/tmp","envs":[],"rows":12,"cols":40}
0|{"type":"ping"}
0|{"type":"list_sessions"}
0|{"type":"attach","session_id":"s1","claim_input":true,"prefer_checkpoint":true}
1|{"type":"attach","session_id":"s1","claim_input":false,"prefer_checkpoint":true}
2|{"type":"attach","session_id":"s1","claim_input":false,"prefer_checkpoint":false}
3|{"type":"attach","session_id":"s1","claim_input":false,"prefer_checkpoint":false}"#);
        assert!(is_err(&c[0].1) && is_err(&c[0].1));
        assert!(c[0].1.try_recv().is_ok() && c[0].1.try_recv().is_ok());
        let _ = c[3].1.try_recv();
        c[3].0 .1.store(MAX_CLI_BYTES, Release);
        assert!(is_att(&c[1].1) && is_leg(&c[2].1));
        let s = st.session("s1").unwrap();
        s.write_pty(999, &c[1].0, b"fenced\n");
        s.write_pty(1, &c[0].0, b"HI_MULTI_AFTER_ATTACH\n");
        thread::sleep(ms(120));
        let _ = [&c[2].1, &c[3].1].map(|r| while r.try_recv().is_ok() {});
        let a = r#"{"type":"attach","session_id":"s1","claim_input":false}"#;
        rpc(4, &mk_c(1, &[C_BIN]).0, a);
        c[2].0 .1.store(MAX_CLI_BYTES, Release);
        run(r#"2|{"type":"claim_input","session_id":"s1"}"#);
        let cv = ev(&c[2].1);
        assert!(cv["type"] == "input_claimed" && cv["was_subscribed"] == false);
        run(r#"2|{"type":"resize","session_id":"s1","rows":20,"cols":60}
0|{"type":"resize","session_id":"s1","rows":14,"cols":50}
2|{"type":"set_palette","session_id":"s1","fg":[1,2,3],"bg":[4,5,6],"cursor":[7,8,9]}
0|{"type":"shutdown_if_idle"}
0|{"type":"client_detach","reason":"test","grace_secs":1}
1|{"type":"detach_session","session_id":"s1"}"#);
        st.snapshot().iter().for_each(|x| x.remove_sub(3));
        s.exited.store(true, Relaxed);
        s.inner.lock().subscribers.clear();
        s.inner.lock().exited_at = Some(Instant::now() - secs(EXITED_TTL + 5));
        st.reap_old_exited();
        assert!(st.sessions.lock().is_empty());
        run("0|{\"type\":\"kill\",\"session_id\":\"s1\"}\n0|{\"type\":\"shutdown_if_idle\"}");
        assert!(st.shutdown.load(SeqCst));
        s.kill();
        let _ = fs::remove_dir_all(&dir);
    }
}
