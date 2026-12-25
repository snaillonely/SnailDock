use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsStr;
use std::io::{BufRead, BufReader};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{
    AtomicBool, AtomicI32, AtomicUsize,
    Ordering::{AcqRel, Acquire, Relaxed, Release},
};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};
use std::{env, fs};

use anyhow::{bail, Context, Result};
use snaildock_domain::AgentKind;
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};

pub use snaildock_sys::*;

pub mod handoff;
#[cfg(target_os = "macos")]
mod macos_appkit;
pub mod media_server;
pub mod webview;

#[cfg(not(target_os = "macos"))]
mod macos_appkit {
    use super::*;
    macro_rules! stubs {
        ($($vis:vis fn $name:ident($($arg:pat_param: $ty:ty),*) $(-> $ret:ty)? { $body:expr })*) => {
            $($vis fn $name($($arg: $ty),*) $(-> $ret)? { $body })*
        };
    }
    stubs! {
        pub(crate) fn lookup_bound_nswindow_ptr(_: u64) -> Option<usize> { None }
        pub fn stage_clipboard_image_to_temp() -> Option<PathBuf> { None }
        pub fn macos_prefers_reduced_motion() -> bool { false }
        pub fn macos_is_frontmost_this_app_bundle() -> bool { true }
        pub fn perform_haptic_feedback() { () }
        pub fn bring_all_windows_to_front() { () }
        pub fn apply_macos_native_menu_polish() { () }
        pub fn macos_display_local_visible_rect_for_uuid(_: Option<&str>) -> Option<(f64, f64, f64, f64)> { None }
        pub fn macos_display_uuid_for_cg_id(_: u32) -> Option<String> { None }
        pub fn list_macos_displays() -> Vec<DisplayInfo> { Vec::new() }
        pub fn macos_display_env_epoch() -> u64 { 1 }
        pub fn macos_occlusion_epoch() -> u64 { 1 }
        pub fn is_macos_dark_mode() -> bool { true }
        pub fn cached_key_window_display_snapshot() -> KeyWindowDisplaySnapshot { Default::default() }
        pub fn cached_window_display_snapshot(_: u64) -> KeyWindowDisplaySnapshot { Default::default() }
        pub fn bind_macos_window_uid_with_size_hint(_: u64, _: bool, _: f32, _: f32) { () }
        pub fn bind_macos_window_uid_to_key_window(_: u64) { () }
        pub fn release_macos_window_uid_tracking(_: u64) { () }
        pub fn is_macos_window_occluded(_: u64) -> bool { false }
        pub fn query_live_macos_window_geometry(_: u64) -> Option<LiveMacosWindowGeometry> { None }
        pub fn move_key_window_to_next_display() -> Result<String, String> { Err("当前平台不支持跨屏移动".into()) }
        pub fn macos_prepare_app_for_fullscreen_restore() { () }
        pub fn macos_begin_hidden_fullscreen_launch() -> bool { false }
        pub fn macos_is_fullscreen_transition_in_progress() -> bool { false }
        pub fn macos_is_window_fullscreen_transition_in_progress(_: u64) -> bool { false }
        pub fn macos_take_window_fullscreen_failed(_: u64) -> bool { false }
        pub fn macos_request_window_enter_fullscreen(_: u64, _: bool) -> u8 { 0 }
        pub fn macos_has_pending_hidden_fullscreen_windows() -> bool { false }
        pub fn macos_reveal_hidden_fullscreen_windows() { () }
        pub fn macos_reveal_hidden_fullscreen_windows_active(_: bool) { () }
        pub fn macos_reveal_hidden_fullscreen_windows_background() { () }
        pub fn probe_macos_permissions_detailed() -> MacOsPermissionsReport { MacOsPermissionsReport { accessibility_trusted: false, screen_recording_granted: false, full_disk_access: false, notifications_available: Path::new("/usr/bin/osascript").exists(), running_as_app_bundle: false } }
        pub fn trash_item_at_path(p: &Path) -> Result<(), String> { Err(if !p.exists() { "目标文件或目录不存在" } else { "当前平台不支持原生废纸篓" }.into()) }
    }
}

pub use handoff::{
    acquire_global_instance_lock, release_global_instance_lock,
    verify_macos_app_bundle_signature_and_arch, SingleInstanceLockGuard,
};
pub use macos_appkit::*;
pub use media_server::*;
pub use webview::*;

static REMOTE_WORKER_MODE: AtomicBool = AtomicBool::new(false);

/// Mark this process as a Dock-free, WindowServer-free Tier 2 UI Worker so local AppKit helpers
/// (`NSApplication::sharedApplication`, `NSScreen`, `WKWebView`, observers) are never invoked.
pub fn set_remote_worker_mode(enabled: bool) {
    REMOTE_WORKER_MODE.store(enabled, Release);
}

/// Return true when running inside a Tier 2 remote UI worker process.
pub fn is_remote_worker_mode() -> bool {
    REMOTE_WORKER_MODE.load(Acquire)
}

pub(crate) const AGENT_ICON_AGY_SVG: &str = include_str!("../../../assets/icons/agy.svg");
pub(crate) const AGENT_ICON_CODEX_SVG: &str = include_str!("../../../assets/icons/codex.svg");
pub(crate) const AGENT_ICON_CLAUDE_SVG: &str = include_str!("../../../assets/icons/claude.svg");
pub(crate) const AGENT_ICON_CODEBUDDY_SVG: &str =
    include_str!("../../../assets/icons/codebuddy.svg");
pub(crate) const AGENT_ICON_GROK_SVG: &str = include_str!("../../../assets/icons/grok.svg");

pub(crate) fn env_nonempty(k: &str) -> Option<String> {
    env::var(k).ok().filter(|s| !s.trim().is_empty())
}
pub(crate) fn lock_cell<T: Default>(c: &'static OnceLock<Mutex<T>>) -> MutexGuard<'static, T> {
    c.get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}
fn null_cmd(prog: impl AsRef<OsStr>) -> Command {
    let mut c = Command::new(prog);
    c.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    c
}

#[cfg(test)]
pub(crate) fn test_tmp_dir(tag: &str) -> PathBuf {
    let d = env::temp_dir().join(format!(
        "snaildock-{tag}-{}-{}",
        std::process::id(),
        monotonic_ms()
    ));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

pub fn embedded_agent_icon_bytes(path: &str) -> Option<&'static [u8]> {
    match path {
        "icons/agy.svg" => Some(AGENT_ICON_AGY_SVG.as_bytes()),
        "icons/codex.svg" => Some(AGENT_ICON_CODEX_SVG.as_bytes()),
        "icons/claude.svg" => Some(AGENT_ICON_CLAUDE_SVG.as_bytes()),
        "icons/codebuddy.svg" => Some(AGENT_ICON_CODEBUDDY_SVG.as_bytes()),
        "icons/grok.svg" => Some(AGENT_ICON_GROK_SVG.as_bytes()),
        _ => None,
    }
}

// ─── Binary Resolution, Muxd Launch & Detached Handoff ──────────────────────

pub fn resolve_hook_binary_path() -> PathBuf {
    let exe_hook = env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(|p| p.join("snaildock-hook")));
    let bundle_hook = current_app_bundle_path()
        .or_else(parent_app_bundle_path)
        .map(|app| app.join("Contents/MacOS/snaildock-hook"));
    [exe_hook, bundle_hook]
        .into_iter()
        .flatten()
        .find(|p| p.is_file())
        .unwrap_or_else(|| PathBuf::from("snaildock-hook"))
}

pub fn resolve_muxd_binary_path() -> Option<PathBuf> {
    let exe_dir = env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(Path::to_path_buf));
    let bundle_muxd = current_app_bundle_path()
        .or_else(parent_app_bundle_path)
        .and_then(|app| resolve_muxd_binary_in_bundle(&app));
    let deps_up = exe_dir
        .as_deref()
        .filter(|p| p.file_name() == Some(OsStr::new("deps")))
        .and_then(Path::parent)
        .map(Path::to_path_buf);
    let cwd = env::current_dir().ok();
    [
        env_nonempty("SNAILDOCK_MUXD_BIN").map(|s| PathBuf::from(s.trim())),
        exe_dir.map(|p| p.join("snaildock-muxd")),
        bundle_muxd,
        deps_up.map(|p| p.join("snaildock-muxd")),
        cwd.as_ref()
            .map(|d| d.join("target/release/snaildock-muxd")),
        cwd.map(|d| d.join("target/debug/snaildock-muxd")),
    ]
    .into_iter()
    .flatten()
    .find(|p| p.is_file())
}

pub fn resolve_muxd_binary_build_id(expected_version: &str) -> Option<String> {
    #[cfg(target_os = "macos")]
    let bin = should_use_helper_app_for_muxd(&mux_socket_path())
        .then(resolve_muxd_helper_app_path)
        .flatten()
        .map(|h| h.join("Contents/MacOS/snaildock-muxd"))
        .filter(|p| p.is_file())
        .or_else(resolve_muxd_binary_path)?;
    #[cfg(not(target_os = "macos"))]
    let bin = resolve_muxd_binary_path()?;
    file_build_signature(&bin).map(|sig| format!("{expected_version}:{sig}"))
}

const MUXD_LEGACY_LAUNCHD_LABEL: &str = "com.isnailbook.snaildock.muxd";
const MUXD_HELPER_APP_REL_PATH: &str = "Contents/Helpers/SnailDockMuxd.app";

fn resolve_muxd_binary_in_bundle(app_bundle: &Path) -> Option<PathBuf> {
    let bin = app_bundle
        .join(MUXD_HELPER_APP_REL_PATH)
        .join("Contents/MacOS/snaildock-muxd");
    bin.is_file().then_some(bin)
}

fn resolve_muxd_helper_app_in_bundle(app_bundle: &Path) -> Option<PathBuf> {
    let h = app_bundle.join(MUXD_HELPER_APP_REL_PATH);
    (h.join("Contents/Info.plist").is_file() && resolve_muxd_binary_in_bundle(app_bundle).is_some())
        .then_some(h)
}

pub fn resolve_muxd_helper_app_path() -> Option<PathBuf> {
    env_nonempty("SNAILDOCK_MUXD_BIN")
        .is_none()
        .then(|| {
            let app = current_app_bundle_path().or_else(parent_app_bundle_path)?;
            resolve_muxd_helper_app_in_bundle(&app)
        })
        .flatten()
}

fn build_muxd_helper_open_args(
    helper_app: &Path,
    socket_path: &Path,
    envs: &[(String, String)],
) -> Vec<std::ffi::OsString> {
    let refs: Vec<_> = envs.iter().map(|(k, v)| (&**k, &**v)).collect();
    let app_args = [
        "--socket".into(),
        socket_path.to_string_lossy().into_owned(),
    ];
    build_open_app_launch_args(helper_app, &refs, &app_args, true)
        .into_iter()
        .map(Into::into)
        .collect()
}

fn wait_for_unix_socket(sock: &Path, timeout_ms: u64, label: &str) -> Result<bool> {
    let dl = Instant::now() + Duration::from_millis(timeout_ms);
    while Instant::now() < dl {
        if UnixStream::connect(sock).is_ok() {
            return Ok(true);
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    bail!("timed out waiting for {label} socket {}", sock.display())
}

#[cfg(target_os = "macos")]
fn should_use_helper_app_for_muxd(s: &Path) -> bool {
    !cfg!(test)
        && env::var("SNAILDOCK_MUXD_DIRECT").ok().as_deref() != Some("1")
        && env::var_os("SNAILDOCK_DATA_DIR").is_none()
        && !s.starts_with("/tmp")
        && !s.starts_with("/private/tmp")
        && !s.starts_with(env::temp_dir())
        && s.starts_with(app_data_dir())
}

#[cfg(target_os = "macos")]
fn is_socket_lock_held(sock: &Path) -> bool {
    use std::os::unix::io::AsRawFd;
    let lock = sock.with_file_name(format!(
        "{}.lock",
        sock.file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("muxd.sock")
    ));
    let Ok(f) = fs::OpenOptions::new().read(true).write(true).open(lock) else {
        return false;
    };
    let free = matches!(try_flock_exclusive(&f), Ok(true));
    if free {
        unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_UN) };
    }
    !free
}

#[cfg(target_os = "macos")]
fn launch_muxd_via_helper_app(helper_app: &Path, socket_path: &Path) -> Result<bool> {
    const KEYS: &str = "PATH HOME USER LOGNAME SHELL LANG LC_ALL LC_CTYPE TMPDIR SSH_AUTH_SOCK SNAILDOCK_DATA_DIR SNAILDOCK_MUX_SOCK HTTP_PROXY HTTPS_PROXY ALL_PROXY NO_PROXY http_proxy https_proxy all_proxy no_proxy";
    let dir = app_data_dir();
    with_advisory_lock(&dir.join("muxd-helper.bootstrap"), || {
        if UnixStream::connect(socket_path).is_ok() {
            return Ok(false);
        }
        if !is_socket_lock_held(socket_path) {
            let legacy = dir.join("muxd-launchd.plist");
            if legacy.exists() {
                let label = fs::read_to_string(&legacy)
                    .ok()
                    .and_then(|s| {
                        s.split("<key>Label</key>")
                            .nth(1)?
                            .split("<string>")
                            .nth(1)?
                            .split("</string>")
                            .next()
                            .map(str::trim)
                            .filter(|v| !v.is_empty())
                            .map(str::to_string)
                    })
                    .unwrap_or_else(|| MUXD_LEGACY_LAUNCHD_LABEL.to_string());
                let svc = format!("gui/{}/{}", unsafe { libc::getuid() }, label);
                let _ = (
                    null_cmd("/bin/launchctl").args(["bootout", &svc]).status(),
                    fs::remove_file(&legacy),
                );
            }
            let envs: Vec<_> = KEYS
                .split(' ')
                .filter_map(|k| Some((k.into(), env::var(k).ok().filter(|v| !v.is_empty())?)))
                .collect();
            let out = null_cmd("/usr/bin/open")
                .args(build_muxd_helper_open_args(helper_app, socket_path, &envs))
                .stderr(Stdio::piped())
                .output()
                .with_context(|| format!("launch helper app {}", helper_app.display()))?;
            if !out.status.success() {
                let err = String::from_utf8_lossy(&out.stderr);
                bail!(
                    "open {} failed ({}): {}",
                    helper_app.display(),
                    out.status,
                    err.trim()
                );
            }
        }
        wait_for_unix_socket(socket_path, 2500, "helper-hosted snaildock-muxd")
    })
}

pub fn ensure_muxd_running(socket_path: &Path) -> Result<bool> {
    if UnixStream::connect(socket_path).is_ok() {
        return Ok(false);
    }
    if let Some(p) = socket_path.parent() {
        let _ = fs::create_dir_all(p);
    }
    #[cfg(target_os = "macos")]
    if should_use_helper_app_for_muxd(socket_path) {
        if let Some(h) = resolve_muxd_helper_app_path() {
            match launch_muxd_via_helper_app(&h, socket_path) {
                Ok(started) => return Ok(started),
                Err(e) => eprintln!("[snaildock-platform] helper app muxd launch failed ({e}); falling back to --daemonize"),
            }
        }
    }
    let bin = resolve_muxd_binary_path()
        .ok_or_else(|| anyhow::anyhow!("snaildock-muxd binary not found"))?;
    let st = null_cmd(&bin)
        .args(["--daemonize", "--socket"])
        .arg(socket_path)
        .status()
        .with_context(|| format!("spawn {}", bin.display()))?;
    if !st.success() {
        bail!("snaildock-muxd --daemonize failed with {st}");
    }
    wait_for_unix_socket(socket_path, 2500, "snaildock-muxd")
}

/// Environment variable passed from Tier 1 Shell (`snaildock`) to child Tier 2 UI Workers
/// carrying the host `.app` bundle path, immune to later APFS `RENAME_SWAP` vnode unlinking.
pub const SHELL_APP_BUNDLE_ENV: &str = "SNAILDOCK_SHELL_APP_BUNDLE";

pub fn current_app_bundle_path() -> Option<PathBuf> {
    env::current_exe()
        .ok()?
        .ancestors()
        .find(|a| a.extension() == Some(OsStr::new("app")))
        .map(Path::to_path_buf)
}

fn parse_app_bundle_from_shell_exe(path: &Path) -> Option<PathBuf> {
    if path.file_name().and_then(OsStr::to_str) != Some("snaildock") {
        return None;
    }
    path.ancestors()
        .find(|a| a.extension() == Some(OsStr::new("app")) && a.is_dir())
        .map(Path::to_path_buf)
}

#[cfg(target_os = "macos")]
fn parse_kern_procargs2_exec_path(raw: &[u8]) -> Option<PathBuf> {
    if raw.len() <= 4 {
        return None;
    }
    let tail = &raw[4..];
    let nul = tail.iter().position(|&b| b == 0).unwrap_or(tail.len());
    let path_str = std::str::from_utf8(&tail[..nul]).ok()?;
    (!path_str.is_empty()).then(|| PathBuf::from(path_str))
}

#[cfg(target_os = "macos")]
fn pid_exec_path_via_procargs2(pid: libc::c_int) -> Option<PathBuf> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut size: libc::size_t = 0;
    let probe = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as u32,
            std::ptr::null_mut(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    let cap = if probe == 0 && size > 4 {
        size.saturating_add(4096).min(1024 * 1024)
    } else {
        16 * 1024
    };
    let mut buf = vec![0u8; cap];
    let mut len = buf.len() as libc::size_t;
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as u32,
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || len <= 4 {
        return None;
    }
    parse_kern_procargs2_exec_path(&buf[..len])
}

/// Resolve the `.app` bundle path of the parent process (used by slotted Tier 2 UI Workers under
/// `<data_dir>/releases/` to locate the host `/Applications/SnailDock.app` bundle).
///
/// Resolution order:
/// 1. Explicit `SNAILDOCK_SHELL_APP_BUNDLE` passed by Tier 1 Shell (fast, immune to swap).
/// 2. macOS `proc_pidpath(ppid)` when the parent executable's vnode is still linked.
/// 3. macOS `sysctl(CTL_KERN, KERN_PROCARGS2, ppid)` startup `exec_path`, which still resolves
///    `/Applications/SnailDock.app/Contents/MacOS/snaildock` even after `sync_staged_app_bundle_atomic`
///    atomically swaps and deletes the parent shell's old `.app` vnode (critical for legacy shells).
pub fn parent_app_bundle_path() -> Option<PathBuf> {
    if let Some(p) = env::var_os(SHELL_APP_BUNDLE_ENV)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.extension() == Some(OsStr::new("app")) && p.is_dir())
    {
        return Some(p);
    }
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn proc_pidpath(
                pid: libc::c_int,
                buffer: *mut libc::c_void,
                buffersize: u32,
            ) -> libc::c_int;
        }
        let ppid = unsafe { libc::getppid() };
        if ppid <= 1 {
            return None;
        }
        let mut buf = [0u8; 4096];
        let len = unsafe { proc_pidpath(ppid, buf.as_mut_ptr().cast(), buf.len() as u32) };
        if len > 0 {
            if let Ok(path_str) = std::str::from_utf8(&buf[..len as usize]) {
                if let Some(app) = parse_app_bundle_from_shell_exe(Path::new(path_str)) {
                    return Some(app);
                }
            }
        }
        pid_exec_path_via_procargs2(ppid).and_then(|p| parse_app_bundle_from_shell_exe(&p))
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// Environment variable passed when Tier 1 Shell is relaunched silently in the background
/// (`open -g -n`) so neither the new Shell nor its initial Tier 2 Worker steals foreground focus.
pub const SILENT_RELAUNCH_ENV: &str = "SNAILDOCK_SILENT_RELAUNCH";

pub fn is_silent_relaunch_env() -> bool {
    env::var(SILENT_RELAUNCH_ENV)
        .ok()
        .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes" | "YES"))
}

/// Spawn a detached macOS helper that waits for `wait_pid` (Tier 1 Shell) to exit and then opens
/// the updated `.app` bundle cleanly via `/usr/bin/open -n` while `snaildock-muxd` preserves PTYs.
pub fn spawn_detached_app_relaunch_after_pid(app_bundle: &Path, wait_pid: u32) -> Result<()> {
    spawn_detached_app_relaunch_after_pid_with_options(app_bundle, wait_pid, false)
}

/// Same as [`spawn_detached_app_relaunch_after_pid`], with optional `background: true` (`open -g`)
/// so macOS launches the updated `.app` silently without activating or stealing foreground focus.
pub fn spawn_detached_app_relaunch_after_pid_with_options(
    app_bundle: &Path,
    wait_pid: u32,
    background: bool,
) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::process::CommandExt;
        anyhow::ensure!(
            app_bundle.is_dir(),
            "app bundle does not exist: {}",
            app_bundle.display()
        );
        let mut open_args: Vec<String> = Vec::new();
        if background {
            open_args.push("-g".into());
        }
        open_args.push("-n".into());
        for key in [
            "SNAILDOCK_DATA_DIR",
            "SNAILDOCK_MUX_SOCK",
            "SNAILDOCK_CORED_SOCK",
            "SNAILDOCK_SHELL_CTL_SOCK",
            "SNAILDOCK_DIRECT_GPUI",
        ] {
            if let Ok(val) = env::var(key) {
                let t = val.trim();
                if !t.is_empty() {
                    open_args.push("--env".into());
                    open_args.push(format!("{key}={t}"));
                }
            }
        }
        if background {
            open_args.push("--env".into());
            open_args.push(format!("{SILENT_RELAUNCH_ENV}=1"));
        }
        open_args.push("-a".into());
        open_args.push(app_bundle.to_string_lossy().into_owned());

        let mut cmd = null_cmd(Path::new("/bin/sh"));
        cmd.args([
            "-c",
            "wp=\"$1\"; shift; i=0; while [ $i -lt 200 ] && kill -0 \"$wp\" 2>/dev/null; do sleep 0.05; i=$((i+1)); done; exec /usr/bin/open \"$@\"",
            "_",
            &wait_pid.to_string(),
        ])
        .args(&open_args);
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        cmd.spawn()
            .map(reap_child)
            .with_context(|| format!("spawn detached relauncher for {}", app_bundle.display()))?;
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (app_bundle, wait_pid, background);
        anyhow::bail!("app bundle relaunch is only supported on macOS")
    }
}

/// Spawn a detached relauncher targeting the parent Tier 1 Shell PID (`getppid()`), with optional
/// silent background launch (`open -g`).
pub fn spawn_detached_parent_shell_relaunch_with_options(
    app_bundle: &Path,
    background: bool,
) -> Result<()> {
    #[cfg(unix)]
    let wait_pid = unsafe { libc::getppid() as u32 };
    #[cfg(not(unix))]
    let wait_pid = std::process::id();
    spawn_detached_app_relaunch_after_pid_with_options(app_bundle, wait_pid, background)
}

/// Copy the current `snaildock` binary to a temporary location and spawn it detached with
/// `--install-bundle-offline` so `--direct` mode can perform a clean exit-and-replace install
/// without overlapping two GUI processes.
pub fn spawn_detached_offline_bundle_installer(
    wait_pid: u32,
    staging_app: &Path,
    target_app: &Path,
    expected_version: &str,
    cleanup_dir: Option<&Path>,
    relaunch: bool,
) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::CommandExt;

    let cur_exe = env::current_exe().context("locate current executable")?;
    let helper = env::temp_dir().join(format!(
        "snaildock-offline-installer-{}-{}",
        std::process::id(),
        monotonic_ms()
    ));
    fs::copy(&cur_exe, &helper)
        .with_context(|| format!("copy {} -> {}", cur_exe.display(), helper.display()))?;
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o755))?;

    let mut cmd = null_cmd(&helper);
    cmd.args([
        "--install-bundle-offline",
        "--wait-pid",
        &wait_pid.to_string(),
        "--staging-app",
    ])
    .arg(staging_app)
    .arg("--target-app")
    .arg(target_app)
    .args(["--expected-version", expected_version]);
    if let Some(dir) = cleanup_dir {
        cmd.arg("--cleanup-dir").arg(dir);
    }
    if relaunch {
        cmd.arg("--relaunch");
    }
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    if let Err(err) = cmd.spawn().map(reap_child) {
        let _ = fs::remove_file(&helper);
        return Err(err).context("spawn detached offline bundle installer");
    }
    Ok(())
}

// ─── Network Proxy, Desktop Helpers & Instance Lock ─────────────────────────

pub fn detect_system_proxy() -> Option<String> {
    if let Some(v) = "HTTPS_PROXY https_proxy HTTP_PROXY http_proxy ALL_PROXY all_proxy"
        .split(' ')
        .find_map(env_nonempty)
    {
        return Some(v.trim().to_string());
    }
    let out = Command::new("/usr/sbin/scutil")
        .arg("--proxy")
        .output()
        .ok()?;
    let txt = String::from_utf8_lossy(&out.stdout);
    let kv: HashMap<_, _> = txt
        .lines()
        .filter_map(|l| l.trim().split_once(':'))
        .map(|(k, v)| (k.trim(), v.trim()))
        .collect();
    [
        ("HTTPEnable", "HTTPProxy", "HTTPPort", "http"),
        ("SOCKSEnable", "SOCKSProxy", "SOCKSPort", "socks5"),
    ]
    .into_iter()
    .find_map(|(en, h, p, sc)| {
        (kv.get(en) == Some(&"1")).then_some(())?;
        let (host, port) = (*kv.get(h)?, *kv.get(p)?);
        (!host.is_empty() && !port.is_empty()).then(|| format!("{sc}://{host}:{port}"))
    })
}

pub fn test_proxy_reachability(proxy_url: &str) -> Result<u64, String> {
    use std::net::{TcpStream, ToSocketAddrs};
    let t = proxy_url.trim();
    if t.is_empty() {
        return Err("empty proxy url".into());
    }
    let rest = ["http://", "https://", "socks5://", "socks5h://"]
        .into_iter()
        .find_map(|p| t.strip_prefix(p))
        .ok_or("invalid scheme")?;
    let hp = rest
        .rsplit_once('@')
        .map_or(rest, |(_, hp)| hp)
        .split('/')
        .next()
        .unwrap_or("");
    let t0 = Instant::now();
    let addr = hp
        .to_socket_addrs()
        .map_err(|e| e.to_string())?
        .next()
        .ok_or("unresolved address")?;
    TcpStream::connect_timeout(&addr, Duration::from_secs(2)).map_err(|e| e.to_string())?;
    Ok(t0.elapsed().as_millis() as u64)
}

fn reap_child(mut c: std::process::Child) {
    std::thread::spawn(move || {
        let _ = c.wait();
    });
}
pub fn launch_desktop_helper(cmd: &mut Command) {
    if let Ok(c) = cmd.spawn() {
        reap_child(c);
    }
}
pub fn reveal_in_finder(path: &Path) {
    launch_desktop_helper(Command::new("/usr/bin/open").arg("-R").arg(path));
}
pub fn open_in_default_app(path: &Path) {
    launch_desktop_helper(Command::new("/usr/bin/open").arg(path));
}
pub fn open_external_url(url: &str) {
    launch_desktop_helper(Command::new("/usr/bin/open").arg(url));
}
pub fn open_macos_privacy_settings() {
    open_external_url("x-apple.systempreferences:com.apple.preference.security?Privacy");
}
pub fn open_macos_quicklook(path: &Path) {
    launch_desktop_helper(
        Command::new("/usr/bin/qlmanage")
            .arg("-p")
            .arg(path)
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
    );
}

const BLOCKED_CONTAINER_RULES: &[(&str, &str)] = &[
    (
        "com.tencent.xinwechat|/wechat/",
        "workspace.blockedApp.wechat",
    ),
    ("lark|feishu", "workspace.blockedApp.feishu"),
    ("dingtalk", "workspace.blockedApp.dingtalk"),
    ("mobilesms|/messages/", "workspace.blockedApp.messages"),
    ("com.apple.mail", "workspace.blockedApp.mail"),
    ("com.apple.notes", "workspace.blockedApp.notes"),
    (
        "photos library|com.apple.photos",
        "workspace.blockedApp.photos",
    ),
];

pub fn detect_blocked_container_app_key(path: &Path) -> Option<&'static str> {
    let s = path.to_string_lossy().to_ascii_lowercase();
    BLOCKED_CONTAINER_RULES
        .iter()
        .find_map(|&(pats, k)| pats.split('|').any(|n| s.contains(n)).then_some(k))
}

pub fn send_macos_notification(title: &str, body: &str) {
    let esc = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
    let script = format!(
        "display notification \"{}\" with title \"{}\"",
        esc(body),
        esc(title)
    );
    launch_desktop_helper(Command::new("/usr/bin/osascript").args(["-e", &script]));
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MacOsPermissionsReport {
    pub accessibility_trusted: bool,
    pub screen_recording_granted: bool,
    pub full_disk_access: bool,
    pub notifications_available: bool,
    pub running_as_app_bundle: bool,
}

pub fn install_crash_guard_and_instance_lock() -> std::result::Result<(), Option<u32>> {
    install_crash_log_panic_hook(app_data_dir().join("logs/crash.log"), "snaildock", None);
    acquire_global_instance_lock(150).inspect_err(|o| {
        eprintln!("[snaildock-platform] single-instance flock already held by pid={o:?}; refusing duplicate GUI writer");
    })
}

pub fn clear_instance_lock() {
    release_global_instance_lock();
}

// ─── Process Tree, Libproc & System Metrics ─────────────────────────────────

fn for_each_descendant(
    roots: &[i32],
    children: &HashMap<i32, Vec<i32>>,
    mut visit: impl FnMut(i32),
) {
    let (mut q, mut seen) = (VecDeque::new(), HashSet::new());
    for &r in roots {
        if r > 0 && seen.insert(r) {
            q.push_back(r);
        }
    }
    while let Some(cur) = q.pop_front() {
        visit(cur);
        for &k in children.get(&cur).into_iter().flatten() {
            if seen.insert(k) {
                q.push_back(k);
            }
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct PtyProcessTreeSample {
    pub detected_agent: Option<AgentKind>,
    pub agent_pid: Option<i32>,
    pub agent_started_epoch: Option<i64>,
    pub agent_resume_id: Option<String>,
    pub agent_cwd: Option<String>,
    pub listening_ports: Vec<u16>,
}

pub fn extract_resume_session_id_from_args(kind: AgentKind, args: &str) -> Option<String> {
    const PFX: &str = "--resume= --conversation= --conversation-id= --session-id= --session=";
    const FLG: &str = "--resume -r --conversation --conversation-id --session-id --session";
    let toks: Vec<&str> = args.split_whitespace().collect();
    let clean = |tok: &str| {
        let t = tok.trim_matches(['"', '\'']);
        (!t.is_empty()
            && !t.starts_with('-')
            && t.len() >= 6
            && !matches!(t, "last" | "latest" | "continue"))
        .then(|| t.into())
    };
    for (i, &tok) in toks.iter().enumerate() {
        if let Some(v) = PFX
            .split(' ')
            .find_map(|p| tok.strip_prefix(p))
            .and_then(clean)
        {
            return Some(v);
        }
        if FLG.split(' ').any(|f| f == tok) || (kind == AgentKind::Codex && tok == "resume") {
            if let Some(v) = toks.get(i + 1).copied().and_then(clean) {
                return Some(v);
            }
        }
    }
    None
}

#[cfg(target_os = "macos")]
mod macos_libproc {
    use libc::*;
    use std::collections::{HashMap, HashSet};
    use std::mem::{size_of, MaybeUninit};
    use std::{path::Path, ptr};

    const PROC_PIDFDSOCKETINFO: c_int = 3;
    const SOCKINFO_TCP: c_int = 2;
    const TSI_S_LISTEN: c_int = 1;
    const SZOMB: u32 = 5;
    const PROC_FLAG_INEXIT: u32 = 4;

    /// Exact ABI layout of XNU `struct socket_fdinfo` (`<sys/proc_info.h>`, 792 bytes).
    #[repr(C, align(8))]
    struct SocketFdInfo {
        bytes: [u8; 792],
    }
    const OFF_SOI_KIND: usize = 256;
    const OFF_INSI_LPORT: usize = 268;
    const OFF_TCPSI_STATE: usize = 344;

    fn ne_i32(b: &[u8], o: usize) -> i32 {
        i32::from_ne_bytes(b[o..o + 4].try_into().unwrap())
    }

    fn cstr(buf: &[c_char]) -> String {
        let b = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), buf.len()) };
        String::from_utf8_lossy(&b[..b.iter().position(|&x| x == 0).unwrap_or(b.len())])
            .into_owned()
    }

    fn pidinfo<T>(pid: i32, flavor: c_int) -> Option<T> {
        let (mut out, sz) = (MaybeUninit::<T>::zeroed(), size_of::<T>() as c_int);
        (unsafe { proc_pidinfo(pid, flavor, 0, out.as_mut_ptr().cast(), sz) } == sz)
            .then(|| unsafe { out.assume_init() })
    }

    fn pidfdinfo<T>(pid: i32, fd: i32, flavor: c_int) -> Option<T> {
        let (mut out, sz) = (MaybeUninit::<T>::zeroed(), size_of::<T>() as c_int);
        (unsafe { proc_pidfdinfo(pid, fd, flavor, out.as_mut_ptr().cast(), sz) } == sz)
            .then(|| unsafe { out.assume_init() })
    }

    pub(super) type ProcessSnapshot = (HashMap<i32, Vec<i32>>, HashMap<i32, (Option<i64>, String)>);

    pub(super) fn snapshot_processes() -> ProcessSnapshot {
        let (mut kids, mut info) = (HashMap::<i32, Vec<i32>>::new(), HashMap::new());
        let pids = crate::macos_list_uid_pids();
        let mut seen = HashSet::with_capacity(pids.len());
        for pid in pids.into_iter().map(|p| p as i32).filter(|&p| p > 0) {
            if !seen.insert(pid) {
                continue;
            }
            let Some(b) = pidinfo::<proc_bsdinfo>(pid, PROC_PIDTBSDINFO) else {
                continue;
            };
            if b.pbi_status == SZOMB || (b.pbi_flags & PROC_FLAG_INEXIT) != 0 {
                continue;
            }
            let st = (b.pbi_start_tvsec > 0).then_some(b.pbi_start_tvsec as i64);
            let nm = match cstr(&b.pbi_name) {
                s if !s.is_empty() => s,
                _ => cstr(&b.pbi_comm),
            };
            kids.entry(b.pbi_ppid as i32).or_default().push(pid);
            info.insert(pid, (st, nm));
        }
        (kids, info)
    }

    pub(super) fn read_procargs2(pid: i32) -> Option<(String, Vec<String>)> {
        if pid <= 0 {
            return None;
        }
        let mut mib = [CTL_KERN, KERN_PROCARGS2, pid];
        let mut sc = |p: *mut u8, sz: &mut usize| unsafe {
            sysctl(mib.as_mut_ptr(), 3, p.cast(), sz, ptr::null_mut(), 0) == 0 && *sz >= 4
        };
        let mut sz: size_t = 0;
        if !sc(ptr::null_mut(), &mut sz) {
            return None;
        }
        let mut buf = vec![0u8; sz.saturating_add(256).min(512 * 1024)];
        let mut actual = buf.len();
        if !sc(buf.as_mut_ptr(), &mut actual) {
            return None;
        }
        buf.truncate(actual);
        let argc = ne_i32(&buf, 0).clamp(0, 256) as usize;
        let exec_end = 4 + buf[4..].iter().position(|&b| b == 0)?;
        let exec_path = String::from_utf8_lossy(&buf[4..exec_end]).into_owned();
        let mut pos = exec_end;
        while pos < buf.len() && buf[pos] == 0 {
            pos += 1;
        }
        let mut argv = Vec::with_capacity(argc.min(32));
        for _ in 0..argc {
            if pos >= buf.len() {
                break;
            }
            let end = buf[pos..]
                .iter()
                .position(|&b| b == 0)
                .map_or(buf.len(), |r| pos + r);
            argv.push(String::from_utf8_lossy(&buf[pos..end]).into_owned());
            pos = end + 1;
        }
        Some((exec_path, argv))
    }

    pub(super) fn read_pid_cwd(pid: i32) -> Option<String> {
        let vp = (pid > 0)
            .then(|| pidinfo::<proc_vnodepathinfo>(pid, PROC_PIDVNODEPATHINFO))
            .flatten()?;
        let s = unsafe {
            std::slice::from_raw_parts(
                vp.pvi_cdir.vip_path.as_ptr().cast(),
                size_of::<[[c_char; 32]; 32]>(),
            )
        };
        let cwd = cstr(s);
        (!cwd.is_empty() && Path::new(&cwd).is_dir()).then_some(cwd)
    }

    pub(super) fn collect_listening_tcp_ports(pid: i32, out: &mut Vec<u16>, max: usize) {
        if pid <= 0 || out.len() >= max {
            return;
        }
        let (fsz, est) = (size_of::<proc_fdinfo>(), unsafe {
            proc_pidinfo(pid, PROC_PIDLISTFDS, 0, ptr::null_mut(), 0)
        });
        if est <= 0 {
            return;
        }
        let mut fds = vec![
            MaybeUninit::<proc_fdinfo>::zeroed();
            (est as usize / fsz).saturating_add(16).min(4096)
        ];
        let got = unsafe {
            proc_pidinfo(
                pid,
                PROC_PIDLISTFDS,
                0,
                fds.as_mut_ptr().cast(),
                (fds.len() * fsz) as c_int,
            )
        };
        if got <= 0 {
            return;
        }
        for raw_fd in &fds[..(got as usize / fsz).min(fds.len())] {
            let fd = unsafe { raw_fd.assume_init() };
            if fd.proc_fdtype != PROX_FDTYPE_SOCKET as u32 {
                continue;
            }
            let Some(si) = pidfdinfo::<SocketFdInfo>(pid, fd.proc_fd, PROC_PIDFDSOCKETINFO) else {
                continue;
            };
            if ne_i32(&si.bytes, OFF_SOI_KIND) != SOCKINFO_TCP
                || ne_i32(&si.bytes, OFF_TCPSI_STATE) != TSI_S_LISTEN
            {
                continue;
            }
            let port = u16::from_be(ne_i32(&si.bytes, OFF_INSI_LPORT) as u16);
            if (1024..49152).contains(&port) && !out.contains(&port) {
                out.push(port);
                out.sort_unstable();
                if out.len() >= max {
                    break;
                }
            }
        }
    }
}

fn leaf_lower(s: &str) -> String {
    let t = s.trim();
    Path::new(t).file_name().map_or_else(
        || t.to_ascii_lowercase(),
        |f| f.to_string_lossy().to_ascii_lowercase(),
    )
}

fn match_agent_comm_leaf(comm: &str) -> Option<AgentKind> {
    let leaf = leaf_lower(comm);
    match leaf.as_str() {
        "" => None,
        "claude" | "claude-code" => Some(AgentKind::Claude),
        "codex" => Some(AgentKind::Codex),
        "codebuddy" | "codebuddy-code" => Some(AgentKind::CodeBuddy),
        "grok" => Some(AgentKind::Grok),
        "agy" | "antigravity" => Some(AgentKind::Agy),
        _ if leaf.starts_with("codex-") && !leaf.contains("code-mode") => Some(AgentKind::Codex),
        _ if leaf.starts_with("claude-") => Some(AgentKind::Claude),
        _ if leaf.starts_with("codebuddy-") => Some(AgentKind::CodeBuddy),
        _ => None,
    }
}

fn extract_script_runtime_agent_arg(argv: &[String]) -> Option<AgentKind> {
    const VAL_FLAGS: &str = "-r --require --import --loader --experimental-loader -C --conditions --input-type --max-old-space-size --inspect-port --title --env-file --env-file-if-exists --config -c -e --eval -p --print -m -W -X";
    if let Some(ak) = argv.first().and_then(|a| match_agent_comm_leaf(a)) {
        return Some(ak);
    }
    let mut i = 1;
    while i < argv.len() {
        let tok = argv[i].trim();
        if tok == "--" {
            return argv.get(i + 1).and_then(|s| match_agent_comm_leaf(s));
        }
        if tok.starts_with('-') {
            i += if VAL_FLAGS.split(' ').any(|f| f == tok) {
                2
            } else {
                1
            };
            continue;
        }
        return match_agent_comm_leaf(tok);
    }
    None
}

#[cfg(target_os = "macos")]
fn sample_pty_trees_macos(root_pids: &[i32]) -> HashMap<i32, PtyProcessTreeSample> {
    let (mut result, mut cache) = (
        HashMap::new(),
        HashMap::<i32, Option<(String, Vec<String>)>>::new(),
    );
    let (kids, info) = macos_libproc::snapshot_processes();
    let (mut descs, mut agents) = (Vec::new(), HashMap::new());
    for &root in root_pids.iter().filter(|&&r| r > 0) {
        let mut s = PtyProcessTreeSample::default();
        for_each_descendant(&[root], &kids, |pid| {
            descs.push((pid, root));
            if s.detected_agent.is_some() {
                return;
            }
            let Some((st, comm)) = info.get(&pid) else {
                return;
            };
            let ak = match_agent_comm_leaf(comm).or_else(|| {
                let rt = matches!(
                    leaf_lower(comm).as_str(),
                    "node" | "bun" | "deno" | "python" | "python3"
                );
                (rt || comm.len() >= 15)
                    .then(|| {
                        cache
                            .entry(pid)
                            .or_insert_with(|| macos_libproc::read_procargs2(pid))
                            .as_ref()
                    })
                    .flatten()
                    .and_then(|(ex, av)| {
                        match_agent_comm_leaf(ex).or_else(|| extract_script_runtime_agent_arg(av))
                    })
            });
            if let Some(ak) = ak {
                (s.detected_agent, s.agent_pid, s.agent_started_epoch) = (Some(ak), Some(pid), *st);
                agents.insert(pid, (root, ak));
            }
        });
        result.insert(root, s);
    }
    for (&apid, &(root, ak)) in &agents {
        let args = cache
            .entry(apid)
            .or_insert_with(|| macos_libproc::read_procargs2(apid));
        if let Some(s) = result.get_mut(&root) {
            s.agent_resume_id = args
                .as_ref()
                .and_then(|(_, av)| extract_resume_session_id_from_args(ak, &av.join(" ")));
            s.agent_cwd = macos_libproc::read_pid_cwd(apid);
        }
    }
    for (cpid, root) in descs {
        if agents.contains_key(&cpid) {
            continue;
        }
        let Some(s) = result
            .get_mut(&root)
            .filter(|s| s.listening_ports.len() < 4)
        else {
            continue;
        };
        let comm = info
            .get(&cpid)
            .map(|(_, c)| c.to_ascii_lowercase())
            .unwrap_or_default();
        if !comm.contains("language_server") && match_agent_comm_leaf(&comm).is_none() {
            macos_libproc::collect_listening_tcp_ports(cpid, &mut s.listening_ports, 4);
        }
    }
    result
}

pub fn sample_pty_process_trees(root_pids: &[i32]) -> HashMap<i32, PtyProcessTreeSample> {
    #[cfg(target_os = "macos")]
    {
        if root_pids.is_empty() {
            HashMap::new()
        } else {
            sample_pty_trees_macos(root_pids)
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = root_pids;
        HashMap::new()
    }
}

fn parse_nettop_csv_line(line: &str) -> Option<(i32, u64, u64)> {
    let t = line.trim().trim_end_matches(',');
    if t.is_empty() || t.starts_with(',') {
        return None;
    }
    let (rest, tx) = t.rsplit_once(',')?;
    let (proc_col, rx) = rest.rsplit_once(',')?;
    let pid = proc_col
        .trim()
        .rsplit_once('.')?
        .1
        .trim()
        .parse::<i32>()
        .ok()?;
    (pid > 0).then_some((pid, rx.trim().parse().ok()?, tx.trim().parse().ok()?))
}

fn is_nettop_header_line(line: &str) -> bool {
    line.trim().starts_with(",bytes_in,bytes_out")
}

fn sum_trees_net_rates(
    roots: &[i32],
    children: &HashMap<i32, Vec<i32>>,
    rates: &HashMap<i32, (f64, f64)>,
    extra: Option<&HashSet<i32>>,
) -> (f64, f64) {
    let (mut down, mut up, mut seen) = (0.0, 0.0, HashSet::new());
    let mut add = |p| {
        if let Some(&(d, u)) = rates.get(&p) {
            down += d;
            up += u;
        }
    };
    for_each_descendant(roots, children, |p| {
        seen.insert(p);
        add(p);
    });
    for &p in extra.into_iter().flatten() {
        if p > 0 && seen.insert(p) {
            add(p);
        }
    }
    (down, up)
}

type NetMonState = (
    Mutex<Option<(Instant, HashMap<i32, (f64, f64)>)>>,
    AtomicBool,
    AtomicI32,
);
struct ProcessNetMonitor(Arc<NetMonState>);

#[cfg(target_os = "macos")]
fn nettop_loop(st: Arc<NetMonState>) {
    let (snap, stop, cpid) = &*st;
    while !stop.load(Relaxed) {
        let Ok(mut ch) = null_cmd("/usr/bin/nettop")
            .args("-P -x -d -L 0 -s 1 -J bytes_in,bytes_out".split(' '))
            .stdout(Stdio::piped())
            .spawn()
        else {
            std::thread::sleep(Duration::from_secs(3));
            continue;
        };
        cpid.store(ch.id() as i32, Relaxed);
        if let Some(out) = ch.stdout.take() {
            let (mut batch, mut last, mut totals) =
                (0u64, None::<Instant>, HashMap::<i32, (u64, u64)>::new());
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                if stop.load(Relaxed) {
                    break;
                }
                if is_nettop_header_line(&line) {
                    let now = Instant::now();
                    batch = batch.saturating_add(1);
                    if batch >= 3 {
                        let dt = last
                            .map_or(1.0, |p| now.duration_since(p).as_secs_f64())
                            .clamp(0.25, 10.0);
                        let rates = totals
                            .drain()
                            .filter(|&(_, (r, t))| r > 0 || t > 0)
                            .map(|(p, (r, t))| (p, (r as f64 / dt, t as f64 / dt)))
                            .collect();
                        if let Ok(mut g) = snap.lock() {
                            *g = Some((now, rates));
                        }
                        if NETWORK_METRICS_SUBSCRIBERS.load(Acquire) > 0 {
                            notify_system_metrics_worker();
                        }
                    } else {
                        totals.clear();
                    }
                    last = Some(now);
                } else if batch >= 2 {
                    if let Some((pid, rx, tx)) =
                        parse_nettop_csv_line(&line).filter(|&(_, r, t)| r > 0 || t > 0)
                    {
                        let e = totals.entry(pid).or_insert((0, 0));
                        (e.0, e.1) = (e.0.saturating_add(rx), e.1.saturating_add(tx));
                    }
                }
            }
        }
        cpid.store(0, Relaxed);
        let _ = (ch.kill(), ch.wait());
        if !stop.load(Relaxed) {
            std::thread::sleep(Duration::from_secs(2));
        }
    }
}

impl ProcessNetMonitor {
    fn start() -> Self {
        let st: Arc<NetMonState> =
            Arc::new((Mutex::new(None), AtomicBool::new(false), AtomicI32::new(0)));
        #[cfg(target_os = "macos")]
        {
            let bg = Arc::clone(&st);
            let _ = std::thread::Builder::new()
                .name("snaildock-nettop".into())
                .spawn(move || nettop_loop(bg));
        }
        Self(st)
    }

    fn fresh_rates(&self) -> HashMap<i32, (f64, f64)> {
        self.0
             .0
            .lock()
            .ok()
            .and_then(|g| {
                g.as_ref()
                    .filter(|(ts, _)| ts.elapsed() <= Duration::from_secs(5))
                    .map(|(_, m)| m.clone())
            })
            .unwrap_or_default()
    }
}

impl Drop for ProcessNetMonitor {
    fn drop(&mut self) {
        self.0 .1.store(true, Relaxed);
        let pid = self.0 .2.swap(0, Relaxed);
        if pid > 0 {
            unsafe { libc::kill(pid, libc::SIGTERM) };
        }
    }
}

pub struct SystemMetricsSampler {
    background: Arc<Mutex<SystemMetricsSnapshot>>,
    network_monitoring_active: bool,
    metrics_visible_active: bool,
    last_sample: Option<Instant>,
    last_display_sig: Option<(i32, i32, i32, u64, u64, u64)>,
    pub cpu_percent: f32,
    pub mem_used_gib: f32,
    pub mem_total_gib: f32,
    pub net_up_bps: f64,
    pub net_down_bps: f64,
    pub cpu_history: VecDeque<f32>,
}

#[derive(Default)]
struct SystemMetricsSnapshot {
    sampled_at: Option<Instant>,
    stats: (f32, f32, f32, f64, f64), // (cpu, mem_used_gib, mem_total_gib, net_down, net_up)
    proc_children: HashMap<i32, Vec<i32>>,
    process_metrics: HashMap<i32, (f32, u64)>,
    net_rates: HashMap<i32, (f64, f64)>,
    detail_hash: u64,
}

static SYSTEM_METRICS_SNAPSHOT: OnceLock<Arc<Mutex<SystemMetricsSnapshot>>> = OnceLock::new();
static NETWORK_METRICS_SUBSCRIBERS: AtomicUsize = AtomicUsize::new(0);
static VISIBLE_METRICS_VIEWERS: AtomicUsize = AtomicUsize::new(0);
static NET_SUBSCRIBER_JUST_OPENED: AtomicBool = AtomicBool::new(false);
static MANAGED_METRICS_ROOT_PIDS: OnceLock<Mutex<Vec<i32>>> = OnceLock::new();
static SYSTEM_METRICS_WAKE: OnceLock<(Mutex<u64>, Condvar)> = OnceLock::new();

fn wake_pair() -> &'static (Mutex<u64>, Condvar) {
    SYSTEM_METRICS_WAKE.get_or_init(|| (Mutex::new(0), Condvar::new()))
}

fn notify_system_metrics_worker() {
    let (lock, cv) = wake_pair();
    if let Ok(mut seq) = lock.lock() {
        *seq = seq.wrapping_add(1);
        cv.notify_all();
    }
}

fn wake_wait(timeout: Option<Duration>) {
    let (lock, cv) = wake_pair();
    let Ok(mut g) = lock.lock() else {
        if let Some(d) = timeout {
            std::thread::sleep(d);
        }
        return;
    };
    if let Some(d) = timeout {
        let seq = *g;
        let _ = cv.wait_timeout_while(g, d, |s| *s == seq);
    } else {
        while VISIBLE_METRICS_VIEWERS.load(Acquire) == 0
            && NETWORK_METRICS_SUBSCRIBERS.load(Acquire) == 0
        {
            g = cv.wait(g).unwrap_or_else(|e| e.into_inner());
        }
    }
}

pub fn update_managed_metrics_root_pids(pids: &[i32]) {
    let mut g = lock_cell(&MANAGED_METRICS_ROOT_PIDS);
    g.clear();
    g.extend(pids.iter().copied().filter(|&p| p > 0));
    g.sort_unstable();
    g.dedup();
}

fn read_managed_metrics_root_pids(self_pid: i32) -> Vec<i32> {
    let mut roots: Vec<i32> = (self_pid > 0).then_some(self_pid).into_iter().collect();
    if let Some(Ok(g)) = MANAGED_METRICS_ROOT_PIDS.get().map(|m| m.lock()) {
        roots.extend(g.iter().copied().filter(|&p| p > 0 && p != self_pid));
    }
    roots
}

fn quantize_net_rate_display_bucket(bps: f64) -> u64 {
    if !bps.is_finite() || bps < 1.0 {
        0
    } else if bps < 1024.0 {
        bps.round() as u64
    } else if bps < 1_048_576.0 {
        1_000_000 + (bps / 102.4).round() as u64
    } else {
        2_000_000 + (bps / (102.4 * 1024.0)).round() as u64
    }
}

fn collect_proc_children(
    sys: &mut System,
    roots: &[i32],
    now: Instant,
    recent: &mut HashMap<i32, Instant>,
) -> (HashMap<i32, Vec<i32>>, Vec<i32>) {
    #[cfg(target_os = "macos")]
    let children = macos_libproc::snapshot_processes().0;
    #[cfg(not(target_os = "macos"))]
    let children = {
        sys.refresh_processes_specifics(
            ProcessesToUpdate::All,
            ProcessRefreshKind::new().with_cpu().with_memory(),
        );
        let mut m: HashMap<i32, Vec<i32>> = HashMap::new();
        for (&pid, p) in sys.processes() {
            if let Some(pp) = p.parent() {
                m.entry(pp.as_u32() as i32)
                    .or_default()
                    .push(pid.as_u32() as i32);
            }
        }
        m
    };
    let mut targets = Vec::new();
    for_each_descendant(roots, &children, |pid| {
        recent.insert(pid, now);
        targets.push(pid);
    });
    #[cfg(target_os = "macos")]
    {
        let sp: Vec<Pid> = targets
            .iter()
            .filter(|&&p| p > 0)
            .map(|&p| Pid::from_u32(p as u32))
            .collect();
        sys.refresh_processes_specifics(
            ProcessesToUpdate::Some(&sp),
            ProcessRefreshKind::new().with_cpu().with_memory(),
        );
    }
    (children, targets)
}

fn metrics_worker_loop(shared: Arc<Mutex<SystemMetricsSnapshot>>) {
    let mut sys = System::new();
    sys.refresh_cpu_usage();
    let (mut net_mon, mut recent) = (None::<ProcessNetMonitor>, HashMap::<i32, Instant>::new());
    loop {
        let (has_vis, has_net) = (
            VISIBLE_METRICS_VIEWERS.load(Acquire) > 0,
            NETWORK_METRICS_SUBSCRIBERS.load(Acquire) > 0,
        );
        if !has_vis && !has_net {
            net_mon = None;
            wake_wait(None);
            continue;
        }
        sys.refresh_cpu_usage();
        sys.refresh_memory();
        let (now, roots) = (
            Instant::now(),
            read_managed_metrics_root_pids(std::process::id() as i32),
        );
        let (children, mut targets) = if has_net {
            collect_proc_children(&mut sys, &roots, now, &mut recent)
        } else {
            Default::default()
        };
        recent.retain(|_, ts| now.duration_since(*ts) <= Duration::from_secs(3));
        if has_net {
            net_mon.get_or_insert_with(ProcessNetMonitor::start);
        } else {
            net_mon = None;
        }
        let net_rates = net_mon
            .as_ref()
            .map(ProcessNetMonitor::fresh_rates)
            .unwrap_or_default();
        let extra: HashSet<i32> = recent.keys().copied().collect();
        let (nd, nu) = if has_net {
            sum_trees_net_rates(&roots, &children, &net_rates, Some(&extra))
        } else {
            (0.0, 0.0)
        };
        let cpus = sys.cpus();
        let ncpus = cpus.len().max(1) as f32;
        let cpu = if !cpus.is_empty() {
            (cpus.iter().map(|c| c.cpu_usage()).sum::<f32>() / ncpus).clamp(0.0, 100.0)
        } else {
            0.0
        };
        let (mut hash, mut pmetrics) =
            (0xcbf29ce484222325u64, HashMap::with_capacity(targets.len()));
        let mut mix = |v: u64| hash = (hash ^ v).wrapping_mul(0x100000001b3);
        if has_net {
            targets.sort_unstable();
            for &pid in &targets {
                if let Some(p) = sys.process(Pid::from_u32(pid as u32)) {
                    let (pc, pm) = (p.cpu_usage() / ncpus, p.memory());
                    pmetrics.insert(pid, (pc, pm));
                    mix(pid as u64);
                    mix((pc * 10.0).round() as u64);
                    mix(pm / 1_048_576);
                }
                if let Some(&(rd, ru)) = net_rates.get(&pid) {
                    mix(quantize_net_rate_display_bucket(rd));
                    mix(quantize_net_rate_display_bucket(ru));
                }
            }
        }
        if let Ok(mut cur) = shared.lock() {
            const GIB: f32 = 1024.0 * 1024.0 * 1024.0;
            *cur = SystemMetricsSnapshot {
                sampled_at: Some(now),
                stats: (
                    cpu,
                    sys.used_memory() as f32 / GIB,
                    sys.total_memory() as f32 / GIB,
                    nd,
                    nu,
                ),
                proc_children: children,
                process_metrics: pmetrics,
                net_rates,
                detail_hash: hash,
            };
        }
        let ms = if NET_SUBSCRIBER_JUST_OPENED.swap(false, AcqRel) {
            150
        } else if has_net {
            1000
        } else {
            2000
        };
        wake_wait(Some(Duration::from_millis(ms)));
    }
}

fn shared_system_metrics_snapshot() -> Arc<Mutex<SystemMetricsSnapshot>> {
    SYSTEM_METRICS_SNAPSHOT
        .get_or_init(|| {
            let snap = Arc::new(Mutex::new(SystemMetricsSnapshot::default()));
            let bg = Arc::clone(&snap);
            let _ = std::thread::Builder::new()
                .name("snaildock-system-metrics".into())
                .spawn(move || metrics_worker_loop(bg));
            snap
        })
        .clone()
}

impl Default for SystemMetricsSampler {
    fn default() -> Self {
        Self::new()
    }
}

impl SystemMetricsSampler {
    pub const HISTORY_CAP: usize = 24;

    pub fn new() -> Self {
        VISIBLE_METRICS_VIEWERS.fetch_add(1, AcqRel);
        let background = shared_system_metrics_snapshot();
        notify_system_metrics_worker();
        Self {
            background,
            network_monitoring_active: false,
            metrics_visible_active: true,
            last_sample: None,
            last_display_sig: None,
            cpu_percent: 0.0,
            mem_used_gib: 0.0,
            mem_total_gib: 0.0,
            net_up_bps: 0.0,
            net_down_bps: 0.0,
            cpu_history: VecDeque::with_capacity(Self::HISTORY_CAP),
        }
    }

    fn by_root<V>(
        &self,
        roots: &[i32],
        f: impl Fn(&SystemMetricsSnapshot, i32) -> V,
    ) -> HashMap<i32, V> {
        let Ok(s) = self.background.lock() else {
            return HashMap::new();
        };
        roots
            .iter()
            .copied()
            .filter(|&r| r > 0)
            .map(|r| (r, f(&s, r)))
            .collect()
    }

    pub fn sample_session_net_rates(&self, root_pids: &[i32]) -> HashMap<i32, (f64, f64)> {
        self.by_root(root_pids, |s, r| {
            sum_trees_net_rates(&[r], &s.proc_children, &s.net_rates, None)
        })
    }

    pub fn sample_session_process_metrics(&self, root_pids: &[i32]) -> HashMap<i32, (f32, u64)> {
        self.by_root(root_pids, |s, r| {
            let (mut cpu, mut mem) = (0.0f32, 0u64);
            for_each_descendant(&[r], &s.proc_children, |pid| {
                if let Some(&(c, m)) = s.process_metrics.get(&pid) {
                    cpu += c;
                    mem = mem.saturating_add(m);
                }
            });
            (cpu, mem)
        })
    }

    pub fn sample(&mut self) -> bool {
        let hash = {
            let Ok(s) = self.background.lock() else {
                return false;
            };
            if self.last_sample == s.sampled_at || s.sampled_at.is_none() {
                return false;
            }
            self.last_sample = s.sampled_at;
            (
                self.cpu_percent,
                self.mem_used_gib,
                self.mem_total_gib,
                self.net_down_bps,
                self.net_up_bps,
            ) = s.stats;
            s.detail_hash
        };
        if self.cpu_history.is_empty() {
            self.cpu_history.push_back(self.cpu_percent);
        }
        if self.cpu_history.len() >= Self::HISTORY_CAP {
            self.cpu_history.pop_front();
        }
        self.cpu_history.push_back(self.cpu_percent);
        let (sc, dh) = if self.network_monitoring_active {
            (10.0, hash)
        } else {
            (1.0, 0)
        };
        let sig = (
            (self.cpu_percent * sc).round() as i32,
            (self.cpu_percent / 4.0).round() as i32,
            (self.mem_used_gib * 10.0).round() as i32,
            quantize_net_rate_display_bucket(self.net_down_bps),
            quantize_net_rate_display_bucket(self.net_up_bps),
            dh,
        );
        if self.last_display_sig == Some(sig) {
            return false;
        }
        self.last_display_sig = Some(sig);
        true
    }

    pub fn set_metrics_visible(&mut self, visible: bool) {
        if self.metrics_visible_active == visible {
            return;
        }
        self.metrics_visible_active = visible;
        if visible {
            if VISIBLE_METRICS_VIEWERS.fetch_add(1, AcqRel) == 0 {
                notify_system_metrics_worker();
            }
        } else {
            VISIBLE_METRICS_VIEWERS.fetch_sub(1, AcqRel);
        }
    }

    pub fn set_network_monitoring_active(&mut self, active: bool) {
        if self.network_monitoring_active == active {
            return;
        }
        self.network_monitoring_active = active;
        if active {
            if NETWORK_METRICS_SUBSCRIBERS.fetch_add(1, AcqRel) == 0 {
                NET_SUBSCRIBER_JUST_OPENED.store(true, Release);
            }
            notify_system_metrics_worker();
        } else {
            (self.net_down_bps, self.net_up_bps, self.last_display_sig) = (0.0, 0.0, None);
            if NETWORK_METRICS_SUBSCRIBERS.fetch_sub(1, AcqRel) == 1 {
                notify_system_metrics_worker();
            }
        }
    }
}

impl Drop for SystemMetricsSampler {
    fn drop(&mut self) {
        self.set_network_monitoring_active(false);
        self.set_metrics_visible(false);
    }
}

// ─── Display Geometry & Pure Math ───────────────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
pub struct DisplayInfo {
    pub display_key: String,
    pub index: usize,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub visible_x: f64,
    pub visible_y: f64,
    pub visible_width: f64,
    pub visible_height: f64,
    pub is_main: bool,
}

#[derive(Debug, Clone, Default)]
pub struct KeyWindowDisplaySnapshot {
    pub display_key: Option<String>,
    pub display_uuid: Option<String>,
    pub screen_width: f32,
    pub screen_height: f32,
}

#[derive(Debug, Clone)]
pub struct LiveMacosWindowGeometry {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub screen_width: f64,
    pub is_native_fullscreen: bool,
    pub is_split_view_fullscreen: bool,
    pub is_maximized: bool,
    pub display_uuid: Option<String>,
}

pub fn display_local_visible_rect(d: &DisplayInfo) -> (f64, f64, f64, f64) {
    (
        (d.visible_x - d.x).max(0.0),
        ((d.y + d.height) - (d.visible_y + d.visible_height)).max(0.0),
        d.visible_width.clamp(320.0, d.width.max(320.0)),
        d.visible_height.clamp(240.0, d.height.max(240.0)),
    )
}

pub fn clamp_window_to_local_visible_rect(
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    (vx, vy, vw, vh): (f64, f64, f64, f64),
    min_w: f64,
    min_h: f64,
) -> (f64, f64, f64, f64) {
    let cw = (if w.is_finite() { w } else { min_w })
        .min(vw.max(min_w))
        .max(min_w.min(vw));
    let ch = (if h.is_finite() { h } else { min_h })
        .min(vh.max(min_h))
        .max(min_h.min(vh));
    let cx = (if x.is_finite() { x } else { vx }).clamp(vx, (vx + vw - cw).max(vx));
    let cy = (if y.is_finite() { y } else { vy }).clamp(vy, (vy + vh - ch).max(vy));
    (cx, cy, cw, ch)
}

pub fn compute_next_display_rect(
    wx: f64,
    wy: f64,
    ww: f64,
    wh: f64,
    from: &DisplayInfo,
    to: &DisplayInfo,
) -> (f64, f64, f64, f64) {
    let (vx, vy, vw, vh) = (
        to.visible_x,
        to.visible_y,
        to.visible_width,
        to.visible_height,
    );
    let rx = ((wx - from.visible_x) / from.visible_width.max(1.0)).clamp(0.0, 0.85);
    let ry = ((wy - from.visible_y) / from.visible_height.max(1.0)).clamp(0.0, 0.85);
    let (tw, th) = (ww.min(vw).max(320.0), wh.min(vh).max(240.0));
    (
        (vx + rx * vw).clamp(vx, (vx + vw - tw).max(vx)),
        (vy + ry * vh).clamp(vy, (vy + vh - th).max(vy)),
        tw,
        th,
    )
}

pub fn is_split_view_tiled_fullscreen(fs: bool, ww: f64, sw: f64) -> bool {
    fs && sw > 200.0 && ww > 100.0 && ww < sw - 40.0
}

pub fn current_key_window_display_key() -> Option<String> {
    cached_key_window_display_snapshot().display_key
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    #[test]
    fn test_macos_native_menu_icons_rasterize() {
        let r = macos_appkit::rasterize_svg_to_nsimage;
        let imgs = [
            r(AGENT_ICON_AGY_SVG, Some("#58A6FF"), 32, 16.0),
            r(AGENT_ICON_CODEX_SVG, Some("#E5E9F0"), 32, 16.0),
            r(AGENT_ICON_CLAUDE_SVG, None, 32, 16.0),
            r(AGENT_ICON_CODEBUDDY_SVG, Some("#00A870"), 32, 16.0),
            r(AGENT_ICON_GROK_SVG, Some("#E5E9F0"), 32, 16.0),
        ];
        for (i, img) in imgs.into_iter().enumerate() {
            let sz = img
                .unwrap_or_else(|| panic!("NSImage None for agent {i}"))
                .size();
            assert_eq!((sz.width, sz.height), (16.0, 16.0));
        }
        let p = Path::new("/Users/x/Library/Containers/com.apple.MobileSMS/Data/a.png");
        assert_eq!(
            detect_blocked_container_app_key(p),
            Some("workspace.blockedApp.messages")
        );
    }

    #[test]
    fn test_system_metrics_permissions_and_libproc() {
        let (mut s, dl) = (
            SystemMetricsSampler::new(),
            Instant::now() + Duration::from_secs(5),
        );
        while !s.sample() {
            assert!(Instant::now() < dl, "background sample timed out");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(s.cpu_percent.is_finite() && s.mem_total_gib > 1.0 && s.cpu_history.len() == 2);
        s.network_monitoring_active = true;
        NETWORK_METRICS_SUBSCRIBERS.fetch_add(1, AcqRel);
        (s.net_down_bps, s.net_up_bps) = (42_600.0, 11_700.0);
        s.set_network_monitoring_active(false);
        assert_eq!((s.net_down_bps, s.net_up_bps), (0.0, 0.0));
        assert!(!probe_macos_permissions_detailed().running_as_app_bundle);

        let me = std::process::id() as i32;
        let (kids, info) = macos_libproc::snapshot_processes();
        assert!(info.contains_key(&me) && !kids.is_empty());
        assert!(Path::new(&macos_libproc::read_pid_cwd(me).expect("live cwd")).is_dir());
        let (ex, av) = macos_libproc::read_procargs2(me).expect("procargs2");
        assert!(!ex.is_empty() && !av.is_empty());

        let bound = (38411u16..38440).find_map(|p| {
            std::net::TcpListener::bind(("127.0.0.1", p))
                .ok()
                .map(|l| (l, p))
        });
        let samples = sample_pty_process_trees(&[me]);
        let mine = samples.get(&me).expect("root PID sample");
        if let Some((_l, port)) = bound {
            assert!(mine.listening_ports.contains(&port));
        }
    }

    #[test]
    fn test_cli_arg_extractors_and_nettop_tree_aggregation() {
        let ex = extract_resume_session_id_from_args;
        let (u1, u2) = (
            "5ea9e3a7-b59e-40fe-af11-2f7bc6c1167b",
            "11111111-2222-3333-4444-555555555555",
        );
        assert_eq!(
            ex(
                AgentKind::Agy,
                &format!("/Users/luosk/.local/bin/agy --resume {u1}")
            )
            .as_deref(),
            Some(u1)
        );
        assert_eq!(
            ex(AgentKind::Codex, &format!("codex resume {u2}")).as_deref(),
            Some(u2)
        );
        assert_eq!(ex(AgentKind::Agy, "/usr/local/bin/agy"), None);

        let argv = |s: &str| s.split(' ').map(String::from).collect::<Vec<_>>();
        let cb = argv("node -r ./preload.js --max-old-space-size 4096 /opt/homebrew/bin/codebuddy --resume abc12345");
        assert_eq!(
            extract_script_runtime_agent_arg(&cb),
            Some(AgentKind::CodeBuddy)
        );
        assert_eq!(
            extract_script_runtime_agent_arg(&argv("node server.js codex")),
            None
        );
        assert!(is_nettop_header_line(",bytes_in,bytes_out,"));
        for (line, exp) in [
            (",bytes_in,bytes_out,", None),
            (
                "antigravity.2566,809473,35660,",
                Some((2566, 809473, 35660)),
            ),
            ("com.apple.Safar.1756,2692,2685,", Some((1756, 2692, 2685))),
            (
                "Google Chrome H.1834,1387809,1904600,",
                Some((1834, 1387809, 1904600)),
            ),
            ("invalid_no_pid,10,20,", None),
        ] {
            assert_eq!(parse_nettop_csv_line(line), exp);
        }

        let kids = HashMap::from([
            (100, vec![200, 300]),
            (200, vec![201]),
            (201, vec![202]),
            (300, vec![301]),
            (500, vec![501]),
            (501, vec![502]),
        ]);
        let rates = HashMap::from([
            (100, (10., 5.)),
            (201, (1000., 200.)),
            (202, (500., 50.)),
            (203, (40., 15.)),
            (301, (300., 80.)),
            (500, (8., 2.)),
            (501, (2000., 400.)),
            (502, (500., 50.)),
            (999, (999999., 888888.)),
        ]);
        let extra = HashSet::from([203]);
        for (roots, ex, (ed, eu)) in [
            (&[100][..], Some(&extra), (1850., 350.)),
            (&[200], None, (1500., 250.)),
            (&[100, 500, 501, 200], None, (4318., 787.)),
        ] {
            let (d, u) = sum_trees_net_rates(roots, &kids, &rates, ex);
            assert!((d - ed).abs() < 1e-6 && (u - eu).abs() < 1e-6);
        }
    }

    #[test]
    fn test_display_geometry_clamping_and_split_view() {
        let mk = |i, r: [f64; 8], m| DisplayInfo {
            display_key: format!("cgdisplay-{}", i + 1),
            index: i,
            is_main: m,
            x: r[0],
            y: r[1],
            width: r[2],
            height: r[3],
            visible_x: r[4],
            visible_y: r[5],
            visible_width: r[6],
            visible_height: r[7],
        };
        let d0 = mk(0, [0., 0., 1512., 982., 0., 40., 1512., 910.], true);
        let d1 = mk(
            1,
            [1512., 0., 2560., 1440., 1512., 40., 2560., 1375.],
            false,
        );
        let (nx, ny, nw, nh) = compute_next_display_rect(100., 80., 1200., 800., &d0, &d1);
        assert!(
            nx >= 1512.
                && nx + nw <= 4072.
                && ny >= 40.
                && ny + nh <= 1415.
                && (nw, nh) == (1200., 800.)
        );

        let c = clamp_window_to_local_visible_rect;
        let v =
            display_local_visible_rect(&mk(0, [0., 0., 1512., 982., 0., 70., 1512., 875.], true));
        assert_eq!(v, (0., 37., 1512., 875.));
        assert_eq!(
            c(120., 37., 1300., 820., v, 1100., 600.),
            (120., 37., 1300., 820.)
        );
        assert_eq!(
            c(1800., 200., 2200., 1200., v, 1100., 600.),
            (0., 37., 1512., 875.)
        );

        let u = display_local_visible_rect(&mk(
            1,
            [0., 982., 2560., 1440., 64., 982., 2496., 1415.],
            false,
        ));
        assert_eq!(u, (64., 25., 2496., 1415.));
        assert_eq!(
            c(300., 120., 1900., 1100., u, 1100., 600.),
            (300., 120., 1900., 1100.)
        );

        for (fs, ww, sw, exp) in [
            (true, 3840., 3840., false),
            (true, 1728., 1728., false),
            (true, 3820., 3840., false),
            (true, 1916., 3840., true),
            (true, 2340., 3840., true),
            (true, 860., 1728., true),
            (false, 1920., 3840., false),
            (true, 1920., 0., false),
        ] {
            assert_eq!(is_split_view_tiled_fullscreen(fs, ww, sw), exp);
        }
    }

    #[test]
    fn test_with_advisory_lock_times_out_instead_of_deadlocking() {
        use std::os::unix::io::AsRawFd;
        let dir = test_tmp_dir("flock-timeout");
        let mut o = fs::OpenOptions::new();
        let h = o
            .create(true)
            .read(true)
            .write(true)
            .open(dir.join("directories.json.lock"))
            .unwrap();
        assert_eq!(
            unsafe { libc::flock(h.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        let t0 = Instant::now();
        let res: Result<()> = with_advisory_lock(&dir.join("directories.json"), || Ok(()));
        let dt = t0.elapsed();
        unsafe { libc::flock(h.as_raw_fd(), libc::LOCK_UN) };
        drop(h);
        let _ = fs::remove_dir_all(&dir);
        assert!(res.unwrap_err().to_string().contains("timed out"));
        assert!(dt >= Duration::from_millis(400) && dt < Duration::from_secs(3));
    }

    #[test]
    fn test_muxd_helper_app_resolution_and_open_args() {
        let base = test_tmp_dir("muxd-helper");
        let app = base.join("SnailDock.app");
        let h = app.join(MUXD_HELPER_APP_REL_PATH);
        let res = resolve_muxd_helper_app_in_bundle;
        fs::create_dir_all(h.join("Contents/MacOS")).unwrap();
        assert!(res(&app).is_none());
        fs::write(h.join("Contents/Info.plist"), "<plist/>").unwrap();
        assert!(res(&app).is_none());
        fs::write(h.join("Contents/MacOS/snaildock-muxd"), b"bin").unwrap();
        assert_eq!(res(&app).as_deref(), Some(h.as_path()));
        assert_eq!(
            resolve_muxd_binary_in_bundle(&app).as_deref(),
            Some(h.join("Contents/MacOS/snaildock-muxd").as_path())
        );

        let sock = "/Users/a&b/Application Support/SnailDock/snaildock-muxd-v1.sock";
        let envs = [
            ("PATH".into(), "/opt/homebrew/bin:/usr/bin".into()),
            ("CUSTOM".into(), "x=y & z".into()),
        ];
        let s: Vec<String> = build_muxd_helper_open_args(&h, Path::new(sock), &envs)
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(&s[..3], &["-n", "-g", "-F"]);
        assert!(s
            .windows(2)
            .any(|w| w == ["--env", "PATH=/opt/homebrew/bin:/usr/bin"]));
        assert!(s.windows(2).any(|w| w == ["--env", "CUSTOM=x=y & z"]));
        assert_eq!(
            Path::new(&s[s.iter().position(|x| x == "-a").unwrap() + 1]),
            h.as_path()
        );
        assert_eq!(
            &s[s.iter().position(|x| x == "--args").unwrap() + 1..],
            &["--socket", sock]
        );
        assert!(!s.contains(&"--daemonize".to_string()));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_parent_shell_app_bundle_parsing_and_procargs2() {
        let base = test_tmp_dir("parent-bundle");
        let app = base.join("SnailDock.app");
        let exe = app.join("Contents/MacOS/snaildock");
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        assert_eq!(parse_app_bundle_from_shell_exe(&exe).as_deref(), Some(app.as_path()));
        assert!(parse_app_bundle_from_shell_exe(&app.join("Contents/MacOS/other")).is_none());
        let _ = fs::remove_dir_all(&app);
        // Deleted/swapped-out `.app` bundle must not be returned so caller falls back to KERN_PROCARGS2.
        assert!(parse_app_bundle_from_shell_exe(&exe).is_none());

        #[cfg(target_os = "macos")]
        {
            let mut raw = 1i32.to_ne_bytes().to_vec();
            raw.extend_from_slice(b"/Applications/SnailDock.app/Contents/MacOS/snaildock\0/Applications/SnailDock.app/Contents/MacOS/snaildock\0");
            assert_eq!(
                parse_kern_procargs2_exec_path(&raw),
                Some(PathBuf::from(
                    "/Applications/SnailDock.app/Contents/MacOS/snaildock"
                ))
            );
            assert!(parse_kern_procargs2_exec_path(&[1, 0, 0, 0]).is_none());
            assert!(parse_kern_procargs2_exec_path(&[1, 0, 0, 0, 0]).is_none());
            let self_path = pid_exec_path_via_procargs2(std::process::id() as libc::c_int)
                .expect("KERN_PROCARGS2 must resolve current test binary path");
            assert!(self_path.is_file());
        }
        let _ = fs::remove_dir_all(&base);
    }
}
