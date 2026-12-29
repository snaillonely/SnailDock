//! Control Socket Server (`shell-ctl.sock`) for `UnifiedAppUpdateManager`.
//!
//! Supports non-blocking `pause_accept()` / `wait_in_flight_at_most()` quiescing and `SCM_RIGHTS`
//! listener FD adoption across 2-phase dual-window relays (`App A -> App B`).

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use snaildock_domain::{ShellControlRequest, ShellControlResponse};

pub struct PausableShellCtlServer {
    stop: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    in_flight: Arc<AtomicUsize>,
    pub(crate) listener_fd: RawFd,
    wake_write_fd: RawFd,
    socket_path: PathBuf,
    unlink_on_stop: Arc<AtomicBool>,
}

impl PausableShellCtlServer {
    pub fn start(
        socket_path: PathBuf,
        adopted_listener: Option<OwnedFd>,
        start_paused: bool,
        handler: Arc<dyn Fn(ShellControlRequest) -> ShellControlResponse + Send + Sync>,
    ) -> Result<Self> {
        let listener = if let Some(fd) = adopted_listener {
            UnixListener::from(fd)
        } else {
            if let Some(parent) = socket_path.parent() {
                fs::create_dir_all(parent)?;
                let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
            }
            let _ = fs::remove_file(&socket_path);
            let l = UnixListener::bind(&socket_path)
                .with_context(|| format!("bind control socket {}", socket_path.display()))?;
            let _ = fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600));
            l
        };
        listener.set_nonblocking(true)?;
        let listener_fd = listener.as_raw_fd();

        let mut pipe_fds = [0i32; 2];
        if unsafe { libc::pipe(pipe_fds.as_mut_ptr()) } != 0 {
            bail!("create wake pipe for control server");
        }
        for &fd in &pipe_fds {
            unsafe {
                let fl = libc::fcntl(fd, libc::F_GETFL);
                if fl >= 0 {
                    libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK);
                }
                libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            }
        }
        let (wake_read_fd, wake_write_fd) = (pipe_fds[0], pipe_fds[1]);

        let stop = Arc::new(AtomicBool::new(false));
        let paused = Arc::new(AtomicBool::new(start_paused));
        let in_flight = Arc::new(AtomicUsize::new(0));
        let unlink_on_stop = Arc::new(AtomicBool::new(true));

        let stop_bg = Arc::clone(&stop);
        let paused_bg = Arc::clone(&paused);
        let in_flight_bg = Arc::clone(&in_flight);

        thread::Builder::new()
            .name("app-update-ctl".into())
            .spawn(move || {
                while !stop_bg.load(Ordering::Acquire) {
                    let is_paused = paused_bg.load(Ordering::Acquire);
                    let mut fds = [
                        libc::pollfd {
                            fd: wake_read_fd,
                            events: libc::POLLIN,
                            revents: 0,
                        },
                        libc::pollfd {
                            fd: if is_paused { -1 } else { listener.as_raw_fd() },
                            events: libc::POLLIN,
                            revents: 0,
                        },
                    ];
                    let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, 250) };
                    if fds[0].revents & libc::POLLIN != 0 {
                        let mut drain = [0u8; 64];
                        while unsafe {
                            libc::read(wake_read_fd, drain.as_mut_ptr().cast(), drain.len())
                        } > 0
                        {}
                    }
                    if stop_bg.load(Ordering::Acquire) || paused_bg.load(Ordering::Acquire) {
                        continue;
                    }
                    if rc <= 0 || (fds[1].revents & libc::POLLIN == 0) {
                        continue;
                    }
                    while !stop_bg.load(Ordering::Acquire) && !paused_bg.load(Ordering::Acquire) {
                        match listener.accept() {
                            Ok((stream, _)) => {
                                let h = Arc::clone(&handler);
                                let inf = Arc::clone(&in_flight_bg);
                                inf.fetch_add(1, Ordering::AcqRel);
                                let _ = thread::Builder::new()
                                    .name("app-update-ctl-conn".into())
                                    .spawn(move || {
                                        let _ = handle_shell_ctl_stream(stream, &*h);
                                        inf.fetch_sub(1, Ordering::AcqRel);
                                    });
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                            Err(_) => break,
                        }
                    }
                }
                unsafe {
                    libc::close(wake_read_fd);
                }
            })?;

        Ok(Self {
            stop,
            paused,
            in_flight,
            listener_fd,
            wake_write_fd,
            socket_path,
            unlink_on_stop,
        })
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    fn wake(&self) {
        if self.wake_write_fd >= 0 {
            let b = [1u8; 1];
            unsafe {
                let _ = libc::write(self.wake_write_fd, b.as_ptr().cast(), 1);
            }
        }
    }

    pub fn pause_accept(&self) {
        self.paused.store(true, Ordering::Release);
        self.wake();
    }

    pub fn resume_accept(&self) {
        self.paused.store(false, Ordering::Release);
        self.wake();
    }

    pub fn wait_in_flight_at_most(&self, max_allowed: usize, timeout: Duration) -> bool {
        let dl = Instant::now() + timeout;
        while self.in_flight.load(Ordering::Acquire) > max_allowed {
            if Instant::now() >= dl {
                return false;
            }
            thread::sleep(Duration::from_millis(2));
        }
        true
    }

    pub fn stop_without_unlinking(&self) {
        self.unlink_on_stop.store(false, Ordering::Release);
        self.stop.store(true, Ordering::Release);
        self.wake();
    }
}

impl Drop for PausableShellCtlServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.wake();
        if self.unlink_on_stop.load(Ordering::Acquire) {
            let _ = fs::remove_file(&self.socket_path);
        }
        if self.wake_write_fd >= 0 {
            unsafe {
                libc::close(self.wake_write_fd);
            }
            self.wake_write_fd = -1;
        }
    }
}

fn handle_shell_ctl_stream(
    stream: UnixStream,
    handler: &dyn Fn(ShellControlRequest) -> ShellControlResponse,
) -> Result<()> {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(15)));
    snaildock_sys::verify_unix_peer_same_uid(&stream)?;
    let mut writer = stream.try_clone()?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    let n = reader.read_line(&mut line)?;
    if n == 0 {
        return Ok(());
    }
    let resp = match serde_json::from_str::<ShellControlRequest>(line.trim()) {
        Ok(req) => handler(req),
        Err(e) => ShellControlResponse::Error {
            code: "invalid_request".into(),
            stage: "ctl".into(),
            retryable: false,
            message: format!("invalid ShellControlRequest JSON: {e}"),
        },
    };
    let mut raw = serde_json::to_vec(&resp)?;
    raw.push(b'\n');
    writer.write_all(&raw)?;
    writer.flush()?;
    Ok(())
}

// ─── CLI Control Client, Transaction Wait & Exit Code Semantics ─────────────

/// Classified control-socket transport error so CLI strictly distinguishes "no running App owner"
/// (`ENOENT`/`ECONNREFUSED`) from timeout, permission error, peer disconnect, or malformed JSON
/// before ever attempting an offline bootstrap.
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
            Self::NoOnlineOwner(m) => write!(f, "no online App owner: {m}"),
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
            Self::NoOnlineOwner(_) => "app_offline",
            Self::PermissionDenied(_) => "permission_denied",
            Self::Timeout(_) => "timeout",
            Self::PeerClosed(_) => "peer_closed",
            Self::MalformedResponse(_) => "malformed_response",
            Self::Other(_) => "app_unreachable",
        }
    }

    pub fn is_retryable(&self) -> bool {
        matches!(
            self,
            Self::Timeout(_) | Self::PeerClosed(_) | Self::NoOnlineOwner(_)
        )
    }
}

/// Send a single NDJSON control request to the running SnailDock App with strict error classification.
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
            "SnailDock App closed control socket without returning a response".into(),
        ));
    }
    serde_json::from_str(line.trim()).map_err(|e| {
        ShellControlError::MalformedResponse(format!("parse ShellControlResponse JSON: {e}"))
    })
}

pub fn send_shell_control_request(
    socket_path: &Path,
    req: &ShellControlRequest,
    timeout: Duration,
) -> Result<ShellControlResponse> {
    send_shell_control_request_classified(socket_path, req, timeout).map_err(anyhow::Error::new)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CliUpdateCommandKind {
    ImportLocal { stage_only: bool },
    Apply,
    Retry,
    Prepare,
    Check,
    Cancel,
    RelaunchApp,
    Status,
}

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
        CliUpdateCommandKind::RelaunchApp => match snap.phase {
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
        CliUpdateCommandKind::Status => 0,
    }
}

/// Poll the running App strictly for `target_tx_id` until THAT transaction reaches a non-busy
/// state or `timeout` elapses. Unrelated transactions are never mistaken for `target_tx_id`.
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
    while Instant::now() < dl {
        thread::sleep(Duration::from_millis(100));
        let req = match &target_tx_id {
            Some(tid) => ShellControlRequest::StatusForTx { tx_id: tid.clone() },
            None => ShellControlRequest::Status,
        };
        let remaining = dl.saturating_duration_since(Instant::now());
        let call_timeout = remaining
            .min(Duration::from_secs(3))
            .max(Duration::from_millis(100));
        if let Ok(ShellControlResponse::Snapshot { snapshot }) =
            send_shell_control_request_classified(sock, &req, call_timeout)
        {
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
    }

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
