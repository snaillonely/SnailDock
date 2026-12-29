use std::collections::hash_map::RandomState;
use std::collections::HashMap;
use std::fs::{self, File};
use std::hash::{BuildHasher, Hasher};
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Seek, SeekFrom, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::io::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use snaildock_domain::{CoredRequest, CoredResponse, SerializedMediaGrant};
pub use snaildock_domain::{MediaViewerMode, PreviewThemeColors};
use percent_encoding::{percent_decode_str, utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};

const TPL_STATUS: &str = include_str!("../../../assets/templates/status.html");
const TPL_IMAGE: &str = include_str!("../../../assets/templates/image.html");
const TPL_VIDEO: &str = include_str!("../../../assets/templates/video.html");
const TPL_AUDIO: &str = include_str!("../../../assets/templates/audio.html");
const SEG_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');
const DEFAULT_ERR_COLORS: [&str; 5] = ["#16171f", "#e5e7ef", "#1e202b", "#58a6ff", "#8b95a7"];

type CacheKey = (
    Option<PathBuf>,
    PathBuf,
    MediaViewerMode,
    PreviewThemeColors,
);

#[derive(Clone)]
struct Grant {
    cache_key: CacheKey,
    url: String,
    grant_id: usize,
    target_path: PathBuf,
    is_project_root: bool,
}

struct MediaServerCore {
    port: u16,
    secret_token: String,
    grants: Mutex<HashMap<u64, Grant>>,
    next_grant_id: AtomicUsize,
    accept_paused: AtomicBool,
    shutdown: AtomicBool,
    wake_wr: RawFd,
}

impl Drop for MediaServerCore {
    fn drop(&mut self) {
        if self.wake_wr >= 0 {
            unsafe { libc::close(self.wake_wr) };
        }
    }
}

/// Stand-alone, `SCM_RIGHTS` handoff-capable loopback HTTP media server owned by Tier 3b `cored`
/// (or used in-process for direct/test fallback).
pub struct HostedMediaServer {
    core: Arc<MediaServerCore>,
    listener_fd: RawFd,
}

pub struct LocalMediaServer {
    slot: Mutex<Option<Arc<HostedMediaServer>>>,
}

static SERVER_INSTANCE: OnceLock<LocalMediaServer> = OnceLock::new();
static CORED_GENERATION_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static MEDIA_STANDBY_DEFERRED: AtomicBool = AtomicBool::new(false);

/// Defer automatic loopback listener binding on `LocalMediaServer` while Standby App B warms up
/// so B can adopt Old App A's `SCM_RIGHTS`-transferred listener FD, port, token, and grants cleanly.
pub fn set_media_server_standby_deferred(deferred: bool) {
    MEDIA_STANDBY_DEFERRED.store(deferred, Ordering::SeqCst);
}

pub fn is_media_server_standby_deferred() -> bool {
    MEDIA_STANDBY_DEFERRED.load(Ordering::Acquire)
}

/// Configure the active Tier 3b `cored` fencing generation used by the transparent media proxy.
pub fn set_media_proxy_generation_id(generation_id: u64) {
    CORED_GENERATION_ID.store(generation_id, Ordering::Release);
}

fn cored_proxy_socket_if_explicit() -> Option<PathBuf> {
    let raw = std::env::var("SNAILDOCK_CORED_SOCK").ok()?;
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
}

fn send_cored_media_rpc(sock: &Path, req: &CoredRequest) -> Option<CoredResponse> {
    let mut s = UnixStream::connect(sock).ok()?;
    let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = s.set_write_timeout(Some(Duration::from_secs(2)));
    let mut b = serde_json::to_vec(req).ok()?;
    b.push(b'\n');
    s.write_all(&b).ok()?;
    s.flush().ok()?;
    let mut line = String::new();
    BufReader::new(s).read_line(&mut line).ok()?;
    serde_json::from_str(line.trim()).ok()
}

fn make_nonblocking_pipe() -> (RawFd, RawFd) {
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

fn signal_wake(fd: RawFd) {
    if fd >= 0 {
        let b = [1u8; 1];
        let _ = unsafe { libc::write(fd, b.as_ptr().cast(), 1) };
    }
}

fn drain_wake(fd: RawFd) {
    if fd >= 0 {
        let mut buf = [0u8; 64];
        while unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) } > 0 {}
    }
}

fn generate_secret_token() -> String {
    let ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let pid = std::process::id();
    let mut h1 = RandomState::new().build_hasher();
    h1.write_u128(ns);
    h1.write_u32(pid);
    let mut h2 = RandomState::new().build_hasher();
    h2.write_u64(h1.finish());
    h2.write_u128(ns.rotate_left(37));
    format!("{:016x}{:016x}", h1.finish(), h2.finish())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RangeParse {
    Ignore,
    Partial { start: u64, end: u64 },
    Unsatisfiable,
}

fn parse_byte_range(range_hdr: &str, total: u64) -> RangeParse {
    let Some(spec) = range_hdr.trim().strip_prefix("bytes=") else {
        return RangeParse::Ignore;
    };
    let spec = spec.trim();
    if spec.contains(',') {
        return RangeParse::Ignore;
    }
    let Some((start_s, end_s)) = spec.split_once('-') else {
        return RangeParse::Ignore;
    };
    let (start_s, end_s) = (start_s.trim(), end_s.trim());
    if total == 0 {
        return RangeParse::Unsatisfiable;
    }
    if start_s.is_empty() {
        let Ok(suffix) = end_s.parse::<u64>() else {
            return RangeParse::Ignore;
        };
        if suffix == 0 {
            return RangeParse::Unsatisfiable;
        }
        let start = total.saturating_sub(suffix);
        return RangeParse::Partial {
            start,
            end: total - 1,
        };
    }
    let Ok(start) = start_s.parse::<u64>() else {
        return RangeParse::Ignore;
    };
    if start >= total {
        return RangeParse::Unsatisfiable;
    }
    let end = if end_s.is_empty() {
        total - 1
    } else {
        let Ok(parsed_end) = end_s.parse::<u64>() else {
            return RangeParse::Ignore;
        };
        if parsed_end < start {
            return RangeParse::Unsatisfiable;
        }
        parsed_end.min(total - 1)
    };
    RangeParse::Partial { start, end }
}

impl HostedMediaServer {
    pub fn start_fresh() -> io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let token = generate_secret_token();
        Self::start_with_listener(listener, token, Vec::new())
    }

    pub fn start_with_listener(
        listener: TcpListener,
        secret_token: String,
        initial_grants: Vec<SerializedMediaGrant>,
    ) -> io::Result<Self> {
        Self::start_with_listener_and_pause(listener, secret_token, initial_grants, false)
    }

    pub fn start_with_listener_and_pause(
        listener: TcpListener,
        secret_token: String,
        initial_grants: Vec<SerializedMediaGrant>,
        start_paused: bool,
    ) -> io::Result<Self> {
        let port = listener.local_addr()?.port();
        listener.set_nonblocking(true)?;
        let lfd = listener.as_raw_fd();
        unsafe { libc::fcntl(lfd, libc::F_SETFD, libc::FD_CLOEXEC) };
        let (wake_rd, wake_wr) = make_nonblocking_pipe();

        let mut map = HashMap::new();
        let mut max_gid = 0usize;
        for g in initial_grants {
            max_gid = max_gid.max(g.grant_id);
            map.insert(
                g.window_id,
                Grant {
                    cache_key: (
                        g.project_root.map(PathBuf::from),
                        PathBuf::from(g.file_path),
                        g.mode.into(),
                        g.colors.into(),
                    ),
                    url: g.url,
                    grant_id: g.grant_id,
                    target_path: PathBuf::from(g.target_path),
                    is_project_root: g.is_project_root,
                },
            );
        }

        let core = Arc::new(MediaServerCore {
            port,
            secret_token,
            grants: Mutex::new(map),
            next_grant_id: AtomicUsize::new(max_gid + 1),
            accept_paused: AtomicBool::new(start_paused),
            shutdown: AtomicBool::new(false),
            wake_wr,
        });
        let bg = Arc::clone(&core);
        std::thread::Builder::new()
            .name("snaildock-local-media-server".into())
            .spawn(move || {
                static CLIENTS: AtomicUsize = AtomicUsize::new(0);
                while !bg.shutdown.load(Ordering::Acquire) {
                    let paused = bg.accept_paused.load(Ordering::Acquire);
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
                        drain_wake(wake_rd);
                        if bg.shutdown.load(Ordering::Acquire) {
                            break;
                        }
                    }
                    if !bg.accept_paused.load(Ordering::Acquire)
                        && (pfds[0].revents & libc::POLLIN) != 0
                    {
                        loop {
                            match listener.accept() {
                                Ok((stream, _)) => {
                                    let _ = stream.set_nonblocking(false);
                                    if let Some(p) = crate::ConnectionPermit::acquire(&CLIENTS, 32)
                                    {
                                        let c = Arc::clone(&bg);
                                        let _ = std::thread::spawn(move || {
                                            let _p = p;
                                            handle_tcp_http_request(stream, &c);
                                        });
                                    }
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
            })?;
        Ok(Self {
            core,
            listener_fd: lfd,
        })
    }

    pub fn port(&self) -> u16 {
        self.core.port
    }

    pub fn secret_token(&self) -> &str {
        &self.core.secret_token
    }

    pub fn listener_raw_fd(&self) -> RawFd {
        self.listener_fd
    }

    pub fn pause_accept(&self) {
        self.core.accept_paused.store(true, Ordering::SeqCst);
        signal_wake(self.core.wake_wr);
    }

    pub fn resume_accept(&self) {
        self.core.accept_paused.store(false, Ordering::SeqCst);
        signal_wake(self.core.wake_wr);
    }

    pub fn shutdown(&self) {
        self.core.shutdown.store(true, Ordering::SeqCst);
        signal_wake(self.core.wake_wr);
    }

    pub fn export_grants(&self) -> Vec<SerializedMediaGrant> {
        let g = self.core.grants.lock().unwrap_or_else(|e| e.into_inner());
        g.iter()
            .map(|(&window_id, v)| SerializedMediaGrant {
                window_id,
                grant_id: v.grant_id,
                url: v.url.clone(),
                target_path: v.target_path.to_string_lossy().into_owned(),
                is_project_root: v.is_project_root,
                project_root: v
                    .cache_key
                    .0
                    .as_ref()
                    .map(|p| p.to_string_lossy().into_owned()),
                file_path: v.cache_key.1.to_string_lossy().into_owned(),
                mode: v.cache_key.2.into(),
                colors: v.cache_key.3.into(),
            })
            .collect()
    }

    pub fn release_window(&self, window: u64) {
        self.core
            .grants
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&window);
    }

    pub fn build_preview_url(
        &self,
        window: u64,
        project_root: Option<&Path>,
        file_path: &Path,
        mode: MediaViewerMode,
        colors: PreviewThemeColors,
    ) -> String {
        let req_key = (
            project_root.map(Path::to_owned),
            file_path.to_owned(),
            mode,
            colors,
        );
        if let Some(g) = self
            .core
            .grants
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&window)
            .filter(|g| g.cache_key == req_key)
        {
            return g.url.clone();
        }
        let key = self.core.next_grant_id.fetch_add(1, Ordering::Relaxed);
        let canon = fs::canonicalize(file_path).unwrap_or_else(|_| file_path.to_owned());
        let base = format!(
            "http://127.0.0.1:{}/{}",
            self.core.port, self.core.secret_token
        );
        let (url, target, proj) = if mode == MediaViewerMode::RawDocument {
            project_root
                .and_then(|r| {
                    let rc = fs::canonicalize(r).unwrap_or_else(|_| r.to_path_buf());
                    let enc: Vec<_> = canon
                        .strip_prefix(&rc)
                        .ok()?
                        .components()
                        .map(|c| {
                            utf8_percent_encode(&c.as_os_str().to_string_lossy(), SEG_SET)
                                .to_string()
                        })
                        .collect();
                    Some((format!("{base}/proj/{key}/{}", enc.join("/")), rc, true))
                })
                .unwrap_or_else(|| (format!("{base}/raw/{key}"), canon, false))
        } else {
            let slug = ["image", "video", "audio", "raw"][mode as usize];
            let [bg, fg, card, acc, m] = [
                colors.bg,
                colors.fg,
                colors.card_bg,
                colors.accent,
                colors.muted,
            ]
            .map(|c| c & 0xFFFFFF);
            (
                format!(
                    "{base}/view/{slug}/{key}?bg={bg:06x}&fg={fg:06x}&card={card:06x}&accent={acc:06x}&muted={m:06x}"
                ),
                canon,
                false,
            )
        };
        self.core
            .grants
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                window,
                Grant {
                    cache_key: req_key,
                    url: url.clone(),
                    grant_id: key,
                    target_path: target,
                    is_project_root: proj,
                },
            );
        url
    }
}

impl MediaServerCore {
    fn lookup(&self, key: &str, project: bool) -> Option<PathBuf> {
        let id = key.parse::<usize>().ok()?;
        let g = self.grants.lock().unwrap_or_else(|e| e.into_inner());
        g.values()
            .find(|x| x.grant_id == id && x.is_project_root == project)
            .map(|x| x.target_path.clone())
    }
}

impl LocalMediaServer {
    fn instance() -> &'static LocalMediaServer {
        SERVER_INSTANCE.get_or_init(|| LocalMediaServer {
            slot: Mutex::new(None),
        })
    }

    fn ensure_started(&self) -> Option<Arc<HostedMediaServer>> {
        let mut g = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref s) = *g {
            return Some(Arc::clone(s));
        }
        if is_media_server_standby_deferred() {
            return None;
        }
        let srv = Arc::new(HostedMediaServer::start_fresh().ok()?);
        *g = Some(Arc::clone(&srv));
        Some(srv)
    }

    pub fn global() -> Option<&'static LocalMediaServer> {
        let inst = Self::instance();
        if is_media_server_standby_deferred() {
            return Some(inst);
        }
        inst.ensure_started()?;
        Some(inst)
    }

    pub fn port(&self) -> u16 {
        self.ensure_started().map_or(0, |s| s.port())
    }

    /// Pause accept on Old App A's in-process media server and export `(listener_fd, port, secret_token, grants)`
    /// for `SCM_RIGHTS` transfer to New App B. Returns `None` if no media server was started yet.
    pub fn pause_and_export_handoff() -> Option<(RawFd, u16, String, Vec<SerializedMediaGrant>)> {
        let inst = SERVER_INSTANCE.get()?;
        let g = inst.slot.lock().unwrap_or_else(|e| e.into_inner());
        let srv = g.as_ref()?;
        srv.pause_accept();
        Some((
            srv.listener_raw_fd(),
            srv.port(),
            srv.secret_token().to_string(),
            srv.export_grants(),
        ))
    }

    pub fn resume_after_aborted_handoff() {
        if let Some(inst) = SERVER_INSTANCE.get() {
            let g = inst.slot.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref srv) = *g {
                srv.resume_accept();
            }
        }
    }

    /// Adopt a handed-off `TcpListener` + `secret_token` + `grants` on Standby App B.
    pub fn adopt_handed_off_server(
        listener: TcpListener,
        secret_token: String,
        grants: Vec<SerializedMediaGrant>,
        start_paused: bool,
    ) -> io::Result<u16> {
        set_media_server_standby_deferred(false);
        let hosted = Arc::new(HostedMediaServer::start_with_listener_and_pause(
            listener,
            secret_token,
            grants,
            start_paused,
        )?);
        let port = hosted.port();
        let inst = Self::instance();
        let mut g = inst.slot.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(prev) = g.replace(hosted) {
            prev.shutdown();
        }
        Ok(port)
    }

    pub fn resume_adopted_server() {
        set_media_server_standby_deferred(false);
        if let Some(inst) = SERVER_INSTANCE.get() {
            let g = inst.slot.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref srv) = *g {
                srv.resume_accept();
            }
        }
    }

    pub fn shutdown_global() {
        if let Some(inst) = SERVER_INSTANCE.get() {
            let mut g = inst.slot.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(prev) = g.take() {
                prev.shutdown();
            }
        }
    }

    pub fn release_window(window: u64) {
        if let Some(sock) = cored_proxy_socket_if_explicit() {
            let gen_id = CORED_GENERATION_ID.load(Ordering::Acquire);
            if send_cored_media_rpc(
                &sock,
                &CoredRequest::ReleaseMediaWindow {
                    generation_id: gen_id,
                    window_id: window,
                },
            )
            .is_some()
            {
                return;
            }
        }
        if let Some(inst) = SERVER_INSTANCE.get() {
            let g = inst.slot.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref s) = *g {
                s.release_window(window);
            }
        }
    }

    pub fn build_preview_url(
        &self,
        window: u64,
        project_root: Option<&Path>,
        file_path: &Path,
        mode: MediaViewerMode,
        colors: PreviewThemeColors,
    ) -> String {
        if let Some(sock) = cored_proxy_socket_if_explicit() {
            let gen_id = CORED_GENERATION_ID.load(Ordering::Acquire);
            let req = CoredRequest::GrantMediaPreview {
                generation_id: gen_id,
                window_id: window,
                project_root: project_root.map(|p| p.to_string_lossy().into_owned()),
                file_path: file_path.to_string_lossy().into_owned(),
                mode,
                colors,
            };
            if let Some(CoredResponse::MediaGranted { url, .. }) = send_cored_media_rpc(&sock, &req)
            {
                return url;
            }
        }
        let Some(srv) = self.ensure_started() else {
            return String::new();
        };
        srv.build_preview_url(window, project_root, file_path, mode, colors)
    }
}

fn pct_decode(s: &str) -> String {
    percent_decode_str(s).decode_utf8_lossy().into_owned()
}

fn status_reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        206 => "Partial Content",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        416 => "Range Not Satisfiable",
        500 => "Internal Server Error",
        _ => "OK",
    }
}

fn write_http_response(
    stream: &mut TcpStream,
    status: u16,
    headers: &[(&str, String)],
    body: &[u8],
    head_only: bool,
) {
    let mut head = format!("HTTP/1.1 {status} {}\r\n", status_reason(status));
    for (k, v) in headers {
        head.push_str(k);
        head.push_str(": ");
        head.push_str(v);
        head.push_str("\r\n");
    }
    head.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    ));
    if stream.write_all(head.as_bytes()).is_ok() && !head_only && !body.is_empty() {
        let _ = stream.write_all(body);
    }
    let _ = stream.flush();
}

fn respond_bytes(
    stream: &mut TcpStream,
    status: u16,
    ct: &str,
    body: &[u8],
    head_only: bool,
) {
    let hdrs = [
        ("Content-Type", ct.to_string()),
        ("Cache-Control", "no-cache".to_string()),
    ];
    write_http_response(stream, status, &hdrs, body, head_only);
}

fn plain(stream: &mut TcpStream, status: u16, msg: &str, head_only: bool) {
    respond_bytes(stream, status, "text/plain", msg.as_bytes(), head_only);
}

fn handle_tcp_http_request(mut stream: TcpStream, srv: &MediaServerCore) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let Ok(rd_clone) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(rd_clone.take(64 * 1024));
    let mut req_line = String::new();
    if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
        return;
    }
    let mut parts = req_line.split_whitespace();
    let (Some(method), Some(raw_url)) = (parts.next(), parts.next()) else {
        return plain(&mut stream, 400, "Bad Request", false);
    };
    let head_only = method.eq_ignore_ascii_case("HEAD");
    if !method.eq_ignore_ascii_case("GET") && !head_only {
        return plain(&mut stream, 405, "405", false);
    }

    let mut host_hdr: Option<String> = None;
    let mut range_hdr: Option<String> = None;
    for _ in 0..64 {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            if k.eq_ignore_ascii_case("host") {
                host_hdr = Some(v.trim().to_string());
            } else if k.eq_ignore_ascii_case("range") {
                range_hdr = Some(v.trim().to_string());
            }
        }
    }

    if host_hdr
        .as_deref()
        .is_some_and(|h| !is_allowed_loopback_host(h, srv.port))
    {
        return plain(&mut stream, 403, "Forbidden Host", head_only);
    }

    let (path, query) = raw_url.split_once('?').unwrap_or((raw_url, ""));
    let segs: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    if segs.len() < 3 || segs[0] != srv.secret_token {
        return plain(&mut stream, 403, "Forbidden", head_only);
    }
    match segs[1] {
        "raw" => {
            if let Some(fp) = srv.lookup(segs[2], false) {
                return stream_file_with_range(&mut stream, &fp, range_hdr.as_deref(), head_only);
            }
        }
        "proj" if segs.len() >= 4 => {
            if let Some(root) = srv.lookup(segs[2], true) {
                let dec: Vec<_> = segs[3..].iter().map(|s| pct_decode(s)).collect();
                return match resolve_safe_project_file(&root, &dec) {
                    Some(c) => {
                        stream_file_with_range(&mut stream, &c, range_hdr.as_deref(), head_only)
                    }
                    None => plain(&mut stream, 403, "Forbidden Path", head_only),
                };
            }
        }
        "view" if segs.len() >= 4 => {
            if let Some(fp) = srv.lookup(segs[3], false) {
                let params: HashMap<_, _> = query
                    .split('&')
                    .filter_map(|p| p.split_once('='))
                    .map(|(k, v)| (pct_decode(k), pct_decode(v)))
                    .collect();
                let colors = theme_colors_from_query(&params);
                let name = fp
                    .file_name()
                    .map_or_else(|| "media".into(), |s| s.to_string_lossy().into_owned());
                let ext = fp.extension().map_or_else(
                    || "FILE".into(),
                    |s| s.to_string_lossy().to_ascii_uppercase(),
                );
                let sz = format_human_bytes(fs::metadata(&fp).map_or(0, |m| m.len()));
                let src = format!("/{}/raw/{}", srv.secret_token, segs[3]);
                let html = render_media_template(segs[2], &colors, &name, &ext, &sz, &src);
                return respond_bytes(
                    &mut stream,
                    200,
                    "text/html; charset=utf-8",
                    html.as_bytes(),
                    head_only,
                );
            }
        }
        _ => {}
    }
    let err = render_template(
        TPL_STATUS,
        &DEFAULT_ERR_COLORS,
        &[
            ("{{TITLE}}", "404 Not Found".into()),
            (
                "{{DETAIL}}",
                "The requested preview asset could not be located.".into(),
            ),
        ],
    );
    respond_bytes(
        &mut stream,
        404,
        "text/html; charset=utf-8",
        err.as_bytes(),
        head_only,
    );
}

fn stream_file_with_range(
    stream: &mut TcpStream,
    path: &Path,
    range_hdr: Option<&str>,
    head_only: bool,
) {
    let Ok(mut file) = File::open(path) else {
        return plain(stream, 404, "Not Found", head_only);
    };
    let Ok(total) = file.metadata().map(|m| m.len()) else {
        return plain(stream, 500, "IO Error", head_only);
    };
    let mut headers = vec![
        ("Content-Type", guess_mime_type(path).to_string()),
        ("Accept-Ranges", "bytes".to_string()),
        ("Cache-Control", "no-cache".to_string()),
    ];
    let (status, start, len) = match range_hdr.map(|r| parse_byte_range(r, total)) {
        Some(RangeParse::Unsatisfiable) => {
            let hdrs = [
                ("Content-Type", "text/plain".to_string()),
                ("Content-Range", format!("bytes */{total}")),
                ("Cache-Control", "no-cache".to_string()),
            ];
            write_http_response(stream, 416, &hdrs, b"Range Not Satisfiable", head_only);
            return;
        }
        Some(RangeParse::Partial { start, end }) => (206u16, start, end - start + 1),
        Some(RangeParse::Ignore) | None => (200u16, 0, total),
    };
    if status == 206 {
        headers.push((
            "Content-Range",
            format!("bytes {start}-{}/{total}", start + len - 1),
        ));
    }
    if start > 0 && file.seek(SeekFrom::Start(start)).is_err() {
        return plain(stream, 500, "Seek Error", head_only);
    }
    let mut head = format!("HTTP/1.1 {status} {}\r\n", status_reason(status));
    for (k, v) in &headers {
        head.push_str(k);
        head.push_str(": ");
        head.push_str(v);
        head.push_str("\r\n");
    }
    head.push_str(&format!("Content-Length: {len}\r\nConnection: close\r\n\r\n"));
    if stream.write_all(head.as_bytes()).is_err() {
        return;
    }
    if !head_only && len > 0 {
        let _ = io::copy(&mut file.take(len), stream);
    }
    let _ = stream.flush();
}

pub fn guess_mime_type(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "application/javascript; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "txt" | "md" => "text/plain; charset=utf-8",
        "ico" | "icns" => "image/x-icon",
        "m4v" => "video/mp4",
        "m4a" | "aac" => "audio/mp4",
        _ => mime_guess::from_path(path)
            .first_raw()
            .unwrap_or("application/octet-stream"),
    }
}

fn format_human_bytes(b: u64) -> String {
    if b >= 1_048_576 {
        format!("{:.1} MB", b as f64 / 1_048_576.0)
    } else if b >= 1024 {
        format!("{:.1} KB", b as f64 / 1024.0)
    } else {
        format!("{b} B")
    }
}

fn theme_colors_from_query(params: &HashMap<String, String>) -> [String; 5] {
    [
        ("bg", "#12151e"),
        ("fg", "#e6ecf8"),
        ("card", "#1a1f2e"),
        ("accent", "#58a6ff"),
        ("muted", "#8b95a7"),
    ]
    .map(|(k, fb)| sanitize_hex_color(params.get(k).map(String::as_str), fb))
}

fn sanitize_hex_color(raw: Option<&str>, fallback: &str) -> String {
    raw.map(|v| v.trim().trim_start_matches('#'))
        .filter(|t| t.len() == 6 && t.bytes().all(|b| b.is_ascii_hexdigit()))
        .map_or_else(|| fallback.to_string(), |t| format!("#{t}"))
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn render_template<S: AsRef<str>>(tpl: &str, colors: &[S; 5], extra: &[(&str, String)]) -> String {
    let mut out = ["{{BG}}", "{{FG}}", "{{CARD_BG}}", "{{ACCENT}}", "{{MUTED}}"]
        .into_iter()
        .zip(colors)
        .fold(tpl.to_string(), |a, (k, v)| a.replace(k, v.as_ref()));
    for (k, v) in extra {
        out = out.replace(k, v);
    }
    out
}

fn render_media_template(
    kind: &str,
    colors: &[String; 5],
    name: &str,
    ext: &str,
    sz: &str,
    src: &str,
) -> String {
    let tpl = match kind {
        "image" => TPL_IMAGE,
        "video" => TPL_VIDEO,
        "audio" => TPL_AUDIO,
        _ => TPL_STATUS,
    };
    let (e, esc_sz) = (html_escape, html_escape(sz));
    render_template(
        tpl,
        colors,
        &[
            ("{{TITLE}}", e(name)),
            ("{{DETAIL}}", esc_sz.clone()),
            ("{{EXT}}", e(ext)),
            ("{{SIZE_STR}}", esc_sz),
            ("{{SRC}}", e(src)),
        ],
    )
}

pub fn is_allowed_loopback_host(host_header: &str, expected_port: u16) -> bool {
    let t = host_header.trim().to_ascii_lowercase();
    let (host, port) = if let Some(rest) = t.strip_prefix("[::1]") {
        match rest {
            "" => ("[::1]", None),
            r => match r.strip_prefix(':') {
                Some(p) => ("[::1]", Some(p)),
                None => return false,
            },
        }
    } else {
        t.rsplit_once(':')
            .map_or((t.as_str(), None), |(h, p)| (h, Some(p)))
    };
    matches!(host, "127.0.0.1" | "localhost" | "[::1]")
        && port.is_none_or(|p| p.parse::<u16>().ok() == Some(expected_port))
}

pub fn resolve_safe_project_file(root: &Path, decoded_segments: &[String]) -> Option<PathBuf> {
    if decoded_segments.is_empty() {
        return None;
    }
    let rc = fs::canonicalize(root).ok()?;
    let mut cand = rc.clone();
    for seg in decoded_segments {
        if seg.is_empty() || matches!(seg.as_str(), "." | "..") || seg.contains(['/', '\\', '\0']) {
            return None;
        }
        cand.push(seg);
    }
    let canon = fs::canonicalize(&cand).ok()?;
    (canon.starts_with(&rc) && canon.is_file()).then_some(canon)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_loopback_host_hex_color_and_path_traversal_guards() {
        for h in "127.0.0.1:41234 localhost:41234 [::1]:41234 localhost".split(' ') {
            assert!(is_allowed_loopback_host(h, 41234));
        }
        for h in [
            "127.0.0.1:9999",
            "evil.rebind.attacker:41234",
            "127.0.0.1.evil.com:41234",
            "",
        ] {
            assert!(!is_allowed_loopback_host(h, 41234));
        }
        for (raw, fb, exp) in [
            (Some("a1b2c3"), "#000000", "#a1b2c3"),
            (Some("#ABCDEF"), "#000000", "#ABCDEF"),
            (Some("fff;background:red"), "#12151e", "#12151e"),
            (Some("12345"), "#12151e", "#12151e"),
            (None, "#12151e", "#12151e"),
        ] {
            assert_eq!(sanitize_hex_color(raw, fb), exp);
        }
        let base = crate::test_tmp_dir("media-guard");
        let (root, outside) = (base.join("proj"), base.join("secret.txt"));
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("sub/ok.html"), "<h1>ok</h1>").unwrap();
        fs::write(&outside, "SECRET").unwrap();
        let ok = |segs: &[&str]| {
            resolve_safe_project_file(&root, &segs.iter().map(|s| (*s).into()).collect::<Vec<_>>())
                .is_some()
        };
        #[cfg(unix)]
        {
            let _ = std::os::unix::fs::symlink(&outside, root.join("escape.txt"));
            assert!(!ok(&["escape.txt"]));
        }
        assert!(!ok(&["..", "secret.txt"]) && !ok(&["sub/../escape"]) && ok(&["sub", "ok.html"]));
        assert_eq!(
            parse_byte_range("bytes=-500", 1000),
            RangeParse::Partial {
                start: 500,
                end: 999
            }
        );
        assert_eq!(
            parse_byte_range("bytes=-500", 100),
            RangeParse::Partial { start: 0, end: 99 }
        );
        assert_eq!(
            parse_byte_range("bytes=1000-", 1000),
            RangeParse::Unsatisfiable
        );
        assert_eq!(
            parse_byte_range("bytes=50-10", 1000),
            RangeParse::Unsatisfiable
        );
        assert_eq!(
            parse_byte_range("bytes=-0", 1000),
            RangeParse::Unsatisfiable
        );
        assert_eq!(generate_secret_token().len(), 32);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_media_and_status_templates() {
        let params: HashMap<_, _> = "bg=10131a&fg=eef2fa&card=181c26&accent=4f9cff&muted=8e98ad"
            .split('&')
            .filter_map(|p| p.split_once('='))
            .map(|(k, v)| (k.into(), v.into()))
            .collect();
        let colors = theme_colors_from_query(&params);
        for (kind, name, ext) in [
            ("image", "preview <1> & \"test\".png", "PNG"),
            ("video", "demo-clip.mp4", "MP4"),
            ("audio", "voice-note.mp3", "MP3"),
            ("status", "unknown.bin", "BIN"),
        ] {
            let h = render_media_template(kind, &colors, name, ext, "1.2 MB", "/tok/raw/42");
            assert!(
                h.starts_with("<!DOCTYPE html>")
                    && !h.contains("{{")
                    && !h.contains("}}")
                    && h.contains("#10131a")
            );
            if kind != "status" {
                assert!(h.contains("/tok/raw/42"));
            }
            if kind == "image" {
                assert!(h.contains("preview &lt;1&gt; &amp; &quot;test&quot;.png"));
            }
        }
        let err = render_template(
            TPL_STATUS,
            &DEFAULT_ERR_COLORS,
            &[
                ("{{TITLE}}", html_escape("404 Not Found")),
                ("{{DETAIL}}", html_escape("Missing <asset>")),
            ],
        );
        assert!(
            err.starts_with("<!DOCTYPE html>")
                && !err.contains("{{")
                && err.contains("Missing &lt;asset&gt;")
        );
    }

    #[test]
    fn test_local_media_server_http_security_range_and_revocation() {
        let Some(srv) = LocalMediaServer::global() else {
            return;
        };
        let port = srv.port();
        let base =
            std::env::temp_dir().join(format!("snaildock_media_http_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("proj");
        let outside = base.join("secret.txt");
        fs::create_dir_all(&root).unwrap();
        let asset = root.join("hello.txt");
        fs::write(&asset, b"0123456789ABCDEF").unwrap();
        fs::write(&outside, b"TOP_SECRET").unwrap();
        #[cfg(unix)]
        let _ = std::os::unix::fs::symlink(&outside, root.join("escape.txt"));

        let colors = PreviewThemeColors {
            bg: 0x10131a,
            fg: 0xeef2fa,
            card_bg: 0x181c26,
            accent: 0x4f9cff,
            muted: 0x8e98ad,
        };
        let win_id = 990_123u64;
        let url = srv.build_preview_url(
            win_id,
            Some(&root),
            &asset,
            MediaViewerMode::RawDocument,
            colors,
        );
        let path_part = url
            .strip_prefix(&format!("http://127.0.0.1:{port}"))
            .expect("loopback preview url");

        let send = |raw_req: &str| -> String {
            let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
            s.set_read_timeout(Some(std::time::Duration::from_secs(2)))
                .unwrap();
            s.write_all(raw_req.as_bytes()).unwrap();
            let mut resp = String::new();
            let _ = s.read_to_string(&mut resp);
            resp
        };

        let host = format!("127.0.0.1:{port}");
        let r200 = send(&format!(
            "GET {path_part} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"
        ));
        assert!(r200.starts_with("HTTP/1.1 200") && r200.ends_with("0123456789ABCDEF"));

        let r206 = send(&format!("GET {path_part} HTTP/1.1\r\nHost: {host}\r\nRange: bytes=2-5\r\nConnection: close\r\n\r\n"));
        assert!(
            r206.starts_with("HTTP/1.1 206")
                && r206.contains("bytes 2-5/16")
                && r206.ends_with("2345")
        );

        let rsuf = send(&format!("GET {path_part} HTTP/1.1\r\nHost: {host}\r\nRange: bytes=-4\r\nConnection: close\r\n\r\n"));
        assert!(
            rsuf.starts_with("HTTP/1.1 206")
                && rsuf.contains("bytes 12-15/16")
                && rsuf.ends_with("CDEF")
        );

        let r416 = send(&format!("GET {path_part} HTTP/1.1\r\nHost: {host}\r\nRange: bytes=99-\r\nConnection: close\r\n\r\n"));
        assert!(r416.starts_with("HTTP/1.1 416") && r416.contains("bytes */16"));

        let r_bad_tok = send(&format!(
            "GET /wrongtoken/raw/1 HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"
        ));
        assert!(r_bad_tok.starts_with("HTTP/1.1 403"));

        let r_bad_host = send(&format!(
            "GET {path_part} HTTP/1.1\r\nHost: evil.example.com\r\nConnection: close\r\n\r\n"
        ));
        assert!(r_bad_host.starts_with("HTTP/1.1 403"));

        let r_post = send(&format!("POST {path_part} HTTP/1.1\r\nHost: {host}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"));
        assert!(r_post.starts_with("HTTP/1.1 405"));

        #[cfg(unix)]
        {
            let esc_path = path_part.replace("hello.txt", "escape.txt");
            let r_esc = send(&format!(
                "GET {esc_path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"
            ));
            assert!(r_esc.starts_with("HTTP/1.1 403") && !r_esc.contains("TOP_SECRET"));
        }

        LocalMediaServer::release_window(win_id);
        let r_revoked = send(&format!(
            "GET {path_part} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"
        ));
        assert!(r_revoked.starts_with("HTTP/1.1 404"));
        let _ = fs::remove_dir_all(&base);
    }
}
