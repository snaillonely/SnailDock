pub mod daemon;
pub mod fd_passing;
pub mod mach_surface;
pub mod trust;
pub use daemon::*;
pub use fd_passing::{
    atomic_swap_paths_apfs, read_surface_frame, recv_fds_with_payload, send_fds_with_payload,
    write_surface_frame, MAX_SCM_RIGHTS_FDS,
};
pub use mach_surface::*;
pub use trust::*;

use std::{
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, ErrorKind, Write},
    os::unix::{fs::OpenOptionsExt, io::AsRawFd, net::UnixStream},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::atomic::{AtomicU64, AtomicUsize, Ordering},
    time::{Duration, Instant, UNIX_EPOCH},
};

use anyhow::{bail, Context, Result};
use snaildock_domain::{CtlRequest, CtlResponse, HookEnvelope};
use serde::Serialize;

pub const EXPECTED_BUNDLE_IDENTIFIER: &str = "com.isnailbook.snaildock";
pub const MUX_DEFAULT_PROTOCOL_VERSION: u32 = 1;
pub const SHELL_JUMP_DB_ENV: &str = "SNAILDOCK_SHELL_JUMP_DB";
pub const SHELL_JUMP_DB_FILENAME: &str = "directories.json";

#[cfg(target_os = "macos")]
const MONO_CLK: libc::clockid_t = libc::CLOCK_UPTIME_RAW;
#[cfg(not(target_os = "macos"))]
const MONO_CLK: libc::clockid_t = libc::CLOCK_MONOTONIC;

pub struct ConnectionPermit(&'static AtomicUsize);
impl ConnectionPermit {
    pub fn acquire(c: &'static AtomicUsize, lim: usize) -> Option<Self> {
        c.try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
            (n < lim).then_some(n + 1)
        })
        .ok()
        .map(|_| Self(c))
    }
}
impl Drop for ConnectionPermit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

macro_rules! ensure {
    ($($ok:expr => $fmt:literal $(, $arg:expr)*);+ $(;)?) => { $(if !($ok) { bail!($fmt $(, $arg)*); })+ };
}

fn env_path(keys: &[&str]) -> Option<PathBuf> {
    keys.iter()
        .find_map(|k| std::env::var(k).ok().filter(|v| !v.trim().is_empty()))
        .map(PathBuf::from)
}

fn fname<'a>(p: &'a Path, fb: &'a str) -> &'a str {
    p.file_name().and_then(|s| s.to_str()).unwrap_or(fb)
}

fn open_file(path: &Path, append: bool, read: bool, mode: Option<u32>) -> std::io::Result<File> {
    if let Some(p) = path.parent() {
        fs::create_dir_all(p)?;
    }
    let mut o = OpenOptions::new();
    o.create(true).read(read);
    if append {
        o.append(true);
    } else {
        o.write(true).truncate(!read);
    }
    if let Some(m) = mode {
        o.mode(m);
    }
    o.open(path)
}

fn run_macos_tool(bin: &str, args: &[&str], target: &Path, sc: &str, fc: &str) -> Result<Output> {
    let out = Command::new(bin)
        .args(args)
        .arg(target)
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("{sc}：{}", target.display()))?;
    ensure! { out.status.success() => "{fc}（{}）：{}", out.status, String::from_utf8_lossy(&out.stderr).trim(); }
    Ok(out)
}

pub fn app_data_dir() -> PathBuf {
    if let Some(p) = env_path(&["SNAILDOCK_DATA_DIR"]) {
        let _ = fs::create_dir_all(p.join("logs"));
        return p;
    }
    let dir = dirs::data_dir()
        .unwrap_or_else(|| {
            dirs::home_dir()
                .unwrap_or_else(|| "/tmp".into())
                .join("Library/Application Support")
        })
        .join("SnailDock");
    for s in ["", "reviews", "logs", "cache"] {
        let _ = fs::create_dir_all(dir.join(s));
    }
    dir
}

pub fn hook_socket_path() -> PathBuf {
    env_path(&["SNAILDOCK_HOOK_IPC"]).unwrap_or_else(|| app_data_dir().join("snaildock-hook.sock"))
}

pub fn ctl_socket_path() -> PathBuf {
    env_path(&["SNAILDOCK_CTL_IPC"])
        .unwrap_or_else(|| app_data_dir().join("snaildock-ctl.sock"))
}

pub fn shell_jump_db_path() -> PathBuf {
    env_path(&[SHELL_JUMP_DB_ENV])
        .unwrap_or_else(|| app_data_dir().join(SHELL_JUMP_DB_FILENAME))
}

pub fn mux_socket_path() -> PathBuf {
    env_path(&["SNAILDOCK_MUX_SOCK"]).unwrap_or_else(|| {
        app_data_dir().join(format!(
            "snaildock-muxd-v{MUX_DEFAULT_PROTOCOL_VERSION}.sock"
        ))
    })
}

pub fn cored_socket_path() -> PathBuf {
    env_path(&["SNAILDOCK_CORED_SOCK"])
        .unwrap_or_else(|| app_data_dir().join("snaildock-cored-v1.sock"))
}

pub fn shell_control_socket_path() -> PathBuf {
    if let Some(p) = env_path(&["SNAILDOCK_SHELL_CTL_SOCK"]) {
        return p;
    }
    let candidate = app_data_dir().join("snaildock-shell-ctl-v1.sock");
    if candidate.as_os_str().len() <= 96 {
        candidate
    } else {
        let uid = unsafe { libc::getuid() };
        PathBuf::from(format!("/tmp/snaildock-shell-ctl-{uid}.sock"))
    }
}

pub use snaildock_domain::host_release_arch;

fn is_executable_regular_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn normalize_dir_for_prefix(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn infer_cargo_profile_dir_from_exe(exe: &Path) -> Option<PathBuf> {
    let exe_dir = exe.parent()?;
    let dir_name = exe_dir.file_name().and_then(|s| s.to_str());
    match dir_name {
        Some("deps" | "examples") => exe_dir.parent().map(Path::to_path_buf),
        Some("out") => {
            let p1 = exe_dir.parent()?;
            let p2 = p1.parent()?;
            if p2.file_name().and_then(|s| s.to_str()) == Some("build") {
                return p2.parent().map(Path::to_path_buf);
            }
            let p3 = p2.parent()?;
            if p3.file_name().and_then(|s| s.to_str()) == Some("build") {
                return p3.parent().map(Path::to_path_buf);
            }
            None
        }
        _ => Some(exe_dir.to_path_buf()),
    }
}

/// Pure, testable workspace binary resolver supporting Cargo `deps/`, Cargo 1.100+
/// `build/<pkg>/<hash>/out/`, custom `CARGO_TARGET_DIR`, separate `CARGO_BUILD_BUILD_DIR`,
/// `debug`/`release`/custom profiles, explicit `--target <triple>`, and explicit env/JSON driver
/// paths — strictly scoped to the active build's target directory (never falling back to stale
/// repository `target/` leftovers).
pub fn try_locate_workspace_binary_with(
    name: &str,
    current_exe: &Path,
    explicit_override: Option<&Path>,
    cargo_target_dir: Option<&Path>,
    cargo_build_dir: Option<&Path>,
) -> Result<PathBuf> {
    if let Some(ov) = explicit_override {
        ensure! {
            is_executable_regular_file(ov) =>
            "explicitly configured workspace binary '{name}' not found or not executable at {}",
            ov.display();
        }
        return Ok(ov.to_path_buf());
    }

    let canon_exe = fs::canonicalize(current_exe).unwrap_or_else(|_| current_exe.to_path_buf());
    let profile_dir = infer_cargo_profile_dir_from_exe(&canon_exe)
        .or_else(|| infer_cargo_profile_dir_from_exe(current_exe))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "cannot infer Cargo profile directory for '{name}' from test executable {}",
                current_exe.display()
            )
        })?;
    let norm_profile_dir = normalize_dir_for_prefix(&profile_dir);

    let candidate_dir = if let Some(td) = cargo_target_dir {
        let norm_td = normalize_dir_for_prefix(td);
        if norm_profile_dir.starts_with(&norm_td) {
            norm_profile_dir
        } else if let Some(bd) = cargo_build_dir {
            let norm_bd = normalize_dir_for_prefix(bd);
            if let Ok(rel) = norm_profile_dir.strip_prefix(&norm_bd) {
                norm_td.join(rel)
            } else {
                let prof_name = norm_profile_dir
                    .file_name()
                    .ok_or_else(|| anyhow::anyhow!("missing profile component in {}", norm_profile_dir.display()))?;
                norm_td.join(prof_name)
            }
        } else {
            let prof_name = norm_profile_dir
                .file_name()
                .ok_or_else(|| anyhow::anyhow!("missing profile component in {}", norm_profile_dir.display()))?;
            let maybe_triple = norm_profile_dir
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|s| s.to_str())
                .filter(|s| s.matches('-').count() >= 2);
            if let Some(triple) = maybe_triple {
                let triple_dir = norm_td.join(triple).join(prof_name);
                if triple_dir.is_dir() {
                    triple_dir
                } else {
                    norm_td.join(prof_name)
                }
            } else {
                norm_td.join(prof_name)
            }
        }
    } else {
        norm_profile_dir
    };

    let mut cand = candidate_dir.join(name);
    if !is_executable_regular_file(&cand) && name == "snaildock-cored" {
        let ex_cand = candidate_dir.join("examples").join(name);
        if is_executable_regular_file(&ex_cand) {
            cand = ex_cand;
        }
    }
    ensure! {
        is_executable_regular_file(&cand) =>
        "compiled workspace binary '{name}' not found at {} (current_exe={}); pre-build `-p {name}` in the active CARGO_TARGET_DIR/profile first",
        cand.display(),
        current_exe.display();
    }
    Ok(cand)
}

pub fn try_locate_workspace_binary(name: &str) -> Result<PathBuf> {
    let upper: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    let underscored = name.replace('-', "_");
    let explicit_keys = [
        format!("SNAILDOCK_TEST_BIN_{upper}"),
        format!("CARGO_BIN_EXE_{name}"),
        format!("CARGO_BIN_EXE_{underscored}"),
    ];
    let explicit = explicit_keys
        .iter()
        .find_map(|k| std::env::var(k).ok().filter(|v| !v.trim().is_empty()))
        .map(PathBuf::from);
    let target_dir = env_path(&["CARGO_TARGET_DIR"]);
    let build_dir = env_path(&["CARGO_BUILD_BUILD_DIR"]);
    let cur_exe = std::env::current_exe().context("resolve std::env::current_exe()")?;
    try_locate_workspace_binary_with(
        name,
        &cur_exe,
        explicit.as_deref(),
        target_dir.as_deref(),
        build_dir.as_deref(),
    )
}

pub fn locate_workspace_binary(name: &str) -> PathBuf {
    try_locate_workspace_binary(name).unwrap_or_else(|err| panic!("{err}"))
}

pub fn file_build_signature(path: &Path) -> Option<String> {
    let m = fs::metadata(path).ok()?;
    let t = m.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    Some(format!("{}:{}:{}", m.len(), t.as_secs(), t.subsec_nanos()))
}

pub fn format_muxd_build_id(version: &str, binary_path: &Path) -> String {
    file_build_signature(binary_path).map_or_else(|| version.into(), |s| format!("{version}:{s}"))
}

pub fn build_open_app_launch_args(
    app_bundle: &Path,
    envs: &[(&str, &str)],
    app_args: &[String],
    background: bool,
) -> Vec<String> {
    let mut a = vec!["-n".into()];
    if background {
        a.push("-g".into());
    }
    a.push("-F".into());
    for (k, v) in envs {
        a.extend(["--env".into(), format!("{k}={v}")]);
    }
    a.extend(["-a".into(), app_bundle.to_string_lossy().into_owned()]);
    if !app_args.is_empty() {
        a.push("--args".into());
        a.extend(app_args.iter().cloned());
    }
    a
}

pub fn monotonic_ms() -> u64 {
    let mut ts: libc::timespec = unsafe { std::mem::zeroed() };
    if unsafe { libc::clock_gettime(MONO_CLK, &mut ts) } != 0 {
        return 0;
    }
    (ts.tv_sec.max(0) as u64)
        .saturating_mul(1000)
        .saturating_add(ts.tv_nsec.max(0) as u64 / 1_000_000)
}

pub fn is_pid_alive(pid: u32) -> bool {
    match i32::try_from(pid) {
        Ok(p) if p > 0 => {
            (unsafe { libc::kill(p, 0) }) == 0
                || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
        }
        _ => false,
    }
}

#[cfg(target_os = "macos")]
pub fn macos_list_uid_pids() -> Vec<u32> {
    let uid = unsafe { libc::getuid() };
    let call = |p, l| unsafe { libc::proc_listpids(4, uid, p, l) };
    let est = call(std::ptr::null_mut(), 0);
    let cap = if est > 0 {
        (est as usize / 4).max(64) + 64
    } else {
        256
    };
    let mut buf = vec![0i32; cap];
    let n = call(buf.as_mut_ptr().cast(), (cap * 4) as i32);
    if n <= 0 {
        return Vec::new();
    }
    buf[..(n as usize / 4).min(cap)]
        .iter()
        .filter_map(|&p| (p > 0).then_some(p as u32))
        .collect()
}

pub fn try_flock_exclusive(file: &File) -> std::io::Result<bool> {
    loop {
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(true);
        }
        let err = std::io::Error::last_os_error();
        #[allow(unreachable_patterns)]
        match err.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(libc::EWOULDBLOCK | libc::EAGAIN) => return Ok(false),
            _ => return Err(err),
        }
    }
}

pub fn write_atomic(path: &Path, contents: &[u8]) -> Result<()> {
    write_atomic_impl(path, contents, false)
}

pub fn write_atomic_durable(path: &Path, bytes: &[u8]) -> Result<()> {
    write_atomic_impl(path, bytes, true)
}

pub fn write_json_durable<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    write_atomic_durable(path, &serde_json::to_vec_pretty(value)?)
}

const OFFLINE_HOOK_QUEUE_MAX_EVENTS: usize = 2048;
const OFFLINE_HOOK_QUEUE_MAX_BYTES: usize = 4 * 1024 * 1024;

pub fn generate_hook_event_id() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};

    static HOOK_SEQ: AtomicU64 = AtomicU64::new(1);
    let now_ns = std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let pid = std::process::id();
    let seq = HOOK_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u128(now_ns);
    hasher.write_u32(pid);
    hasher.write_u64(seq);
    format!(
        "hk_{}_{pid}_{:016x}_{seq}",
        (now_ns / 1_000_000) as u64,
        hasher.finish()
    )
}

pub fn offline_hook_queue_dir(sock_path: &Path) -> PathBuf {
    let base = sock_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(app_data_dir);
    base.join("hooks")
}

pub fn offline_hook_queue_path(sock_path: &Path) -> PathBuf {
    offline_hook_queue_dir(sock_path).join("pending_hooks.ndjson")
}

fn ensure_private_hook_dir(dir: &Path) -> Result<()> {
    if let Ok(meta) = fs::symlink_metadata(dir) {
        ensure! { !meta.file_type().is_symlink() => "refusing symlinked hook queue dir {}", dir.display(); }
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let my_uid = unsafe { libc::geteuid() };
            ensure! { meta.uid() == my_uid => "refusing hook queue dir owned by uid {} != {}", meta.uid(), my_uid; }
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
        }
        return Ok(());
    }
    fs::create_dir_all(dir)
        .with_context(|| format!("create private hook queue dir {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("chmod 0700 {}", dir.display()))?;
    }
    Ok(())
}

fn verify_private_regular_file_if_exists(path: &Path) -> Result<()> {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return Ok(());
    };
    ensure! {
        !meta.file_type().is_symlink() && meta.is_file() =>
        "refusing non-regular hook queue file {}",
        path.display();
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let my_uid = unsafe { libc::geteuid() };
        ensure! { meta.uid() == my_uid => "refusing hook queue file owned by uid {} != {}", meta.uid(), my_uid; }
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

fn with_offline_hook_queue_lock<T>(
    sock_path: &Path,
    f: impl FnOnce(&Path) -> Result<T>,
) -> Result<T> {
    let dir = offline_hook_queue_dir(sock_path);
    ensure_private_hook_dir(&dir)?;
    let lock_path = dir.join("pending_hooks.lock");
    verify_private_regular_file_if_exists(&lock_path)?;
    let mut opts = OpenOptions::new();
    opts.create(true).read(true).write(true);
    #[cfg(unix)]
    {
        opts.mode(0o600);
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    let lf = opts
        .open(&lock_path)
        .with_context(|| format!("open hook queue lock {}", lock_path.display()))?;
    let dl = Instant::now() + Duration::from_secs(2);
    while !try_flock_exclusive(&lf)? {
        ensure! { Instant::now() < dl => "hook queue lock timed out at {}", lock_path.display(); }
        std::thread::sleep(Duration::from_millis(10));
    }
    let queue_path = dir.join("pending_hooks.ndjson");
    let res = (|| {
        verify_private_regular_file_if_exists(&queue_path)?;
        f(&queue_path)
    })();
    unsafe {
        let _ = libc::flock(lf.as_raw_fd(), libc::LOCK_UN);
    }
    res
}

pub fn enqueue_offline_hook_envelope(envelope: &HookEnvelope, sock_path: &Path) -> Result<()> {
    let mut env = envelope.clone();
    if env.event_id.trim().is_empty() {
        env.event_id = generate_hook_event_id();
    }
    let line = serde_json::to_string(&env)?;
    ensure! {
        line.len() <= 512 * 1024 =>
        "hook envelope exceeds offline queue single-event limit ({} bytes)",
        line.len();
    }
    with_offline_hook_queue_lock(sock_path, |queue_path| {
        let existing = if queue_path.exists() {
            fs::read_to_string(queue_path).unwrap_or_default()
        } else {
            String::new()
        };
        let mut lines: Vec<&str> = existing
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        // Fast path: if well under bounds, append directly with 0600 + O_NOFOLLOW + fsync.
        if lines.len() + 1 <= OFFLINE_HOOK_QUEUE_MAX_EVENTS
            && existing.len() + line.len() + 1 <= OFFLINE_HOOK_QUEUE_MAX_BYTES
        {
            let mut opts = OpenOptions::new();
            opts.create(true).append(true);
            #[cfg(unix)]
            {
                opts.mode(0o600);
                opts.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
            }
            let mut f = opts
                .open(queue_path)
                .with_context(|| format!("open offline hook queue {}", queue_path.display()))?;
            f.write_all(line.as_bytes())?;
            f.write_all(b"\n")?;
            f.sync_all()?;
            return Ok(());
        }
        // Bounded ring rotation: drop oldest events to stay within event & byte caps.
        let mut total_bytes = lines.iter().map(|l| l.len() + 1).sum::<usize>() + line.len() + 1;
        while !lines.is_empty()
            && (lines.len() + 1 > OFFLINE_HOOK_QUEUE_MAX_EVENTS
                || total_bytes > OFFLINE_HOOK_QUEUE_MAX_BYTES)
        {
            let removed = lines.remove(0);
            total_bytes = total_bytes.saturating_sub(removed.len() + 1);
        }
        let mut out = String::with_capacity(total_bytes);
        for l in lines {
            out.push_str(l);
            out.push('\n');
        }
        out.push_str(&line);
        out.push('\n');
        write_atomic_durable(queue_path, out.as_bytes())
    })
}

pub fn drain_offline_hook_envelopes(sock_path: &Path) -> Result<Vec<HookEnvelope>> {
    let dir = offline_hook_queue_dir(sock_path);
    if !dir.exists() {
        return Ok(Vec::new());
    }
    with_offline_hook_queue_lock(sock_path, |queue_path| {
        if !queue_path.exists() {
            return Ok(Vec::new());
        }
        let raw = fs::read_to_string(queue_path)
            .with_context(|| format!("read offline hook queue {}", queue_path.display()))?;
        let mut out = Vec::new();
        for line in raw.lines().map(str::trim).filter(|l| !l.is_empty()) {
            if let Ok(mut env) = serde_json::from_str::<HookEnvelope>(line) {
                if env.event_id.trim().is_empty() {
                    env.event_id = generate_hook_event_id();
                }
                out.push(env);
            }
        }
        let _ = fs::remove_file(queue_path);
        Ok(out)
    })
}

fn send_ndjson_ipc<T: Serialize>(
    payload: &T,
    sock: &Path,
    retry_ms: u64,
    wt_ms: u64,
    rt_secs: Option<u64>,
    ctx: &str,
) -> Result<UnixStream> {
    let mut s = connect_unix_with_retry(sock, Duration::from_millis(retry_ms))
        .with_context(|| format!("{ctx} {}", sock.display()))?;
    let _ = s.set_write_timeout(Some(Duration::from_millis(wt_ms)));
    if let Some(rs) = rt_secs {
        let _ = s.set_read_timeout(Some(Duration::from_secs(rs)));
    }
    let mut b = serde_json::to_vec(payload)?;
    b.push(b'\n');
    s.write_all(&b)?;
    s.flush()?;
    Ok(s)
}

pub fn send_hook_envelope(envelope: &HookEnvelope, sock_path: &Path) -> Result<()> {
    let mut env = envelope.clone();
    if env.event_id.trim().is_empty() {
        env.event_id = generate_hook_event_id();
    }
    match send_ndjson_ipc(&env, sock_path, 400, 800, None, "connect hook socket") {
        Ok(_) => Ok(()),
        Err(_) => enqueue_offline_hook_envelope(&env, sock_path),
    }
}

pub fn send_ctl_request(req: &CtlRequest, sock: &Path, timeout_secs: u64) -> Result<CtlResponse> {
    let total_timeout = Duration::from_secs(timeout_secs.max(10));
    let deadline = Instant::now() + total_timeout;
    let mut handoff_retries = 0u32;
    loop {
        let rem_secs = deadline
            .saturating_duration_since(Instant::now())
            .as_secs()
            .max(1);
        let mut s = match connect_unix_with_retry(sock, Duration::from_millis(1200)) {
            Ok(s) => s,
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::NotFound | ErrorKind::ConnectionRefused
                ) =>
            {
                return Ok(CtlResponse {
                    ok: false,
                    error: Some(format!(
                        "app_offline: SnailDock App 未运行，控制通道当前离线（{}）",
                        sock.display()
                    )),
                    data: serde_json::json!({
                        "offline": true,
                        "code": "app_offline",
                    }),
                });
            }
            Err(e) => {
                return Err(e).with_context(|| format!("无法连接控制通道 {}", sock.display()));
            }
        };
        let _ = s.set_write_timeout(Some(Duration::from_secs(10)));
        let _ = s.set_read_timeout(Some(Duration::from_secs(rem_secs)));
        let mut b = serde_json::to_vec(req)?;
        b.push(b'\n');
        if let Err(e) = s.write_all(&b).and_then(|_| s.flush()) {
            if handoff_retries < 6 && Instant::now() < deadline {
                handoff_retries += 1;
                std::thread::sleep(Duration::from_millis(35));
                continue;
            }
            return Err(e).with_context(|| "向控制通道写入请求失败");
        }
        let mut line = String::new();
        let n = BufReader::new(s).read_line(&mut line).unwrap_or(0);
        if n == 0 {
            if handoff_retries < 6 && Instant::now() < deadline {
                handoff_retries += 1;
                std::thread::sleep(Duration::from_millis(35));
                continue;
            }
            bail!("控制通道未返回响应（对端已断开）");
        }
        let resp: CtlResponse =
            serde_json::from_str(line.trim()).with_context(|| "解析控制通道 JSON 响应失败")?;
        let is_handoff_retry = resp
            .data
            .get("handoff_retry")
            .and_then(|v| v.as_bool())
            == Some(true)
            || resp.data.get("code").and_then(|v| v.as_str()) == Some("handoff_retry");
        if is_handoff_retry && handoff_retries < 8 && Instant::now() < deadline {
            handoff_retries += 1;
            std::thread::sleep(Duration::from_millis(35));
            continue;
        }
        return Ok(resp);
    }
}

pub fn read_plist_string(app_bundle: &Path, key_name: &str) -> Option<String> {
    let p = fs::read_to_string(app_bundle.join("Contents/Info.plist")).ok()?;
    let v = p
        .split_once(&format!("<key>{key_name}</key>"))?
        .1
        .split_once("<string>")?
        .1
        .split_once("</string>")?
        .0
        .trim();
    (!v.is_empty()).then(|| v.into())
}

pub fn read_app_bundle_identifier(app_bundle: &Path) -> Option<String> {
    read_plist_string(app_bundle, "CFBundleIdentifier")
}

pub fn read_app_bundle_version(app_bundle: &Path) -> Option<String> {
    read_plist_string(app_bundle, "CFBundleShortVersionString")
}

pub fn read_app_bundle_build(app_bundle: &Path) -> Option<u64> {
    read_plist_string(app_bundle, "CFBundleVersion")?.parse().ok()
}

/// Verify that a connected Unix domain socket peer belongs to the same effective UID as this
/// process (using `getpeereid` on macOS/BSD).
pub fn verify_unix_peer_same_uid(stream: &UnixStream) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        let mut euid: libc::uid_t = 0;
        let mut egid: libc::gid_t = 0;
        let rc = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut euid, &mut egid) };
        if rc != 0 {
            bail!(
                "getpeereid failed on control socket: {}",
                std::io::Error::last_os_error()
            );
        }
        let my_uid = unsafe { libc::geteuid() };
        if euid != my_uid {
            bail!("rejected control socket peer uid {euid} != expected {my_uid}");
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = stream;
    Ok(())
}

pub fn parse_codesign_identity(stderr: &str) -> (Option<String>, Option<String>) {
    let pick = |pfx: &str, skip: bool| {
        stderr
            .lines()
            .rev()
            .filter_map(|l| l.trim().strip_prefix(pfx).map(str::trim))
            .find(|v| !(v.is_empty() || (skip && v.eq_ignore_ascii_case("not set"))))
            .map(String::from)
    };
    (pick("Identifier=", false), pick("TeamIdentifier=", true))
}

pub fn read_bundle_codesign_identity(
    app_bundle: &Path,
) -> Result<(Option<String>, Option<String>)> {
    let out = run_macos_tool(
        "/usr/bin/codesign",
        &["-dvv"],
        app_bundle,
        "读取应用包签名信息失败",
        "应用包缺少有效代码签名",
    )?;
    Ok(parse_codesign_identity(&String::from_utf8_lossy(
        &out.stderr,
    )))
}

pub fn resolve_expected_team_identifier(reference_app: Option<&Path>) -> Option<String> {
    read_bundle_codesign_identity(reference_app.filter(|p| p.is_dir())?)
        .ok()?
        .1
}

fn write_atomic_impl(path: &Path, bytes: &[u8], durable: bool) -> Result<()> {
    static TMP_SEQ: AtomicU64 = AtomicU64::new(1);
    let (pid, ms, seq) = (
        std::process::id(),
        monotonic_ms(),
        TMP_SEQ.fetch_add(1, Ordering::Relaxed),
    );
    let tmp = path.with_file_name(format!(".{}.{pid}.{ms}.{seq}.tmp", fname(path, "data")));
    let res: Result<()> = (|| {
        {
            let mut f = open_file(&tmp, false, false, durable.then_some(0o600))
                .with_context(|| format!("create temp file {}", tmp.display()))?;
            f.write_all(bytes)?;
            if durable {
                f.sync_all()?;
            }
        }
        fs::rename(&tmp, path)
            .with_context(|| format!("atomic rename {} -> {}", tmp.display(), path.display()))?;
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res?;
    if durable {
        if let Some(Ok(d)) = path.parent().map(File::open) {
            let _ = d.sync_all();
        }
    }
    Ok(())
}

pub fn with_advisory_lock<T, F: FnOnce() -> Result<T>>(target_path: &Path, f: F) -> Result<T> {
    let lp = target_path.with_file_name(format!("{}.lock", fname(target_path, "store")));
    let lf = open_file(&lp, false, true, None)?;
    let dl = Instant::now() + Duration::from_millis(500);
    while !try_flock_exclusive(&lf)? {
        ensure! { Instant::now() < dl => "advisory lock timed out for {}", lp.display(); }
        std::thread::sleep(Duration::from_millis(10));
    }
    let res = f();
    unsafe {
        let _ = libc::flock(lf.as_raw_fd(), libc::LOCK_UN);
    }
    res
}

pub fn connect_unix_with_retry(
    socket_path: &Path,
    max_wait: Duration,
) -> std::io::Result<UnixStream> {
    let (mut dl, mut ms) = (None, 30u64);
    loop {
        let e = match UnixStream::connect(socket_path) {
            Ok(s) => return Ok(s),
            Err(e) => e,
        };
        if !matches!(e.kind(), ErrorKind::ConnectionRefused | ErrorKind::NotFound)
            || max_wait.is_zero()
        {
            return Err(e);
        }
        let end = *dl.get_or_insert_with(|| {
            let ok = socket_path.exists();
            Instant::now() + if ok { max_wait } else { Duration::ZERO }
        });
        if Instant::now() >= end {
            return Err(e);
        }
        std::thread::sleep(Duration::from_millis(ms));
        ms = (ms + 25).min(100);
    }
}

pub type CrashLogExtraFn = Box<dyn Fn(&str, &str, &str) + Send + Sync>;

pub fn install_crash_log_panic_hook(
    crash_log_path: PathBuf,
    proc_name: &'static str,
    extra_log: Option<CrashLogExtraFn>,
) {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let th = std::thread::current()
            .name()
            .unwrap_or("unnamed")
            .to_string();
        let loc = info.location().map_or_else(
            || "unknown".into(),
            |l| format!("{}:{}:{}", l.file(), l.line(), l.column()),
        );
        let pl = info.payload();
        let msg = pl
            .downcast_ref::<&str>()
            .map(|s| (*s).to_string())
            .or_else(|| pl.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "non-string panic payload".into())
            .replace('\n', " ");
        if let Some(ref extra) = extra_log {
            extra(&th, &loc, &msg);
        }
        if let Ok(mut f) = open_file(&crash_log_path, true, false, None) {
            let (now, pid) = (chrono::Utc::now().to_rfc3339(), std::process::id());
            let _ = writeln!(
                f,
                "[{now}] pid={pid} proc={proc_name} thread={th} loc={loc} panic={msg}"
            );
        }
        prev(info);
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sys_primitives_atomic_lock_plist_codesign_and_permits() {
        static CNT: AtomicUsize = AtomicUsize::new(0);
        let p1 = ConnectionPermit::acquire(&CNT, 1).unwrap();
        assert!(ConnectionPermit::acquire(&CNT, 1).is_none());
        drop(p1);
        assert!(ConnectionPermit::acquire(&CNT, 1).is_some() && is_pid_alive(std::process::id()));
        assert!(
            !is_pid_alive(0)
                && !is_pid_alive(u32::MAX)
                && !is_pid_alive((i32::MAX as u32) + 1)
                && monotonic_ms() > 0
                && matches!(host_release_arch(), "arm64" | "x86_64")
        );
        let tmp = std::env::temp_dir().join(format!("snaildock-sys-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let t = tmp.join("a.json");
        write_atomic(&t, b"hello").unwrap();
        write_json_durable(&t, &serde_json::json!({"ok": true})).unwrap();
        assert!(
            file_build_signature(&t).is_some()
                && format_muxd_build_id("0.1.0", &t).starts_with("0.1.0:")
        );
        with_advisory_lock(&t, || Ok(())).unwrap();
        let app = tmp.join("Test.app");
        fs::create_dir_all(app.join("Contents")).unwrap();
        fs::write(app.join("Contents/Info.plist"), "<key>CFBundleIdentifier</key><string>com.isnailbook.snaildock</string><key>CFBundleShortVersionString</key><string>0.1.0</string><key>CFBundleVersion</key><string>42</string>").unwrap();
        assert_eq!(read_app_bundle_identifier(&app).as_deref(), Some(EXPECTED_BUNDLE_IDENTIFIER));
        assert_eq!(read_app_bundle_version(&app).as_deref(), Some("0.1.0"));
        assert_eq!(read_app_bundle_build(&app), Some(42));
        let id = EXPECTED_BUNDLE_IDENTIFIER;
        let pc = parse_codesign_identity;
        assert_eq!(
            pc("Identifier=com.isnailbook.snaildock\nTeamIdentifier=ABC123\n"),
            (Some(id.into()), Some("ABC123".into()))
        );
        assert_eq!(pc("TeamIdentifier=not set\n"), (None, None));
        let args = build_open_app_launch_args(&app, &[("K", "V")], &["--flag".into()], true);
        assert!(args.contains(&"-g".to_string()) && args.contains(&"K=V".to_string()));
        let prev_data = std::env::var_os("SNAILDOCK_DATA_DIR");
        let prev_jump = std::env::var_os(SHELL_JUMP_DB_ENV);
        let custom_jump = tmp.join("custom-jump.json");
        unsafe {
            std::env::set_var("SNAILDOCK_DATA_DIR", &tmp);
            std::env::set_var(SHELL_JUMP_DB_ENV, &custom_jump);
        }
        assert_eq!(shell_jump_db_path(), custom_jump);
        unsafe {
            std::env::set_var(SHELL_JUMP_DB_ENV, "   ");
        }
        assert_eq!(shell_jump_db_path(), tmp.join(SHELL_JUMP_DB_FILENAME));
        unsafe {
            match prev_data {
                Some(v) => std::env::set_var("SNAILDOCK_DATA_DIR", v),
                None => std::env::remove_var("SNAILDOCK_DATA_DIR"),
            }
            match prev_jump {
                Some(v) => std::env::set_var(SHELL_JUMP_DB_ENV, v),
                None => std::env::remove_var(SHELL_JUMP_DB_ENV),
            }
        }
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn concurrent_write_atomic_leaves_no_tmp_and_handoff_retry_connects() {
        let dir = std::env::temp_dir().join(format!("snaildock-sys-conc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("state.json");
        let handles: Vec<_> = (0..8)
            .map(|tid| {
                let p = target.clone();
                std::thread::spawn(move || {
                    for iter in 0..25 {
                        let body = format!("{{\"t\":{tid},\"i\":{iter}}}");
                        write_atomic(&p, body.as_bytes()).unwrap();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let final_txt = fs::read_to_string(&target).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&final_txt).unwrap();
        assert!(parsed.get("t").is_some() && parsed.get("i").is_some());
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "leftover tmp files: {leftovers:?}");

        // Verify transient socket-rebind retry succeeds when stale socket path exists
        let sock = dir.join("retry.sock");
        drop(std::os::unix::net::UnixListener::bind(&sock).unwrap());
        let sock_bg = sock.clone();
        let listener_thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            let _ = fs::remove_file(&sock_bg);
            let listener = std::os::unix::net::UnixListener::bind(&sock_bg).unwrap();
            let _ = listener.accept();
        });
        let stream = connect_unix_with_retry(&sock, Duration::from_secs(2));
        assert!(stream.is_ok(), "retry connect failed: {stream:?}");
        drop(stream);
        listener_thread.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn offline_hook_queue_fifo_permissions_and_ctl_offline_handoff_retry() {
        use std::os::unix::fs::PermissionsExt;
        use snaildock_domain::CtlCommand;

        let dir = std::env::temp_dir().join(format!(
            "snaildock-sys-hookq-{}-{}",
            std::process::id(),
            monotonic_ms()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let hook_sock = dir.join("snaildock-hook.sock");
        let ctl_sock = dir.join("snaildock-ctl.sock");

        // 1. Offline hooks append to 0700/0600 private queue and drain in FIFO order.
        for idx in 0..3 {
            let env = HookEnvelope {
                event_id: if idx == 0 {
                    String::new()
                } else {
                    format!("ev-fixed-{idx}")
                },
                agent_kind: "claude".into(),
                event_name: format!("Event{idx}"),
                native_session_id: Some(format!("nid-{idx}")),
                managed_session_id: Some("sess-1".into()),
                surface_id: None,
                account_id: None,
                tty_name: None,
                cwd: None,
                model: None,
                model_display_name: None,
                payload: serde_json::json!({"seq": idx}),
                sent_at_ms: 1000 + idx,
            };
            send_hook_envelope(&env, &hook_sock).unwrap();
        }
        let qdir = offline_hook_queue_dir(&hook_sock);
        let qpath = offline_hook_queue_path(&hook_sock);
        assert_eq!(fs::metadata(&qdir).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(fs::metadata(&qpath).unwrap().permissions().mode() & 0o777, 0o600);

        let drained = drain_offline_hook_envelopes(&hook_sock).unwrap();
        assert_eq!(drained.len(), 3);
        assert!(drained[0].event_id.starts_with("hk_"));
        assert_eq!(drained[1].event_id, "ev-fixed-1");
        assert_eq!(drained[2].event_id, "ev-fixed-2");
        assert_eq!(drained[0].event_name, "Event0");
        assert_eq!(drained[1].event_name, "Event1");
        assert_eq!(drained[2].event_name, "Event2");
        assert!(drain_offline_hook_envelopes(&hook_sock).unwrap().is_empty());

        // 2. Offline CTL returns structured `app_offline` response instead of hanging.
        let ping_req = CtlRequest {
            caller_token: None,
            command: CtlCommand::Ping,
        };
        let offline_resp = send_ctl_request(&ping_req, &ctl_sock, 5).unwrap();
        assert!(!offline_resp.ok);
        assert_eq!(
            offline_resp.data.get("code").and_then(|v| v.as_str()),
            Some("app_offline")
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn p1_09_locate_workspace_binary_supports_deps_build_out_triples_and_rejects_stale_fallback() {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!(
            "snaildock-p1-09-locator-{}-{}",
            std::process::id(),
            monotonic_ms()
        ));
        let _ = fs::remove_dir_all(&root);
        let mk_exec = |p: &Path| {
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, b"#!/bin/sh\nexit 0\n").unwrap();
            fs::set_permissions(p, fs::Permissions::from_mode(0o755)).unwrap();
        };

        // 1. Cargo <=1.99 `<target>/debug/deps/<test_exe>` layout.
        let t1 = root.join("t-deps");
        let exe1 = t1.join("debug/deps/r07-1234");
        let bin1 = t1.join("debug/snaildock-muxd");
        mk_exec(&exe1);
        mk_exec(&bin1);
        assert_eq!(
            try_locate_workspace_binary_with("snaildock-muxd", &exe1, None, Some(&t1), None)
                .unwrap(),
            normalize_dir_for_prefix(&t1).join("debug/snaildock-muxd")
        );

        // 2. Cargo 1.100+ `<target>/debug/build/<pkg>/<hash>/out/<test_exe>` layout
        //    even when `<target>/debug/build/snaildock` exists as a directory!
        let t2 = root.join("t-build-out");
        let exe2 = t2.join("debug/build/snaildock-shell/cb25745327cece2a/out/r10-cb257453");
        let bin2 = t2.join("debug/snaildock");
        fs::create_dir_all(t2.join("debug/build/snaildock/deadbeef/out")).unwrap();
        mk_exec(&exe2);
        mk_exec(&bin2);
        assert_eq!(
            try_locate_workspace_binary_with("snaildock", &exe2, None, Some(&t2), None).unwrap(),
            normalize_dir_for_prefix(&t2).join("debug/snaildock")
        );

        // 3. Explicit `--target aarch64-apple-darwin` + `--release` + separate `CARGO_BUILD_BUILD_DIR`.
        let t3_target = root.join("t-explicit-target");
        let t3_build = root.join("t-explicit-build");
        let exe3 = t3_build
            .join("aarch64-apple-darwin/release/build/snaildock-update/e225b8/out/r12-e225b8");
        let bin3 = t3_target.join("aarch64-apple-darwin/release/snaildock");
        // Place a decoy in `debug` to prove profile isolation (`release` test MUST NOT use `debug`!).
        mk_exec(&t3_target.join("aarch64-apple-darwin/debug/snaildock"));
        mk_exec(&exe3);
        mk_exec(&bin3);
        assert_eq!(
            try_locate_workspace_binary_with(
                "snaildock",
                &exe3,
                None,
                Some(&t3_target),
                Some(&t3_build),
            )
            .unwrap(),
            normalize_dir_for_prefix(&t3_target).join("aarch64-apple-darwin/release/snaildock")
        );

        // 4. Stale artifact in another target dir MUST NOT be picked when active CARGO_TARGET_DIR is empty!
        let t4_empty = root.join("t-empty");
        fs::create_dir_all(t4_empty.join("debug")).unwrap();
        let err =
            try_locate_workspace_binary_with("snaildock-muxd", &exe1, None, Some(&t4_empty), None)
                .unwrap_err();
        assert!(
            err.to_string().contains("t-empty/debug/snaildock-muxd"),
            "unexpected error: {err}"
        );

        // 5. Explicit JSON/driver override succeeds when executable and fails closed when missing.
        let custom = root.join("custom-driver/snaildock-cored");
        mk_exec(&custom);
        assert_eq!(
            try_locate_workspace_binary_with(
                "snaildock-cored",
                &exe2,
                Some(&custom),
                Some(&t4_empty),
                None,
            )
            .unwrap(),
            custom
        );
        assert!(try_locate_workspace_binary_with(
            "snaildock-cored",
            &exe2,
            Some(&root.join("missing-bin")),
            Some(&t2),
            None,
        )
        .is_err());

        let _ = fs::remove_dir_all(&root);
    }
}
