pub mod fd_passing;
pub mod mach_surface;
pub mod trust;
pub use fd_passing::{
    atomic_swap_paths_apfs, recv_fds_with_payload, send_fds_with_payload,
    sync_staged_app_bundle_atomic, MAX_SCM_RIGHTS_FDS,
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

fn env_nonempty(keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|k| {
        std::env::var(k)
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    })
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

pub fn host_release_arch() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "x86_64"
    }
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
    send_ndjson_ipc(envelope, sock_path, 1200, 800, None, "connect hook socket").map(|_| ())
}

pub fn send_ctl_request(req: &CtlRequest, sock: &Path, timeout_secs: u64) -> Result<CtlResponse> {
    let s = send_ndjson_ipc(
        req,
        sock,
        2000,
        10_000,
        Some(timeout_secs.max(10)),
        "无法连接控制通道",
    )?;
    let mut line = String::new();
    ensure! { BufReader::new(s).read_line(&mut line)? != 0 => "控制通道未返回响应（对端已断开）"; }
    serde_json::from_str(line.trim()).with_context(|| "解析控制通道 JSON 响应失败")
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
    env_nonempty(&["SNAILDOCK_EXPECTED_TEAM_ID"]).or_else(|| {
        read_bundle_codesign_identity(reference_app.filter(|p| p.is_dir())?)
            .ok()?
            .1
    })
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

pub const REQUIRED_MACOS_BUNDLE_BINARIES: &[(&str, &str)] = &[
    ("snaildock", "Contents/MacOS/snaildock"),
    ("snaildock-hook", "Contents/MacOS/snaildock-hook"),
    (
        "snaildock-ui-worker",
        "Contents/Helpers/snaildock-ui-worker",
    ),
    (
        "SnailDockMuxd.app/snaildock-muxd",
        "Contents/Helpers/SnailDockMuxd.app/Contents/MacOS/snaildock-muxd",
    ),
    (
        "SnailDockCored.app/snaildock-cored",
        "Contents/Helpers/SnailDockCored.app/Contents/MacOS/snaildock-cored",
    ),
];

pub fn verify_macos_app_bundle_signature_and_arch_with_team(
    app: &Path,
    expected_version: Option<&str>,
    expected_team: Option<&str>,
    enforce_codesign: bool,
) -> Result<(String, String, Option<String>)> {
    ensure! { app.is_dir() => "更新包目录不存在：{}", app.display(); }
    let bid = read_app_bundle_identifier(app).with_context(|| {
        format!(
            "更新包缺少 Info.plist 或 CFBundleIdentifier：{}",
            app.display()
        )
    })?;
    let ver = read_app_bundle_version(app)
        .ok_or_else(|| anyhow::anyhow!("更新包缺少有效 CFBundleShortVersionString"))?;
    let norm = ver.trim().trim_start_matches('v');
    let parts: Vec<&str> = norm.split('.').collect();
    let exp_v = expected_version
        .map(|s| s.trim().trim_start_matches('v'))
        .filter(|s| !s.is_empty());
    ensure! {
        bid == EXPECTED_BUNDLE_IDENTIFIER => "更新包 Bundle ID 不匹配：期望 {EXPECTED_BUNDLE_IDENTIFIER}，实际 {bid}";
        parts.len() == 3 && parts.iter().all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())) => "更新包版本号格式非法：{ver}";
        exp_v.is_none_or(|e| norm == e) => "更新包版本与清单不匹配：期望 {}，实际 {norm}", exp_v.unwrap_or("");
    }
    for (_, rel) in REQUIRED_MACOS_BUNDLE_BINARIES {
        let p = app.join(rel);
        ensure! { p.is_file() => "更新包缺少必需可执行文件：{}", p.display(); }
    }
    let mut team = None;
    #[cfg(target_os = "macos")]
    if enforce_codesign {
        let host = host_release_arch();
        for (label, rel) in REQUIRED_MACOS_BUNDLE_BINARIES {
            let bin_path = app.join(rel);
            let out = run_macos_tool(
                "/usr/bin/lipo",
                &["-archs"],
                &bin_path,
                "检测更新包二进制架构失败",
                "更新包可执行文件非有效 Mach-O 二进制",
            )?;
            let archs = String::from_utf8_lossy(&out.stdout);
            ensure! { archs.split_whitespace().any(|a| a == host) => "更新包 CPU 架构不匹配：{label} 仅支持 [{}]，当前主机需要 {host}", archs.trim(); }
        }
        run_macos_tool(
            "/usr/bin/codesign",
            &["--verify", "--deep", "--strict"],
            app,
            "校验更新包代码签名失败",
            "更新包代码签名校验未通过",
        )?;
        let (sid, tid) = read_bundle_codesign_identity(app)?;
        ensure! {
            sid.as_deref() == Some(EXPECTED_BUNDLE_IDENTIFIER) => "更新包签名 Identifier 不匹配：期望 {EXPECTED_BUNDLE_IDENTIFIER}，实际 {sid:?}";
            expected_team.is_none_or(|e| tid.as_deref() == Some(e)) => "更新包发布者 TeamIdentifier 不匹配：期望 {}，实际 {tid:?}（已拒绝不可信签名来源）", expected_team.unwrap_or("");
        }
        team = tid;
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (expected_team, enforce_codesign);
    Ok((bid, ver, team))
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
        fs::write(app.join("Contents/Info.plist"), "<key>CFBundleIdentifier</key><string>com.isnailbook.snaildock</string><key>CFBundleShortVersionString</key><string>0.1.0</string>").unwrap();
        for (_, rel) in REQUIRED_MACOS_BUNDLE_BINARIES {
            let p = app.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, b"stub").unwrap();
        }
        assert!(!app.join("Contents/MacOS/snaildock-muxd").exists());
        assert!(!app.join("Contents/MacOS/snaildock-cored").exists());
        let vf = verify_macos_app_bundle_signature_and_arch_with_team;
        let (bid, ver, _) = vf(&app, Some("v0.1.0"), None, false).unwrap();
        let id = EXPECTED_BUNDLE_IDENTIFIER;
        assert_eq!((bid.as_str(), ver.as_str()), (id, "0.1.0"));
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
}
