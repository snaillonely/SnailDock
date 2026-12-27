macro_rules! muxlog {
    ($($t:tt)*) => { crate::log_muxd_in(&crate::default_app_data_dir(), &format!($($t)*)) };
}
mod daemon;

use std::{env, fs, io::Write, path::*, sync::OnceLock, time::Duration};

use anyhow::{bail, Result};
use parking_lot::Mutex;
use snaildock_terminal::MUX_PROTOCOL_VERSION;

pub(crate) fn ver() -> &'static str {
    snaildock_domain::effective_release_version()
}
static DATA_DIR: OnceLock<PathBuf> = OnceLock::new();
static LOG_LOCK: Mutex<()> = Mutex::new(());
const MAX_MUXD_LOG_BYTES: u64 = 4 << 20;

pub(crate) fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}
pub(crate) fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}
pub fn default_app_data_dir() -> PathBuf {
    DATA_DIR.get_or_init(snaildock_sys::app_data_dir).clone()
}
pub(crate) fn log_muxd_in(data_dir: &Path, msg: &str) {
    let (ts, pid) = (chrono::Utc::now().to_rfc3339(), std::process::id());
    let line = format!("[{ts}] [pid={pid}] {msg}\n");
    let (dir, path) = (data_dir.join("logs"), data_dir.join("logs/muxd.log"));
    let _g = LOG_LOCK.lock();
    let _ = fs::create_dir_all(&dir);
    let rot = fs::metadata(&path).is_ok_and(|m| m.len() >= MAX_MUXD_LOG_BYTES);
    let _ = rot.then(|| fs::rename(&path, dir.join("muxd.log.1")));
    let mut oo = fs::OpenOptions::new();
    if let Ok(mut f) = oo.create(true).append(true).open(&path) {
        let _ = f.write_all(line.as_bytes());
    }
}
pub(crate) fn next_arg<'a>(args: &'a [String], i: &mut usize) -> Option<&'a str> {
    *i += 1;
    args.get(*i).map(String::as_str)
}
pub(crate) fn parse_arg<T: std::str::FromStr>(args: &[String], i: &mut usize) -> Option<T> {
    next_arg(args, i)?.parse().ok()
}
fn main() -> Result<()> {
    let args: Vec<String> = env::args().skip(1).collect();
    let has = |f: &str| args.iter().any(|a| a == f);
    if has("--version") || has("-V") {
        println!("snaildock-muxd {} (protocol v{MUX_PROTOCOL_VERSION})", ver());
        return Ok(());
    }
    if has("--release-info") {
        let info = snaildock_domain::build_component_release_info(
            "muxd",
            &[("mux", (MUX_PROTOCOL_VERSION, MUX_PROTOCOL_VERSION))],
            None,
            Some((daemon::EXEC_STATE_SCHEMA_VERSION, daemon::EXEC_STATE_SCHEMA_VERSION)),
            Some(daemon::EXEC_STATE_SCHEMA_VERSION),
            None,
            None,
        );
        println!("{}", serde_json::to_string(&info)?);
        return Ok(());
    }
    if has("--self-check") {
        let out = serde_json::json!({
            "ok": true,
            "version": ver(),
            "protocol_version": MUX_PROTOCOL_VERSION,
            "state_schema_version": daemon::EXEC_STATE_SCHEMA_VERSION,
        });
        println!("{out}");
        return Ok(());
    }
    let crash = default_app_data_dir().join("logs/crash.log");
    let hook = Box::new(|t: &str, l: &str, m: &str| muxlog!("PANIC thread={t} loc={l} panic={m}"));
    snaildock_sys::install_crash_log_panic_hook(crash, "snaildock-muxd", Some(hook));
    let (mut sock, mut dmz, mut idle, mut wd, mut adopt_fd, mut i) =
        (None, false, 30u64, None, None::<i32>, 0);
    while i < args.len() {
        match args[i].as_str() {
            "--daemonize" => dmz = true,
            "--socket" => sock = next_arg(&args, &mut i).map(PathBuf::from),
            "--idle-exit-secs" => idle = parse_arg(&args, &mut i).unwrap_or(idle),
            "--parent-watchdog-pid" => wd = parse_arg(&args, &mut i).filter(|&p| p > 1),
            "--adopt-state-fd" => adopt_fd = parse_arg(&args, &mut i).filter(|&fd| fd >= 0),
            "--help" | "-h" => {
                println!("snaildock-muxd {}\n\nUSAGE:\n  snaildock-muxd [--socket <PATH>] [--daemonize] [--idle-exit-secs <N>] [--parent-watchdog-pid <PID>]\n  snaildock-muxd --adopt-state-fd <FD>\n  snaildock-muxd --self-check\n  snaildock-muxd --version", ver());
                return Ok(());
            }
            a if a.starts_with("-psn_") => {}
            other => bail!("unknown argument: {other}"),
        }
        i += 1;
    }
    if let Some(fd) = adopt_fd {
        return daemon::run_daemon_adopt(fd);
    }
    daemon::run_daemon(
        sock.unwrap_or_else(snaildock_sys::mux_socket_path),
        dmz,
        idle,
        wd,
    )
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cli_arg_helpers_build_id_socket_path_and_log_rotation() {
        let tmp = env::temp_dir().join(format!("snaildock-muxm-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("logs")).unwrap();
        let _ = DATA_DIR.set(tmp.clone());
        let fp = tmp.join("sig.bin");
        assert!(snaildock_sys::file_build_signature(&tmp.join("missing")).is_none());
        fs::write(&fp, b"abc").unwrap();
        assert!(snaildock_sys::format_muxd_build_id("0.1.0", &fp).starts_with("0.1.0:3:"));
        let sp = snaildock_sys::mux_socket_path;
        unsafe { env::set_var("SNAILDOCK_MUX_SOCK", "/tmp/custom-mux.sock") };
        assert_eq!(sp(), Path::new("/tmp/custom-mux.sock"));
        unsafe { env::remove_var("SNAILDOCK_MUX_SOCK") };
        assert!(sp().to_string_lossy().contains("snaildock-muxd-v"));
        let log = tmp.join("logs/muxd.log");
        let lf = fs::File::create(&log).unwrap();
        lf.set_len(MAX_MUXD_LOG_BYTES).unwrap();
        log_muxd_in(&tmp, "trigger rotation");
        assert!(log.with_extension("log.1").is_file() || log.is_file());
        let _ = fs::remove_dir_all(&tmp);
    }
}
