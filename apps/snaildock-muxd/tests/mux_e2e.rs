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
    assert!(
        c1.supports_capability(snaildock_terminal::CAP_IDEMPOTENT_WRITE_OP),
        "muxd must advertise CAP_IDEMPOTENT_WRITE_OP"
    );
    let ping1 = c1.ping_detailed().unwrap();
    let orig_pid = ping1.daemon_pid;
    let gen_before = ping1.exec_generation;

    let p1 = d.spawn(&c1, "sess-op");
    let log_file = d.1.join("op_counter.log");
    let cmd = format!("echo HIT >> '{}'\n", log_file.display());

    // 1. First idempotent write op writes full bytes and executes once.
    let out1 = p1.write_input_op("op-pty-1", cmd.as_bytes(), true).unwrap();
    assert!(out1.accepted && !out1.deduplicated && out1.bytes_written == cmd.len());
    assert!(wait(4, || fs::read_to_string(&log_file)
        .map(|s| s.lines().count() == 1)
        .unwrap_or(false)));

    // 2. Retrying the EXACT same op_id before execv deduplicates cleanly without writing twice!
    let out1_dup = p1.write_input_op("op-pty-1", cmd.as_bytes(), true).unwrap();
    assert!(out1_dup.accepted && out1_dup.deduplicated && out1_dup.bytes_written == cmd.len());
    nap(120);
    assert_eq!(
        fs::read_to_string(&log_file).unwrap_or_default().lines().count(),
        1,
        "duplicate write_input_op before execv must not re-execute command"
    );

    // 3. Non-owner client is fenced (confirmed NOT executed) and ClaimInput advances session generation!
    let c_ro = d.conn();
    let _p_ro = att(&c_ro, "sess-op", false, true);
    let fenced_err = c_ro.write_input_op(
        "sess-op",
        "op-fenced",
        cmd.as_bytes(),
        None,
        Duration::from_secs(2),
    );
    assert!(fenced_err.is_err(), "non-owner write_input_op must be fenced");
    let claim1 = c_ro.claim_input("sess-op", Duration::from_secs(2)).unwrap();
    assert!(claim1.owner_claimed && claim1.generation > out1.generation);
    // Stale expected_generation is rejected without executing.
    let stale_err = c_ro.write_input_op(
        "sess-op",
        "op-stale-gen",
        cmd.as_bytes(),
        Some(out1.generation),
        Duration::from_secs(2),
    );
    assert!(stale_err.is_err(), "stale expected_generation must be rejected");
    assert_eq!(
        c_ro.query_write_op("sess-op", "op-stale-gen", Duration::from_secs(2))
            .unwrap(),
        None
    );
    drop((_p_ro, c_ro));

    // 4. Perform in-place execv upgrade to a copy of muxd.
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

    // 5. Reconnect and verify PID unchanged, exec_generation incremented, AND op-pty-1 dedupe
    // ledger + session input generation survived execv!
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
    assert_eq!(
        c2.query_write_op("sess-op", "op-pty-1", Duration::from_secs(2))
            .unwrap(),
        Some(cmd.len()),
        "committed op-pty-1 ledger must survive in-place execv"
    );

    let p2 = att(&c2, "sess-op", true, true);
    // Retrying op-pty-1 AFTER execv MUST deduplicate and NOT execute a second time!
    let out1_after_exec = p2.write_input_op("op-pty-1", cmd.as_bytes(), true).unwrap();
    assert!(
        out1_after_exec.accepted
            && out1_after_exec.deduplicated
            && out1_after_exec.generation >= claim1.generation
    );
    nap(150);
    assert_eq!(
        fs::read_to_string(&log_file).unwrap_or_default().lines().count(),
        1,
        "duplicate write_input_op after execv must not re-execute command"
    );

    // New op-pty-2 executes once, and retrying it deduplicates.
    let out2 = p2.write_input_op("op-pty-2", cmd.as_bytes(), true).unwrap();
    assert!(out2.accepted && !out2.deduplicated && out2.bytes_written == cmd.len());
    assert!(wait(4, || fs::read_to_string(&log_file)
        .map(|s| s.lines().count() == 2)
        .unwrap_or(false)));
    let out2_dup = p2.write_input_op("op-pty-2", cmd.as_bytes(), true).unwrap();
    assert!(out2_dup.accepted && out2_dup.deduplicated);
    nap(120);
    assert_eq!(
        fs::read_to_string(&log_file).unwrap_or_default().lines().count(),
        2
    );

    p2.write_input(b"exit 0\n");
    assert!(wait(4, || p2.is_exited()));
    c2.shutdown_if_idle();
    drop((p2, c2));
    assert!(wait(4, || matches!(d.0.try_wait(), Ok(Some(_)))));
}

/// R08: Covers preflight failure, `execv` syscall failure recovery (preserving live PTY & old
/// exec_generation), exact `(tx_id, target_identity, expected_epoch)` idempotent replay vs
/// `tx_id_conflict` rejection, stale `expected_exec_generation` fencing, and `attach(claim_input=true)`
/// session generation bump fencing stale writers.
#[test]
fn r08_muxd_exec_syscall_failure_tx_conflict_idempotent_replay_and_attach_generation_fence() {
    let mut d = Daemon::start("r08-exec", std::process::id());
    let c1 = d.conn();
    let p0 = c1.ping_detailed().unwrap();
    let orig_pid = p0.daemon_pid;
    let orig_gen = p0.exec_generation;

    let pty1 = d.spawn(&c1, "sess-r08");
    let cpid = pty1.child_pid();
    pty1.write_input(b"echo R08_BEFORE_EXEC_FAIL\n");
    scr(&pty1, "R08_BEFORE_EXEC_FAIL", 4);
    let seq_before = c1
        .list_sessions()
        .unwrap()
        .into_iter()
        .find(|s| s.session_id == "sess-r08")
        .unwrap()
        .seq;

    // 1. Trigger a real `libc::execv` syscall failure AFTER `--self-check` preflight passes:
    //    wrapper succeeds on `--self-check` and immediately removes its own execute bit so `execv`
    //    fails with EACCES -> muxd v1 MUST recover cleanly, keep PID/PTY/exec_gen untouched!
    let eacces_bin = d.1.join("muxd-selfcheck-then-eacces");
    fs::write(
        &eacces_bin,
        format!(
            "#!/bin/sh\n\
             if [ \"$1\" = \"--self-check\" ]; then\n\
               echo '{{\"ok\":true,\"version\":\"{}\",\"protocol_version\":{},\"state_schema_version\":1}}'\n\
               chmod 0644 \"$0\"\n\
               exit 0\n\
             fi\n\
             exit 99\n",
            env!("CARGO_PKG_VERSION"),
            snaildock_terminal::MUX_PROTOCOL_VERSION
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&eacces_bin, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let _ = c1
        .hot_exec_upgrade_with_tx(
            &eacces_bin,
            Some(env!("CARGO_PKG_VERSION")),
            Some("tx-mux-exec-fail"),
            Some(orig_gen),
        )
        .expect("preflight passed so HotExecScheduled is sent before execv syscall fails");
    nap(250);
    // Original v1 MUST still be serving with exact same PID, unchanged exec_generation, and live PTY!
    let c_after_fail = d.conn();
    let pf = c_after_fail.ping_detailed().unwrap();
    assert_eq!(pf.daemon_pid, orig_pid);
    assert_eq!(pf.exec_generation, orig_gen, "failed execv MUST NOT increment exec_generation");
    assert_ne!(
        pf.last_tx_id.as_deref(),
        Some("tx-mux-exec-fail"),
        "failed execv MUST NOT record tx_id as committed"
    );
    assert!(alive(cpid));
    pty1.write_input(b"echo R08_SURVIVED_EXEC_EACCES\n");
    scr(&pty1, "R08_SURVIVED_EXEC_EACCES", 4);
    drop(c_after_fail);

    // 2. Ownership takeover via `attach(claim_input=true)` bumps `input_generation` & fences stale writer!
    let gen_before_takeover = c1
        .list_sessions()
        .unwrap()
        .into_iter()
        .find(|s| s.session_id == "sess-r08")
        .unwrap()
        .generation;
    let c_take = d.conn();
    let p_take = att(&c_take, "sess-r08", true, true);
    let gen_after_takeover = c_take
        .list_sessions()
        .unwrap()
        .into_iter()
        .find(|s| s.session_id == "sess-r08")
        .unwrap()
        .generation;
    assert!(
        gen_after_takeover > gen_before_takeover,
        "attach(claim_input=true) must advance input_generation ({gen_before_takeover} -> {gen_after_takeover})"
    );
    assert!(
        c1.write_input_op(
            "sess-r08",
            "op-stale-owner",
            b"echo STALE\n",
            Some(gen_before_takeover),
            Duration::from_secs(2)
        )
        .is_err(),
        "old owner must be fenced after attach(claim_input=true)"
    );
    drop((p_take, c_take, pty1));

    // 3. Successful in-place execv with tx_id + expected_exec_generation:
    let v2_bin = d.1.join("snaildock-muxd-r08-v2");
    let v2_other = d.1.join("snaildock-muxd-r08-other");
    fs::copy(BIN, &v2_bin).unwrap();
    fs::copy(BIN, &v2_other).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&v2_bin, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&v2_other, fs::Permissions::from_mode(0o755)).unwrap();
    }
    #[cfg(target_os = "macos")]
    {
        let out = Command::new("/usr/bin/codesign")
            .args([
                "--force",
                "--sign",
                "-",
                "--identifier",
                "com.isnailbook.snaildock.r08.muxd.other",
            ])
            .arg(&v2_other)
            .output()
            .unwrap();
        assert!(out.status.success());
    }

    c1.hot_exec_upgrade_with_tx(
        &v2_bin,
        Some(env!("CARGO_PKG_VERSION")),
        Some("tx-mux-ok-1"),
        Some(orig_gen),
    )
    .expect("valid hot_exec_upgrade_with_tx must succeed");
    drop(c1);

    let mut c2 = None;
    assert!(wait(6, || {
        if let Ok(cli) = MuxClient::connect(&d.2, "0.2.0") {
            if cli
                .ping_detailed()
                .is_ok_and(|p| p.exec_generation == orig_gen + 1)
            {
                c2 = Some(cli);
                return true;
            }
        }
        false
    }));
    let c2 = c2.unwrap();
    let p_after = c2.ping_detailed().unwrap();
    assert_eq!(p_after.daemon_pid, orig_pid);
    assert_eq!(p_after.exec_generation, orig_gen + 1);
    assert_eq!(p_after.last_tx_id.as_deref(), Some("tx-mux-ok-1"));

    // Verify PTY session, child_pid, and monotonic output sequence survived!
    let sess_after = c2
        .list_sessions()
        .unwrap()
        .into_iter()
        .find(|s| s.session_id == "sess-r08")
        .unwrap();
    assert_eq!(sess_after.child_pid, cpid);
    assert!(sess_after.seq >= seq_before);

    // 4. Exact duplicate replay of (tx-mux-ok-1, v2_bin, orig_gen) -> idempotent, ZERO second execv!
    c2.hot_exec_upgrade_with_tx(
        &v2_bin,
        Some(env!("CARGO_PKG_VERSION")),
        Some("tx-mux-ok-1"),
        Some(orig_gen),
    )
    .expect("exact same HotExecUpgrade tx replay must succeed idempotently");
    nap(150);
    assert_eq!(
        c2.ping_detailed().unwrap().exec_generation,
        orig_gen + 1,
        "idempotent replay MUST NOT perform a second execv!"
    );

    // 5. Conflicting binary OR conflicting expected_exec_generation on SAME tx_id -> REJECTED!
    let conflict_bin = c2.hot_exec_upgrade_with_tx(
        &v2_other,
        Some(env!("CARGO_PKG_VERSION")),
        Some("tx-mux-ok-1"),
        Some(orig_gen),
    );
    assert!(
        conflict_bin
            .as_ref()
            .is_err_and(|e| e.to_string().contains("tx_id_conflict")),
        "conflicting binary for same tx_id must fail with tx_id_conflict, got: {conflict_bin:?}"
    );
    let conflict_epoch = c2.hot_exec_upgrade_with_tx(
        &v2_bin,
        Some(env!("CARGO_PKG_VERSION")),
        Some("tx-mux-ok-1"),
        Some(orig_gen + 1),
    );
    assert!(
        conflict_epoch
            .as_ref()
            .is_err_and(|e| e.to_string().contains("tx_id_conflict")),
        "conflicting expected_exec_generation for same tx_id must fail with tx_id_conflict, got: {conflict_epoch:?}"
    );

    // 6. Stale expected_exec_generation with a NEW tx_id -> REJECTED with fence mismatch!
    let stale_fence = c2.hot_exec_upgrade_with_tx(
        &v2_other,
        Some(env!("CARGO_PKG_VERSION")),
        Some("tx-mux-stale-2"),
        Some(orig_gen),
    );
    assert!(
        stale_fence
            .as_ref()
            .is_err_and(|e| e.to_string().contains("fence mismatch")),
        "stale expected_exec_generation must fail with fence mismatch, got: {stale_fence:?}"
    );

    // 7. Business PTY op dedupe (`op_id`) stays strictly separate from upgrade `tx_id`!
    let p_end = att(&c2, "sess-r08", true, true);
    let op_res = p_end
        .write_input_op("tx-mux-ok-1", b"echo BIZ_OP_SEPARATE\n", true)
        .unwrap();
    assert!(op_res.accepted && !op_res.deduplicated);
    scr(&p_end, "BIZ_OP_SEPARATE", 4);

    p_end.write_input(b"exit 0\n");
    assert!(wait(4, || p_end.is_exited()));
    c2.shutdown_if_idle();
    drop((p_end, c2));
    assert!(wait(4, || matches!(d.0.try_wait(), Ok(Some(_)))));
}

#[test]
fn muxd_strict_readonly_standby_atomic_transfer_owners_query_and_crash_reclaim() {
    use snaildock_terminal::mux_protocol::{
        encode_session_bytes, read_frame_into, write_frame_no_flush, MuxEvent, MuxEventEnvelope,
        MuxOwnerTransferItem, MuxRequest, MuxRequestEnvelope, CAP_STRICT_READONLY_ATTACH,
        CAP_TRANSFER_OWNERS, FRAME_TAG_EVENT_JSON, FRAME_TAG_REQUEST_JSON, FRAME_TAG_WRITE_INPUT,
        MUX_PROTOCOL_VERSION,
    };
    use std::io::Write as _;

    let d = Daemon::start("stage1-xfer", std::process::id());
    let ca = d.conn();
    assert!(ca.supports_capability(CAP_STRICT_READONLY_ATTACH));
    assert!(ca.supports_capability(CAP_TRANSFER_OWNERS));
    assert!(ca.client_id() > 0);

    // Spawn 3 sessions owned by App A (ca), including continuous background output on s1.
    let pa1 = d.spawn(&ca, "s1");
    let pa2 = d.spawn(&ca, "s2");
    let pa3 = d.spawn(&ca, "s3-exited");
    let pid1 = pa1.child_pid();
    let pid3 = pa3.child_pid();

    pa1.write_input(
        b"i=1; while [ $i -le 120 ]; do printf 'STREAM_S1_%03d\\n' $i; sleep 0.01; i=$((i+1)); done\n",
    );
    pa2.write_input(b"echo S2_INIT_FROM_A\n");
    pa3.write_input(b"echo S3_EXITING_NOW; exit 0\n");
    scr(&pa2, "S2_INIT_FROM_A", 4);
    assert!(wait(4, || pa3.is_exited()));

    // Verify strict read-only attach NEVER auto-claims even when a session has NO owner!
    // Temporarily spawn s_orphan on a short-lived client that disconnects immediately.
    {
        let c_temp = d.conn();
        let p_orphan = d.spawn(&c_temp, "s-orphan");
        p_orphan.write_input(b"echo ORPHAN_ALIVE\n");
        scr(&p_orphan, "ORPHAN_ALIVE", 4);
    }
    assert!(wait(3, || {
        ca.list_sessions()
            .unwrap()
            .into_iter()
            .find(|s| s.session_id == "s-orphan")
            .is_some_and(|s| s.owner_client_id.is_none())
    }));

    // Connect Standby App B in strict read-only mode.
    let cb = MuxClient::connect_standby_readonly(&d.2, "0.2.0").unwrap();
    assert!(cb.is_standby_readonly());
    assert!(cb.client_id() > 0 && cb.client_id() != ca.client_id());

    let pb_orphan = PtyTerminal::attach_via_mux_strict_readonly(cb.clone(), "s-orphan", true, None)
        .expect("strict readonly attach to unowned session");
    scr(&pb_orphan, "ORPHAN_ALIVE", 3);
    let orphan_meta = ca
        .list_sessions()
        .unwrap()
        .into_iter()
        .find(|s| s.session_id == "s-orphan")
        .unwrap();
    assert_eq!(
        orphan_meta.owner_client_id, None,
        "strict_readonly attach MUST NOT auto-claim unowned session"
    );

    let pb1 = PtyTerminal::attach_via_mux_strict_readonly(cb.clone(), "s1", true, None).unwrap();
    let pb2 = PtyTerminal::attach_via_mux_strict_readonly(cb.clone(), "s2", true, None).unwrap();
    let pb3 =
        PtyTerminal::attach_via_mux_strict_readonly(cb.clone(), "s3-exited", true, None).unwrap();
    scr(&pb2, "S2_INIT_FROM_A", 3);

    // Standby client mutations are blocked both client-side and server-side (even over raw socket!).
    pb2.write_input(b"echo STANDBY_FORBIDDEN_CLIENT\n");
    pb2.resize(12, 40);
    assert!(cb
        .write_input_op("s2", "op-standby", b"echo BAD\n", Some(1), Duration::from_secs(2))
        .is_err());
    assert!(cb.claim_input("s2", Duration::from_secs(2)).is_err());

    // Forge raw mutating wire frames directly on a standby_readonly connection to verify daemon-side role checks!
    {
        let mut raw_ro = UnixStream::connect(&d.2).unwrap();
        let hello = MuxRequestEnvelope {
            req_id: 1,
            req: MuxRequest::Hello {
                protocol_version: MUX_PROTOCOL_VERSION,
                client_version: "raw-ro".into(),
                client_pid: std::process::id(),
                capabilities: vec![],
                standby_readonly: true,
            },
        };
        write_frame_no_flush(
            &mut raw_ro,
            FRAME_TAG_REQUEST_JSON,
            &serde_json::to_vec(&hello).unwrap(),
        )
        .unwrap();
        raw_ro.flush().unwrap();
        let mut pay = Vec::new();
        assert_eq!(
            read_frame_into(&mut raw_ro, &mut pay).unwrap(),
            Some(FRAME_TAG_EVENT_JSON)
        );
        // Attempt raw T_IN + ClaimInput + Spawn + Kill on standby connection -> all rejected/ignored!
        write_frame_no_flush(
            &mut raw_ro,
            FRAME_TAG_WRITE_INPUT,
            &encode_session_bytes("s2", b"echo RAW_FORGED_STANDBY\n"),
        )
        .unwrap();
        for (rid, req) in [
            (
                2u64,
                MuxRequest::ClaimInput {
                    session_id: "s2".into(),
                },
            ),
            (
                3u64,
                MuxRequest::Kill {
                    session_id: "s2".into(),
                },
            ),
            (
                4u64,
                MuxRequest::Spawn {
                    session_id: "s-forged".into(),
                    program: "/bin/sh".into(),
                    args: vec![],
                    cwd: "/tmp".into(),
                    envs: vec![],
                    rows: 24,
                    cols: 80,
                    initial_history_b64: None,
                    divider_label: None,
                    seed_to_scrollback_only: false,
                },
            ),
        ] {
            write_frame_no_flush(
                &mut raw_ro,
                FRAME_TAG_REQUEST_JSON,
                &serde_json::to_vec(&MuxRequestEnvelope { req_id: rid, req }).unwrap(),
            )
            .unwrap();
            raw_ro.flush().unwrap();
            assert_eq!(
                read_frame_into(&mut raw_ro, &mut pay).unwrap(),
                Some(FRAME_TAG_EVENT_JSON)
            );
            let env: MuxEventEnvelope = serde_json::from_slice(&pay).unwrap();
            assert!(
                matches!(env.event, MuxEvent::Error { .. }),
                "expected daemon error on forged standby request {rid}, got {:?}",
                env.event
            );
        }
    }
    nap(80);
    assert!(
        !has_l(&pa2, "STANDBY_FORBIDDEN_CLIENT") && !has_l(&pa2, "RAW_FORGED_STANDBY"),
        "standby connection must never write to PTY"
    );
    assert_eq!(sz(&ca, "s2"), Some((24, 80)));

    // All-or-nothing batch failure: wrong expected_generation on s2 MUST leave s1 & s2 untouched!
    let bad_batch = ca.transfer_owners(
        "tx-bad-gen",
        cb.client_id(),
        vec![
            MuxOwnerTransferItem {
                session_id: "s1".into(),
                expected_generation: 1,
            },
            MuxOwnerTransferItem {
                session_id: "s2".into(),
                expected_generation: 99,
            },
        ],
        false,
        Duration::from_secs(3),
    );
    assert!(bad_batch.is_err());
    for sid in ["s1", "s2"] {
        let sum = ca
            .list_sessions()
            .unwrap()
            .into_iter()
            .find(|s| s.session_id == sid)
            .unwrap();
        assert_eq!(sum.owner_client_id, Some(ca.client_id()));
        assert_eq!(sum.generation, 1, "failed batch must not mutate {sid}");
    }
    assert!(
        !ca.query_transfer("tx-bad-gen", vec!["s1".into(), "s2".into()], Duration::from_secs(2))
            .unwrap()
            .committed
    );

    // Atomic batch transfer of (s1, s2, s3-exited) from A -> B!
    let spec = vec![
        MuxOwnerTransferItem {
            session_id: "s1".into(),
            expected_generation: 1,
        },
        MuxOwnerTransferItem {
            session_id: "s2".into(),
            expected_generation: 1,
        },
        MuxOwnerTransferItem {
            session_id: "s3-exited".into(),
            expected_generation: 1,
        },
    ];
    let xfer = ca
        .transfer_owners(
            "tx-relay-1",
            cb.client_id(),
            spec.clone(),
            false,
            Duration::from_secs(3),
        )
        .expect("atomic transfer_owners should succeed");
    assert_eq!(xfer.target_client_id, cb.client_id());
    assert_eq!(xfer.sessions.len(), 3);
    assert!(xfer.sessions.iter().all(|s| s.generation == 2));
    assert!(
        xfer.sessions
            .iter()
            .find(|s| s.session_id == "s3-exited")
            .unwrap()
            .exited
    );
    assert!(!alive(pid3), "exited session must NEVER respawn child process");

    // Idempotent retry returns exact same outcome without bumping generation to 3; conflict fails!
    let xfer_idem = ca
        .transfer_owners(
            "tx-relay-1",
            cb.client_id(),
            spec.clone(),
            false,
            Duration::from_secs(3),
        )
        .expect("idempotent transfer_owners retry");
    assert_eq!(xfer_idem, xfer);
    assert!(ca
        .transfer_owners(
            "tx-relay-1",
            cb.client_id(),
            vec![spec[0].clone()],
            false,
            Duration::from_secs(3),
        )
        .is_err());

    // Wait briefly for B's notice applier to process promotion (and call promote_from_standby_readonly).
    cb.promote_from_standby_readonly(&xfer.sessions);
    assert!(!cb.is_standby_readonly());

    // Old App A is IMMEDIATELY fenced on both legacy write_input and generation-checked write_input_op!
    pa2.write_input(b"echo STALE_A_LEGACY_WRITE\n");
    assert!(pa2
        .write_input_op("op-stale-a", b"echo STALE_A_OP\n", true)
        .is_err());

    // New App B is now authoritative owner: can resize and execute idempotent write_input_op!
    pb2.resize(32, 100);
    let b_op = pb2
        .write_input_op("op-b-live-1", b"echo B_TOOK_OVER_CLEANLY\n", true)
        .expect("promoted B write_input_op must succeed");
    assert!(b_op.accepted && !b_op.deduplicated && b_op.generation == 2);
    scr(&pb2, "B_TOOK_OVER_CLEANLY", 4);
    assert!(!has_l(&pb2, "STALE_A_LEGACY_WRITE") && !has_l(&pb2, "STALE_A_OP"));
    assert_eq!(sz(&cb, "s2"), Some((32, 100)));

    // Verify s1 continuous output stream arrived completely intact on B with unchanged child PID!
    scr(&pb1, "STREAM_S1_120", 5);
    assert_eq!(pb1.child_pid(), pid1);
    assert!(!pb1.needs_resync());
    let dump_b1 = String::from_utf8_lossy(&pb1.export_history_ansi(2000)).into_owned();
    for idx in 1..=120 {
        let line = format!("STREAM_S1_{idx:03}");
        assert!(dump_b1.contains(&line), "B missed continuous output {line}");
    }

    // QueryTransfer confirms committed state & current owner.
    let q = cb
        .query_transfer("tx-relay-1", vec![], Duration::from_secs(2))
        .unwrap();
    assert!(q.committed && q.target_client_id == Some(cb.client_id()));
    assert!(q
        .sessions
        .iter()
        .filter(|s| s.session_id != "s3-exited")
        .all(|s| s.owner_client_id == Some(cb.client_id()) && s.generation == 2));

    // Crash recovery test: while B is still alive, A CANNOT reclaim ownership via allow_recovery_reclaim!
    let premature_reclaim = ca.transfer_owners(
        "tx-reclaim-premature",
        ca.client_id(),
        vec![
            MuxOwnerTransferItem {
                session_id: "s1".into(),
                expected_generation: 2,
            },
            MuxOwnerTransferItem {
                session_id: "s2".into(),
                expected_generation: 2,
            },
        ],
        true,
        Duration::from_secs(2),
    );
    assert!(
        premature_reclaim.is_err(),
        "must refuse recovery reclaim while owner B is still connected!"
    );

    // Simulate B crashing before writing Committed -> drop B's connection & PTY handles!
    drop((pb_orphan, pb1, pb2, pb3, cb));
    assert!(wait(3, || {
        ca.query_transfer("tx-relay-1", vec!["s2".into()], Duration::from_secs(2))
            .unwrap()
            .sessions
            .first()
            .is_some_and(|s| s.owner_client_id.is_none())
    }));

    // Now authorized recovery side A reclaims s1 & s2 at generation 3!
    let reclaim = ca
        .transfer_owners(
            "tx-reclaim-after-b-crash",
            ca.client_id(),
            vec![
                MuxOwnerTransferItem {
                    session_id: "s1".into(),
                    expected_generation: 2,
                },
                MuxOwnerTransferItem {
                    session_id: "s2".into(),
                    expected_generation: 2,
                },
            ],
            true,
            Duration::from_secs(3),
        )
        .expect("authorized recovery reclaim after B disconnect must succeed");
    ca.promote_from_standby_readonly(&reclaim.sessions);
    assert!(reclaim.sessions.iter().all(|s| s.generation == 3));
    let a_resumed = pa2
        .write_input_op("op-a-recovered", b"echo A_RECOVERED_AFTER_B_CRASH\n", true)
        .expect("A should write cleanly after recovery reclaim");
    assert!(a_resumed.accepted && a_resumed.generation == 3);
    scr(&pa2, "A_RECOVERED_AFTER_B_CRASH", 4);
}
