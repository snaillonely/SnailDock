//! Dual-Window Overlap Relay for seamless sub-second Tier 1 Shell restarts on macOS.
//!
//! Coordinates live visual handoff between the exiting Old Shell and the warming New Shell over a
//! private `0600` Unix domain socket (verified via peer UID):
//! - **Windowed** (`windowed`): Old Shell keeps its frozen `IOSurface`-backed `NSWindow`s on screen
//!   while New Shell warms up invisibly (`Accessory` + `alphaValue = 0`), restores the `0600`
//!   `HandoffEnvelope` checkpoint, renders its first frame to `CALayer`, flips `alphaValue = 1`,
//!   and signals `CutoverComplete` -> Old Shell hides instantly (`orderOut`) & exits -> New Shell
//!   promotes to `Regular` and activates. Result: 0 flicker, 0 window disappearance.
//! - **Foreground Fullscreen** (`fullscreen`): Old Shell stays frozen in Space A while New Shell
//!   warms up off-screen at full screen dimensions; once rendered, New Shell displays an opaque
//!   borderless `CanJoinAllSpaces | FullScreenAuxiliary` cover window holding the rendered frame,
//!   signals `CutoverComplete` -> Old Shell exits Space A silently behind the cover -> New Shell
//!   enters fullscreen in 1 fast transition (<= 1s) and dismisses the cover on
//!   `windowDidEnterFullScreen:` (with a failsafe timer).
//! - **Silent Background** (`silent_background` / `silent_background_fullscreen`): Zero focus steal
//!   and zero Space switch; background fullscreen windows stay hidden (`orderOut`) with deferred
//!   fullscreen re-entry until the user switches back to SnailDock.

use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use snaildock_sys::verify_unix_peer_same_uid;

pub const ENV_HANDOFF_RELAY_SOCK: &str = "SNAILDOCK_HANDOFF_RELAY_SOCK";
pub const ENV_HANDOFF_RELAY_NONCE: &str = "SNAILDOCK_HANDOFF_RELAY_NONCE";
pub const ENV_HANDOFF_RELAY_OLD_PID: &str = "SNAILDOCK_HANDOFF_RELAY_OLD_PID";
pub const ENV_HANDOFF_RELAY_MODE: &str = "SNAILDOCK_HANDOFF_RELAY_MODE";
pub const ENV_STANDBY_RELAY_TX_ID: &str = "SNAILDOCK_STANDBY_RELAY_TX_ID";

use serde::{Deserialize, Serialize};
use snaildock_domain::{HandoffEnvelope, WindowRelaunchRecord};
use std::collections::HashMap;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

/// Monotonic per-stage latency telemetry for 2-process (`App + muxd`) background warmup &
/// dual-window overlap cutover (`docs/architecture.md`).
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

    /// Wait for the candidate New Shell to finish rendering and send `CutoverComplete`.
    /// Immediately invokes `on_cutover_before_ack` (e.g., `hide_all_windows_immediately()`)
    /// BEFORE sending `CutoverAck` so Old Shell's windows are already gone when New Shell proceeds.
    pub fn wait_for_cutover<F>(
        &self,
        child: &mut Child,
        timeout: Duration,
        on_cutover_before_ack: F,
    ) -> Result<u32>
    where
        F: FnOnce(),
    {
        let dl = Instant::now() + timeout;
        while Instant::now() < dl {
            match self.listener.accept() {
                Ok((stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                    if verify_unix_peer_same_uid(&stream).is_err() {
                        continue;
                    }
                    let Ok(mut writer) = stream.try_clone() else {
                        continue;
                    };
                    let mut reader = BufReader::new(stream);
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        continue;
                    }
                    if let Ok(val) = serde_json::from_str::<serde_json::Value>(line.trim()) {
                        let is_cutover = val
                            .get("kind")
                            .and_then(|v| v.as_str())
                            == Some("cutover_complete");
                        let msg_nonce = val.get("nonce").and_then(|v| v.as_str());
                        let new_pid = val
                            .get("new_pid")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0) as u32;
                        if is_cutover && msg_nonce == Some(self.nonce.as_str()) && new_pid > 0 {
                            on_cutover_before_ack();
                            let ack_val = serde_json::json!({
                                "kind": "cutover_ack",
                                "ok": true,
                            });
                            if let Ok(ack) = serde_json::to_vec(&ack_val) {
                                let _ = writer.write_all(&ack);
                                let _ = writer.write_all(b"\n");
                                let _ = writer.flush();
                            }
                            return Ok(new_pid);
                        }
                    }
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    if let Ok(Some(status)) = child.try_wait() {
                        bail!(
                            "candidate Shell exited early ({status}) before signaling handoff cutover"
                        );
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                Err(e) => {
                    bail!("accept on handoff relay socket failed: {e}");
                }
            }
        }
        bail!("timed out after {:?} waiting for candidate Shell handoff cutover", timeout)
    }
}

impl Drop for HandoffRelayServer {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.socket_path);
    }
}

/// Signal the Old Shell that New Shell's window/cover is painted and ready, and wait briefly for
/// Old Shell's `CutoverAck` (sent right after Old Shell hides its windows).
pub fn notify_handoff_cutover_complete(cfg: &HandoffRelayClientConfig) -> Result<()> {
    let mut stream = UnixStream::connect(&cfg.socket_path).with_context(|| {
        format!(
            "connect to Old Shell handoff relay socket {}",
            cfg.socket_path.display()
        )
    })?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    verify_unix_peer_same_uid(&stream).context("verify Old Shell relay peer UID")?;

    let msg = serde_json::json!({
        "kind": "cutover_complete",
        "nonce": cfg.nonce,
        "new_pid": std::process::id(),
    });
    let raw = serde_json::to_vec(&msg)?;
    stream.write_all(&raw)?;
    stream.write_all(b"\n")?;
    stream.flush()?;

    let mut reader = BufReader::new(stream);
    let mut ack_line = String::new();
    let _ = reader.read_line(&mut ack_line);
    Ok(())
}

/// Wait briefly for the Old Shell PID to exit after `CutoverComplete` so Dock/WindowServer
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

/// Resolve the Mach-O executable inside a macOS `.app` bundle (`Contents/MacOS/snaildock`).
fn resolve_bundle_shell_executable(app_bundle: &Path) -> Result<PathBuf> {
    let default_exe = app_bundle.join("Contents/MacOS/snaildock");
    if default_exe.is_file() {
        return Ok(default_exe);
    }
    let macos_dir = app_bundle.join("Contents/MacOS");
    if let Ok(entries) = fs::read_dir(&macos_dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_file() {
                return Ok(p);
            }
        }
    }
    bail!(
        "no Shell executable found under {}/Contents/MacOS",
        app_bundle.display()
    )
}

/// Spawn the candidate New Shell binary directly in its own session (`setsid`) with relay env vars.
/// Direct spawning avoids `/bin/sh` polling + LaunchServices `open -n` latency (~300-800ms) and
/// guarantees relay environment variables are preserved intact.
pub fn spawn_relay_candidate_shell(
    target_app: &Path,
    relay_sock: &Path,
    nonce: &str,
    mode: HandoffRelayMode,
    silent: bool,
) -> Result<Child> {
    use std::os::unix::process::CommandExt;

    let exe = resolve_bundle_shell_executable(target_app)?;
    let mut cmd = Command::new(&exe);
    cmd.env(ENV_HANDOFF_RELAY_SOCK, relay_sock)
        .env(ENV_HANDOFF_RELAY_NONCE, nonce)
        .env(ENV_HANDOFF_RELAY_OLD_PID, std::process::id().to_string())
        .env(ENV_HANDOFF_RELAY_MODE, mode.as_str())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if silent {
        cmd.env("SNAILDOCK_SILENT_RELAUNCH", "1");
    } else {
        cmd.env_remove("SNAILDOCK_SILENT_RELAUNCH");
    }
    // Detach into a fresh session so Old Shell exiting never sends SIGHUP to New Shell.
    unsafe {
        cmd.pre_exec(|| {
            let _ = libc::setsid();
            Ok(())
        });
    }
    cmd.spawn()
        .with_context(|| format!("spawn relay candidate Shell {}", exe.display()))
}

// ─── 2-Phase Interactive-Warmup Relay Transport (`SCM_RIGHTS` + JSON frames) ─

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

    #[cfg(unix)]
    {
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
            anyhow::ensure!(space <= std::mem::size_of_val(&cmsg_storage), "cmsg buffer overflow");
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
            // Ancillary FDs are delivered with the first byte; write any remaining payload tail.
            let mut combined = Vec::with_capacity(total_expected);
            combined.extend_from_slice(&len_hdr);
            combined.extend_from_slice(&payload);
            let mut s_clone = stream.try_clone()?;
            s_clone.write_all(&combined[sent..])?;
            s_clone.flush()?;
        }
        Ok(())
    }
}

/// Receive a framed `TwoPhaseRelayMsg` and any attached `SCM_RIGHTS` `OwnedFd`s from `stream`.
pub fn recv_two_phase_relay_msg(stream: &UnixStream) -> Result<(TwoPhaseRelayMsg, Vec<OwnedFd>)> {
    #[cfg(unix)]
    {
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

        // Extract any SCM_RIGHTS FDs attached to the first recvmsg call.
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
}

/// Accept the authenticated Standby Candidate `App B` connection on `HandoffRelayServer`,
/// verifying peer UID, `tx_id`, one-time `nonce`, `candidate_pid == child.id()`, and
/// `read_pid_start_identity(candidate_pid)`.
impl HandoffRelayServer {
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

/// Verify that a Mach-O executable on macOS has an intact code signature before spawning it as a
/// Standby candidate, preventing Apple Silicon's kernel `CODESIGNING` subsystem from delivering
/// `SIGKILL (EXC_BAD_ACCESS / Invalid Page)` and writing a `.ips` crash report if a temp or
/// corrupted binary has invalidated pages (`P04`).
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
/// while `Old App A` stays 100% live and interactive (`docs/architecture.md`).
pub fn spawn_standby_relay_candidate_app(
    target_app: &Path,
    relay_sock: &Path,
    tx_id: &str,
    nonce: &str,
    mode: HandoffRelayMode,
    silent: bool,
) -> Result<Child> {
    use std::os::unix::process::CommandExt;

    let exe = resolve_bundle_shell_executable(target_app)?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering as AtomicOrd};
    use std::sync::Arc;

    #[test]
    fn relay_handshake_runs_cutover_callback_and_acks_matching_nonce() {
        let dir = std::env::temp_dir().join(format!("sd-relay-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let nonce = "relay-nonce-123".to_string();
        let server = HandoffRelayServer::bind(&dir, "tx-relay-ok", nonce.clone()).unwrap();
        let sock = server.socket_path().to_path_buf();

        let mut sleeper = Command::new("/bin/sleep")
            .arg("5")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();

        let cfg = HandoffRelayClientConfig {
            socket_path: sock,
            nonce: nonce.clone(),
            old_pid: std::process::id(),
            mode: HandoffRelayMode::Windowed,
        };
        let client_handle = thread::spawn(move || {
            thread::sleep(Duration::from_millis(30));
            notify_handoff_cutover_complete(&cfg).unwrap();
        });

        let hidden = Arc::new(AtomicBool::new(false));
        let hidden_cb = Arc::clone(&hidden);
        let new_pid = server
            .wait_for_cutover(&mut sleeper, Duration::from_secs(2), move || {
                hidden_cb.store(true, AtomicOrd::SeqCst);
            })
            .unwrap();

        client_handle.join().unwrap();
        let _ = sleeper.kill();
        let _ = sleeper.wait();
        let _ = fs::remove_dir_all(&dir);

        assert!(hidden.load(AtomicOrd::SeqCst));
        assert_eq!(new_pid, std::process::id());
    }

    #[test]
    fn relay_wait_aborts_immediately_when_candidate_exits_early() {
        let dir = std::env::temp_dir().join(format!("sd-relay-early-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let server = HandoffRelayServer::bind(&dir, "tx-relay-early", "n1".into()).unwrap();

        let mut failing_child = Command::new("/usr/bin/false")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();

        let start = Instant::now();
        let err = server
            .wait_for_cutover(&mut failing_child, Duration::from_secs(5), || {})
            .unwrap_err();
        let elapsed = start.elapsed();
        let _ = fs::remove_dir_all(&dir);

        assert!(err.to_string().contains("exited early"));
        assert!(
            elapsed < Duration::from_secs(1),
            "expected fast abort on early candidate exit, took {elapsed:?}"
        );
    }
}
