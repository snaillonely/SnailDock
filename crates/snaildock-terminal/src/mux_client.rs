use std::collections::{HashMap, VecDeque};
use std::io::{BufReader, BufWriter, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use parking_lot::{Condvar, Mutex};

use crate::grid::{ScreenGrid, TermShared};
use crate::mux_protocol::*;
use crate::types::{defer, pack_dims, spawn_named, TerminalColorPalette};

const MAX_CLIENT_OUTBOUND_BYTES: usize = 32 * 1024 * 1024;
const MAX_APPLIER_QUEUE_BYTES: usize = 64 * 1024 * 1024;
const WRITE_INPUT_CHUNK_BYTES: usize = 64 * 1024;

enum ApplierItem {
    PtyOutput(Vec<u8>),
    PtyOutputSeq(Vec<u8>),
    AttachedBin(Vec<u8>),
    SessionEvent(Box<MuxEventEnvelope>),
}

impl ApplierItem {
    fwd! {
        #[inline] fn approx_bytes(&self) -> usize => match self { Self::PtyOutput(b) | Self::PtyOutputSeq(b) | Self::AttachedBin(b) => b.len(), Self::SessionEvent(_) => 512 };
        fn fallback(&self) -> (Option<u64>, Option<String>) => match self {
            Self::PtyOutput(b) => (None, decode_session_bytes(b).map(|(s, _)| s.into())),
            Self::PtyOutputSeq(b) => (None, decode_sequenced_session_bytes(b).map(|(s, _, _)| s.into())),
            Self::AttachedBin(b) => ((b.len() >= 9 && b[0] != 0).then(|| u64::from_be_bytes(b[1..9].try_into().unwrap())), None),
            Self::SessionEvent(env) => (env.req_id, None),
        };
    }
}

pub_struct! {
    #[derive(Default)]
    struct ClientOutQueue { frames: VecDeque<(u8, Vec<u8>)>, queued_bytes: usize, closed: bool }
    #[derive(Default)]
    struct ApplierQueue { items: VecDeque<ApplierItem>, queued_bytes: usize, closed: bool }
    struct ApplierChannel { queue: Mutex<ApplierQueue>, data_cv: Condvar, space_cv: Condvar }
    pub(crate) struct MuxSessionSink {
        shared: Arc<TermShared>, generation: AtomicU64, last_seq: AtomicU64,
        attached: AtomicBool, strict_readonly: AtomicBool,
        needs_resync: AtomicBool, resync_in_flight: AtomicBool, next_resync_at: Mutex<Instant>,
    }
    struct MuxCore {
        outbound: (Mutex<ClientOutQueue>, Condvar), applier: ApplierChannel, connected: AtomicBool,
        standby_readonly: AtomicBool,
        pending_rpcs: Mutex<HashMap<u64, mpsc::SyncSender<MuxEvent>>>,
        sinks: Mutex<HashMap<String, Arc<MuxSessionSink>>>,
    }
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct MuxClaimInputOutcome { owner_claimed: bool, stream_continuous: bool, generation: u64, seq: u64 }
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct MuxWriteOpOutcome { accepted: bool, deduplicated: bool, bytes_written: usize, generation: u64 }
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct MuxTransferOutcome { tx_id: String, target_client_id: u64, sessions: Vec<MuxTransferredSession> }
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct MuxTransferQueryOutcome {
        tx_id: String, committed: bool, target_client_id: Option<u64>, sessions: Vec<MuxSessionOwnerStatus>,
    }
    #[derive(Debug, Clone, Default)]
    pub struct MuxDaemonStatus {
        connected: bool, protocol_version: u32, daemon_version: String, daemon_pid: u32,
        daemon_generation: String, daemon_build_id: String, capabilities: Vec<String>, socket_path: PathBuf,
        exec_generation: u64, client_id: u64, standby_readonly: bool,
    }
    #[derive(Debug, Clone, Default)]
    pub struct MuxPingDetails {
        protocol_version: u32, daemon_version: String, daemon_pid: u32,
        live_sessions: usize, total_sessions: usize, daemon_generation: String,
        daemon_build_id: String, exec_generation: u64, last_tx_id: Option<String>,
        daemon_exe_sha256: Option<String>, daemon_build: Option<u64>,
    }
    #[derive(Debug, Clone)]
    pub struct MuxAttachResult {
        session_id: String, child_pid: i32, rows: u16, cols: u16, cwd: String, title: String,
        exited: bool, exit_code: i32, generation: u64, seq: u64, owner_claimed: bool, used_checkpoint: bool,
    }
}

fwd! { fn
    fn mux_err(r: &str, m: impl Into<String>) -> MuxEvent => MuxEvent::Error { request: r.into(), message: m.into() };
    fn bin_to_attached(b: BinaryAttachedPayload) -> MuxEvent => {
        let (rows, cols) = (b.checkpoint.meta.rows as u16, b.checkpoint.meta.cols as u16);
        let (cwd, title) = (b.checkpoint.meta.cwd.clone(), b.checkpoint.meta.title.clone());
        MuxEvent::Attached {
            session_id: b.session_id, child_pid: b.child_pid, rows, cols, cwd, title,
            exited: b.exited, exit_code: b.exit_code, seed_history_b64: None, seed_divider: None,
            seed_scrollback_only: false, replay_b64: String::new(), used_raw_only: false,
            modes: None, generation: b.generation, seq: b.seq, owner_claimed: b.owner_claimed,
            checkpoint: Some(Box::new(b.checkpoint)), used_binary_checkpoint: true,
        }
    };
    fn ev_to_attach_res(ev: MuxEvent) -> std::result::Result<MuxAttachResult, Box<MuxEvent>> => match ev {
        MuxEvent::Attached {
            session_id, child_pid, rows, cols, cwd, title, exited, exit_code,
            generation, seq, owner_claimed, checkpoint, used_binary_checkpoint, ..
        } => Ok(MuxAttachResult {
            session_id, child_pid, rows, cols, cwd, title, exited, exit_code, generation,
            seq, owner_claimed, used_checkpoint: checkpoint.is_some() || used_binary_checkpoint,
        }),
        other => Err(Box::new(other)),
    };
    fn apply_output_bytes(sink: &MuxSessionSink, bytes: &[u8]) => {
        ret!(bytes.is_empty());
        let (buf, imgs) = {
            let mut g = sink.shared.grid.lock();
            g.feed_bytes_no_io(bytes, false);
            let (imgs, active) = (g.take_pending_osc1337_images(), g.is_frame_buffering());
            when!(!active => g.record_visible_cursor());
            (active, imgs)
        };
        sink.shared.apply_chunk_post(buf, imgs);
    };
    #[allow(clippy::too_many_arguments)]
    fn apply_attach_replay(
        sink: &MuxSessionSink, rows: usize, cols: usize, cwd: &str, title: &str, exited: bool,
        exit_code: i32, seed_b64: Option<&str>, seed_div: Option<&str>, seed_sb: bool,
        replay_b64: &str, raw_only: bool, modes: Option<&MuxTerminalModes>, gen: u64, seq: u64,
        cp: Option<GridCheckpoint>
    ) => {
        let mut fresh = if let Some(cp) = cp {
            ScreenGrid::from_checkpoint(cp)
        } else {
            let mut g = ScreenGrid::new(rows.max(6), cols.max(20), cwd);
            if raw_only {
                when!(let Some(sb) = seed_b64 => { let b = b64_decode(sb); when!(!b.is_empty() => g.seed_history_ansi(&b, seed_div, seed_sb)); });
                let raw = b64_decode(replay_b64);
                when!(!raw.is_empty() => g.feed_bytes_no_io(&raw, false));
            } else {
                let snap = b64_decode(replay_b64);
                when!(!snap.is_empty() => g.seed_history_ansi(&snap, None, false));
                if let Some(m) = modes {
                    (g.in_alt_screen, g.app_cursor_keys, g.bracketed_paste) = (m.in_alt_screen, m.app_cursor_keys, m.bracketed_paste);
                    (g.mouse_tracking, g.sgr_mouse, g.alt_scroll, g.cursor_visible) = (m.mouse_tracking, m.sgr_mouse, m.alt_scroll, m.cursor_visible);
                    g.cursor_row = m.cursor_row.min(g.rows.saturating_sub(1));
                    g.cursor_col = m.cursor_col.min(g.cols.saturating_sub(1));
                    g.last_visible_cursor = (g.cursor_row, g.cursor_col);
                }
            }
            g
        };
        when!(!title.is_empty() && fresh.title.is_empty() => fresh.title = title.into());
        when!(!cwd.is_empty() && fresh.cwd.is_empty() => fresh.cwd = cwd.into());
        fresh.end_sync_output();
        let dims = pack_dims(fresh.rows, fresh.cols);
        *sink.shared.grid.lock() = fresh;
        sink.shared.dims.store(dims, Ordering::Release);
        sink.generation.store(gen, Ordering::Release);
        sink.last_seq.store(seq, Ordering::Release);
        sink.attached.store(true, Ordering::Release);
        sink.needs_resync.store(false, Ordering::Release);
        sink.shared.exit_code.store(exit_code, Ordering::Release);
        sink.shared.sync_active.store(false, Ordering::Relaxed);
        sink.shared.exited.store(exited, Ordering::Release);
        sink.shared.bump_and_wake();
    };
    fn apply_session_event(core: &MuxCore, ev: &mut MuxEvent) => match ev {
        MuxEvent::Attached {
            session_id: sid, rows, cols, cwd, title, exited, exit_code, seed_history_b64,
            seed_divider, seed_scrollback_only, replay_b64, used_raw_only, modes, generation, seq,
            checkpoint, ..
        } => {
            when!(let Some(s) = core.sink(sid) => apply_attach_replay(
                &s, *rows as usize, *cols as usize, cwd, title, *exited, *exit_code,
                seed_history_b64.as_deref(), seed_divider.as_deref(), *seed_scrollback_only,
                replay_b64, *used_raw_only, modes.as_ref(), *generation, *seq, checkpoint.take().map(|b| *b),
            ));
        }
        MuxEvent::InputClaimed { session_id: sid, owner_claimed: oc, generation: g, seq, was_subscribed: ws, .. } => {
            *ws = core.sink(sid).is_some_and(|s| {
                let continuous = *oc
                    && *ws
                    && !s.needs_resync.load(Ordering::Acquire)
                    && *g >= s.generation.load(Ordering::Acquire)
                    && s.last_seq.load(Ordering::Acquire) == *seq;
                if continuous {
                    s.generation.store(*g, Ordering::Release);
                    s.strict_readonly.store(false, Ordering::Release);
                }
                continuous
            });
        }
        MuxEvent::OwnersTransferred { sessions, .. } => {
            core.standby_readonly.store(false, Ordering::Release);
            for item in sessions.iter() {
                if let Some(s) = core.sink(&item.session_id) {
                    s.generation.store(item.generation, Ordering::Release);
                    s.strict_readonly.store(false, Ordering::Release);
                }
            }
        }
        MuxEvent::ResyncRequired { session_id: sid, .. } => when!(let Some(s) = core.sink(sid) => { s.needs_resync.store(true, Ordering::Release); s.shared.wake(); }),
        MuxEvent::Exited { session_id: sid, exit_code: c } => when!(let Some(s) = core.sink(sid) => s.shared.finish_exit(*c)),
        _ => {}
    };
}

impl MuxSessionSink {
    fwd! { fn
        pub(crate) fn new(shared: Arc<TermShared>, gen: u64) -> Arc<Self> => Self::new_with_readonly(shared, gen, false);
        pub(crate) fn new_with_readonly(shared: Arc<TermShared>, gen: u64, strict_readonly: bool) -> Arc<Self> => Arc::new(Self {
            shared,
            generation: AtomicU64::new(gen),
            last_seq: AtomicU64::new(0),
            attached: AtomicBool::new(false),
            strict_readonly: AtomicBool::new(strict_readonly),
            needs_resync: AtomicBool::new(false),
            resync_in_flight: AtomicBool::new(false),
            next_resync_at: Mutex::new(Instant::now()),
        });
    }
}

impl MuxCore {
    fwd! { fn
        fn new(standby_readonly: bool) -> Arc<Self> => Arc::new(Self {
            outbound: (Mutex::new(ClientOutQueue { frames: VecDeque::with_capacity(64), ..Default::default() }), Condvar::new()),
            applier: ApplierChannel { queue: Mutex::new(ApplierQueue { items: VecDeque::with_capacity(128), ..Default::default() }), data_cv: Condvar::new(), space_cv: Condvar::new() },
            connected: AtomicBool::new(true),
            standby_readonly: AtomicBool::new(standby_readonly),
            pending_rpcs: Mutex::new(HashMap::new()),
            sinks: Mutex::new(HashMap::new()),
        });
    }
    fwd! {
        fn close_outbound(&self, clear: bool) => { let mut q = self.outbound.0.lock(); q.closed = true; when!(clear => { q.frames.clear(); q.queued_bytes = 0; }); self.outbound.1.notify_all(); };
        fn close_applier(&self, clear: bool) => { let mut q = self.applier.queue.lock(); q.closed = true; when!(clear => { q.items.clear(); q.queued_bytes = 0; }); self.applier.data_cv.notify_all(); self.applier.space_cv.notify_all(); };
        fn fail_all_pending(&self, msg: &str) => self.pending_rpcs.lock().drain().for_each(|(_, tx)| { let _ = tx.send(mux_err("disconnect", msg)); });
        fn reply_rpc(&self, req_id: Option<u64>, ev: MuxEvent) => when!(let Some(tx) = req_id.and_then(|id| self.pending_rpcs.lock().remove(&id)) => { let _ = tx.send(ev); });
        fn sink(&self, sid: &str) -> Option<Arc<MuxSessionSink>> => self.sinks.lock().get(sid).cloned();
    }
}

pub struct MuxClient {
    socket_path: PathBuf,
    core: Arc<MuxCore>,
    shutdown_stream: Option<UnixStream>,
    next_req_id: AtomicU64,
    daemon_info: Mutex<MuxDaemonStatus>,
}

impl Drop for MuxClient {
    fn drop(&mut self) {
        self.core.connected.store(false, Ordering::Relaxed);
        self.core.close_outbound(true);
        self.core.close_applier(true);
        if let Some(ref s) = self.shutdown_stream {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
    }
}

fn rpc_expect<T>(
    ev: MuxEvent,
    lbl: &str,
    f: impl FnOnce(MuxEvent) -> std::result::Result<T, Box<MuxEvent>>,
) -> Result<T> {
    match f(ev) {
        Ok(v) => Ok(v),
        Err(err) => match *err {
            MuxEvent::Error { message, .. } => bail!("{lbl}{message}"),
            other => bail!("unexpected {lbl}response: {other:?}"),
        },
    }
}

impl MuxClient {
    pub fn connect(socket_path: &Path, client_version: &str) -> Result<Arc<Self>> {
        Self::connect_with_options(socket_path, client_version, false)
    }

    pub fn connect_standby_readonly(socket_path: &Path, client_version: &str) -> Result<Arc<Self>> {
        Self::connect_with_options(socket_path, client_version, true)
    }

    pub fn connect_with_options(
        socket_path: &Path,
        client_version: &str,
        standby_readonly: bool,
    ) -> Result<Arc<Self>> {
        let stream = UnixStream::connect(socket_path)
            .with_context(|| format!("connect snaildock-muxd at {}", socket_path.display()))?;
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
        let rstream = stream.try_clone().context("clone muxd socket")?;
        let core = MuxCore::new(standby_readonly);
        let st = MuxDaemonStatus {
            protocol_version: MUX_PROTOCOL_VERSION,
            socket_path: socket_path.to_path_buf(),
            standby_readonly,
            ..Default::default()
        };
        let shutdown_stream = stream.try_clone().ok();
        let client = Arc::new(Self {
            socket_path: socket_path.to_path_buf(),
            core: core.clone(),
            shutdown_stream,
            next_req_id: AtomicU64::new(1),
            daemon_info: Mutex::new(st),
        });
        let (c1, c2, c3) = (core.clone(), core.clone(), core);
        spawn_named("snaildock-mux-writer", move || writer_loop(stream, c1))?;
        spawn_named("snaildock-mux-applier", move || applier_loop(c2))?;
        spawn_named("snaildock-mux-reader", move || reader_loop(rstream, c3))?;
        let caps = [
            CAP_GRID_CHECKPOINT,
            CAP_BINARY_CHECKPOINT,
            CAP_SEQUENCED_OUTPUT,
            CAP_INPUT_OWNERSHIP,
            CAP_CLAIM_INPUT,
            CAP_HOT_EXEC_UPGRADE,
            CAP_IDEMPOTENT_WRITE_OP,
            CAP_STRICT_READONLY_ATTACH,
            CAP_TRANSFER_OWNERS,
        ];
        let req = MuxRequest::Hello {
            protocol_version: MUX_PROTOCOL_VERSION,
            client_version: client_version.into(),
            client_pid: std::process::id(),
            capabilities: caps.into_iter().map(str::to_string).collect(),
            standby_readonly,
        };
        let ev = client.rpc(req, Duration::from_secs(5))?;
        let (pv, dv, pid, gen, bid, caps, exec_gen, client_id) =
            rpc_expect(ev, "muxd hello failed: ", |ev| match ev {
                MuxEvent::Welcome {
                    protocol_version: a,
                    daemon_version: b,
                    daemon_pid: c,
                    daemon_generation: d,
                    daemon_build_id: e,
                    capabilities: f,
                    exec_generation: g,
                    client_id: h,
                    ..
                } => Ok((a, b, c, d, e, f, g, h)),
                other => Err(Box::new(other)),
            })?;
        if pv != MUX_PROTOCOL_VERSION {
            bail!("mux protocol mismatch: client v{MUX_PROTOCOL_VERSION} vs daemon v{pv}");
        }
        let mut info = client.daemon_info.lock();
        (
            info.connected,
            info.protocol_version,
            info.daemon_version,
            info.daemon_pid,
            info.exec_generation,
            info.client_id,
            info.standby_readonly,
        ) = (true, pv, dv, pid, exec_gen, client_id, standby_readonly);
        info.daemon_generation = if gen.is_empty() {
            format!("pid-{pid}")
        } else {
            gen
        };
        (info.daemon_build_id, info.capabilities) = (bid, caps);
        drop(info);
        Ok(client)
    }

    pub fn promote_from_standby_readonly(&self, transferred: &[MuxTransferredSession]) {
        self.core.standby_readonly.store(false, Ordering::Release);
        self.daemon_info.lock().standby_readonly = false;
        let sinks = self.core.sinks.lock();
        for item in transferred {
            if let Some(sink) = sinks.get(&item.session_id) {
                sink.generation.store(item.generation, Ordering::Release);
                sink.strict_readonly.store(false, Ordering::Release);
            }
        }
        for sink in sinks.values() {
            sink.strict_readonly.store(false, Ordering::Release);
        }
    }

    pub fn session_seq_and_generation(&self, session_id: &str) -> Option<(u64, u64)> {
        let sink = self.core.sink(session_id)?;
        Some((
            sink.last_seq.load(Ordering::Acquire),
            sink.generation.load(Ordering::Acquire),
        ))
    }

    pub fn attached_session_seqs(&self) -> HashMap<String, u64> {
        self.core
            .sinks
            .lock()
            .iter()
            .filter(|(_, s)| s.attached.load(Ordering::Acquire))
            .map(|(sid, s)| (sid.clone(), s.last_seq.load(Ordering::Acquire)))
            .collect()
    }

    fwd! {
        pub fn is_connected(&self) -> bool => self.core.connected.load(Ordering::Relaxed);
        pub fn is_standby_readonly(&self) -> bool => self.core.standby_readonly.load(Ordering::Acquire);
        pub fn client_id(&self) -> u64 => self.daemon_info.lock().client_id;
        pub fn socket_path(&self) -> &Path => &self.socket_path;
        pub fn status(&self) -> MuxDaemonStatus => {
            let mut st = self.daemon_info.lock().clone();
            st.connected = self.is_connected();
            st.standby_readonly = self.is_standby_readonly();
            st
        };
        pub fn supports_capability(&self, cap: &str) -> bool => self.daemon_info.lock().capabilities.iter().any(|c| c == cap);
        pub fn resize(&self, session_id: &str, rows: u16, cols: u16) => {
            ret!(self.is_standby_readonly());
            self.send_ff(MuxRequest::Resize { session_id: session_id.into(), rows, cols });
        };
        pub fn set_palette(&self, session_id: &str, p: TerminalColorPalette) => {
            ret!(self.is_standby_readonly());
            self.send_ff(MuxRequest::SetPalette { session_id: session_id.into(), fg: p.fg, bg: p.bg, cursor: p.cursor });
        };
        pub fn kill_session(&self, session_id: &str) => {
            ret!(self.is_standby_readonly());
            self.core.sinks.lock().remove(session_id);
            self.send_ff(MuxRequest::Kill { session_id: session_id.into() });
        };
        pub fn kill_session_sync(&self, session_id: &str) => {
            ret!(self.is_standby_readonly());
            self.core.sinks.lock().remove(session_id);
            let _ = self.rpc(MuxRequest::Kill { session_id: session_id.into() }, Duration::from_secs(3));
        };
        pub fn detach_session(&self, session_id: &str) => { self.core.sinks.lock().remove(session_id); self.send_ff(MuxRequest::DetachSession { session_id: session_id.into() }); };
        pub fn notify_client_detach(&self, reason: &str, grace_secs: u64) -> Result<()> => self.rpc(MuxRequest::ClientDetach { reason: reason.into(), grace_secs }, Duration::from_secs(3)).map(|_| ());
        pub fn shutdown_if_idle(&self) => {
            ret!(self.is_standby_readonly());
            let _ = self.rpc(MuxRequest::ShutdownIfIdle, Duration::from_secs(2));
        };
        pub fn hot_exec_upgrade(&self, binary_path: &Path, expected_version: Option<&str>) -> Result<(u32, usize)> => self.hot_exec_upgrade_with_tx(binary_path, expected_version, None, None);
        pub fn hot_exec_upgrade_with_tx(&self, binary_path: &Path, expected_version: Option<&str>, tx_id: Option<&str>, expected_exec_generation: Option<u64>) -> Result<(u32, usize)> => rpc_expect(
            self.rpc(MuxRequest::HotExecUpgrade {
                binary_path: binary_path.to_string_lossy().into_owned(),
                expected_version: expected_version.map(str::to_string),
                tx_id: tx_id.map(str::to_string),
                expected_exec_generation,
            }, Duration::from_secs(10))?,
            "muxd hot_exec_upgrade failed: ",
            |e| match e {
                MuxEvent::HotExecScheduled { pid, session_count, .. } => Ok((pid, session_count)),
                other => Err(Box::new(other)),
            },
        );
        fn send_ff(&self, req: MuxRequest) => { ret!(!self.is_connected()); let req_id = self.next_req_id.fetch_add(1, Ordering::Relaxed); when!(let Ok(p) = serde_json::to_vec(&MuxRequestEnvelope { req_id, req }) => { let _ = self.enqueue_outbound(FRAME_TAG_REQUEST_JSON, p); }); };
        pub(crate) fn attach_existing_with_options(&self, sid: &str, claim: bool, cp: bool, sink: Arc<MuxSessionSink>) -> Result<MuxAttachResult> => self.attach_existing_with_timeout(sid, claim, cp, sink, Duration::from_secs(10));
        pub fn ping(&self) -> Result<(String, u32, usize, usize)> => rpc_expect(self.rpc(MuxRequest::Ping, Duration::from_secs(3))?, "", |e| match e { MuxEvent::Pong { daemon_version, daemon_pid, live_sessions, total_sessions, .. } => Ok((daemon_version, daemon_pid, live_sessions, total_sessions)), other => Err(Box::new(other)) });
        pub fn ping_detailed(&self) -> Result<MuxPingDetails> => rpc_expect(self.rpc(MuxRequest::Ping, Duration::from_secs(3))?, "", |e| match e { MuxEvent::Pong { protocol_version, daemon_version, daemon_pid, live_sessions, total_sessions, daemon_generation, daemon_build_id, exec_generation, last_tx_id, daemon_exe_sha256, daemon_build } => Ok(MuxPingDetails { protocol_version, daemon_version, daemon_pid, live_sessions, total_sessions, daemon_generation, daemon_build_id, exec_generation, last_tx_id, daemon_exe_sha256, daemon_build }), other => Err(Box::new(other)) });
        pub fn list_sessions(&self) -> Result<Vec<MuxSessionSummary>> => rpc_expect(self.rpc(MuxRequest::ListSessions, Duration::from_secs(5))?, "", |e| match e { MuxEvent::SessionList { sessions } => Ok(sessions), other => Err(Box::new(other)) });
        pub fn claim_input(&self, session_id: &str, timeout: Duration) -> Result<MuxClaimInputOutcome> => {
            if self.is_standby_readonly() {
                bail!("muxd claim_input forbidden on standby read-only client");
            }
            rpc_expect(self.rpc(MuxRequest::ClaimInput { session_id: session_id.into() }, timeout)?, "", |e| match e { MuxEvent::InputClaimed { owner_claimed, generation, seq, was_subscribed, .. } => Ok(MuxClaimInputOutcome { owner_claimed, stream_continuous: was_subscribed, generation, seq }), other => Err(Box::new(other)) })
        };
        pub fn transfer_owners(
            &self,
            tx_id: &str,
            target_client_id: u64,
            sessions: Vec<MuxOwnerTransferItem>,
            allow_recovery_reclaim: bool,
            timeout: Duration
        ) -> Result<MuxTransferOutcome> => {
            if self.is_standby_readonly() {
                bail!("muxd transfer_owners forbidden on standby read-only client");
            }
            let out = rpc_expect(
                self.rpc(
                    MuxRequest::TransferOwners {
                        tx_id: tx_id.into(),
                        target_client_id,
                        sessions,
                        allow_recovery_reclaim,
                    },
                    timeout,
                )?,
                "muxd transfer_owners failed: ",
                |e| match e {
                    MuxEvent::OwnersTransferred {
                        tx_id,
                        target_client_id,
                        sessions,
                    } => Ok(MuxTransferOutcome {
                        tx_id,
                        target_client_id,
                        sessions,
                    }),
                    other => Err(Box::new(other)),
                },
            )?;
            if out.target_client_id == self.client_id() && self.client_id() != 0 {
                self.promote_from_standby_readonly(&out.sessions);
            }
            Ok(out)
        };
        pub fn query_transfer(
            &self,
            tx_id: &str,
            session_ids: Vec<String>,
            timeout: Duration
        ) -> Result<MuxTransferQueryOutcome> => rpc_expect(
            self.rpc(
                MuxRequest::QueryTransfer {
                    tx_id: tx_id.into(),
                    session_ids,
                },
                timeout,
            )?,
            "muxd query_transfer failed: ",
            |e| match e {
                MuxEvent::TransferStatus {
                    tx_id,
                    committed,
                    target_client_id,
                    sessions,
                } => Ok(MuxTransferQueryOutcome {
                    tx_id,
                    committed,
                    target_client_id,
                    sessions,
                }),
                other => Err(Box::new(other)),
            },
        );
        /// Execute an idempotent, generation-fenced, full-write-confirmed PTY input op (R04).
        pub fn write_input_op(&self, session_id: &str, op_id: &str, data: &[u8], expected_generation: Option<u64>, timeout: Duration) -> Result<MuxWriteOpOutcome> => {
            if self.is_standby_readonly() {
                bail!("muxd write_input_op forbidden on standby read-only client");
            }
            rpc_expect(
                self.rpc(MuxRequest::WriteInputOp {
                    session_id: session_id.into(),
                    op_id: op_id.into(),
                    data_b64: b64_encode(data),
                    expected_generation,
                }, timeout)?,
                "muxd write_input_op failed: ",
                |e| match e {
                    MuxEvent::WriteInputAck { accepted, deduplicated, bytes_written, generation, .. } => Ok(MuxWriteOpOutcome { accepted, deduplicated, bytes_written, generation }),
                    other => Err(Box::new(other)),
                },
            )
        };
        /// Query whether a previously dispatched `op_id` was durably written to the PTY (R04).
        pub fn query_write_op(&self, session_id: &str, op_id: &str, timeout: Duration) -> Result<Option<usize>> => rpc_expect(
            self.rpc(MuxRequest::QueryWriteOp {
                session_id: session_id.into(),
                op_id: op_id.into(),
            }, timeout)?,
            "muxd query_write_op failed: ",
            |e| match e {
                MuxEvent::WriteOpStatus { committed, bytes_written, .. } => Ok(committed.then_some(bytes_written)),
                other => Err(Box::new(other)),
            },
        );
        fn enqueue_outbound(&self, tag: u8, payload: Vec<u8>) -> Result<()> => {
            let (lock, cv) = &self.core.outbound;
            let mut q = lock.lock();
            if q.closed || !self.is_connected() { bail!("snaildock-muxd outbound queue closed"); }
            let next = q.queued_bytes.saturating_add(payload.len());
            if next > MAX_CLIENT_OUTBOUND_BYTES { bail!("snaildock-muxd outbound queue exceeded 32 MiB cap"); }
            let empty = q.frames.is_empty();
            q.queued_bytes = next;
            q.frames.push_back((tag, payload));
            when!(empty => cv.notify_one());
            Ok(())
        };
        fn rpc(&self, req: MuxRequest, timeout: Duration) -> Result<MuxEvent> => {
            if !self.is_connected() { bail!("snaildock-muxd client disconnected"); }
            let req_id = self.next_req_id.fetch_add(1, Ordering::Relaxed);
            let (tx, rx) = mpsc::sync_channel(1);
            self.core.pending_rpcs.lock().insert(req_id, tx);
            let payload = serde_json::to_vec(&MuxRequestEnvelope { req_id, req })?;
            if let Err(err) = self.enqueue_outbound(FRAME_TAG_REQUEST_JSON, payload) { self.core.pending_rpcs.lock().remove(&req_id); return Err(err); }
            rx.recv_timeout(timeout).map_err(|err| { self.core.pending_rpcs.lock().remove(&req_id); anyhow::anyhow!("muxd RPC timed out or disconnected: {err}") })
        };
        #[allow(clippy::too_many_arguments)]
        pub(crate) fn spawn_and_attach(&self, sid: &str, prog: &str, args: &[String], cwd: &Path, envs: &[(String, String)], rows: u16, cols: u16, hist: Option<&[u8]>, div: Option<&str>, sb_only: bool, sink: Arc<MuxSessionSink>) -> Result<(i32, u16, u16)> => {
            if self.is_standby_readonly() {
                bail!("muxd spawn forbidden on standby read-only client");
            }
            self.core.sinks.lock().insert(sid.into(), sink);
            let mut rb = defer(|| { self.core.sinks.lock().remove(sid); });
            let req = MuxRequest::Spawn { session_id: sid.into(), program: prog.into(), args: args.to_vec(), cwd: cwd.to_string_lossy().into(), envs: envs.to_vec(), rows, cols, initial_history_b64: hist.map(b64_encode), divider_label: div.map(str::to_string), seed_to_scrollback_only: sb_only };
            let out = rpc_expect(self.rpc(req, Duration::from_secs(10))?, "muxd spawn failed: ", |e| match e { MuxEvent::Spawned { child_pid, rows, cols, .. } => Ok((child_pid, rows, cols)), other => Err(Box::new(other)) })?;
            rb.disarm();
            Ok(out)
        };
        pub(crate) fn attach_existing_with_timeout(&self, sid: &str, claim_input: bool, prefer_checkpoint: bool, sink: Arc<MuxSessionSink>, timeout: Duration) -> Result<MuxAttachResult> => {
            let strict_ro = self.is_standby_readonly() || sink.strict_readonly.load(Ordering::Acquire);
            self.attach_existing_with_mode_timeout(sid, claim_input && !strict_ro, prefer_checkpoint, strict_ro, sink, timeout)
        };
        pub(crate) fn attach_existing_strict_readonly(&self, sid: &str, prefer_checkpoint: bool, sink: Arc<MuxSessionSink>, timeout: Duration) -> Result<MuxAttachResult> => {
            sink.strict_readonly.store(true, Ordering::Release);
            self.attach_existing_with_mode_timeout(sid, false, prefer_checkpoint, true, sink, timeout)
        };
        pub(crate) fn attach_existing_with_mode_timeout(&self, sid: &str, claim_input: bool, prefer_checkpoint: bool, strict_readonly: bool, sink: Arc<MuxSessionSink>, timeout: Duration) -> Result<MuxAttachResult> => {
            let effective_ro = strict_readonly || self.is_standby_readonly();
            sink.strict_readonly.store(effective_ro, Ordering::Release);
            let prev = self.core.sinks.lock().insert(sid.into(), sink);
            let mut rb = defer(|| { let mut m = self.core.sinks.lock(); if let Some(old) = prev { m.insert(sid.into(), old); } else { m.remove(sid); } });
            let out = rpc_expect(self.rpc(MuxRequest::Attach { session_id: sid.into(), claim_input: claim_input && !effective_ro, prefer_checkpoint, strict_readonly: effective_ro }, timeout)?, "muxd attach failed: ", ev_to_attach_res)?;
            rb.disarm();
            Ok(out)
        };
        pub fn write_input(&self, session_id: &str, data: &[u8]) => {
            ret!(data.is_empty() || !self.is_connected() || self.is_standby_readonly());
            let (lock, cv) = &self.core.outbound;
            let mut q = lock.lock();
            ret!(q.closed || !self.is_connected());
            let est: usize = data.chunks(WRITE_INPUT_CHUNK_BYTES).map(|c| 2 + session_id.len() + c.len()).sum();
            ret!(q.queued_bytes.saturating_add(est) > MAX_CLIENT_OUTBOUND_BYTES);
            let empty = q.frames.is_empty();
            for chunk in data.chunks(WRITE_INPUT_CHUNK_BYTES) {
                let f = encode_session_bytes(session_id, chunk);
                q.queued_bytes = q.queued_bytes.saturating_add(f.len());
                q.frames.push_back((FRAME_TAG_WRITE_INPUT, f));
            }
            when!(empty && !q.frames.is_empty() => cv.notify_one());
        };
    }
}

fn writer_loop(stream: UnixStream, core: Arc<MuxCore>) {
    let shut = stream.try_clone().ok();
    let mut w = BufWriter::with_capacity(64 * 1024, stream);
    loop {
        let batch = {
            let (lock, cv) = &core.outbound;
            let mut q = lock.lock();
            while q.frames.is_empty() && !q.closed {
                cv.wait(&mut q);
            }
            if q.frames.is_empty() && q.closed {
                if let Some(ref s) = shut {
                    let _ = s.shutdown(std::net::Shutdown::Both);
                }
                break;
            }
            q.queued_bytes = 0;
            std::mem::take(&mut q.frames)
        };
        if !batch
            .into_iter()
            .all(|(t, p)| write_frame_no_flush(&mut w, t, &p).is_ok())
            || w.flush().is_err()
        {
            core.connected.store(false, Ordering::Relaxed);
            core.close_outbound(true);
            when!(let Some(ref s) = shut => { let _ = s.shutdown(std::net::Shutdown::Both); });
            core.fail_all_pending("snaildock-muxd writer closed");
            break;
        }
    }
}

fn apply_applier_item(core: &MuxCore, item: ApplierItem, fallback_req: Option<u64>) {
    match item {
        ApplierItem::PtyOutput(buf) => {
            when!(let Some((sid, b)) = decode_session_bytes(&buf) => when!(let Some(s) = core.sink(sid) => apply_output_bytes(&s, b)));
        }
        ApplierItem::PtyOutputSeq(buf) => {
            let Some((sid, seq, b)) = decode_sequenced_session_bytes(&buf) else {
                return;
            };
            let Some(sink) = core.sink(sid) else {
                return;
            };
            if !sink.attached.load(Ordering::Acquire) {
                return;
            }
            let prev = sink.last_seq.load(Ordering::Acquire);
            if seq > prev {
                if seq > prev + 1 {
                    sink.needs_resync.store(true, Ordering::Release);
                    sink.shared.wake();
                } else {
                    sink.last_seq.store(seq, Ordering::Release);
                    apply_output_bytes(&sink, b);
                }
            }
        }
        ApplierItem::AttachedBin(buf) => match decode_binary_attached_frame(&buf) {
            Ok((req_id, b)) => {
                let mut ev = bin_to_attached(b);
                apply_session_event(core, &mut ev);
                when!(let MuxEvent::Attached { checkpoint, .. } = &mut ev => *checkpoint = None);
                core.reply_rpc(req_id, ev);
            }
            Err(e) => core.reply_rpc(
                fallback_req,
                mux_err("attach", format!("corrupt binary attached frame: {e}")),
            ),
        },
        ApplierItem::SessionEvent(mut env) => {
            apply_session_event(core, &mut env.event);
            core.reply_rpc(env.req_id, env.event);
        }
    }
}

fn applier_loop(core: Arc<MuxCore>) {
    let _guard = defer(|| {
        core.close_applier(true);
        core.fail_all_pending("snaildock-muxd connection closed");
        for (_, sink) in core.sinks.lock().drain() {
            if !sink.shared.exited.load(Ordering::Acquire) {
                sink.needs_resync.store(false, Ordering::Release);
                sink.shared.finish_exit(-1);
            }
        }
    });
    loop {
        let (batch, closed) = {
            let mut q = core.applier.queue.lock();
            while q.items.is_empty() && !q.closed {
                core.applier.data_cv.wait(&mut q);
            }
            stop!(q.items.is_empty() && q.closed);
            q.queued_bytes = 0;
            let drained = std::mem::take(&mut q.items);
            core.applier.space_cv.notify_all();
            (drained, q.closed)
        };
        for item in batch {
            let (freq, fsid) = item.fallback();
            let run = std::panic::AssertUnwindSafe(|| apply_applier_item(&core, item, freq));
            if std::panic::catch_unwind(run).is_err() {
                if let Some(sink) = fsid.as_deref().and_then(|s| core.sink(s)) {
                    sink.shared.grid.lock().recover_after_parse_panic();
                    sink.shared.sync_active.store(false, Ordering::Relaxed);
                    sink.needs_resync.store(true, Ordering::Release);
                    sink.shared.bump_and_wake();
                }
                core.reply_rpc(
                    freq,
                    mux_err("applier_panic", "mux session applier recovered from panic"),
                );
            }
        }
        stop!(closed && core.applier.queue.lock().items.is_empty());
    }
}

fn reader_loop(read_stream: UnixStream, core: Arc<MuxCore>) {
    let _guard = defer(|| {
        core.connected.store(false, Ordering::Relaxed);
        core.close_outbound(false);
        core.close_applier(false);
    });
    let push = |item: ApplierItem| -> bool {
        let cost = item.approx_bytes();
        let mut q = core.applier.queue.lock();
        while !q.closed
            && !q.items.is_empty()
            && q.queued_bytes.saturating_add(cost) > MAX_APPLIER_QUEUE_BYTES
        {
            core.applier.space_cv.wait(&mut q);
        }
        ret!(q.closed => false);
        let empty = q.items.is_empty();
        q.queued_bytes = q.queued_bytes.saturating_add(cost);
        q.items.push_back(item);
        when!(empty => core.applier.data_cv.notify_one());
        true
    };
    let (mut rdr, mut pay) = (
        BufReader::with_capacity(64 * 1024, read_stream),
        Vec::with_capacity(16 * 1024),
    );
    while let Ok(Some(tag)) = read_frame_into(&mut rdr, &mut pay) {
        let item = match tag {
            FRAME_TAG_PTY_OUTPUT => Some(ApplierItem::PtyOutput(std::mem::take(&mut pay))),
            FRAME_TAG_PTY_OUTPUT_SEQ => Some(ApplierItem::PtyOutputSeq(std::mem::take(&mut pay))),
            FRAME_TAG_ATTACHED_BIN => Some(ApplierItem::AttachedBin(std::mem::take(&mut pay))),
            FRAME_TAG_EVENT_JSON => serde_json::from_slice::<MuxEventEnvelope>(&pay)
                .ok()
                .and_then(|env| {
                    let q = matches!(
                        env.event,
                        MuxEvent::Attached { .. }
                            | MuxEvent::InputClaimed { .. }
                            | MuxEvent::ResyncRequired { .. }
                            | MuxEvent::Exited { .. }
                    ) || (env.req_id.is_none()
                        && matches!(env.event, MuxEvent::OwnersTransferred { .. }));
                    if q {
                        Some(ApplierItem::SessionEvent(Box::new(env)))
                    } else {
                        core.reply_rpc(env.req_id, env.event);
                        None
                    }
                }),
            _ => None,
        };
        when!(let Some(it) = item => stop!(!push(it)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pty::PtyTerminal;
    use std::os::unix::net::UnixListener;

    fwd! { fn
        fn send_ev(w: &mut UnixStream, req_id: Option<u64>, event: MuxEvent) => { let raw = serde_json::to_vec(&MuxEventEnvelope { req_id, event }).unwrap(); write_frame_no_flush(w, FRAME_TAG_EVENT_JSON, &raw).unwrap(); let _ = w.flush(); };
        fn read_req(r: &mut UnixStream) -> Option<MuxRequestEnvelope> => { let mut b = Vec::new(); (read_frame_into(r, &mut b).ok()?? == FRAME_TAG_REQUEST_JSON).then(|| serde_json::from_slice(&b).ok()).flatten() };
        fn welcome(pv: u32, pid: u32, bid: &str, caps: &[&str]) -> MuxEvent => MuxEvent::Welcome { protocol_version: pv, daemon_version: "0.1.0".into(), daemon_pid: pid, exec_generation: 0, sessions: vec![], daemon_generation: String::new(), daemon_build_id: bid.into(), capabilities: caps.iter().map(|s| (*s).into()).collect(), last_tx_id: None, client_id: 1 };
        fn mk_att(sid: String, cp: GridCheckpoint) -> MuxEvent => MuxEvent::Attached { session_id: sid, child_pid: 11, rows: 10, cols: 40, cwd: "/tmp".into(), title: "T2".into(), exited: false, exit_code: 0, seed_history_b64: None, seed_divider: None, seed_scrollback_only: false, replay_b64: String::new(), used_raw_only: false, modes: None, generation: 1, seq: 2, owner_claimed: false, checkpoint: Some(Box::new(cp)), used_binary_checkpoint: false };
        fn mk_claim(sid: String) -> MuxEvent => MuxEvent::InputClaimed { session_id: sid, owner_claimed: true, generation: 1, seq: 5, was_subscribed: true, rows: 10, cols: 40 };
        fn mk_resync(sid: &str) -> MuxEvent => MuxEvent::ResyncRequired { session_id: sid.into(), current_seq: 9, reason: "overflow".into() };
        fn mk_exit(sid: &str, code: i32) -> MuxEvent => MuxEvent::Exited { session_id: sid.into(), exit_code: code };
        fn send_bin_attach(s: &mut UnixStream, req_id: u64, sid: &str) => {
            let mut g = ScreenGrid::new(10, 40, "/tmp");
            g.feed_bytes(b"BIN_OK\r\n", -1);
            let bin = g.encode_binary_attached_frame(Some(req_id), sid, 10, false, 0, 1, 1, true, 50).unwrap();
            write_frame_no_flush(s, FRAME_TAG_ATTACHED_BIN, &bin).unwrap();
            write_frame_no_flush(s, FRAME_TAG_PTY_OUTPUT, &encode_session_bytes(sid, b"LEG_OUT\r\n")).unwrap();
            write_frame_no_flush(s, FRAME_TAG_PTY_OUTPUT_SEQ, &encode_sequenced_session_bytes(sid, 5, b"GAP")).unwrap();
            let _ = s.flush();
        };
    }
    fn wait_for(mut cond: impl FnMut() -> bool) {
        let dl = Instant::now() + Duration::from_secs(2);
        while !cond() && Instant::now() < dl {
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn mux_client_handshake_replays_seq_gaps_resync_and_batch_claims() {
        let dir = std::env::temp_dir().join(format!("snaildock-muxc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let sock_bad = dir.join("bad.sock");
        let l_bad = UnixListener::bind(&sock_bad).unwrap();
        let t_bad = std::thread::spawn(move || {
            for idx in 0..2 {
                let (mut s, _) = l_bad.accept().unwrap();
                let req = read_req(&mut s).unwrap();
                let ev = if idx == 0 {
                    welcome(99, 1, "", &[])
                } else {
                    mux_err("hello", "denied")
                };
                send_ev(&mut s, Some(req.req_id), ev);
            }
        });
        assert!(
            MuxClient::connect(&sock_bad, "0.1").is_err()
                && MuxClient::connect(&sock_bad, "0.1").is_err()
        );
        t_bad.join().unwrap();

        let sock = dir.join("ok.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let hello = read_req(&mut s).unwrap();
            let caps = [CAP_CLAIM_INPUT, CAP_SEQUENCED_OUTPUT, CAP_BINARY_CHECKPOINT];
            send_ev(
                &mut s,
                Some(hello.req_id),
                welcome(MUX_PROTOCOL_VERSION, 4242, "b1", &caps),
            );
            while let Some(env) = read_req(&mut s) {
                match env.req {
                    MuxRequest::Attach { session_id, .. } if session_id == "s-bin" => {
                        send_bin_attach(&mut s, env.req_id, &session_id)
                    }
                    MuxRequest::Attach { session_id, .. } if session_id == "s-modes" => {
                        let mut g = ScreenGrid::new(10, 40, "/tmp");
                        g.feed_bytes(b"\x1b[?1h\x1b[?2004h\x1b[?1000h\x1b[?1006hJSON_CP\r\n", -1);
                        send_ev(
                            &mut s,
                            Some(env.req_id),
                            mk_att(session_id, g.to_checkpoint(50)),
                        );
                    }
                    MuxRequest::Attach { session_id, .. } if session_id == "s-legacy-raw" => {
                        send_ev(
                            &mut s,
                            Some(env.req_id),
                            MuxEvent::Attached {
                                session_id,
                                child_pid: 12,
                                rows: 10,
                                cols: 40,
                                cwd: "/tmp".into(),
                                title: "LegacyRaw".into(),
                                exited: false,
                                exit_code: 0,
                                seed_history_b64: Some(b64_encode(b"SEED_OK\r\n")),
                                seed_divider: None,
                                seed_scrollback_only: false,
                                replay_b64: b64_encode(b"RAW_OK\r\n"),
                                used_raw_only: true,
                                modes: None,
                                generation: 1,
                                seq: 3,
                                owner_claimed: true,
                                checkpoint: None,
                                used_binary_checkpoint: false,
                            },
                        );
                    }
                    MuxRequest::Attach { session_id, .. } if session_id == "s-legacy-ansi" => {
                        let modes = MuxTerminalModes {
                            app_cursor_keys: true,
                            bracketed_paste: true,
                            ..Default::default()
                        };
                        send_ev(
                            &mut s,
                            Some(env.req_id),
                            MuxEvent::Attached {
                                session_id,
                                child_pid: 13,
                                rows: 10,
                                cols: 40,
                                cwd: "/tmp".into(),
                                title: "LegacyAnsi".into(),
                                exited: false,
                                exit_code: 0,
                                seed_history_b64: None,
                                seed_divider: None,
                                seed_scrollback_only: false,
                                replay_b64: b64_encode(b"ANSI_OK\r\n"),
                                used_raw_only: false,
                                modes: Some(modes),
                                generation: 1,
                                seq: 4,
                                owner_claimed: true,
                                checkpoint: None,
                                used_binary_checkpoint: false,
                            },
                        );
                    }
                    MuxRequest::Attach { session_id, .. } if session_id == "s-corrupt-bin" => {
                        let mut bad = vec![1u8];
                        bad.extend_from_slice(&env.req_id.to_be_bytes());
                        bad.extend_from_slice(b"CORRUPT");
                        write_frame_no_flush(&mut s, FRAME_TAG_ATTACHED_BIN, &bad).unwrap();
                        let _ = s.flush();
                    }
                    MuxRequest::ClaimInput { session_id } if session_id == "s-bin" => {
                        send_ev(&mut s, Some(env.req_id), mk_claim(session_id))
                    }
                    MuxRequest::ClaimInput { session_id } => send_ev(
                        &mut s,
                        Some(env.req_id),
                        mux_err("claim", format!("no {session_id}")),
                    ),
                    MuxRequest::Ping => {
                        send_ev(&mut s, None, mk_resync("s-modes"));
                        send_ev(&mut s, None, mk_exit("s-modes", 7));
                        send_ev(&mut s, Some(env.req_id), mux_err("ping", "err"));
                        break;
                    }
                    _ => {}
                }
            }
        });

        let client = MuxClient::connect(&sock, "0.1.0").unwrap();
        assert_eq!(client.socket_path(), sock.as_path());
        assert_eq!(client.status().daemon_generation, "pid-4242");
        let att = |id: &str, cl: bool| {
            PtyTerminal::attach_via_mux_with_options(client.clone(), id, cl, true, None)
        };
        let p_bin = att("s-bin", true).unwrap();
        wait_for(|| p_bin.needs_resync());
        assert!(p_bin.needs_resync());
        let lines = p_bin.snapshot().plain_lines;
        assert!(
            lines.iter().any(|l| l.contains("BIN_OK"))
                && lines.iter().any(|l| l.contains("LEG_OUT"))
        );
        let p_raw = att("s-legacy-raw", true).unwrap();
        let raw_lines = p_raw.snapshot().plain_lines;
        assert!(
            raw_lines.iter().any(|l| l.contains("SEED_OK"))
                && raw_lines.iter().any(|l| l.contains("RAW_OK"))
        );
        let p_ansi = att("s-legacy-ansi", true).unwrap();
        assert!(
            p_ansi
                .snapshot()
                .plain_lines
                .iter()
                .any(|l| l.contains("ANSI_OK"))
                && p_ansi.is_bracketed_paste()
                && p_ansi.app_cursor_keys()
        );
        assert!(att("s-corrupt-bin", false).is_err());
        let p_modes = att("s-modes", false).unwrap();
        assert!(p_modes.is_bracketed_paste() && p_modes.app_cursor_keys());
        PtyTerminal::claim_mux_input_ownership_batch_async(vec![p_bin.clone(), p_modes.clone()]);
        wait_for(|| p_modes.needs_resync());
        assert!(client.ping().is_err());
        server.join().unwrap();
        wait_for(|| p_modes.is_exited() && p_bin.is_exited() && !client.is_connected());
        assert_eq!((p_modes.is_exited(), p_modes.exit_code()), (true, 7));
        assert_eq!(
            (p_bin.is_exited(), p_bin.exit_code(), p_bin.needs_resync()),
            (true, -1, false)
        );
        assert!(!p_modes.trigger_resync_from_mux_async());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
