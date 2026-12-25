use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::process::{Command, Stdio};

use snaildock_domain::{HookEnvelope, StoredFrecencyIndex};
use snaildock_sys::{SHELL_JUMP_DB_ENV, SHELL_JUMP_DB_FILENAME};

#[test]
fn hook_binary_cli_flags_frecency_ctl_and_stdin_envelope_e2e() {
    let bin = env!("CARGO_BIN_EXE_snaildock-hook");
    let tmp = std::env::temp_dir().join(format!("snaildock-hook-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let mut idx = StoredFrecencyIndex::default();
    idx.touch(&tmp.to_string_lossy(), 1_750_000_000);
    let idx_bytes = serde_json::to_vec(&idx).unwrap();
    let custom_jump_db = tmp.join("custom-jump-index.json");
    std::fs::write(&custom_jump_db, &idx_bytes).unwrap();

    for (args, ok) in [
        (&["--version"][..], true),
        (&["--help"], true),
        (&["ctl", "guide"], true),
        (&["ctl", "unknown-cmd"], false),
        (&["--frecency-query", "snaildock-hook-e2e"], true),
        (&["--frecency-query", "definitely-no-match-xyz"], false),
    ] {
        let st = Command::new(bin)
            .args(args)
            .env("SNAILDOCK_DATA_DIR", &tmp)
            .env(SHELL_JUMP_DB_ENV, &custom_jump_db)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert_eq!(st.success(), ok, "args={args:?}");
    }

    // Verify default fallback to `<SNAILDOCK_DATA_DIR>/directories.json` when `SNAILDOCK_SHELL_JUMP_DB` is unset.
    std::fs::remove_file(&custom_jump_db).unwrap();
    std::fs::write(tmp.join(SHELL_JUMP_DB_FILENAME), &idx_bytes).unwrap();
    let fallback_st = Command::new(bin)
        .args(["--frecency-query", "snaildock-hook-e2e"])
        .env("SNAILDOCK_DATA_DIR", &tmp)
        .env_remove(SHELL_JUMP_DB_ENV)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(fallback_st.success(), "fallback frecency query should succeed");

    let hook_sock = tmp.join("hook.sock");
    let listener = UnixListener::bind(&hook_sock).unwrap();
    let recv_t = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line).unwrap();
        serde_json::from_str::<HookEnvelope>(line.trim()).unwrap()
    });

    let handoff_md = tmp.join("handoff.md");
    std::fs::write(&handoff_md, "# Handoff Context\nContinue phase 2.").unwrap();

    let mut child = Command::new(bin)
        .arg("SessionStart")
        .env("SNAILDOCK_DATA_DIR", &tmp)
        .env("SNAILDOCK_HOOK_IPC", &hook_sock)
        .env("SNAILDOCK_MANAGED_SESSION_ID", "sess-e2e-1")
        .env("SNAILDOCK_SURFACE_ID", "surf-1")
        .env("SNAILDOCK_HANDOFF_CONTEXT_FILE", &handoff_md)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(br#"{"session_id":"native-99","cwd":"/tmp","model":"claude-sonnet-4-6"}"#)
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("additionalContext"));
    assert!(tmp.join("handoff.md.injected").exists());

    let env = recv_t.join().unwrap();
    assert_eq!(
        (
            env.event_name.as_str(),
            env.native_session_id.as_deref(),
            env.managed_session_id.as_deref()
        ),
        ("SessionStart", Some("native-99"), Some("sess-e2e-1"))
    );

    let mut bad_plan = Command::new(bin)
        .args(["ctl", "plan", "submit", "--stdin"])
        .stdin(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    bad_plan
        .stdin
        .take()
        .unwrap()
        .write_all(b"not-valid-json")
        .unwrap();
    assert_eq!(bad_plan.wait().unwrap().code(), Some(2));
    let _ = std::fs::remove_dir_all(&tmp);
}
