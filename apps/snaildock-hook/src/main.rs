use chrono::Utc;
use snaildock_domain::{
    build_ctl_guide_json, resolve_model_id_and_display, CtlRequest, DispatchPlanInput,
    HookEnvelope, StoredFrecencyIndex, CTL_PROTOCOL_VERSION,
};
use snaildock_sys::{
    ctl_socket_path, generate_hook_event_id, hook_socket_path, send_ctl_request,
    send_hook_envelope, shell_jump_db_path,
};
use serde_json::{json, Value};
use std::io::{self, IsTerminal, Read};
use std::{env, fs, path::PathBuf};

fn ver() -> &'static str {
    snaildock_domain::effective_release_version()
}
const HELP: &str = "L3 Agent lifecycle hook & shell frecency helper\nUsage:\n  snaildock-hook [event_name] < hook_payload.json\n  snaildock-hook --frecency-query <keyword>";
const GUIDE: &str = "Agents: agy, codex, claude, codebuddy, grok\nSubcommands: guide | ping | context | plan submit | spawn | wait | pr submit | pr review | send | board | status | finish\nRun `snaildock-hook ctl guide --json` for full machine schema.";
const MAX_STDIN: u64 = 512 * 1024;
const RUN_ENV: &str = "SNAILDOCK_ORCH_RUN_ID";
const SESSION_KEYS: &str = "session_id sessionId session-id conversation_id conversationId conversation-id thread_id threadId thread-id";
const EVENT_KEYS: &str = "hook_event_name hookEventName event Event type";
const MODEL_FLAT_ID: &str = "model model_id modelId modelName model_name";
const MODEL_FLAT_DISP: &str = "model_display_name modelDisplayName";
const TIMEOUTS: &str =
    "ping:10 context:15 board:20 status:20 send:30 pr_review:120 plan_submit:1800";
const AGENT_RULES: &[&str] = &[
    "claude|CLAUDE_CONFIG_DIR|transcript_path hook_event_name",
    "codex|CODEX_HOME|thread_id thread-id",
    "agy|CLI_AGENTS_AGY_HOME|conversation_id",
    "codebuddy|CODEBUDDY_CONFIG_DIR CODEBUDDY_HOME|",
    "grok|GROK_HOME|",
];

macro_rules! fail {
    ($c:expr, $($t:tt)*) => {{ eprintln!($($t)*); $c }};
}

fn ev(k: &str) -> Option<String> {
    env::var(k).ok()
}
fn ev_path(k: &str, def: impl FnOnce() -> PathBuf) -> PathBuf {
    ev(k)
        .filter(|s| !s.trim().is_empty())
        .map_or_else(def, PathBuf::from)
}
fn pick_str(v: &Value, keys: &str) -> Option<String> {
    keys.split_whitespace()
        .find_map(|k| v.get(k)?.as_str().filter(|s| !s.trim().is_empty()))
        .map(str::to_string)
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--version" | "-V" | "version") => return println!("snaildock-hook {}", ver()),
        Some("--release-info") => {
            let info = snaildock_domain::build_component_release_info(
                "hook",
                &[
                    ("hook", (1, 1)),
                    ("ctl", (CTL_PROTOCOL_VERSION, CTL_PROTOCOL_VERSION)),
                ],
                None,
                None,
                None,
                None,
                None,
            );
            println!("{}", serde_json::to_string(&info).unwrap_or_default());
            return;
        }
        Some("--help" | "-h") => return println!("snaildock-hook {} — {HELP}", ver()),
        Some("ctl") => return run_ctl_cli(&args[1..]).unwrap_or_else(|c| std::process::exit(c)),
        Some("--frecency-query") => {
            let query = args[1..].join(" ");
            let best = query_frecency(&query)
                .unwrap_or_else(|| std::process::exit(fail!(1, "z: no match found")));
            return println!("{best}");
        }
        _ => {}
    }
    let mut raw = Vec::new();
    if !io::stdin().is_terminal() {
        let _ = io::stdin().take(MAX_STDIN).read_to_end(&mut raw);
    }
    let (event_name, payload) = parse_hook(&args, &raw);
    let (model, model_display_name) = extract_model(&payload);
    let cwd = pick_str(&payload, "cwd").or_else(|| {
        env::current_dir()
            .ok()
            .map(|p| p.to_string_lossy().into_owned())
    });
    let agent_kind = ev("SNAILDOCK_AGENT_KIND")
        .or_else(|| infer_agent(&payload))
        .unwrap_or_else(|| "shell".into());
    let native_session_id =
        ev("SNAILDOCK_NATIVE_SESSION_ID").or_else(|| pick_str(&payload, SESSION_KEYS));
    let envelope = HookEnvelope {
        event_id: generate_hook_event_id(),
        agent_kind,
        event_name,
        native_session_id,
        managed_session_id: ev("SNAILDOCK_MANAGED_SESSION_ID"),
        surface_id: ev("SNAILDOCK_SURFACE_ID"),
        account_id: ev("SNAILDOCK_AGENT_ACCOUNT_ID"),
        tty_name: ev("SNAILDOCK_TTY_NAME"),
        cwd,
        model,
        model_display_name,
        payload,
        sent_at_ms: Utc::now().timestamp_millis(),
    };
    let sock = ev_path("SNAILDOCK_HOOK_IPC", hook_socket_path);
    let _ = send_hook_envelope(&envelope, &sock);
    if envelope.event_name.eq_ignore_ascii_case("SessionStart") {
        emit_handoff_ctx();
    }
}

fn emit_handoff_ctx() {
    let _ = (|| -> Option<()> {
        let raw = ev("SNAILDOCK_HANDOFF_CONTEXT_FILE")?;
        let t = raw.trim();
        let (path, marker) = (PathBuf::from(t), PathBuf::from(format!("{t}.injected")));
        let content = (!t.is_empty() && path.is_file() && !marker.exists())
            .then(|| fs::read_to_string(&path).ok())??;
        let body = content.trim();
        let end = body.floor_char_boundary((48 * 1024).min(body.len()));
        let bounded = (!body.is_empty()).then(|| &body[..end])?;
        let _ = fs::write(&marker, b"1");
        let out = json!({"hookSpecificOutput":{"hookEventName":"SessionStart","additionalContext":bounded}});
        println!("{out}");
        Some(())
    })();
}
fn parse_hook(args: &[String], stdin_raw: &[u8]) -> (String, Value) {
    let obj = |b| serde_json::from_slice(b).ok().filter(Value::is_object);
    let (mut explicit, mut cli_json) = (None, None);
    for t in args.iter().map(|a| a.trim()).filter(|s| !s.is_empty()) {
        if cli_json.is_none() {
            if let Some(v) = obj(t.as_bytes()) {
                cli_json = Some(v);
                continue;
            }
        }
        explicit.get_or_insert_with(|| t.to_string());
    }
    let payload = obj(stdin_raw).or(cli_json).unwrap_or_else(|| json!({}));
    let event = explicit.or_else(|| pick_str(&payload, EVENT_KEYS));
    (event.unwrap_or_else(|| "Notification".into()), payload)
}
fn infer_agent(payload: &Value) -> Option<String> {
    AGENT_RULES.iter().find_map(|rule| {
        let c: Vec<&str> = rule.split('|').collect();
        let hit = c[1].split_whitespace().any(|e| env::var(e).is_ok())
            || c[2].split_whitespace().any(|k| payload.get(k).is_some());
        hit.then(|| c[0].to_string())
    })
}
fn query_frecency(keyword: &str) -> Option<String> {
    let path = shell_jump_db_path();
    let idx: StoredFrecencyIndex = serde_json::from_slice(&fs::read(&path).ok()?).ok()?;
    idx.query(keyword, Utc::now().timestamp(), |p| {
        PathBuf::from(p).is_dir()
    })
}
fn extract_model(p: &Value) -> (Option<String>, Option<String>) {
    let (s, ik, dk) = match p.get("model").filter(|v| v.is_object()) {
        Some(o) => (o, "id model", "display_name displayName name"),
        None => (p, MODEL_FLAT_ID, MODEL_FLAT_DISP),
    };
    resolve_model_id_and_display(pick_str(s, ik).as_deref(), pick_str(s, dk).as_deref())
}
fn run_ctl_cli(args: &[String]) -> Result<(), i32> {
    let sub = args.first().map_or("guide", String::as_str);
    let sub2 = args.get(1).map(String::as_str);
    let has = |n: &str| args.iter().any(|a| a == n);
    if sub == "guide" {
        let s = if has("--json") {
            serde_json::to_string_pretty(&build_ctl_guide_json()).unwrap_or_default()
        } else {
            format!("SnailDock Orchestration Control Protocol v{CTL_PROTOCOL_VERSION}\n{GUIDE}")
        };
        println!("{s}");
        return Ok(());
    }
    let f = |ns: &str| {
        ns.split_whitespace()
            .find_map(|n| args.windows(2).find(|w| w[0] == n).map(|w| w[1].clone()))
    };
    let uerr = |u: &str| fail!(2, "Usage: snaildock-hook ctl {u}");
    let rq = |k: &str, u: &str| {
        let (fl, e) = k.split_once('|').map_or((k, None), |(a, b)| (a, Some(b)));
        let v = f(fl).or_else(|| e.and_then(ev)).filter(|s| !s.is_empty());
        v.ok_or_else(|| uerr(u))
    };
    let cmd_json: Value = match (sub, sub2) {
        ("ping", _) => json!({"cmd": "ping"}),
        ("context", _) => json!({"cmd": "context"}),
        ("plan", Some("submit")) => {
            let raw = match f("--file") {
                Some(p) => fs::read_to_string(&p).map_err(|e| fail!(1, "读取计划文件失败: {e}"))?,
                None => {
                    let mut buf = String::new();
                    let r = io::stdin().take(MAX_STDIN).read_to_string(&mut buf);
                    r.map_err(|e| fail!(1, "读取 stdin 失败: {e}"))?;
                    buf
                }
            };
            let plan: DispatchPlanInput = serde_json::from_str(&raw)
                .map_err(|e| fail!(2, "DispatchPlan JSON 解析失败: {e}"))?;
            json!({"cmd": "plan_submit", "plan": plan})
        }
        ("plan", _) => return Err(uerr("plan submit [--stdin | --file <path>]")),
        ("spawn", _) => {
            let u = "spawn --run <id> --step <id>";
            json!({"cmd": "spawn", "run_id": rq("--run", u)?, "step_id": rq("--step", u)?})
        }
        ("wait", _) => {
            let u = "wait --run <id> [--any-event|--any-pr|--all] [--timeout <secs>]";
            let mode = has("--all")
                .then_some("all")
                .or_else(|| has("--any-pr").then_some("any_pr"));
            let t: u64 = f("--timeout").and_then(|s| s.parse().ok()).unwrap_or(600);
            json!({"cmd": "wait", "run_id": rq("--run", u)?, "mode": mode.unwrap_or("any_event"), "timeout_secs": t.clamp(5, 3600)})
        }
        ("pr", Some("submit")) => {
            let u =
                "pr submit --run <id> --step <id> --summary <text> --verification-passed <bool>";
            let run_id = rq("--run|SNAILDOCK_ORCH_RUN_ID", u)?;
            let step_id = rq("--step|SNAILDOCK_ORCH_STEP_ID", u)?;
            let vp = f("--verification-passed")
                .is_some_and(|s| s.eq_ignore_ascii_case("true") || s == "1");
            json!({"cmd": "pr_submit", "run_id": run_id, "step_id": step_id, "summary": f("--summary").unwrap_or_default(), "verification_passed": vp})
        }
        ("pr", Some("review")) => {
            let u = "pr review --pr <id> --decision approve|request_changes --comment <text> [--head <sha>] [--revision <n>] [--strategy ff|squash]";
            let (pr_id, decision) = (rq("--pr", u)?, rq("--decision", u)?);
            let mut rev = None;
            if let Some(r) = f("--revision --expected-revision") {
                let v = r.trim().parse::<u64>().ok().filter(|&v| v > 0);
                let e = "expected positive integer";
                rev = Some(v.ok_or_else(|| fail!(2, "Invalid --revision value '{r}': {e}"))?);
            }
            let strat = f("--strategy").and_then(|s| match s.to_ascii_lowercase().as_str() {
                "ff" | "fast_forward" => Some("fast_forward"),
                "squash" => Some("squash"),
                _ => None,
            });
            let head = f("--head --expected-head").filter(|s| !s.trim().is_empty());
            json!({"cmd": "pr_review", "pr_id": pr_id, "decision": decision, "comment": f("--comment").unwrap_or_default(), "strategy": strat, "expected_head_commit": head, "expected_revision": rev})
        }
        ("pr", _) => return Err(uerr("pr <submit|review> ...")),
        ("send", _) => {
            let u = "send --run <id> --step <id> --message <text>";
            json!({"cmd": "send", "run_id": rq("--run", u)?, "step_id": rq("--step", u)?, "message": rq("--message", u)?})
        }
        ("board", _) => {
            let u = "board --run <id> [--post <text>] [--kind status|note|warning]";
            let kind = f("--kind").map(|s| {
                "note warning"
                    .split(' ')
                    .find(|&x| s.eq_ignore_ascii_case(x))
                    .unwrap_or("status")
            });
            json!({"cmd": "board", "run_id": rq("--run|SNAILDOCK_ORCH_RUN_ID", u)?, "post": f("--post"), "kind": kind})
        }
        ("status", _) => json!({"cmd": "status", "run_id": f("--run").or_else(|| ev(RUN_ENV))}),
        ("finish", _) => {
            let run_id = rq("--run", "finish --run <id> --summary <text>")?;
            json!({"cmd": "finish", "run_id": run_id, "summary": f("--summary").unwrap_or_default()})
        }
        (other, _) => {
            let h = "Run `snaildock-hook ctl guide`.";
            return Err(fail!(2, "Unknown ctl subcommand: `{other}`. {h}"));
        }
    };
    let c = cmd_json["cmd"].as_str().unwrap_or("");
    let wait_t = cmd_json["timeout_secs"].as_u64().unwrap_or(600) + 15;
    let timeout: u64 = TIMEOUTS
        .split_whitespace()
        .find_map(|p| p.strip_prefix(c)?.strip_prefix(':')?.parse().ok())
        .unwrap_or(if c == "wait" { wait_t } else { 60 });
    let tok = ev("SNAILDOCK_CTL_TOKEN").filter(|v| !v.trim().is_empty());
    let req_v = json!({"caller_token": tok, "command": cmd_json});
    let req: CtlRequest = serde_json::from_value(req_v).map_err(|e| fail!(1, "ctl error: {e}"))?;
    let resp = send_ctl_request(&req, &ctl_socket_path(), timeout)
        .map_err(|e| fail!(1, "ctl error: {e}"))?;
    let out = serde_json::to_string_pretty(&resp).unwrap_or_default();
    println!("{out}");
    if resp.ok {
        Ok(())
    } else {
        Err(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;

    fn sp(cmd: &str) -> Vec<String> {
        cmd.split_whitespace().map(str::to_string).collect()
    }

    static HOOK_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn hook_parsing_model_extraction_agent_inference_frecency_and_handoff() {
        let _env_guard = HOOK_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let s1 = r#"{"type":"agent-turn-complete","thread-id":"t-1","cwd":"/tmp"}"#;
        let (e1, p1) = parse_hook(&[" ".into(), s1.into()], b"");
        assert_eq!(e1, "agent-turn-complete");
        assert_eq!(pick_str(&p1, "thread-id").as_deref(), Some("t-1"));
        assert_eq!(infer_agent(&p1).as_deref(), Some("codex"));
        let s2 = br#"{"hook_event_name":"PermissionRequest","tool_name":"Bash"}"#;
        let (e2, p2) = parse_hook(&["ExplicitEvent".into()], s2);
        assert_eq!(e2, "ExplicitEvent");
        assert_eq!(infer_agent(&p2).as_deref(), Some("claude"));
        let (e3, p3) = parse_hook(&["{invalid".into()], b"[]");
        assert_eq!(e3, "{invalid");
        assert!(p3.as_object().unwrap().is_empty());
        assert_eq!(parse_hook(&[], b"").0, "Notification");
        let agy = json!({"conversation_id":"c1"});
        assert_eq!(infer_agent(&agy).as_deref(), Some("agy"));
        for row in [
            r#""Gemini Neon (XHigh)"|gemini-4-neon-xhigh|Gemini Neon (XHigh)"#,
            r#"{"id":"claude-opus-4-6","display_name":"Opus 4.6"}|claude-opus-4-6|Opus 4.6"#,
            r#"{"display_name":"Gemini Carbon (High)"}|gemini-4-carbon-high|Gemini Carbon (High)"#,
        ] {
            let c: Vec<&str> = row.split('|').collect();
            let v: Value = serde_json::from_str(&format!(r#"{{"model":{}}}"#, c[0])).unwrap();
            assert_eq!(extract_model(&v), (Some(c[1].into()), Some(c[2].into())));
        }
        let tmp = env::temp_dir().join(format!("snaildock-hook-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let (ctx_file, custom_jump_db) = (tmp.join("handoff.md"), tmp.join("custom-jump.json"));
        fs::write(&ctx_file, format!("{}你好世界", "a".repeat(48 * 1024 - 1))).unwrap();
        let mut idx = StoredFrecencyIndex::default();
        idx.touch(&tmp.to_string_lossy(), 1_750_000_000);
        let idx_bytes = serde_json::to_vec(&idx).unwrap();
        fs::write(&custom_jump_db, &idx_bytes).unwrap();
        unsafe {
            env::set_var("SNAILDOCK_DATA_DIR", &tmp);
            env::set_var("SNAILDOCK_HANDOFF_CONTEXT_FILE", &ctx_file);
            env::set_var(snaildock_sys::SHELL_JUMP_DB_ENV, &custom_jump_db);
            env::set_var("CODEBUDDY_HOME", "/tmp/cb");
            assert_eq!(infer_agent(&Value::Null).as_deref(), Some("codebuddy"));
            env::remove_var("CODEBUDDY_HOME");
            env::set_var("GROK_HOME", "/tmp/grok");
            assert_eq!(infer_agent(&Value::Null).as_deref(), Some("grok"));
            env::remove_var("GROK_HOME");
        }
        emit_handoff_ctx();
        assert!(tmp.join("handoff.md.injected").exists());
        emit_handoff_ctx();
        let hit = query_frecency("snaildock-hook-test");
        assert_eq!(hit.as_deref(), Some(tmp.to_string_lossy().as_ref()));
        fs::remove_file(&custom_jump_db).unwrap();
        fs::write(tmp.join(snaildock_sys::SHELL_JUMP_DB_FILENAME), &idx_bytes).unwrap();
        unsafe {
            env::set_var(snaildock_sys::SHELL_JUMP_DB_ENV, "   ");
        }
        let fallback_hit = query_frecency("snaildock-hook-test");
        assert_eq!(fallback_hit.as_deref(), Some(tmp.to_string_lossy().as_ref()));
        unsafe {
            env::remove_var(snaildock_sys::SHELL_JUMP_DB_ENV);
            env::remove_var("SNAILDOCK_HANDOFF_CONTEXT_FILE");
            env::remove_var("SNAILDOCK_DATA_DIR");
        }
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn ctl_cli_dispatches_all_subcommands_and_validates_arguments() {
        let _env_guard = HOOK_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = env::temp_dir().join(format!("snaildock-ctl-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let (sock, plan_file) = (tmp.join("ctl.sock"), tmp.join("plan.json"));
        let pj = r#"{"summary":"Test","steps":[{"step_id":"s1","title":"T","objective":"O"}]}"#;
        fs::write(&plan_file, pj).unwrap();

        let listener = UnixListener::bind(&sock).unwrap();
        let server = std::thread::spawn(move || {
            for idx in 0..14 {
                if let Ok((mut s, _)) = listener.accept() {
                    let _ = BufReader::new(&s).read_line(&mut String::new());
                    let _ = writeln!(s, "{{\"ok\":{},\"error\":null,\"data\":{{}}}}", idx != 13);
                }
            }
        });
        unsafe {
            env::set_var("SNAILDOCK_DATA_DIR", &tmp);
            env::set_var("SNAILDOCK_CTL_IPC", &sock);
            env::set_var("SNAILDOCK_ORCH_DEPTH", "0");
            env::set_var("SNAILDOCK_CTL_TOKEN", "tok-1");
        }
        assert!(run_ctl_cli(&sp("guide")).is_ok() && run_ctl_cli(&sp("guide --json")).is_ok());
        let plan_cmd =
            ["plan", "submit", "--file", &*plan_file.to_string_lossy()].map(String::from);
        for cmd in "ping;context;spawn --run r1 --step s1;wait --run r1 --all --timeout 10;wait --run r1 --any-pr;pr submit --run r1 --step s1 --summary ok --verification-passed true;pr review --pr p1 --decision approve --head abc --revision 1 --strategy ff;pr review --pr p1 --decision request_changes --strategy squash;send --run r1 --step s1 --message hi;board --run r1 --post note --kind note;board --run r1 --kind warning;status --run r1".split(';') {
            assert!(run_ctl_cli(&sp(cmd)).is_ok(), "{cmd}");
        }
        assert!(run_ctl_cli(&plan_cmd).is_ok());
        assert_eq!(run_ctl_cli(&sp("finish --run r1 --summary done")), Err(1));
        server.join().unwrap();
        for bad in "plan other;plan submit --file /nonexistent/plan.json;spawn --run r1;wait;pr submit;pr review --pr p1;pr review --pr p1 --decision approve --revision 0;pr unknown;send --run r1;board;finish;unknown_sub".split(';') {
            assert!(run_ctl_cli(&sp(bad)).is_err(), "{bad}");
        }
        let _ = fs::remove_dir_all(&tmp);
    }
}
