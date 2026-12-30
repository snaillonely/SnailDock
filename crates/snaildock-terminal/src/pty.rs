use std::collections::{BTreeMap, VecDeque};
use std::ffi::CString;
use std::io::ErrorKind;
use std::os::unix::io::RawFd;
use std::path::Path;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use parking_lot::{Mutex, MutexGuard};

use crate::grid::{ScreenGrid, TermShared};
use crate::mux_client::{MuxClient, MuxSessionSink};
use crate::mux_protocol::CAP_CLAIM_INPUT;
use crate::types::{
    char_w, defer, pack_dims, row_plain_trimmed, spawn_named, PinnedComposerStatus, SearchMatch,
    TerminalColorPalette, TerminalSnapshot,
};

const MAX_PTY_INPUT_QUEUE_BYTES: usize = 16 * 1024 * 1024;
const PTY_FAST_WRITE_MAX_BYTES: usize = 256;
const PTY_DRAIN_SLICE_BYTES: usize = 512;

pub_enum! { enum PollOut { Ready, Timeout, Retry, HungUp, Error } }

fwd! { fn
    fn last_err_kind() -> ErrorKind => std::io::Error::last_os_error().kind();
    fn retryable_write_err() -> bool => matches!(last_err_kind(), ErrorKind::Interrupted | ErrorKind::WouldBlock);
    fn c_str_ptrs(owned: &[CString]) -> Vec<*const libc::c_char> => owned.iter().map(|s| s.as_ptr()).chain(std::iter::once(null())).collect();
    fn winsize(r: u16, c: u16) -> libc::winsize => libc::winsize { ws_row: r, ws_col: c, ws_xpixel: 0, ws_ypixel: 0 };
    fn clear_queue_and_stop(qr: &Mutex<PtyInputQueue>) => { let mut q = qr.lock(); q.chunks.clear(); (q.queued_bytes, q.drainer_running) = (0, false); };
    fn seeded_grid(r: usize, c: usize, cwd: &Path, h: Option<&[u8]>, d: Option<&str>, sb: bool) -> ScreenGrid => { let mut g = ScreenGrid::new(r, c, &cwd.to_string_lossy()); when!(let Some(b) = h.filter(|x| !x.is_empty()) => g.seed_history_ansi(b, d, sb)); g };
    fn poll_out(fd: RawFd, ms: i32) -> PollOut => {
        let mut pfd = libc::pollfd { fd, events: libc::POLLOUT, revents: 0 };
        let rc = unsafe { libc::poll(&mut pfd, 1, ms) };
        ret!(rc < 0 => if last_err_kind() == ErrorKind::Interrupted { PollOut::Retry } else { PollOut::Error });
        ret!(rc == 0 => PollOut::Timeout);
        ret!((pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 => PollOut::HungUp);
        if (pfd.revents & libc::POLLOUT) != 0 { PollOut::Ready } else { PollOut::Retry }
    };
    fn encode_mouse_seq(out: &mut Vec<u8>, sgr: bool, cb: u8, active: bool, c: usize, r: usize) -> bool => {
        if sgr { out.extend_from_slice(format!("\x1b[<{cb};{c};{r}{}", if active { 'M' } else { 'm' }).as_bytes()); true }
        else if c <= 223 && r <= 223 { out.extend_from_slice(&[0x1b, b'[', b'M', if active { 32 + cb } else { 35 }, 32 + c as u8, 32 + r as u8]); true }
        else { false }
    };
    pub(crate) fn resolve_executable_before_fork(program: &str, path_env: Option<&str>) -> String => {
        ret!(program.contains('/') => program.into());
        for dir in path_env.unwrap_or("/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin").split(':').filter(|d| !d.is_empty()) {
            let cand = Path::new(dir).join(program);
            skip!(!cand.is_file());
            if let Ok(c) = CString::new(cand.to_string_lossy().as_bytes()) {
                ret!(unsafe { libc::access(c.as_ptr(), libc::X_OK) == 0 } => cand.to_string_lossy().into_owned());
            }
        }
        program.into()
    };
    pub fn write_pty_fd_bounded(fd: RawFd, data: &[u8], timeout: Duration) -> usize => {
        ret!(fd < 0 || data.is_empty() => 0);
        let (dl, mut written) = (Instant::now() + timeout, 0);
        while written < data.len() {
            let Some(rem) = dl.checked_duration_since(Instant::now()).filter(|r| !r.is_zero()) else { break };
            match poll_out(fd, (rem.as_millis().min(i32::MAX as u128) as i32).max(1)) { PollOut::Ready => {} PollOut::Retry => continue, _ => break }
            let chunk = &data[written..(written + 256).min(data.len())];
            let n = unsafe { libc::write(fd, chunk.as_ptr() as *const _, chunk.len()) };
            if n > 0 { written += n as usize; } else if n < 0 && last_err_kind() == ErrorKind::Interrupted { continue; } else { break; }
        }
        written
    };
}

pub_struct! {
    #[derive(Default)]
    struct PtyInputQueue { chunks: VecDeque<(Vec<u8>, usize)>, queued_bytes: usize, drainer_running: bool, closed: bool }
    struct MuxBackend { session_id: String, child_pid: i32, client: Arc<MuxClient>, sink: Arc<MuxSessionSink> }
}

/// Non-blocking, strictly FIFO PTY master-fd input queue.
#[derive(Clone)]
pub struct PtyInputWriter {
    fd: Arc<AtomicI32>,
    exited: Arc<AtomicBool>,
    queue: Arc<Mutex<PtyInputQueue>>,
}

impl PtyInputWriter {
    fwd! { fn pub fn new(fd: Arc<AtomicI32>, exited: Arc<AtomicBool>) -> Self => Self { fd, exited, queue: Arc::new(Mutex::new(PtyInputQueue::default())) }; }
    fwd! { pub fn close(&self) => { let mut q = self.queue.lock(); q.chunks.clear(); (q.closed, q.queued_bytes) = (true, 0); }; }

    pub fn write(&self, data: &[u8]) -> bool {
        ret!(data.is_empty() || self.exited.load(Ordering::Relaxed) => false);
        let raw_fd = self.fd.load(Ordering::Acquire);
        ret!(raw_fd < 0 => false);
        let mut q = self.queue.lock();
        ret!(q.closed || self.exited.load(Ordering::Relaxed) => false);
        let mut off = 0usize;
        if !q.drainer_running && q.chunks.is_empty() && data.len() <= PTY_FAST_WRITE_MAX_BYTES {
            match poll_out(raw_fd, 0) {
                PollOut::HungUp => return false,
                PollOut::Ready => {
                    let n = unsafe { libc::write(raw_fd, data.as_ptr() as *const _, data.len()) };
                    if n > 0 {
                        off = n as usize;
                        ret!(off >= data.len() => true);
                    } else if n < 0 && !retryable_write_err() {
                        return false;
                    }
                }
                _ => {}
            }
        }
        let rem = &data[off..];
        let next = q.queued_bytes.saturating_add(rem.len());
        ret!(next > MAX_PTY_INPUT_QUEUE_BYTES => false);
        q.queued_bytes = next;
        q.chunks.push_back((rem.to_vec(), 0));
        if !q.drainer_running {
            q.drainer_running = true;
            let (f, e, qr) = (self.fd.clone(), self.exited.clone(), self.queue.clone());
            if spawn_named("pty-input-drain", move || drain_pty_input_queue(f, e, qr)).is_err() {
                q.drainer_running = false;
                return false;
            }
        }
        true
    }
}

fn drain_pty_input_queue(fdr: Arc<AtomicI32>, exr: Arc<AtomicBool>, qr: Arc<Mutex<PtyInputQueue>>) {
    let mut sbuf = [0u8; PTY_DRAIN_SLICE_BYTES];
    loop {
        let fd = fdr.load(Ordering::Acquire);
        ret!(exr.load(Ordering::Relaxed) || fd < 0 => clear_queue_and_stop(&qr));
        let slen = {
            let mut q = qr.lock();
            let Some((front, off)) = (!q.closed).then(|| q.chunks.front()).flatten() else {
                q.drainer_running = false;
                return;
            };
            let take = front[*off..].len().min(PTY_DRAIN_SLICE_BYTES);
            sbuf[..take].copy_from_slice(&front[*off..*off + take]);
            take
        };
        match poll_out(fd, 50) {
            PollOut::Ready => {}
            PollOut::Timeout | PollOut::Retry => continue,
            PollOut::HungUp | PollOut::Error => return clear_queue_and_stop(&qr),
        }
        let cfd = fdr.load(Ordering::Acquire);
        ret!(cfd < 0 => clear_queue_and_stop(&qr));
        let n = unsafe { libc::write(cfd, sbuf.as_ptr() as *const _, slen) };
        if n > 0 {
            let mut q = qr.lock();
            let (mut adv, mut pop) = (0, false);
            if let Some((front, off)) = q.chunks.front_mut() {
                adv = (n as usize).min(front.len().saturating_sub(*off));
                *off += adv;
                pop = *off >= front.len();
            }
            q.queued_bytes = q.queued_bytes.saturating_sub(adv);
            when!(pop => { q.chunks.pop_front(); });
            if q.chunks.is_empty() || q.closed {
                q.drainer_running = false;
                return;
            }
        } else if n < 0 && !retryable_write_err() {
            return clear_queue_and_stop(&qr);
        }
    }
}

struct FdGuard(RawFd);
impl FdGuard {
    fn disarm(&mut self) -> RawFd {
        let fd = self.0;
        self.0 = -1;
        fd
    }
}
impl Drop for FdGuard {
    fn drop(&mut self) {
        if self.0 >= 0 {
            unsafe {
                libc::close(self.0);
            }
        }
    }
}

/// Async-signal-safe pre-fork POSIX PTY spawner (zero allocations after `libc::fork()`).
pub fn spawn_posix_pty(
    program: &str,
    args: &[String],
    cwd: &Path,
    envs: &[(String, String)],
    rows: u16,
    cols: u16,
) -> Result<(RawFd, i32)> {
    let (mut mfd, mut sfd, mut ws) = (-1, -1, winsize(rows.max(10), cols.max(30)));
    if unsafe { libc::openpty(&mut mfd, &mut sfd, null_mut(), null_mut(), &mut ws) } != 0 {
        bail!("openpty failed");
    }
    let mut mfd_g = FdGuard(mfd);
    let mut sfd_g = FdGuard(sfd);
    unsafe {
        let _ = libc::fcntl(mfd, libc::F_SETFD, libc::FD_CLOEXEC);
        let _ = libc::fcntl(sfd, libc::F_SETFD, libc::FD_CLOEXEC);
    }
    const SCRUB: &str = "CLAUDECODE CLAUDE_CODE_ENTRYPOINT CLAUDE_CODE_SSE_PORT ANTIGRAVITY_CLI_SESSION \
        ANTIGRAVITY_AGENT CODEX_SANDBOX_NETWORK_DISABLED VSCODE_PID VSCODE_IPC_HOOK \
        SNAILDOCK_SURFACE_SOCK SNAILDOCK_SHELL_CTL_SOCK SNAILDOCK_SHELL_CAPS SNAILDOCK_WORKER_ROLE \
        SNAILDOCK_SHELL_APP_BUNDLE SNAILDOCK_SILENT_RELAUNCH";
    let mut emap: BTreeMap<String, String> = std::env::vars().collect();
    for k in SCRUB.split(' ') {
        emap.remove(k);
    }
    for (k, v) in [
        ("TERM", "xterm-256color"),
        ("COLORTERM", "truecolor"),
        ("TERM_PROGRAM", "SnailDock"),
    ] {
        emap.insert(k.into(), v.into());
    }
    for (k, v) in envs {
        emap.insert(k.clone(), v.clone());
    }

    let resolved = resolve_executable_before_fork(program, emap.get("PATH").map(String::as_str));
    let c_exec = CString::new(resolved)?;
    let mut c_argv = Vec::with_capacity(args.len() + 1);
    for a in std::iter::once(program).chain(args.iter().map(String::as_str)) {
        c_argv.push(CString::new(a)?);
    }
    let c_env: Vec<CString> = emap
        .into_iter()
        .filter_map(|(k, v)| CString::new(format!("{k}={v}")).ok())
        .collect();
    let (argv_p, env_p) = (c_str_ptrs(&c_argv), c_str_ptrs(&c_env));
    let (c_cwd, c_fb) = (
        CString::new(cwd.to_string_lossy().as_bytes())?,
        CString::new("/bin/zsh")?,
    );
    let fb_p = [c_fb.as_ptr(), null()];

    let pid = unsafe { libc::fork() };
    if pid < 0 {
        bail!("fork failed");
    }
    if pid == 0 {
        // Disarm guards in child so `_exit` never runs Drop; manage raw fds explicitly.
        let _ = (mfd_g.disarm(), sfd_g.disarm());
        unsafe {
            libc::close(mfd);
            libc::setsid();
            libc::ioctl(sfd, libc::TIOCSCTTY as _, 0);
            for fd in 0..=2 {
                libc::dup2(sfd, fd);
            }
            when!(sfd > 2 => { libc::close(sfd); });
            let _ = libc::chdir(c_cwd.as_ptr());
            libc::execve(c_exec.as_ptr(), argv_p.as_ptr(), env_p.as_ptr());
            libc::execve(c_fb.as_ptr(), fb_p.as_ptr(), env_p.as_ptr());
            libc::_exit(127);
        }
    }
    drop(sfd_g);
    Ok((mfd_g.disarm(), pid))
}

enum PtyBackend {
    Local {
        master_fd: Arc<AtomicI32>,
        input_writer: PtyInputWriter,
        child_pid: i32,
    },
    Mux(MuxBackend),
}

type RecentPlainCache = Option<(u64, usize, Arc<Vec<String>>)>;

pub struct PtyTerminal {
    backend: PtyBackend,
    shared: Arc<TermShared>,
    recent_plain_cache: Mutex<RecentPlainCache>,
}

fn run_local_pty_reader(
    mfd: RawFd,
    pid: i32,
    sfd: Arc<AtomicI32>,
    rw: PtyInputWriter,
    sh: Arc<TermShared>,
) {
    let eof = AtomicBool::new(false);
    let (rw_g, sh_g) = (rw.clone(), sh.clone());
    let _guard = defer(|| {
        rw_g.close();
        let mut st = 0i32;
        let code = if eof.load(Ordering::Acquire) {
            let rc = loop {
                let r = unsafe { libc::waitpid(pid, &mut st, 0) };
                if r < 0 && last_err_kind() == ErrorKind::Interrupted {
                    continue;
                }
                break r;
            };
            if rc > 0 && libc::WIFEXITED(st) {
                libc::WEXITSTATUS(st)
            } else {
                1
            }
        } else {
            let fd = sfd.swap(-1, Ordering::AcqRel);
            when!(fd >= 0 => unsafe { libc::close(fd); });
            unsafe {
                libc::kill(-pid, libc::SIGHUP);
                let rc = libc::waitpid(pid, &mut st, libc::WNOHANG);
                if rc > 0 && libc::WIFEXITED(st) {
                    libc::WEXITSTATUS(st)
                } else {
                    1
                }
            }
        };
        sh_g.finish_exit(code);
    });
    let mut buf = [0u8; 16384];
    loop {
        let n = unsafe { libc::read(mfd, buf.as_mut_ptr() as *mut _, buf.len()) };
        if n > 0 {
            let chunk = &buf[..n as usize];
            let (buf_on, reps, imgs, osc52) = {
                let mut g = sh.grid.lock();
                let run = std::panic::AssertUnwindSafe(|| g.feed_bytes_collect_replies(chunk));
                match std::panic::catch_unwind(run) {
                    Ok(reps) => {
                        let (imgs, active, osc52) = (
                            g.take_pending_osc1337_images(),
                            g.is_frame_buffering(),
                            g.has_pending_osc52_clipboard(),
                        );
                        when!(!active => g.record_visible_cursor());
                        (active, reps, imgs, osc52)
                    }
                    Err(_) => {
                        g.recover_after_parse_panic();
                        (false, Vec::new(), Vec::new(), false)
                    }
                }
            };
            when!(!reps.is_empty() => { let _ = rw.write(&reps); });
            sh.apply_chunk_post(buf_on, imgs, osc52);
        } else if n < 0 && last_err_kind() == ErrorKind::Interrupted {
            continue;
        } else {
            break;
        }
    }
    eof.store(true, Ordering::Release);
}

impl PtyTerminal {
    fwd! { fn
        fn from_parts(backend: PtyBackend, shared: Arc<TermShared>) -> Arc<Self> => Arc::new(Self { backend, shared, recent_plain_cache: Mutex::new(None) });
        #[allow(clippy::too_many_arguments)]
        pub fn spawn_with_waker_and_history(
            prog: &str, args: &[String], cwd: &Path, envs: &[(String, String)], rows: u16, cols: u16,
            waker: Option<async_channel::Sender<()>>, hist: Option<&[u8]>, div: Option<&str>, sb_only: bool
        ) -> Result<Arc<Self>> => {
            let (mfd, pid) = spawn_posix_pty(prog, args, cwd, envs, rows, cols)?;
            let shared = TermShared::new(seeded_grid(rows as usize, cols as usize, cwd, hist, div, sb_only), waker);
            let sfd = Arc::new(AtomicI32::new(mfd));
            let iw = PtyInputWriter::new(sfd.clone(), shared.exited.clone());
            let (fdc, rwc, shc) = (sfd.clone(), iw.clone(), shared.clone());
            if let Err(e) = spawn_named(format!("pty-reader-{pid}"), move || run_local_pty_reader(mfd, pid, fdc, rwc, shc)) {
                let fd = sfd.swap(-1, Ordering::AcqRel);
                when!(fd >= 0 => unsafe { libc::close(fd); });
                unsafe {
                    libc::kill(-pid, libc::SIGHUP);
                    let mut st = 0i32;
                    let _ = libc::waitpid(pid, &mut st, libc::WNOHANG);
                }
                return Err(e.into());
            }
            Ok(Self::from_parts(PtyBackend::Local { master_fd: sfd, input_writer: iw, child_pid: pid }, shared))
        };
        #[allow(clippy::too_many_arguments)]
        pub fn spawn_via_mux(
            client: Arc<MuxClient>, sid: &str, prog: &str, args: &[String], cwd: &Path, envs: &[(String, String)],
            rows: u16, cols: u16, waker: Option<async_channel::Sender<()>>, hist: Option<&[u8]>, div: Option<&str>, sb_only: bool
        ) -> Result<Arc<Self>> => {
            let shared = TermShared::new(seeded_grid(rows.max(6) as usize, cols.max(20) as usize, cwd, hist, div, sb_only), waker);
            let sink = MuxSessionSink::new(shared.clone(), 1);
            sink.attached.store(true, Ordering::Release);
            let (child_pid, ar, ac) = client.spawn_and_attach(sid, prog, args, cwd, envs, rows.max(10), cols.max(30), hist, div, sb_only, sink.clone())?;
            {
                let mut g = shared.grid.lock();
                when!((g.rows, g.cols) != (ar as usize, ac as usize) => g.resize(ar as usize, ac as usize));
                shared.dims.store(pack_dims(g.rows, g.cols), Ordering::Release);
            }
            Ok(Self::from_parts(PtyBackend::Mux(MuxBackend { session_id: sid.into(), child_pid, client, sink }), shared))
        };
        pub fn attach_via_mux_with_options(client: Arc<MuxClient>, sid: &str, claim: bool, cp: bool, waker: Option<async_channel::Sender<()>>) -> Result<Arc<Self>> => {
            let shared = TermShared::new(ScreenGrid::new(24, 80, ""), waker);
            let sink = MuxSessionSink::new_with_readonly(shared.clone(), 0, client.is_standby_readonly());
            let res = client.attach_existing_with_options(sid, claim, cp, sink.clone())?;
            Ok(Self::from_parts(PtyBackend::Mux(MuxBackend { session_id: res.session_id, child_pid: res.child_pid, client, sink }), shared))
        };
        pub fn attach_via_mux_strict_readonly(client: Arc<MuxClient>, sid: &str, cp: bool, waker: Option<async_channel::Sender<()>>) -> Result<Arc<Self>> => {
            let shared = TermShared::new(ScreenGrid::new(24, 80, ""), waker);
            let sink = MuxSessionSink::new_with_readonly(shared.clone(), 0, true);
            let res = client.attach_existing_strict_readonly(sid, cp, sink.clone(), Duration::from_secs(10))?;
            Ok(Self::from_parts(PtyBackend::Mux(MuxBackend { session_id: res.session_id, child_pid: res.child_pid, client, sink }), shared))
        };
        pub fn claim_mux_input_ownership_batch_async(ptys: Vec<Arc<Self>>) => {
            ret!(ptys.is_empty());
            let fb = ptys.clone();
            let ok = spawn_named("mux-claim-batch", move || for p in ptys { when!(!matches!(p.claim_mux_input_ownership(), Ok(true)) => p.mark_needs_resync()); });
            when!(ok.is_err() => fb.iter().for_each(|p| p.mark_needs_resync()));
        };
    }
    fwd! {
        #[inline] fn grid(&self) -> MutexGuard<'_, ScreenGrid> => self.shared.grid.lock();
        #[inline] fn mux(&self) -> Option<&MuxBackend> => match &self.backend { PtyBackend::Mux(m) => Some(m), PtyBackend::Local { .. } => None };
        pub fn is_mux_backed(&self) -> bool => self.mux().is_some();
        pub fn mux_session_id(&self) -> Option<&str> => self.mux().map(|m| m.session_id.as_str());
        pub fn mux_last_seq(&self) -> u64 => self.mux().map_or(0, |m| m.sink.last_seq.load(Ordering::Acquire));
        pub fn mux_generation(&self) -> u64 => self.mux().map_or(1, |m| m.sink.generation.load(Ordering::Acquire).max(1));
        pub fn sync_owner_dimensions_to_mux(&self) => {
            let Some(m) = self.mux() else { return };
            ret!(m.client.is_standby_readonly());
            let (rows, cols, _) = self.geometry();
            m.client.resize(&m.session_id, rows.max(6), cols.max(20));
        };
        pub fn needs_resync(&self) -> bool => self.mux().is_some_and(|m| m.sink.needs_resync.load(Ordering::Acquire));
        pub fn mark_needs_resync(&self) => when!(let Some(m) = self.mux() => { *m.sink.next_resync_at.lock() = Instant::now(); m.sink.needs_resync.store(true, Ordering::Release); });
        pub fn set_wake_sender(&self, tx: async_channel::Sender<()>) => *self.shared.wake_tx.lock() = Some(tx);
        pub fn write_input(&self, data: &[u8]) => self.write_input_inner(data, true);
        pub fn write_input_keep_scroll(&self, data: &[u8]) => self.write_input_inner(data, false);
        /// Idempotent, complete-write-confirmed PTY input op correlated with a stable `op_id` (R04).
        pub fn write_input_op(&self, op_id: &str, data: &[u8], reset: bool) -> Result<crate::MuxWriteOpOutcome> => {
            ret!(self.shared.exited.load(Ordering::Relaxed) || data.is_empty() => Ok(crate::MuxWriteOpOutcome { accepted: false, deduplicated: false, bytes_written: 0, generation: 0 }));
            when!(reset => self.scroll_to_bottom());
            match &self.backend {
                PtyBackend::Local { input_writer, .. } => {
                    let ok = input_writer.write(data);
                    Ok(crate::MuxWriteOpOutcome { accepted: ok, deduplicated: false, bytes_written: if ok { data.len() } else { 0 }, generation: 1 })
                }
                PtyBackend::Mux(m) => {
                    let g = m.sink.generation.load(Ordering::Acquire);
                    let exp = (g > 0).then_some(g);
                    m.client.write_input_op(&m.session_id, op_id, data, exp, Duration::from_secs(5))
                }
            }
        };
        pub fn paste_text(&self, text: &str) => self.paste_text_inner(text, true);
        pub fn paste_text_keep_scroll(&self, text: &str) => self.paste_text_inner(text, false);
        fn write_input_inner(&self, data: &[u8], reset: bool) => { ret!(self.shared.exited.load(Ordering::Relaxed) || data.is_empty()); when!(reset => self.scroll_to_bottom()); match &self.backend { PtyBackend::Local { input_writer, .. } => { let _ = input_writer.write(data); } PtyBackend::Mux(m) => m.client.write_input(&m.session_id, data) } };
        fn paste_text_inner(&self, text: &str, reset: bool) => { let bp = self.grid().bracketed_paste; if bp { self.write_input_inner(format!("\x1b[200~{text}\x1b[201~").as_bytes(), reset); } else { self.write_input_inner(text.as_bytes(), reset); } };
        pub fn geometry(&self) -> (u16, u16, usize) => { let g = self.grid(); (g.rows as u16, g.cols as u16, g.scroll_offset) };
        pub fn scroll_offset(&self) -> usize => self.grid().scroll_offset;
        pub fn scroll_page_up(&self) => { let p = self.grid().rows.saturating_sub(2).max(1) as isize; self.scroll_by(p); };
        pub fn scroll_page_down(&self) => { let p = self.grid().rows.saturating_sub(2).max(1) as isize; self.scroll_by(-p); };
        pub fn scroll_to_top(&self) => self.set_scroll_offset(|g| g.scrollback.len());
        pub fn scroll_to_bottom(&self) => self.set_scroll_offset(|_| 0);
        pub fn restore_scroll_offset(&self, offset: usize) => self.set_scroll_offset(|g| offset.min(g.scrollback.len()));
        pub fn jump_to_prev_prompt(&self) -> bool => self.jump_prompt(true);
        pub fn jump_to_next_prompt(&self) -> bool => self.jump_prompt(false);
        pub fn snapshot(&self) -> TerminalSnapshot => (*self.shared_snapshot()).clone();
        pub fn shared_snapshot(&self) -> Arc<TerminalSnapshot> => self.grid().shared_snapshot(Some(self.shared.version.load(Ordering::Relaxed)));
        pub fn export_history_ansi(&self, max_lines: usize) -> Vec<u8> => self.grid().snapshot_history_flat(max_lines).encode_ansi();
        pub fn app_cursor_keys(&self) -> bool => self.grid().app_cursor_keys;
        pub fn is_exited(&self) -> bool => self.shared.exited.load(Ordering::Acquire);
        pub fn exit_code(&self) -> i32 => self.shared.exit_code.load(Ordering::Acquire);
        pub fn child_pid(&self) -> i32 => match &self.backend { PtyBackend::Local { child_pid, .. } => *child_pid, PtyBackend::Mux(m) => m.child_pid };
        pub fn osc_cwd(&self) -> Option<String> => { let c = self.grid().cwd.clone(); (!c.is_empty()).then_some(c) };
        pub fn is_bracketed_paste(&self) -> bool => self.grid().bracketed_paste;
        pub fn is_in_alt_screen(&self) -> bool => self.grid().in_alt_screen;
        pub fn is_mouse_tracking(&self) -> bool => self.grid().mouse_tracking != 0;
        pub fn take_osc52_clipboard(&self) -> Option<String> => self.grid().take_pending_osc52_clipboard();
        pub fn extract_tui_inverse_selection(&self) -> Option<String> => self.grid().extract_tui_inverse_selection();
        pub fn reset_terminal(&self) => { self.grid().reset_all(); self.shared.version.fetch_add(1, Ordering::Relaxed); };
        pub fn clear_screen(&self) => {
            let mut g = self.grid();
            let (b, n) = (g.blank_cell(), g.cells.len());
            g.fill_rows(0..n, b);
            g.scrollback.clear();
            g.inline_images.clear();
            g.clear_resize_hold();
            (g.cursor_row, g.cursor_col, g.pending_wrap, g.scroll_offset) = (0, 0, false, 0);
            self.shared.version.fetch_add(1, Ordering::Relaxed);
        };
        pub fn version(&self) -> u64 => {
            if self.shared.sync_active.load(Ordering::Relaxed) && !self.grid().is_frame_buffering() {
                self.shared.sync_active.store(false, Ordering::Relaxed);
                return self.shared.version.fetch_add(1, Ordering::Relaxed) + 1;
            }
            self.shared.version.load(Ordering::Relaxed)
        };
        pub fn set_palette(&self, palette: TerminalColorPalette) => { let chg = { let mut g = self.grid(); (g.palette != palette).then(|| g.palette = palette).is_some() }; when!(chg => when!(let Some(m) = self.mux() => m.client.set_palette(&m.session_id, palette))); };
        pub fn terminate(&self) => match &self.backend { PtyBackend::Local { child_pid, .. } if !self.shared.exited.load(Ordering::Relaxed) => unsafe { libc::kill(-*child_pid, libc::SIGHUP); libc::kill(*child_pid, libc::SIGTERM); }, PtyBackend::Local { .. } => {} PtyBackend::Mux(m) => m.client.kill_session(&m.session_id) };
        pub fn terminate_and_wait_mux(&self) => match &self.backend { PtyBackend::Local { .. } => self.terminate(), PtyBackend::Mux(m) => m.client.kill_session_sync(&m.session_id) };
        pub fn vis_row_to_abs_line(&self, vis_row: usize) -> usize => { let g = self.grid(); g.first_visible_abs_line() + vis_row.min(g.rows.saturating_sub(1)) };
        pub fn extract_text_abs_range(&self, a: (usize, usize), b: (usize, usize)) -> String => self.grid().extract_text_abs_range(a, b);
        pub fn word_abs_range_at_vis_cell(&self, vis_row: usize, grid_col: usize) -> Option<((usize, usize), (usize, usize))> => self.grid().word_abs_range_at_vis_cell(vis_row, grid_col);
        pub fn line_abs_range_at_vis_row(&self, vis_row: usize) -> Option<((usize, usize), (usize, usize))> => self.grid().line_abs_range_at_vis_row(vis_row);
        pub fn select_all_abs_range(&self) -> Option<((usize, usize), (usize, usize))> => self.grid().select_all_abs_range();
        pub fn extract_link_at_cell(&self, row: usize, col: usize) -> Option<String> => self.grid().extract_link_at_grid_cell(row, col);
        pub fn scroll_by(&self, d: isize) => self.set_scroll_offset(|g| if d > 0 { (g.scroll_offset + d as usize).min(g.scrollback.len()) } else { g.scroll_offset.saturating_sub((-d) as usize) });
        pub fn scroll_to_abs_line(&self, ln: usize) => self.set_scroll_offset(|g| if g.in_alt_screen { g.scroll_offset } else { let sb = g.scrollback.len(); sb.saturating_sub(g.abs_line_to_buf_idx(ln).saturating_sub(g.rows / 2).min(sb)) });
        fn search_text(&self) -> (usize, Vec<String>) => { let g = self.grid(); let skip = if g.in_alt_screen { g.scrollback.len() } else { 0 }; (g.base_evicted(), g.scrollback.iter().skip(skip).chain(&g.cells).map(|r| row_plain_trimmed(&r.cells)).collect()) };
        pub fn search_lines(&self, query: &str) -> Vec<(usize, String)> => { let q = query.trim().to_lowercase(); ret!(q.is_empty() => Vec::new()); let (base, lines) = self.search_text(); lines.into_iter().enumerate().filter_map(|(i, l)| l.to_lowercase().contains(&q).then_some((base + i, l))).collect() };
        pub fn pinned_composer_status(&self, allow_relaxed: bool) -> Option<PinnedComposerStatus> => {
            let mut g = self.grid();
            if g.is_sync_buffering() { when!(let Some(ref c) = g.cached_sync_snapshot => return c.pinned_composer.as_ref().filter(|p| p.has_cursor_inside || allow_relaxed).map(|p| p.to_status(c.rows))); }
            else if g.is_resize_blank_hold_active() { when!(let Some(ref c) = g.resize_hold_snapshot => return c.pinned_composer.as_ref().filter(|p| p.has_cursor_inside || allow_relaxed).map(|p| p.to_status(c.rows))); }
            let off = g.scroll_offset.min(g.scrollback.len());
            g.detect_pinned_bottom_composer_status(off).filter(|s| s.has_cursor_inside || allow_relaxed)
        };
        #[allow(clippy::too_many_arguments)]
        pub fn handle_mouse_event(&self, btn: u8, pressed: bool, motion: bool, shift: bool, alt: bool, ctrl: bool, c1: usize, r1: usize) -> bool => {
            ret!(shift => false);
            let (mode, sgr) = { let g = self.grid(); (g.mouse_tracking, g.sgr_mouse) };
            ret!(mode == 0 || (motion && (mode < 1002 || (!pressed && mode < 1003))) => false);
            let base = if motion && !pressed { 3 } else { btn };
            let cb = base + if motion { 32 } else { 0 } + if alt { 8 } else { 0 } + if ctrl { 16 } else { 0 };
            let mut out = Vec::with_capacity(16);
            let ok = encode_mouse_seq(&mut out, sgr, cb, pressed || motion, c1.max(1), r1.max(1));
            when!(ok => self.write_input(&out));
            ok
        };
        pub fn claim_mux_input_ownership(&self) -> Result<bool> => {
            let Some(m) = self.mux() else { return Ok(true) };
            ret!(!m.client.is_connected() => Ok(false));
            if !m.sink.needs_resync.load(Ordering::Acquire) && m.client.supports_capability(CAP_CLAIM_INPUT) {
                if let Ok(o) = m.client.claim_input(&m.session_id, Duration::from_secs(2)) {
                    ret!(o.owner_claimed && o.stream_continuous && !m.sink.needs_resync.load(Ordering::Acquire) => Ok(true));
                }
            }
            m.client.attach_existing_with_options(&m.session_id, true, true, m.sink.clone())?;
            Ok(true)
        };
        pub fn handle_wheel(&self, delta: isize, c1: usize, r1: usize) => {
            ret!(delta == 0);
            let (mode, sgr, alt, alt_sc, app_c) = { let g = self.grid(); (g.mouse_tracking, g.sgr_mouse, g.in_alt_screen, g.alt_scroll, g.app_cursor_keys) };
            let (steps, up) = (delta.unsigned_abs().clamp(1, 12), delta > 0);
            if mode != 0 {
                let (btn, c, r, mut out) = (if up { 64 } else { 65 }, c1.max(1), r1.max(1), Vec::with_capacity(steps * 16));
                (0..steps).for_each(|_| { encode_mouse_seq(&mut out, sgr, btn, true, c, r); });
                when!(!out.is_empty() => self.write_input(&out));
            } else if alt && alt_sc {
                let seq: &[u8] = match (up, app_c) { (true, true) => b"\x1bOA", (true, false) => b"\x1b[A", (false, true) => b"\x1bOB", (false, false) => b"\x1b[B" };
                self.write_input(&seq.repeat(steps));
            } else { self.scroll_by(delta); }
        };
        pub fn resize(&self, rows: u16, cols: u16) => {
            let (rows, cols) = (rows.max(6), cols.max(20));
            let target = pack_dims(rows as usize, cols as usize);
            ret!(self.shared.dims.load(Ordering::Acquire) == target);
            {
                let mut g = self.grid();
                if (g.rows, g.cols) == (rows as usize, cols as usize) { return self.shared.dims.store(target, Ordering::Release); }
                g.arm_resize_hold();
                g.resize(rows as usize, cols as usize);
                self.shared.dims.store(target, Ordering::Release);
            }
            match &self.backend {
                PtyBackend::Local { master_fd, .. } => { let fd = master_fd.load(Ordering::Acquire); when!(fd >= 0 => unsafe { libc::ioctl(fd, libc::TIOCSWINSZ, &winsize(rows, cols)); }); }
                PtyBackend::Mux(m) => m.client.resize(&m.session_id, rows, cols),
            }
            self.shared.version.fetch_add(1, Ordering::Relaxed);
        };
        fn set_scroll_offset(&self, calc: impl FnOnce(&ScreenGrid) -> usize) => { let mut g = self.grid(); let next = calc(&g); if g.scroll_offset != next { (g.scroll_offset, g.snapshot_cache_key) = (next, None); self.shared.version.fetch_add(1, Ordering::Relaxed); } };
        fn jump_prompt(&self, prev: bool) -> bool => {
            let mut g = self.grid();
            ret!(g.in_alt_screen || (prev && g.prompt_marks.is_empty()) || (!prev && g.scroll_offset == 0) => false);
            let (top, sb, ev) = (g.first_visible_abs_line(), g.scrollback.len(), g.evicted_lines);
            let off = if prev {
                let Some(m) = g.prompt_marks.iter().rev().find(|m| m.abs_line < top && m.abs_line >= ev).copied() else { return false };
                sb.saturating_sub(g.abs_line_to_buf_idx(m.abs_line).min(sb))
            } else {
                g.prompt_marks.iter().find(|m| m.abs_line > top && m.abs_line >= ev).copied().map_or(0, |m| sb.saturating_sub(g.abs_line_to_buf_idx(m.abs_line).min(sb)))
            };
            (g.scroll_offset, g.snapshot_cache_key) = (off, None);
            self.shared.version.fetch_add(1, Ordering::Relaxed);
            true
        };
        pub fn recent_screen_plain_lines_shared(&self, max_lines: usize) -> Arc<Vec<String>> => {
            ret!(max_lines == 0 => Arc::new(Vec::new()));
            let ver = self.version();
            when!(let Some((cv, cm, ref ls)) = *self.recent_plain_cache.lock() => ret!(cv == ver && cm == max_lines => ls.clone()));
            let lines = { let g = self.grid(); let mut out: Vec<_> = g.cells.iter().rev().map(|r| row_plain_trimmed(&r.cells)).filter(|s| !s.is_empty()).take(max_lines).collect(); out.reverse(); Arc::new(out) };
            when!(self.version() == ver => *self.recent_plain_cache.lock() = Some((ver, max_lines, lines.clone())));
            lines
        };
    }

    pub fn trigger_resync_from_mux_async(&self) -> bool {
        let Some(m) = self.mux() else { return false };
        ret!(!m.sink.needs_resync.load(Ordering::Acquire) => false);
        if !m.client.is_connected() {
            m.sink.needs_resync.store(false, Ordering::Release);
            return false;
        }
        let busy = Instant::now() < *m.sink.next_resync_at.lock()
            || m.sink
                .resync_in_flight
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err();
        ret!(busy => false);
        let (sid, client, sink) = (m.session_id.clone(), m.client.clone(), m.sink.clone());
        let tag: String = sid.chars().take(12).collect();
        let res = spawn_named(format!("mux-resync-{tag}"), move || {
            let t = Duration::from_secs(3);
            let strict_ro = client.is_standby_readonly() || sink.strict_readonly.load(Ordering::Acquire);
            let res = if strict_ro {
                client.attach_existing_strict_readonly(&sid, true, sink.clone(), t)
            } else {
                client.attach_existing_with_timeout(&sid, true, true, sink.clone(), t)
            };
            match res {
                Ok(_) => *sink.next_resync_at.lock() = Instant::now(),
                Err(_) if !client.is_connected() => {
                    sink.needs_resync.store(false, Ordering::Release)
                }
                Err(_) => *sink.next_resync_at.lock() = Instant::now() + Duration::from_secs(5),
            }
            sink.resync_in_flight.store(false, Ordering::Release);
            sink.shared.wake();
        });
        if res.is_err() {
            *m.sink.next_resync_at.lock() = Instant::now() + Duration::from_secs(5);
            m.sink.resync_in_flight.store(false, Ordering::Release);
            return false;
        }
        true
    }

    pub fn search_matches(&self, query: &str) -> Vec<SearchMatch> {
        let q = query.trim().to_lowercase();
        ret!(q.is_empty() => Vec::new());
        let (base, lines) = self.search_text();
        let (mut out, mut folded, mut cols) = (Vec::new(), String::new(), Vec::new());
        for (idx, line) in lines.into_iter().enumerate() {
            folded.clear();
            folded.extend(line.chars().flat_map(char::to_lowercase));
            skip!(!folded.contains(&q));
            cols.clear();
            let mut col = 0;
            for ch in line.chars() {
                let w = char_w(ch);
                ch.to_lowercase().for_each(|lo| {
                    cols.extend(std::iter::repeat_n((col, col + w - 1), lo.len_utf8()))
                });
                col += w;
            }
            for (byte, _) in folded.match_indices(&q) {
                let (abs_line, start_col, end_col) =
                    (base + idx, cols[byte].0, cols[byte + q.len() - 1].1);
                out.push(SearchMatch {
                    abs_line,
                    start_col,
                    end_col,
                });
            }
        }
        out
    }
}

impl Drop for PtyTerminal {
    fwd! { mut
        fn drop(&mut self) => match &self.backend {
            PtyBackend::Local { master_fd, input_writer, .. } => {
                input_writer.close();
                self.terminate();
                let fd = master_fd.swap(-1, Ordering::AcqRel);
                when!(fd >= 0 => unsafe { libc::close(fd); });
            }
            PtyBackend::Mux(m) => m.client.detach_session(&m.session_id),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fwd! { fn
        fn feed(pty: &PtyTerminal, b: &[u8]) => pty.grid().feed_bytes(b, -1);
        fn rd_n(fd: RawFd, buf: &mut [u8]) -> isize => unsafe { libc::read(fd, buf.as_mut_ptr() as *mut _, buf.len()) };
        fn make_pipe(nonblock: bool) -> (RawFd, RawFd) => { let mut fds = [-1; 2]; assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0); when!(nonblock => unsafe { fds.into_iter().for_each(|fd| { let fl = libc::fcntl(fd, libc::F_GETFL, 0); libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK); }); }); (fds[0], fds[1]) };
        fn new_pipe_pty(rows: u16, cols: u16) -> (PtyTerminal, RawFd) => { let (rfd, wfd) = make_pipe(true); let shared = TermShared::new(ScreenGrid::new(rows as usize, cols as usize, "/tmp"), None); let sfd = Arc::new(AtomicI32::new(wfd)); let iw = PtyInputWriter::new(sfd.clone(), shared.exited.clone()); (PtyTerminal { backend: PtyBackend::Local { master_fd: sfd, input_writer: iw, child_pid: i32::MAX }, shared, recent_plain_cache: Mutex::new(None) }, rfd) };
        fn drain_pipe(rfd: RawFd) -> Vec<u8> => { let (mut out, mut buf) = (Vec::new(), [0u8; 4096]); loop { let n = rd_n(rfd, &mut buf); stop!(n <= 0); out.extend_from_slice(&buf[..n as usize]); } out };
    }

    #[test]
    fn pty_input_writer_fast_path_async_drain_backpressure_and_bounded_fd() {
        let ms = Duration::from_millis;
        assert_eq!(write_pty_fd_bounded(-1, b"x", ms(10)), 0);
        assert_eq!(write_pty_fd_bounded(1, b"", ms(10)), 0);
        let (rfd, wfd) = make_pipe(false);
        assert_eq!(write_pty_fd_bounded(wfd, &vec![b'Z'; 600], ms(50)), 600);
        assert_eq!(rd_n(rfd, &mut vec![0u8; 600]), 600);

        let (fd_ref, ex_ref) = (
            Arc::new(AtomicI32::new(wfd)),
            Arc::new(AtomicBool::new(false)),
        );
        let writer = PtyInputWriter::new(fd_ref.clone(), ex_ref);
        assert!(!writer.write(b"") && writer.write(b"fast"));
        let mut fbuf = [0u8; 4];
        assert_eq!((rd_n(rfd, &mut fbuf), &fbuf), (4, b"fast"));

        assert!(writer.write(&vec![b'A'; 1500]));
        let (mut got, dl, mut b) = (0usize, Instant::now() + Duration::from_secs(2), [0u8; 512]);
        while got < 1500 && Instant::now() < dl {
            let n = rd_n(rfd, &mut b);
            when!(n > 0 => got += n as usize);
        }
        assert_eq!(got, 1500);

        let fill = vec![b'X'; 4096];
        while write_pty_fd_bounded(wfd, &fill, ms(15)) == fill.len() {}
        let big = vec![0u8; MAX_PTY_INPUT_QUEUE_BYTES];
        assert!(writer.write(&vec![b'B'; 1024]) && !writer.write(&big));
        std::thread::sleep(ms(65));
        unsafe { libc::close(rfd) };
        std::thread::sleep(ms(30));
        assert_eq!(write_pty_fd_bounded(wfd, b"closed", ms(10)), 0);

        writer.close();
        assert!(!writer.write(b"after_close"));
        fd_ref.store(-1, Ordering::Release);
        assert!(!writer.write(b"neg_fd"));
        unsafe { libc::close(wfd) };
    }

    #[test]
    fn pty_wheel_mouse_scroll_prompts_composer_search_and_accessors() {
        let (pty, rfd) = new_pipe_pty(14, 60);
        let (wtx, _wrx) = async_channel::bounded(2);
        pty.set_wake_sender(wtx);
        assert!(!pty.is_mux_backed() && pty.mux_session_id().is_none() && pty.mux_last_seq() == 0);
        let ok = !pty.needs_resync()
            && pty.claim_mux_input_ownership().unwrap()
            && !pty.trigger_resync_from_mux_async();
        assert!(ok);
        pty.mark_needs_resync();
        assert_eq!(
            (pty.is_exited(), pty.exit_code(), pty.child_pid()),
            (false, 0, i32::MAX)
        );

        let rule = "─".repeat(58);
        feed(&pty, b"\x1b]7;file://localhost/Users/dev\x07");
        for i in 1..=20 {
            feed(
                &pty,
                format!("\x1b]133;A\x07prompt-{i} 中文 crates/a.rs:12\r\n").as_bytes(),
            );
        }
        let ui = format!(
            "\x1b[11;1H{rule}\x1b[12;1H\x1b[2K> draft\x1b[13;1H{rule}\x1b[14;1H? help\x1b[14;7H"
        );
        feed(&pty, ui.as_bytes());
        assert_eq!(pty.osc_cwd().as_deref(), Some("/Users/dev"));

        pty.scroll_to_top();
        assert!(pty.geometry().2 > 0 && pty.scroll_offset() > 0);
        pty.scroll_page_down();
        pty.scroll_page_up();
        pty.scroll_to_abs_line(4);
        pty.scroll_to_bottom();
        assert!(pty.jump_to_prev_prompt());
        while pty.jump_to_prev_prompt() {}
        assert!(pty.jump_to_next_prompt());
        pty.scroll_to_bottom();
        assert!(!pty.jump_to_next_prompt());

        pty.scroll_by(5);
        assert!(
            pty.pinned_composer_status(false).is_none()
                && pty.pinned_composer_status(true).is_some()
        );
        {
            let mut g = pty.grid();
            g.feed_bytes(b"\x1b[12;8H", -1);
            let _ = g.shared_snapshot(Some(2));
            g.feed_bytes(b"\x1b[?2026h\x1b[1;1Hshimmer", -1);
        }
        assert!(pty.pinned_composer_status(false).is_some());
        feed(&pty, b"\x1b[?2026l");

        let off0 = pty.scroll_offset();
        pty.write_input_keep_scroll(b"k");
        pty.paste_text_keep_scroll("p");
        assert_eq!(pty.scroll_offset(), off0);
        feed(&pty, b"\x1b[?2004h");
        assert!(pty.is_bracketed_paste());
        pty.paste_text("hi");
        assert_eq!(pty.scroll_offset(), 0);
        assert!(String::from_utf8_lossy(&drain_pipe(rfd)).contains("\x1b[200~hi\x1b[201~"));

        pty.handle_wheel(0, 1, 1);
        pty.handle_wheel(2, 1, 1);
        assert!(pty.scroll_offset() > 0);
        let chk = |a: (u8, bool, bool, bool, bool, bool, usize, usize), e: bool| {
            let r = pty.handle_mouse_event(a.0, a.1, a.2, a.3, a.4, a.5, a.6, a.7);
            assert_eq!(r, e);
        };
        chk((0, true, false, true, false, false, 5, 5), false);
        chk((0, true, false, false, false, false, 5, 5), false);

        feed(&pty, b"\x1b[?1000h");
        for (a, e) in [
            ((0, true, true, false, false, false, 5, 5), false),
            ((0, true, false, false, true, true, 10, 5), true),
            ((0, false, false, false, false, false, 10, 5), true),
            ((0, true, false, false, false, false, 250, 5), false),
        ] {
            chk(a, e);
        }
        pty.handle_wheel(1, 10, 5);
        pty.handle_wheel(-1, 250, 5);

        feed(&pty, b"\x1b[?1002h\x1b[?1006h");
        assert!(pty.is_mouse_tracking());
        chk((0, false, true, false, false, false, 10, 5), false);
        chk((0, true, true, false, true, true, 10, 5), true);
        chk((0, false, false, false, false, false, 10, 5), true);
        feed(&pty, b"\x1b[?1003h");
        let _ = drain_pipe(rfd);
        chk((0, false, true, false, false, false, 10, 5), true);
        assert_eq!(String::from_utf8_lossy(&drain_pipe(rfd)), "\x1b[<35;10;5M");
        pty.handle_wheel(1, 10, 5);
        pty.handle_wheel(-1, 10, 5);
        assert!(String::from_utf8_lossy(&drain_pipe(rfd)).contains("\x1b[<64;10;5M"));
        feed(&pty, b"\x1b]52;c;T3BlbkFJIENvZGV4\x07");
        assert_eq!(pty.take_osc52_clipboard().as_deref(), Some("OpenAI Codex"));
        assert_eq!(pty.take_osc52_clipboard(), None);

        let alt_seq = b"\x1b[?1003l\x1b[?1002l\x1b[?1006l\x1b[?1049h\x1b[?1007h\x1b[?1h";
        feed(&pty, alt_seq);
        assert!(pty.is_in_alt_screen() && pty.app_cursor_keys());
        pty.handle_wheel(1, 1, 1);
        pty.handle_wheel(-1, 1, 1);
        feed(&pty, b"\x1b[?1l");
        pty.handle_wheel(1, 1, 1);
        pty.handle_wheel(-1, 1, 1);
        let alt_b = drain_pipe(rfd);
        let has = |w: &[u8]| alt_b.windows(3).any(|x| x == w);
        assert!(has(b"\x1bOA") && has(b"\x1b[B"));
        feed(&pty, b"\x1b[?1049l");

        assert!(pty.recent_screen_plain_lines_shared(0).is_empty());
        let l1 = pty.recent_screen_plain_lines_shared(3);
        assert!(Arc::ptr_eq(&l1, &pty.recent_screen_plain_lines_shared(3)));
        assert!(pty.search_lines("").is_empty() && !pty.search_lines("中文").is_empty());
        assert!(pty.search_matches("").is_empty() && !pty.search_matches("中文").is_empty());
        assert!(!pty.export_history_ansi(20).is_empty());

        let pal = TerminalColorPalette::from_hex(0x112233, 0x010203, 0x445566);
        pty.set_palette(pal);
        pty.set_palette(pal);
        pty.resize(14, 60);
        pty.resize(16, 70);
        assert_eq!(pty.geometry(), (16, 70, 0));

        pty.shared.sync_active.store(true, Ordering::Relaxed);
        let v0 = pty.shared.version.load(Ordering::Relaxed);
        assert!(pty.version() > v0);
        let _ = (
            pty.vis_row_to_abs_line(0),
            pty.extract_text_abs_range((0, 0), (0, 5)),
        );
        let _ = (
            pty.word_abs_range_at_vis_cell(0, 1),
            pty.line_abs_range_at_vis_row(0),
        );
        let _ = (pty.select_all_abs_range(), pty.extract_link_at_cell(0, 1));
        pty.clear_screen();
        pty.reset_terminal();
        pty.shared.exited.store(true, Ordering::Relaxed);
        unsafe { libc::close(rfd) };
    }
}
