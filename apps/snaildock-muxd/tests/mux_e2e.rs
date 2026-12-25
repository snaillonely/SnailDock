use std::os::unix::net::UnixStream;
use std::process::{Child, Command, Stdio};
use std::{fs, path::*, sync::Arc, thread, time::*};

use snaildock_terminal::{
    MuxClient, PtyTerminal, TerminalColorPalette, CAP_BINARY_CHECKPOINT as CB,
    CAP_CLAIM_INPUT as CC, CAP_GRID_CHECKPOINT as CG, CAP_INPUT_OWNERSHIP as CO,
    CAP_SEQUENCED_OUTPUT as CS,
};

const BIN: &str = env!("CARGO_BIN_EXE_snaildock-muxd");
const PASTE_PY: &str = "import os,sys,tty,termios\nfd=sys.stdin.fileno();old=termios.tcgetattr(fd);buf=bytearray()\ntry:\n tty.setraw(fd);os.write(1,b'RAW_READY\\r\\n')\n while b'\\x1b[201~' not in buf:\n  c=os.read(fd,4096)\n  if not c: break\n  buf.extend(c)\nfinally:\n termios.tcsetattr(fd,termios.TCSADRAIN,old)\nprint('PASTE_LEN='+str(len(buf)))\n";

fn tmp_dir(tag: &str) -> PathBuf {
    let dir = PathBuf::from(format!("/tmp/snaildock-mux-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}
fn bin_cmd(args: &[&str], dir: Option<&Path>) -> Command {
    let (mut cmd, n) = (Command::new(BIN), Stdio::null);
    cmd.args(args).stdin(n()).stdout(n()).stderr(n());
    let _ = dir.map(|d| cmd.env("SNAILDOCK_DATA_DIR", d));
    cmd
}
struct Daemon(Child, PathBuf, PathBuf);
impl Daemon {
    fn start(name: &str, wpid: u32) -> Self {
        let dir = tmp_dir(&format!("e2e-{name}"));
        let sock = dir.join("muxd.sock");
        let (ss, wp) = (sock.to_string_lossy(), wpid.to_string());
        let mut cmd = bin_cmd(&["--socket", &ss, "--idle-exit-secs", "15"], Some(&dir));
        cmd.args(["--parent-watchdog-pid", &wp]);
        let d = Self(cmd.spawn().expect("spawn snaildock-muxd"), dir, sock);
        assert!(wait(5, || UnixStream::connect(&d.2).is_ok()));
        d
    }
    fn conn(&self) -> Arc<MuxClient> {
        MuxClient::connect(&self.2, "0.1.0").unwrap()
    }
    fn spawn(&self, c: &Arc<MuxClient>, s: &str) -> Arc<PtyTerminal> {
        let (f, c, sh, d) = (PtyTerminal::spawn_via_mux, c.clone(), "/bin/sh", &self.1);
        f(c, s, sh, &[], d, &[], 24, 80, None, None, None, false).unwrap()
    }
}
impl Drop for Daemon {
    fn drop(&mut self) {
        if let Ok(c) = MuxClient::connect(&self.2, "0.1.0") {
            let live_pid = c.status().daemon_pid;
            if let Ok(sessions) = c.list_sessions() {
                for s in sessions {
                    let _ = c.kill_session(&s.session_id);
                }
            }
            c.shutdown_if_idle();
            if live_pid > 1 && live_pid != self.0.id() && live_pid != std::process::id() {
                let dl = Instant::now() + Duration::from_secs(1);
                while alive(live_pid as i32) && Instant::now() < dl {
                    nap(20);
                }
                if alive(live_pid as i32) {
                    unsafe { libc::kill(live_pid as i32, libc::SIGTERM) };
                }
            }
        }
        let _ = (self.0.kill(), self.0.wait(), fs::remove_dir_all(&self.1));
    }
}

struct DaemonizedSockGuard {
    dir: PathBuf,
    sock: PathBuf,
    pid: Option<u32>,
}

impl Drop for DaemonizedSockGuard {
    fn drop(&mut self) {
        let mut live_pid = self.pid;
        if let Ok(c) = MuxClient::connect(&self.sock, "0.1.0") {
            let p = c.status().daemon_pid;
            if p > 1 && p != std::process::id() {
                live_pid = Some(p);
            }
            c.shutdown_if_idle();
        }
        if let Some(p) = live_pid.filter(|&p| p > 1 && p != std::process::id()) {
            let dl = Instant::now() + Duration::from_secs(2);
            while alive(p as i32) && Instant::now() < dl {
                nap(20);
            }
            if alive(p as i32) {
                unsafe { libc::kill(p as i32, libc::SIGTERM) };
                let dl2 = Instant::now() + Duration::from_millis(500);
                while alive(p as i32) && Instant::now() < dl2 {
                    nap(20);
                }
                if alive(p as i32) {
                    unsafe { libc::kill(p as i32, libc::SIGKILL) };
                }
            }
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}
fn nap(ms: u64) {
    thread::sleep(Duration::from_millis(ms));
}
fn alive(pid: i32) -> bool {
    pid > 0 && unsafe { libc::kill(pid, 0) } == 0
}
fn has_l(p: &PtyTerminal, s: &str) -> bool {
    p.snapshot().plain_lines.iter().any(|l| l.contains(s))
}
fn scr(p: &PtyTerminal, s: &str, secs: u64) {
    assert!(wait(secs, || has_l(p, s)));
}
fn att(c: &Arc<MuxClient>, s: &str, cl: bool, cp: bool) -> Arc<PtyTerminal> {
    PtyTerminal::attach_via_mux_with_options(c.clone(), s, cl, cp, None).unwrap()
}
fn sz(c: &MuxClient, sid: &str) -> Option<(u16, u16)> {
    let v = c.list_sessions().unwrap();
    let s = v.iter().find(|s| s.session_id == sid)?;
    Some((s.rows, s.cols))
}
fn wait(secs: u64, mut f: impl FnMut() -> bool) -> bool {
    let (dl, mut ok) = (Instant::now() + Duration::from_secs(secs), f());
    while !ok && Instant::now() < dl {
        nap(20);
        ok = f();
    }
    ok
}
#[test]
fn muxd_cli_subcommand_dispatch_and_validation() {
    let run_ok = |a: &[&str], d| bin_cmd(a, d).status().unwrap().success();
    for (line, ok) in [
        ("--version", true),
        ("--help", true),
        ("--self-check", true),
        ("--bad-arg", false),
        ("--unknown-updater-flag", false),
    ] {
        let a: Vec<&str> = line.split_whitespace().collect();
        assert_eq!(run_ok(&a, None), ok, "args={a:?}");
    }
    let ddir = tmp_dir("dmz");
    let dsock = ddir.join("dmz.sock");
    let mut dmz_guard = DaemonizedSockGuard {
        dir: ddir.clone(),
        sock: dsock.clone(),
        pid: None,
    };
    let ds = dsock.to_string_lossy();
    let a = ["--daemonize", "--socket", &ds, "--idle-exit-secs", "1"];
    assert!(run_ok(&a, Some(&ddir)) && wait(3, || UnixStream::connect(&dsock).is_ok()));
    if let Ok(c) = MuxClient::connect(&dsock, "0.1.0") {
        dmz_guard.pid = Some(c.status().daemon_pid);
    }
    assert!(run_ok(&a[1..], Some(&ddir)) && dsock.exists());
    nap(2150);
    let _ = MuxClient::connect(&dsock, "0.1.0").map(|c| c.shutdown_if_idle());
    assert!(wait(3, || !dsock.exists()));
    drop(dmz_guard);
}
#[test]
fn muxd_reattach_dsr_checkpoint_readonly_fencing_and_large_paste() {
    let mut d = Daemon::start("unified", std::process::id());
    let c1 = d.conn();
    let st = c1.status();
    assert!(!st.daemon_generation.is_empty() && !st.daemon_build_id.is_empty());
    let caps = [CG, CB, CS, CO, CC];
    assert!(caps.iter().all(|c| c1.supports_capability(c)) && c1.ping().unwrap().2 == 0);
    let p1 = d.spawn(&c1, "sess-hot");
    let cpid = p1.child_pid();
    assert!(p1.is_mux_backed() && p1.mux_session_id() == Some("sess-hot") && alive(cpid));
    p1.write_input(b"echo MUX_BEFORE_DETACH\n");
    scr(&p1, "MUX_BEFORE_DETACH", 4);
    let dsr = d.1.join("dsr.hex");
    let cmd = format!("sleep 0.2; stty raw -echo; printf '\\033[6n'; dd bs=1 count=6 2>/dev/null | od -An -tx1 > '{}'; stty sane\n", dsr.display());
    p1.write_input(cmd.as_bytes());
    nap(60);
    c1.notify_client_detach("hot-upgrade", 30).unwrap();
    drop((p1, c1));
    let has_dsr = |s: String| s.contains("1b") && s.contains("5b") && s.contains("52");
    assert!(wait(4, || fs::read_to_string(&dsr).is_ok_and(has_dsr)) && alive(cpid));
    let c2 = d.conn();
    assert_eq!(c2.list_sessions().unwrap().len(), 1);
    let p2 = att(&c2, "sess-hot", true, false);
    scr(&p2, "MUX_BEFORE_DETACH", 3);
    p2.write_input(b"dd if=/dev/zero bs=1024 count=300 2>/dev/null | tr '\\0' 'A'; printf '\\033[?1049h\\033[?2004h\\033[2;1HM2_ALT_\\344\\270\\255\\346\\226\\207_OK\\r\\n'\n");
    scr(&p2, "M2_ALT_中文_OK", 5);
    assert!(p2.snapshot().in_alt_screen && p2.is_bracketed_paste() && p2.mux_last_seq() > 0);
    drop(p2);
    let pcp = att(&c2, "sess-hot", true, true);
    assert!(pcp.snapshot().in_alt_screen && pcp.is_bracketed_paste() && !pcp.needs_resync());
    scr(&pcp, "M2_ALT_中文_OK", 3);
    pcp.write_input(b"printf '\\033[?1049l'\n");
    assert!(wait(3, || !pcp.snapshot().in_alt_screen));
    let py = d.1.join("read_paste.py");
    fs::write(&py, PASTE_PY).unwrap();
    pcp.write_input(format!("python3 '{}'\n", py.display()).as_bytes());
    scr(&pcp, "RAW_READY", 4);
    let body = "0123456789ABCDEF".repeat(8 * 1024);
    pcp.paste_text(&body);
    scr(&pcp, &format!("PASTE_LEN={}", body.len() + 12), 8);
    let (c3, log) = (d.conn(), d.1.join("logs/muxd.log"));
    let pro = att(&c3, "sess-hot", false, true);
    pro.resize(14, 50);
    pro.write_input(b"echo PREMATURE_FENCED\n");
    nap(120);
    assert_eq!(sz(&c2, "sess-hot"), Some((24, 80)));
    let cnt = || fs::read_to_string(&log).map_or(0, |s| s.matches("attached client=").count());
    let before = cnt();
    assert!(pro.claim_mux_input_ownership().unwrap() && cnt() == before);
    pro.resize(36, 120);
    pro.set_palette(TerminalColorPalette::from_hex(0xC0CAF5, 0x1A1D2A, 0xF5E0DC));
    nap(80);
    pcp.write_input(b"echo STALE_OLD_OWNER\n");
    pcp.resize(12, 40);
    pro.write_input(b"echo NEW_OWNER_OK\n");
    scr(&pro, "NEW_OWNER_OK", 4);
    assert!(!has_l(&pro, "PREMATURE_FENCED") && !has_l(&pro, "STALE_OLD_OWNER"));
    assert_eq!(sz(&c3, "sess-hot"), Some((36, 120)));
    let c4 = d.conn();
    let p4 = att(&c4, "sess-hot", false, true);
    c4.detach_session("sess-hot");
    nap(40);
    pro.write_input(b"echo GAP_MARKER_777\n");
    scr(&pro, "GAP_MARKER_777", 3);
    assert!(p4.claim_mux_input_ownership().unwrap());
    scr(&p4, "GAP_MARKER_777", 3);
    p4.write_input(b"for i in $(seq 1 600); do echo FLOOD_LINE_$i; done; echo FLOOD_DONE\n");
    assert!(c4.ping().is_ok() && !c4.list_sessions().unwrap().is_empty());
    scr(&p4, "FLOOD_DONE", 5);
    c4.shutdown_if_idle();
    assert_eq!(c4.ping().unwrap().2, 1);
    p4.terminate();
    assert!(wait(4, || c4.ping().is_ok_and(|p| p.2 == 0)));
    c4.shutdown_if_idle();
    drop((p4, pro, pcp, c4, c3, c2));
    assert!(wait(4, || matches!(d.0.try_wait(), Ok(Some(_)))));
}
#[test]
fn parent_watchdog_reaps_hosted_children_when_watched_parent_dies() {
    let mut par = Command::new("/bin/sleep").arg("60").spawn().unwrap();
    let mut wd = Daemon::start("watchdog", par.id());
    let c = wd.conn();
    let pid = wd.spawn(&c, "sess-orphan").child_pid();
    assert!(alive(pid));
    drop(c);
    let _ = (par.kill(), par.wait());
    assert!(wait(4, || matches!(wd.0.try_wait(), Ok(Some(_)))) && wait(2, || !alive(pid)));
}
#[test]
fn muxd_in_place_execve_hot_upgrade_preserves_pid_pty_stream_and_waitpid() {
    let mut d = Daemon::start("exec-hot", std::process::id());
    let c1 = d.conn();
    assert!(c1.supports_capability(snaildock_terminal::CAP_HOT_EXEC_UPGRADE));
    let orig_mux_pid = c1.status().daemon_pid;
    let orig_gen = c1.status().daemon_generation.clone();
    assert_eq!(orig_mux_pid, d.0.id());

    // Pre-flight rejects missing binary or wrong expected version without disturbing daemon.
    assert!(c1
        .hot_exec_upgrade(Path::new("/definitely/missing/muxd"), None)
        .is_err());
    assert!(c1
        .hot_exec_upgrade(Path::new(BIN), Some("99.99.99"))
        .is_err());

    let p1 = d.spawn(&c1, "sess-exec");
    let child_pid = p1.child_pid();
    assert!(alive(child_pid));

    // Start a continuous output flood that spans across the in-place execv transition,
    // and also write an identical copy to a file for exact 0-byte-loss verification.
    let marker_file = d.1.join("stream_done.flag");
    let script = format!(
        "i=1; while [ $i -le 300 ]; do printf 'EXEC_STREAM_%04d\\n' $i; if [ $i -eq 80 ]; then sleep 0.35; fi; i=$((i+1)); done; touch '{}'\n",
        marker_file.display()
    );
    p1.write_input(script.as_bytes());
    scr(&p1, "EXEC_STREAM_0080", 4);

    // Copy current muxd binary to a distinct path to simulate an immutable release slot v2.
    let v2_bin = d.1.join("snaildock-muxd-v2");
    fs::copy(BIN, &v2_bin).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&v2_bin, fs::Permissions::from_mode(0o755)).unwrap();
    }

    let (sched_pid, sess_cnt) = c1
        .hot_exec_upgrade(&v2_bin, Some(env!("CARGO_PKG_VERSION")))
        .expect("hot_exec_upgrade RPC should succeed");
    assert_eq!(sched_pid, orig_mux_pid);
    assert_eq!(sess_cnt, 1);
    drop((p1, c1));

    // Wait for execv to adopt state and serve connections again with the EXACT SAME PID.
    let mut c2 = None;
    assert!(wait(6, || {
        if let Ok(cli) = MuxClient::connect(&d.2, "0.2.0") {
            let st = cli.status();
            if st.daemon_pid == orig_mux_pid && st.daemon_generation == orig_gen {
                c2 = Some(cli);
                return true;
            }
        }
        false
    }));
    let c2 = c2.unwrap();
    assert_eq!(c2.status().daemon_pid, orig_mux_pid);
    assert!(alive(child_pid));

    let p2 = att(&c2, "sess-exec", true, true);
    assert_eq!(p2.child_pid(), child_pid);
    assert!(wait(6, || marker_file.exists()), "marker file never created");
    if !wait(3, || has_l(&p2, "EXEC_STREAM_0300")) {
        eprintln!("MUXD LOG:\n{}", fs::read_to_string(d.1.join("logs/muxd.log")).unwrap_or_default());
        eprintln!("P2 SNAP:\n{:?}", p2.snapshot().plain_lines);
        panic!("missing EXEC_STREAM_0300");
    }

    // Verify zero line loss across the entire 1..=300 stream using full scrollback + screen.
    // Send a post-exec command AND exit with a distinct code 42 to verify waitpid() parenthood!
    p2.write_input(b"echo POST_EXEC_INTERACTIVE_OK; exit 42\n");
    scr(&p2, "POST_EXEC_INTERACTIVE_OK", 4);
    assert!(wait(5, || p2.is_exited()));
    assert_eq!(p2.exit_code(), 42);

    // Verify all 300 lines exist in the reconstructed terminal buffer (scrollback + visible).
    let dump = String::from_utf8_lossy(&p2.export_history_ansi(5000)).into_owned();
    for idx in 1..=300 {
        let needle = format!("EXEC_STREAM_{idx:04}");
        assert!(
            dump.contains(&needle),
            "missing line {needle} after in-place execv"
        );
    }

    c2.shutdown_if_idle();
    drop((p2, c2));
    assert!(wait(4, || matches!(d.0.try_wait(), Ok(Some(_)))));
}

#[test]
fn muxd_idempotent_write_op_and_exec_generation_survive_execve() {
    let mut d = Daemon::start("exec-op-idem", std::process::id());
    let c1 = d.conn();
    assert!(c1.supports_capability(snaildock_terminal::CAP_IDEMPOTENT_WRITE_OP));
    let ping1 = c1.ping_detailed().unwrap();
    let orig_pid = ping1.daemon_pid;
    let gen_before = ping1.exec_generation;

    let p1 = d.spawn(&c1, "sess-op");
    let log_file = d.1.join("op_counter.log");
    let cmd = format!("echo HIT >> '{}'\n", log_file.display());

    // Same op_id submitted twice before execv executes EXACTLY ONCE.
    assert!(c1
        .write_input_idempotent("sess-op", "op-unique-1", cmd.as_bytes())
        .unwrap());
    assert!(!c1
        .write_input_idempotent("sess-op", "op-unique-1", cmd.as_bytes())
        .unwrap());
    assert!(wait(4, || fs::read_to_string(&log_file)
        .map(|s| s.lines().count() == 1)
        .unwrap_or(false)));

    // Perform in-place execv upgrade to a copy of muxd.
    let v2_bin = d.1.join("snaildock-muxd-v2");
    fs::copy(BIN, &v2_bin).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&v2_bin, fs::Permissions::from_mode(0o755)).unwrap();
    }
    c1.hot_exec_upgrade(&v2_bin, Some(env!("CARGO_PKG_VERSION")))
        .unwrap();
    drop((p1, c1));

    // Reconnect and verify PID unchanged AND exec_generation incremented!
    let mut c2 = None;
    assert!(wait(6, || {
        if let Ok(cli) = MuxClient::connect(&d.2, "0.2.0") {
            if let Ok(p) = cli.ping_detailed() {
                if p.daemon_pid == orig_pid && p.exec_generation > gen_before {
                    c2 = Some(cli);
                    return true;
                }
            }
        }
        false
    }));
    let c2 = c2.unwrap();
    assert!(c2.ping_detailed().unwrap().exec_generation > gen_before);

    // Replaying the SAME op_id AFTER execv MUST STILL BE DEDUPED!
    assert!(!c2
        .write_input_idempotent("sess-op", "op-unique-1", cmd.as_bytes())
        .unwrap());
    // A brand-new op_id executes once after execv.
    assert!(c2
        .write_input_idempotent("sess-op", "op-unique-2", cmd.as_bytes())
        .unwrap());
    assert!(wait(4, || fs::read_to_string(&log_file)
        .map(|s| s.lines().count() == 2)
        .unwrap_or(false)));
    nap(150);
    assert_eq!(
        fs::read_to_string(&log_file).unwrap().lines().count(),
        2,
        "idempotent WriteInputOp must execute each unique op_id at most once across execv"
    );

    let p2 = att(&c2, "sess-op", true, true);
    p2.write_input(b"exit 0\n");
    assert!(wait(4, || p2.is_exited()));
    c2.shutdown_if_idle();
    drop((p2, c2));
    assert!(wait(4, || matches!(d.0.try_wait(), Ok(Some(_)))));
}
