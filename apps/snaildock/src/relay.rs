//! 2-Phase Interactive-Warmup Dual-Window Relay (`App A -> App B`) for `App + muxd`.
//!
//! Coordinates live visual and single-writer handoff between Active `App A` and hidden Standby
//! `App B` over a private `0600` Unix domain socket (verified via peer UID, `tx_id`, one-time
//! `nonce`, `candidate_pid`, and `pid_start_identity`), including `SCM_RIGHTS` listener FD passing
//! and macOS code-signature preflight checks.

use std::collections::HashMap;
use std::fs;
use std::io::{ErrorKind, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use snaildock_domain::{HandoffEnvelope, WindowRelaunchRecord};
use snaildock_sys::verify_unix_peer_same_uid;

pub const ENV_HANDOFF_RELAY_SOCK: &str = "SNAILDOCK_HANDOFF_RELAY_SOCK";
pub const ENV_HANDOFF_RELAY_NONCE: &str = "SNAILDOCK_HANDOFF_RELAY_NONCE";
pub const ENV_HANDOFF_RELAY_OLD_PID: &str = "SNAILDOCK_HANDOFF_RELAY_OLD_PID";
pub const ENV_HANDOFF_RELAY_MODE: &str = "SNAILDOCK_HANDOFF_RELAY_MODE";
pub const ENV_STANDBY_RELAY_TX_ID: &str = "SNAILDOCK_STANDBY_RELAY_TX_ID";

/// Monotonic per-stage latency telemetry for 2-process (`App + muxd`) background warmup &
/// dual-window overlap cutover.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayStageTimings {
    pub verify_ms: u64,
    pub disk_sync_ms: u64,
    pub standby_spawn_ms: u64,
    pub first_frame_ms: u64,
    pub quiesce_freeze_ms: u64,
    pub mux_transfer_ms: u64,
    pub cutover_operable_ms: u64,
    pub boot_receipt_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TwoPhaseRelayMsg {
    StandbyHello {
        nonce: String,
        tx_id: String,
        candidate_pid: u32,
        candidate_pid_start_identity: String,
    },
    WarmupSnapshot {
        rev: u64,
        mode: String,
        silent: bool,
        handoff: HandoffEnvelope,
        windows: Vec<WindowRelaunchRecord>,
        mux_target_seqs: HashMap<String, u64>,
        bg_rgb_hex: u32,
    },
    StandbyReady {
        rev: u64,
        mux_client_id: u64,
        mux_seqs: HashMap<String, u64>,
        first_frame_ms: u64,
    },
    BeginCutover {
        rev: u64,
        handoff: HandoffEnvelope,
        windows: Vec<WindowRelaunchRecord>,
        queued_texts: Vec<String>,
        expected_window_uid: Option<u64>,
        expected_session_id: Option<String>,
        media_token: Option<String>,
        media_grants: Vec<snaildock_domain::SerializedMediaGrant>,
        consumed_hook_ids: Vec<String>,
        fd_roles: Vec<String>,
        bg_rgb_hex: u32,
    },
    ReadyToTakeOver {
        rev: u64,
        mux_client_id: u64,
    },
    CommitOwnership {
        tx_id: String,
        boot_nonce: String,
        #[serde(default)]
        transferred_sessions: Vec<snaildock_terminal::MuxTransferredSession>,
        #[serde(default)]
        freeze_start_mono_us: u64,
        #[serde(default)]
        pre_commit_timings: RelayStageTimings,
    },
    AbortCutover {
        reason: String,
    },
    CutoverPresented {
        new_pid: u32,
        operable_mono_ms: u64,
    },
    CutoverAck {
        ok: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandoffRelayMode {
    Windowed,
    Fullscreen,
    SilentBackground,
    SilentBackgroundFullscreen,
}

impl HandoffRelayMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Windowed => "windowed",
            Self::Fullscreen => "fullscreen",
            Self::SilentBackground => "silent_background",
            Self::SilentBackgroundFullscreen => "silent_background_fullscreen",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim() {
            "windowed" => Some(Self::Windowed),
            "fullscreen" => Some(Self::Fullscreen),
            "silent_background" => Some(Self::SilentBackground),
            "silent_background_fullscreen" => Some(Self::SilentBackgroundFullscreen),
            _ => None,
        }
    }

    pub fn is_silent(self) -> bool {
        matches!(self, Self::SilentBackground | Self::SilentBackgroundFullscreen)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandoffRelayClientConfig {
    pub socket_path: PathBuf,
    pub nonce: String,
    pub old_pid: u32,
    pub mode: HandoffRelayMode,
}

impl HandoffRelayClientConfig {
    pub fn from_env() -> Option<Self> {
        let sock = std::env::var(ENV_HANDOFF_RELAY_SOCK).ok()?;
        let nonce = std::env::var(ENV_HANDOFF_RELAY_NONCE).ok()?;
        let old_pid: u32 = std::env::var(ENV_HANDOFF_RELAY_OLD_PID).ok()?.parse().ok()?;
        let mode_s = std::env::var(ENV_HANDOFF_RELAY_MODE).ok()?;
        let mode = HandoffRelayMode::parse(&mode_s)?;
        if sock.trim().is_empty() || nonce.trim().is_empty() || old_pid == 0 {
            return None;
        }
        Some(Self {
            socket_path: PathBuf::from(sock),
            nonce,
            old_pid,
            mode,
        })
    }
}

pub struct HandoffRelayServer {
    socket_path: PathBuf,
    listener: UnixListener,
    nonce: String,
}

impl HandoffRelayServer {
    pub fn bind(update_root: &Path, tx_id: &str, nonce: String) -> Result<Self> {
        static RELAY_SEQ: AtomicU64 = AtomicU64::new(1);
        let locks_dir = update_root.join("locks");
        let _ = fs::create_dir_all(&locks_dir);
        let _ = fs::set_permissions(&locks_dir, fs::Permissions::from_mode(0o700));

        let safe_tx: String = tx_id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .take(24)
            .collect();
        let candidate = locks_dir.join(format!("relay-{safe_tx}.sock"));
        let socket_path = if candidate.to_string_lossy().len() <= 96 {
            candidate
        } else {
            let uid = unsafe { libc::geteuid() };
            let short_dir = PathBuf::from(format!("/tmp/snaildock-relay-{uid}"));
            fs::create_dir_all(&short_dir).context("create short relay socket dir")?;
            let _ = fs::set_permissions(&short_dir, fs::Permissions::from_mode(0o700));
            let seq = RELAY_SEQ.fetch_add(1, Ordering::Relaxed);
            short_dir.join(format!("r-{}-{seq}.sock", std::process::id()))
        };

        let _ = fs::remove_file(&socket_path);
        let listener = UnixListener::bind(&socket_path)
            .with_context(|| format!("bind handoff relay socket {}", socket_path.display()))?;
        let _ = fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600));
        listener.set_nonblocking(true)?;

        Ok(Self {
            socket_path,
            listener,
            nonce,
        })
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Accept the authenticated Standby Candidate `App B` connection on `HandoffRelayServer`,
    /// verifying peer UID, `tx_id`, one-time `nonce`, `candidate_pid == child.id()`, and
    /// `read_pid_start_identity(candidate_pid)`.
    pub fn accept_authenticated_standby(
        &self,
        expected_tx_id: &str,
        child: &mut Child,
        timeout: Duration,
    ) -> Result<(UnixStream, String)> {
        let dl = Instant::now() + timeout;
        while Instant::now() < dl {
            match self.listener.accept() {
                Ok((stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                    if verify_unix_peer_same_uid(&stream).is_err() {
                        continue;
                    }
                    let Ok((msg, _)) = recv_two_phase_relay_msg(&stream) else {
                        continue;
                    };
                    if let TwoPhaseRelayMsg::StandbyHello {
                        nonce,
                        tx_id,
                        candidate_pid,
                        candidate_pid_start_identity,
                    } = msg
                    {
                        if nonce != self.nonce || tx_id != expected_tx_id {
                            continue;
                        }
                        if candidate_pid != child.id() {
                            bail!(
                                "standby candidate pid mismatch: hello={} != spawned={}",
                                candidate_pid,
                                child.id()
                            );
                        }
                        if let Some(actual_start) =
                            snaildock_update::read_pid_start_identity(candidate_pid)
                        {
                            if !candidate_pid_start_identity.is_empty()
                                && actual_start != candidate_pid_start_identity
                            {
                                bail!("standby candidate start_identity mismatch");
                            }
                        }
                        return Ok((stream, candidate_pid_start_identity));
                    }
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    if let Ok(Some(status)) = child.try_wait() {
                        bail!(
                            "standby candidate App exited early ({status}) before StandbyHello"
                        );
                    }
                    thread::sleep(Duration::from_millis(8));
                }
                Err(e) => bail!("accept on standby relay socket failed: {e}"),
            }
        }
        bail!("timed out after {:?} waiting for StandbyHello", timeout)
    }
}

impl Drop for HandoffRelayServer {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.socket_path);
    }
}

/// Wait briefly for the Old App PID to exit after `CutoverPresented` so Dock/WindowServer
/// transition cleanly with zero duplicate Dock icon or control-socket race.
pub fn wait_for_old_shell_exit(old_pid: u32, max_wait: Duration) -> bool {
    if old_pid == 0 {
        return true;
    }
    let dl = Instant::now() + max_wait;
    while Instant::now() < dl {
        let rc = unsafe { libc::kill(old_pid as libc::pid_t, 0) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ESRCH) {
                return true;
            }
        }
        thread::sleep(Duration::from_millis(5));
    }
    false
}

fn resolve_bundle_app_executable(app_bundle: &Path) -> Result<PathBuf> {
    let default_exe = app_bundle.join("Contents/MacOS/snaildock");
    if default_exe.is_file() {
        return Ok(default_exe);
    }
    bail!(
        "no App executable found at {}/Contents/MacOS/snaildock",
        app_bundle.display()
    )
}

const MAX_RELAY_FDS: usize = 6;

/// Send a framed `TwoPhaseRelayMsg` with optional `SCM_RIGHTS` file descriptors over `stream`.
pub fn send_two_phase_relay_msg(
    stream: &UnixStream,
    msg: &TwoPhaseRelayMsg,
    fds: &[RawFd],
) -> Result<()> {
    anyhow::ensure!(
        fds.len() <= MAX_RELAY_FDS,
        "too many FDs ({}) in relay message",
        fds.len()
    );
    let mut payload = serde_json::to_vec(msg)?;
    payload.push(b'\n');
    let len_hdr = (payload.len() as u32).to_le_bytes();

    let mut iov = [
        libc::iovec {
            iov_base: len_hdr.as_ptr() as *mut libc::c_void,
            iov_len: len_hdr.len(),
        },
        libc::iovec {
            iov_base: payload.as_ptr() as *mut libc::c_void,
            iov_len: payload.len(),
        },
    ];
    let mut cmsg_storage = [0u64; 16];
    let mut msghdr: libc::msghdr = unsafe { std::mem::zeroed() };
    msghdr.msg_iov = iov.as_mut_ptr();
    msghdr.msg_iovlen = 2;

    if !fds.is_empty() {
        let fds_bytes = std::mem::size_of_val(fds);
        let space = unsafe { libc::CMSG_SPACE(fds_bytes as u32) } as usize;
        anyhow::ensure!(
            space <= std::mem::size_of_val(&cmsg_storage),
            "cmsg buffer overflow"
        );
        msghdr.msg_control = cmsg_storage.as_mut_ptr().cast();
        msghdr.msg_controllen = space as _;
        let cmsg = unsafe { libc::CMSG_FIRSTHDR(&msghdr) };
        anyhow::ensure!(!cmsg.is_null(), "CMSG_FIRSTHDR returned null");
        unsafe {
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(fds_bytes as u32) as _;
            let data_ptr = libc::CMSG_DATA(cmsg).cast::<RawFd>();
            std::ptr::copy_nonoverlapping(fds.as_ptr(), data_ptr, fds.len());
        }
    }

    let total_expected = len_hdr.len() + payload.len();
    let sent = unsafe { libc::sendmsg(stream.as_raw_fd(), &msghdr, 0) };
    if sent < 0 {
        return Err(std::io::Error::last_os_error()).context("sendmsg on relay socket");
    }
    let sent = sent as usize;
    if sent < total_expected {
        let mut combined = Vec::with_capacity(total_expected);
        combined.extend_from_slice(&len_hdr);
        combined.extend_from_slice(&payload);
        let mut s_clone = stream.try_clone()?;
        s_clone.write_all(&combined[sent..])?;
        s_clone.flush()?;
    }
    Ok(())
}

/// Receive a framed `TwoPhaseRelayMsg` and any attached `SCM_RIGHTS` `OwnedFd`s from `stream`.
pub fn recv_two_phase_relay_msg(stream: &UnixStream) -> Result<(TwoPhaseRelayMsg, Vec<OwnedFd>)> {
    let mut len_hdr = [0u8; 4];
    let mut iov = [libc::iovec {
        iov_base: len_hdr.as_mut_ptr().cast(),
        iov_len: len_hdr.len(),
    }];
    let mut cmsg_storage = [0u64; 16];
    let mut msghdr: libc::msghdr = unsafe { std::mem::zeroed() };
    msghdr.msg_iov = iov.as_mut_ptr();
    msghdr.msg_iovlen = 1;
    msghdr.msg_control = cmsg_storage.as_mut_ptr().cast();
    msghdr.msg_controllen = std::mem::size_of_val(&cmsg_storage) as _;

    let mut received_fds: Vec<OwnedFd> = Vec::new();
    let n = unsafe { libc::recvmsg(stream.as_raw_fd(), &mut msghdr, 0) };
    if n < 0 {
        return Err(std::io::Error::last_os_error()).context("recvmsg header on relay socket");
    }
    if n == 0 {
        bail!("relay socket closed by peer (EOF)");
    }

    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(&msghdr);
        while !cmsg.is_null() {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                let data_ptr = libc::CMSG_DATA(cmsg).cast::<RawFd>();
                let hdr_base = cmsg.cast::<u8>();
                let data_off = libc::CMSG_DATA(cmsg).offset_from(hdr_base) as usize;
                let cmsg_len = (*cmsg).cmsg_len as usize;
                if cmsg_len >= data_off {
                    let count = (cmsg_len - data_off) / std::mem::size_of::<RawFd>();
                    for i in 0..count {
                        let fd = std::ptr::read_unaligned(data_ptr.add(i));
                        if fd >= 0 {
                            let _ = libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                            received_fds.push(OwnedFd::from_raw_fd(fd));
                        }
                    }
                }
            }
            cmsg = libc::CMSG_NXTHDR(&msghdr, cmsg);
        }
    }

    let mut got_hdr = n as usize;
    let mut reader = stream.try_clone()?;
    while got_hdr < 4 {
        use std::io::Read;
        let r = reader.read(&mut len_hdr[got_hdr..])?;
        if r == 0 {
            bail!("relay socket EOF mid-header");
        }
        got_hdr += r;
    }
    let body_len = u32::from_le_bytes(len_hdr) as usize;
    anyhow::ensure!(
        body_len > 0 && body_len <= 16 * 1024 * 1024,
        "invalid relay frame length {body_len}"
    );
    let mut body = vec![0u8; body_len];
    {
        use std::io::Read;
        reader.read_exact(&mut body)?;
    }
    let msg: TwoPhaseRelayMsg =
        serde_json::from_slice(&body).context("decode TwoPhaseRelayMsg JSON")?;
    Ok((msg, received_fds))
}

/// Verify that a Mach-O executable on macOS has an intact code signature before spawning it as a
/// Standby candidate, preventing Apple Silicon's kernel `CODESIGNING` subsystem from delivering
/// `SIGKILL (EXC_BAD_ACCESS / Invalid Page)` (`P04`).
pub fn verify_macos_executable_codesign_before_exec(exe: &Path) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        let out = Command::new("/usr/bin/codesign")
            .args(["--verify", "--strict"])
            .arg(exe)
            .output()
            .with_context(|| format!("run codesign --verify on {}", exe.display()))?;
        if !out.status.success() {
            let detail = String::from_utf8_lossy(&out.stderr).trim().to_string();
            bail!(
                "refusing to spawn standby candidate with invalid macOS code signature ({}): {}",
                exe.display(),
                if detail.is_empty() {
                    format!("exit {}", out.status)
                } else {
                    detail
                }
            );
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = exe;
    Ok(())
}

/// Spawn Candidate `App B` (`Contents/MacOS/snaildock --standby-relay`) in hidden Standby mode
/// while `Old App A` stays 100% live and interactive.
pub fn spawn_standby_relay_candidate_app(
    target_app: &Path,
    relay_sock: &Path,
    tx_id: &str,
    nonce: &str,
    mode: HandoffRelayMode,
    silent: bool,
) -> Result<Child> {
    use std::os::unix::process::CommandExt;

    let exe = resolve_bundle_app_executable(target_app)?;
    verify_macos_executable_codesign_before_exec(&exe)?;
    let mut cmd = Command::new(&exe);
    cmd.arg("--standby-relay")
        .env(ENV_HANDOFF_RELAY_SOCK, relay_sock)
        .env(ENV_HANDOFF_RELAY_NONCE, nonce)
        .env(ENV_HANDOFF_RELAY_OLD_PID, std::process::id().to_string())
        .env(ENV_HANDOFF_RELAY_MODE, mode.as_str())
        .env(ENV_STANDBY_RELAY_TX_ID, tx_id)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    if silent {
        cmd.env("SNAILDOCK_SILENT_RELAUNCH", "1");
    } else {
        cmd.env_remove("SNAILDOCK_SILENT_RELAUNCH");
    }
    unsafe {
        cmd.pre_exec(|| {
            let _ = libc::setsid();
            Ok(())
        });
    }
    cmd.spawn()
        .with_context(|| format!("spawn standby candidate App {}", exe.display()))
}
