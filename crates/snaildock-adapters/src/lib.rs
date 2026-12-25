macro_rules! records {
    () => {};
    (pub $name:ident [$($d:path),*] { $($($f:ident),+ : $t:ty);* $(;)? } $($rest:tt)*) => {
        #[derive($($d),*)] pub struct $name { $($(pub $f: $t,)+)* }
        records!($($rest)*);
    };
    (local $vis:vis $name:ident [$($d:path),*] { $($($fv:vis $f:ident),+ : $t:ty);* $(;)? } $($rest:tt)*) => {
        #[derive($($d),*)] $vis struct $name { $($($fv $f: $t,)+)* }
        records!($($rest)*);
    };
}
macro_rules! mk {
    ($t:ident => $($f:ident $(: $v:expr)?),* $(,)?) => { $t { $($f $(: $v)?,)* } };
    ($t:ident => $($f:ident $(: $v:expr)?),* ; ..) => { $t { $($f $(: $v)?,)* ..Default::default() } };
}
macro_rules! static_map {
    ($k:ty => $v:ty) => {{
        static M: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<$k, $v>>> =
            std::sync::OnceLock::new();
        M.get_or_init(Default::default)
    }};
}

mod hooks;
mod quotas;
mod scan;
mod telemetry;

use std::collections::HashMap;
use std::fs;
use std::hash::Hash;
use std::path::Path;
use std::sync::{Mutex, MutexGuard};
use std::time::Instant;

use chrono::DateTime;
use serde_json::Value;

pub use hooks::{
    are_codex_hooks_trusted, augmented_path_dirs, connect_agent_l3_hook, default_agent_config_path,
    disconnect_agent_l3_hook, discover_existing_account_dirs, expand_tilde, find_executable,
    list_agent_config_backups, probe_account_auth_state, probe_agent, probe_all_agents,
    provision_isolated_account, unwrap_snaildock_statusline_command, validate_account_alias,
    wrap_snaildock_statusline_command, AgentConnectionStatus, DiscoveredAccountDir,
};
pub use quotas::{
    estimate_context_window_capacity, extract_agy_or_generic_quota_buckets,
    probe_agent_quotas_active, QuotaWindowSample,
};
pub use scan::{
    build_highlighted_excerpt, decode_claude_project_slug, discover_recent_native_sessions,
    extract_distilled_assistant_reply, extract_handoff_fallback_context, extract_native_session_id,
    extract_session_touched_files, read_prompt_history_locator, read_prompt_search_entries,
    resolve_session_transcript_path, sanitize_prompt_as_title, sanitize_prompt_for_search_snippet,
    scan_and_sync_usage_index, snapshot_assistant_reply_state, DiscoveredNativeSession,
    HandoffFallbackContext, PromptSearchEntry, PromptSearchLocator, SessionTouchedFiles,
};
pub use telemetry::{
    is_valid_restored_native_id, parse_live_telemetry_from_file,
    probe_session_telemetry_for_live_session_with_submit,
    snapshot_existing_native_id_mtimes_with_birthtime, LiveTranscriptTelemetry,
};

pub(crate) fn trim_ne(s: &str) -> Option<&str> {
    let t = s.trim();
    (!t.is_empty()).then_some(t)
}
pub(crate) fn jstr<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str)
}
pub(crate) fn jstr_or<'a>(v: &'a Value, k: &str) -> &'a str {
    jstr(v, k).unwrap_or("")
}
pub(crate) fn jstr_ne<'a>(v: &'a Value, ks: &str) -> Option<&'a str> {
    ks.split(' ')
        .find_map(|k| jstr(v, k).filter(|s| !s.is_empty()))
}
pub(crate) fn jstr_t<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    jstr(v, k).and_then(trim_ne)
}
pub(crate) fn jstr_q<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    jstr(v, k).and_then(|s| trim_ne(s.trim().trim_matches('"')))
}
pub(crate) fn jstr_any<'a>(v: &'a Value, ks: &str) -> Option<&'a str> {
    ks.split(' ').find_map(|k| jstr(v, k))
}
pub(crate) fn jget2<'a>(v: &'a Value, a: &str, b: &str) -> Option<&'a Value> {
    v.get(a)?.get(b)
}
pub(crate) fn jbool(v: &Value, k: &str) -> bool {
    v.get(k).and_then(Value::as_bool) == Some(true)
}
pub(crate) fn ju64(v: &Value, ks: &str) -> u64 {
    ks.split(' ').find_map(|k| v.get(k)?.as_u64()).unwrap_or(0)
}
pub(crate) fn jf64(v: &Value, ks: &str) -> Option<f64> {
    ks.split(' ').find_map(|k| v.get(k)?.as_f64())
}
pub(crate) fn jarr<'a>(v: &'a Value, k: &str) -> &'a [Value] {
    v.get(k)
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}
pub(crate) fn jparse_str(s: &str) -> Option<Value> {
    serde_json::from_str(s).ok()
}
pub(crate) fn jparse_obj(raw: &[u8]) -> Option<Value> {
    let s = String::from_utf8_lossy(raw);
    let t = s.trim();
    t.starts_with('{').then(|| jparse_str(t)).flatten()
}
pub(crate) fn between<'a>(s: &'a str, a: &str, b: &str) -> Option<&'a str> {
    let rest = &s[s.find(a)? + a.len()..];
    Some(&rest[..rest.find(b)?])
}
pub(crate) fn has_word(list: &str, s: &str) -> bool {
    list.split(' ').any(|x| x == s)
}
pub(crate) fn any_pat(s: &str, pats: &str) -> bool {
    pats.split('|').any(|p| s.contains(p))
}
pub(crate) fn any_pfx(s: &str, pfxs: &str) -> bool {
    pfxs.split('|').any(|p| s.starts_with(p))
}
pub(crate) fn put<T>(dst: &mut Option<T>, v: Option<T>) {
    if v.is_some() {
        *dst = v;
    }
}
pub(crate) fn parse_ts_us(v: &Value) -> Option<i64> {
    if let Some(n) = v.as_i64() {
        return match n {
            n if n > 1_000_000_000_000_000 => Some(n),
            n if n > 1_000_000_000_000 => Some(n * 1_000),
            n if n > 1_000_000_000 => Some(n * 1_000_000),
            _ => None,
        };
    }
    let s = v.as_str()?;
    Some(DateTime::parse_from_rfc3339(s).ok()?.timestamp_micros())
}
pub(crate) fn read_dir_entries(dir: &Path) -> impl Iterator<Item = fs::DirEntry> {
    fs::read_dir(dir).ok().into_iter().flatten().flatten()
}
pub(crate) fn is_dir_entry(e: &fs::DirEntry, p: &Path) -> bool {
    e.file_type()
        .is_ok_and(|ft| ft.is_dir() || (ft.is_symlink() && p.is_dir()))
}
pub(crate) fn lock_or_recover<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}
pub(crate) fn evict_oldest<K: Eq + Hash + Clone, V>(
    m: &mut HashMap<K, (Instant, V)>,
    ok: impl Fn(&V) -> bool,
) -> bool {
    let it = m.iter().filter(|(_, (_, v))| ok(v));
    let old = it.min_by_key(|(_, (t, _))| *t).map(|(k, _)| k.clone());
    old.is_some_and(|k| m.remove(&k).is_some())
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};
    use std::fs::{self, OpenOptions};
    use std::io::{Seek, SeekFrom, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use chrono::{DateTime, Local};
    use snaildock_domain::{AccountAuthState::*, AgentAccount, AgentKind, AgentKind::*};
    use snaildock_storage::{DashboardPeriod, SnailDockStorage};
    use rusqlite::Connection;
    use serde_json::{json, Value};

    use super::*;
    use crate::hooks::agent_storage_root;
    use crate::quotas::run_cmd_timeout;
    use crate::scan::*;
    use crate::telemetry::{
        codex_spawned_id, codex_subagent_notif,
        probe_session_telemetry_for_live_session_with_submit as probe_live,
    };

    static ENV_LOCK: Mutex<()> = Mutex::new(());
    static TMP_SEQ: AtomicUsize = AtomicUsize::new(1);

    macro_rules! eq { ($($a:expr => $b:expr);* $(;)?) => { $(assert_eq!($a, $b);)* }; }
    macro_rules! ok { ($($e:expr);* $(;)?) => { $(assert!($e);)* }; }
    macro_rules! table { ($f:expr; $($($x:expr),+ => $exp:expr);* $(;)?) => { $(assert_eq!($f($($x),+), $exp);)* }; }
    macro_rules! files { ($base:expr; $($r:expr => $b:expr);* $(;)?) => { $(wf($base.join($r), $b);)* }; }
    macro_rules! probe {
        ($k:expr, $p:expr) => {
            probe!($k, $p, None, None, 0)
        };
        ($k:expr, $p:expr, $a:expr, $b:expr, $s:expr) => {{
            let (e, b) = (HashSet::new(), $b);
            probe_live($k, $p, $a, b, &e, &e, None, 0, b.is_some(), $s)
        }};
        ($k:expr, $p:expr, $a:expr; $x:expr, $c:expr, $b:expr, $m:expr) => {
            probe_live($k, $p, Some($a), None, &$x, &$c, Some(&$b), $m, false, 0)
        };
    }

    struct TestDir(PathBuf);
    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn td(tag: &str) -> TestDir {
        let (n, pid) = (TMP_SEQ.fetch_add(1, Ordering::Relaxed), std::process::id());
        let p = std::env::temp_dir().join(format!("snaildock-adp-{tag}-{pid}-{n}"));
        let _ = fs::remove_dir_all(&p);
        md(&p);
        TestDir(p)
    }
    fn with_home<T>(home: &Path, path: Option<&Path>, f: impl FnOnce() -> T) -> T {
        let _g = lock_or_recover(&ENV_LOCK);
        let prev = [std::env::var_os("HOME"), std::env::var_os("PATH")];
        md(home);
        std::env::set_var("HOME", home);
        let p = path.map_or("/usr/bin:/bin".into(), |p| p.as_os_str().to_owned());
        std::env::set_var("PATH", p);
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
        for (k, v) in ["HOME", "PATH"].into_iter().zip(prev) {
            match v {
                Some(s) => std::env::set_var(k, s),
                None => std::env::remove_var(k),
            }
        }
        res.unwrap_or_else(|e| std::panic::resume_unwind(e))
    }
    fn md(p: impl AsRef<Path>) {
        fs::create_dir_all(p).unwrap();
    }
    fn j(s: &str) -> Value {
        serde_json::from_str(s).unwrap()
    }
    fn zst(s: &str) -> Vec<u8> {
        zstd::encode_all(s.as_bytes(), 2).unwrap()
    }
    fn wf(p: impl AsRef<Path>, s: impl AsRef<[u8]>) -> PathBuf {
        let p = p.as_ref();
        if let Some(parent) = p.parent() {
            md(parent);
        }
        fs::write(p, s).unwrap();
        p.to_path_buf()
    }
    fn append(p: &Path, s: &str) {
        if let Some(parent) = p.parent() {
            md(parent);
        }
        let mut oo = OpenOptions::new();
        oo.create(true)
            .append(true)
            .open(p)
            .unwrap()
            .write_all(s.as_bytes())
            .unwrap();
    }
    fn set_mt(p: &Path, sec: i64) {
        let st = UNIX_EPOCH + Duration::from_secs(sec.max(0) as u64);
        if let Ok(f) = OpenOptions::new().write(true).open(p) {
            let _ = f.set_times(fs::FileTimes::new().set_modified(st));
        }
    }
    fn agy_log(r: &Path, id: &str, f: &str, body: &str) -> PathBuf {
        let p = r.join(format!("brain/{id}/.system_generated/logs/{f}"));
        wf(p, body)
    }
    fn mk_spec(kind: AgentKind, r: &Path, sub: &str, lbl: &str, max_depth: usize) -> ScanRootSpec {
        let scan_dir = if !sub.is_empty() {
            r.join(sub)
        } else {
            r.into()
        };
        mk!(ScanRootSpec => kind, storage_root: r.into(), scan_dir, account_label: lbl.into(), origin: "cli".into(), max_depth)
    }
    fn mk_acct(id: &str, agent_kind: AgentKind, l: &str, d: &str, a: Option<&str>) -> AgentAccount {
        mk!(AgentAccount => id: id.into(), agent_kind, label: l.into(), config_dir: d.into(), command_alias: a.map(str::to_string), expose_externally: a.is_some())
    }
    fn run_cmd(bin: &str, arg: &str, ms: u64) -> std::io::Result<std::process::Output> {
        let mut c = std::process::Command::new(bin);
        if !arg.is_empty() {
            c.arg(arg);
        }
        run_cmd_timeout(&mut c, Duration::from_millis(ms))
    }
    fn run_phases(kind: AgentKind, p: &Path, script: &str) {
        let mut buf = String::new();
        for line in script.lines().map(str::trim).filter(|l| !l.is_empty()) {
            let Some(meta) = line.strip_prefix('#') else {
                buf.push_str(line);
                buf.push('\n');
                continue;
            };
            append(p, &buf);
            buf.clear();
            let f: Vec<&str> = meta.split('|').collect();
            fn opt(s: &str) -> Option<&str> {
                (!s.is_empty()).then_some(s)
            }
            let (sub, bg): (usize, usize) = (f[3].parse().unwrap(), f[4].parse().unwrap());
            let t = parse_live_telemetry_from_file(kind, p)
                .unwrap_or_else(|| panic!("missing {}", f[0]));
            eq!(
                (t.last_event_is_done, t.last_tool_name.as_deref(), t.waiting_approval_tool.as_deref()) => (f[1] == "1", opt(f[2]), opt(f[5]));
                (t.subagent_running_count, t.async_subagents_pending, t.background_task_running_count, t.async_tasks_pending) => (sub, sub > 0, bg, bg > 0)
            );
        }
    }

    #[test]
    fn usage_index_zstd_dedup_incremental_tail_rewrite_and_recent_discovery() {
        let d = td("usage");
        let (tmp, proj) = (&d.0, "/Users/luosk/projects/SnailDock");
        let now = Local::now().to_rfc3339();
        ok!(is_supported_tr("transcript.jsonl", Agy); is_supported_tr("transcript_full.jsonl", Agy));
        let agy_r = tmp.join("antigravity-cli");
        let agy_id = "11111111-2222-3333-4444-555555555555";
        let agy_j = format!(
            "{{\"step_index\":0,\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"created_at\":\"{now}\",\"content\":\"<USER_REQUEST>\\nImplement feature module\\n</USER_REQUEST>\"}}\n\
             {{\"step_index\":1,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"{now}\",\"model\":\"gemini-2.5-pro\",\"input_tokens\":12000,\"cache_read_tokens\":4000,\"output_tokens\":800,\"tool_calls\":[{{\"name\":\"read_file\",\"args\":{{\"Path\":\"\\\"{proj}/Cargo.toml\\\"\"}}}}]}}\n"
        );
        let agy_tr = agy_log(&agy_r, agy_id, "transcript.jsonl", &agy_j);
        let agy_bak = tmp.join("antigravity-backup");
        let bak_d = agy_bak.join(format!("brain/{agy_id}/.system_generated/logs"));
        md(&bak_d);
        fs::hard_link(&agy_tr, bak_d.join("transcript.jsonl")).unwrap();
        let agy_sym = tmp.join("antigravity-symlink");
        std::os::unix::fs::symlink(&agy_r, &agy_sym).unwrap();
        let cl_r = tmp.join(".claude");
        let lp = json!(format!(
            "First long user prompt for Batch 5 verification: {} END_SENTINEL_420",
            "abcdefghij ".repeat(40)
        ));
        let cl_b = format!(
            "{{\"type\":\"user\",\"timestamp\":\"{now}\",\"cwd\":\"{proj}\",\"sessionId\":\"sess-claude-1\",\"message\":{{\"role\":\"user\",\"content\":{lp}}}}}\n\
             {{\"type\":\"user\",\"isMeta\":true,\"timestamp\":\"{now}\",\"cwd\":\"{proj}\",\"sessionId\":\"sess-claude-1\",\"message\":{{\"role\":\"user\",\"content\":\"meta system noise\"}}}}\n\
             {{\"type\":\"tool_result\",\"blob\":\"{}\"}}\n\
             {{\"type\":\"assistant\",\"timestamp\":\"{now}\",\"cwd\":\"{proj}\",\"sessionId\":\"sess-claude-1\",\"message\":{{\"id\":\"msg_01\",\"model\":\"claude-opus-4-6\",\"usage\":{{\"input_tokens\":5000,\"output_tokens\":100,\"cache_read_input_tokens\":20000,\"cache_creation_input_tokens\":0}}}}}}\n\
             {{\"type\":\"assistant\",\"timestamp\":\"{now}\",\"cwd\":\"{proj}\",\"sessionId\":\"sess-claude-1\",\"message\":{{\"id\":\"msg_01\",\"model\":\"claude-opus-4-6\",\"usage\":{{\"input_tokens\":5000,\"output_tokens\":900,\"cache_read_input_tokens\":20000,\"cache_creation_input_tokens\":0}}}}}}\n",
            "X".repeat(4 * 1024 * 1024 + 32_768)
        );
        let cl_p = cl_r.join("projects/-Users-luosk-projects-SnailDock/sess-claude-1.jsonl");
        let cl_log = wf(cl_p, cl_b);
        let cx_r = tmp.join(".codex");
        let cx_p = format!(
            "{{\"timestamp\":\"{now}\",\"type\":\"session_meta\",\"payload\":{{\"id\":\"019f4f15-8ffd-7321-a745-b303e6c66795\",\"cwd\":\"{proj}\"}}}}\n\
             {{\"timestamp\":\"{now}\",\"type\":\"turn_context\",\"payload\":{{\"cwd\":\"{proj}\",\"model\":\"gpt-5.3-codex\"}}}}\n\
             {{\"timestamp\":\"{now}\",\"type\":\"event_msg\",\"payload\":{{\"type\":\"token_count\",\"info\":{{\"total_token_usage\":{{\"total_tokens\":30500}},\"last_token_usage\":{{\"input_tokens\":30000,\"cached_input_tokens\":25000,\"output_tokens\":500}}}},\"rate_limits\":{{\"primary\":{{\"used_percent\":12.4,\"resets_at\":1800000000}},\"secondary\":{{\"used_percent\":34.1,\"resets_at\":1800500000}}}}}}}}\n\
             {{\"timestamp\":\"{now}\",\"type\":\"event_msg\",\"payload\":{{\"type\":\"token_count\",\"info\":{{\"total_token_usage\":{{\"total_tokens\":30500}},\"last_token_usage\":{{\"input_tokens\":30000,\"cached_input_tokens\":25000,\"output_tokens\":500}}}}}}}}\n"
        );
        let zst_r = "sessions/2026/12/12/rollout-2026-12-12T09-00-00-019f4f15-8ffd-7321-a745-b303e6c66795.jsonl.zst";
        let zst_p = wf(cx_r.join(zst_r), zst(&cx_p));
        let store = SnailDockStorage::open_at(&tmp.join("db")).unwrap();
        let specs = [
            mk_spec(Agy, &agy_r, "brain", "antigravity-cli", 4),
            mk_spec(Agy, &agy_bak, "brain", "antigravity-bak", 4),
            mk_spec(Agy, &agy_sym, "brain", "antigravity-sym", 4),
            mk_spec(Claude, &cl_r, "projects", ".claude", 4),
            mk_spec(Codex, &cx_r, "sessions", ".codex", 5),
        ];
        eq!(scan_specs_into_storage(&store, &specs) => 3; scan_specs_into_storage(&store, &specs) => 0);
        let snap =
            store.query_dashboard_filtered(DashboardPeriod::Today, None, None, None, None, "");
        let bars: u64 = snap.hourly_bars.iter().map(|b| b.1).sum();
        eq!((snap.total_tokens, snap.session_count, bars) => (73_200, 3, 73_200));
        let zl = parse_live_telemetry_from_file(Codex, &zst_p).unwrap();
        let full_b = format!(
            "{agy_j}{{\"step_index\":2,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"{now}\",\"model\":\"gemini-2.5-pro\",\"input_tokens\":1000,\"output_tokens\":200,\"content\":\"Full reply!\"}}\n"
        );
        agy_log(&agy_r, agy_id, "transcript_full.jsonl", &full_b);
        let al = parse_live_telemetry_from_file(Agy, &agy_tr).unwrap();
        eq!((zl.quota_5h.unwrap().used_percent, zl.quota_7d.unwrap().used_percent) => (12, 34); (al.last_event_is_done, al.output_tokens) => (true, 1000));
        let q1 = store.query_indexed_prompts("Batch 5 verification", Some(proj), 10);
        eq!(q1.rows.len() => 1);
        let r0 = &q1.rows[0];
        let l0 = mk!(PromptSearchLocator => file_path: r0.locator.clone().into(), line_number: 0, byte_offset: r0.byte_offset, byte_len: r0.byte_len);
        ok!(r0.snippet.chars().count() <= 320; read_prompt_history_locator(&l0).unwrap().contains("END_SENTINEL_420"); store.query_indexed_prompts("meta system noise", None, 10).rows.is_empty());
        let cl_only = [mk_spec(Claude, &cl_r, "projects", ".claude", 4)];
        let cpb = fs::canonicalize(&cl_log).unwrap();
        let canon = cpb.to_string_lossy().into_owned();
        let st = || store.known_indexed_file_states()[&canon].clone();
        let off0 = st().byte_offset;
        let a1 = format!(
            "{{\"type\":\"assistant\",\"timestamp\":\"{now}\",\"message\":{{\"id\":\"msg_02\",\"model\":\"claude-opus-4-6\","
        );
        let a2 = format!(
            "\"usage\":{{\"input_tokens\":1000,\"output_tokens\":300}}}}}}\n{{\"type\":\"user\",\"timestamp\":\"{now}\",\"cwd\":\"{proj}\",\"sessionId\":\"sess-claude-1\",\"message\":{{\"role\":\"user\",\"content\":\"Second prompt\"}}}}\n"
        );
        let rw = format!(
            "{{\"type\":\"user\",\"timestamp\":\"{now}\",\"cwd\":\"{proj}\",\"sessionId\":\"sess-claude-1\",\"message\":{{\"role\":\"user\",\"content\":\"Rewritten\"}}}}\n"
        );
        append(&cl_log, &a1);
        let _ = scan_specs_into_storage(&store, &cl_only);
        eq!(st().byte_offset => off0);
        append(&cl_log, &a2);
        eq!(scan_specs_into_storage(&store, &cl_only) => 1; st().checkpoint.prompt_count => 2);
        wf(&cl_log, rw);
        eq!(scan_specs_into_storage(&store, &cl_only) => 1; st().checkpoint.prompt_count => 1);
        let rec = discover_recent_native_sessions(&store, 10);
        ok!(rec.len() >= 2; rec.iter().any(|r| r.agent_kind == Codex && r.title.contains("Codex · 019f4f15")));
    }

    #[test]
    fn live_telemetry_agy_claude_codex_async_lifecycles() {
        let d = td("life");
        let agy = d.0.join("agy.jsonl");
        run_phases(
            Agy,
            &agy,
            r#"
{"step_index":0,"type":"USER_INPUT","created_at":"2026-12-20T05:00:00Z","content":"<USER_REQUEST>\nAudit\n</USER_REQUEST>"}
#u|0||0|0|
{"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-20T05:00:02Z","model":"gemini-4-neon-high","input_tokens":1000,"output_tokens":50,"tool_calls":[{"name":"run_command","args":{}}]}
#tool|0|run_command|0|0|
{"step_index":2,"type":"GENERIC","status":"DONE","created_at":"2026-12-20T05:00:03Z","content":"ok"}
{"step_index":3,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-20T05:00:04Z","content":"Done."}
#done|1||0|0|
{"step_index":4,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-20T05:01:00Z","tool_calls":[{"name":"invoke_subagent","args":{}},{"name":"invoke_subagent","args":{}}]}
{"step_index":5,"type":"GENERIC","status":"DONE","created_at":"2026-12-20T05:01:01Z","content":"Created the following subagent:\n{\"conversationId\": \"sub-a1\"}"}
{"step_index":6,"type":"GENERIC","status":"DONE","created_at":"2026-12-20T05:01:02Z","content":"Created the following subagent:\n{\"conversationId\": \"sub-b2\"}"}
{"step_index":7,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-20T05:01:05Z","content":"Wait 2"}
#2sub|0||2|0|
{"step_index":8,"type":"SYSTEM_MESSAGE","status":"DONE","created_at":"2026-12-20T05:02:00Z","content":"[Message] timestamp=t sender=sub-a1 content=Done"}
{"step_index":9,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-20T05:02:02Z","tool_calls":[{"name":"send_message","args":{"Recipient":"\"sub-a1\""}}]}
{"step_index":10,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-20T05:02:04Z","tool_calls":[{"name":"manage_subagents","args":{"Action":"\"kill\"","ConversationIds":["sub-a1"]}}]}
{"step_index":11,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-20T05:02:06Z","content":"Wait 1"}
#sub_kill|0||1|0|
{"step_index":12,"type":"SYSTEM_MESSAGE","status":"DONE","created_at":"2026-12-20T05:03:00Z","content":"[Message] timestamp=t sender=sub-b2 content=Done"}
{"step_index":13,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-20T05:03:05Z","tool_calls":[{"name":"run_command","args":{"CommandLine":"\"cargo clean\""}},{"name":"run_command","args":{"CommandLine":"\"npm run dev\"","IsDaemon":"true"}}]}
{"step_index":14,"type":"GENERIC","status":"RUNNING","created_at":"2026-12-20T05:03:06Z","content":"Tool is running as a background task with task id: conv/task-4201\nTask Description: cargo clean\n"}
{"step_index":15,"type":"GENERIC","status":"RUNNING","created_at":"2026-12-20T05:03:07Z","content":"Tool is running as a background task with task id: conv/task-4202\nTask Description: npm run dev\n"}
{"step_index":16,"type":"SYSTEM_MESSAGE","status":"DONE","created_at":"2026-12-20T05:04:00Z","content":"[Message] timestamp=t sender=conv/task-4201 content=Task is still running after 60s."}
{"step_index":17,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-20T05:04:02Z","content":"Cleaning"}
#daemon_bg|0||0|1|
{"step_index":18,"type":"SYSTEM_MESSAGE","status":"DONE","created_at":"2026-12-20T05:05:00Z","content":"[Message] timestamp=t sender=conv/task-4201 content=Task finished"}
{"step_index":19,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-20T05:05:02Z","tool_calls":[{"name":"run_command","args":{"CommandLine":"\"sleep 99\""}}]}
{"step_index":20,"type":"GENERIC","status":"RUNNING","created_at":"2026-12-20T05:05:03Z","content":"Tool is running as a background task with task id: conv/task-4203\n"}
{"step_index":21,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-20T05:05:04Z","tool_calls":[{"name":"manage_task","args":{"Action":"\"kill\"","TaskId":"\"task-4203\""}}]}
{"step_index":22,"type":"GENERIC","status":"DONE","created_at":"2026-12-20T05:05:05Z","content":"Showing lines 1-3 of 10\nTool is running as a background task with task id: fake-9999\n"}
{"step_index":23,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-20T05:05:06Z","content":"Clear"}
#bg_kill|1||0|0|
{"step_index":24,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-20T05:05:10Z","tool_calls":[{"name":"invoke_subagent","args":{}},{"name":"invoke_subagent","args":{}}]}
{"step_index":25,"type":"GENERIC","status":"DONE","created_at":"2026-12-20T05:05:11Z","content":"Created the following subagent:\n{\"conversationId\": \"s1\"}"}
{"step_index":26,"type":"GENERIC","status":"DONE","created_at":"2026-12-20T05:05:12Z","content":"Created the following subagent:\n{\"conversationId\": \"s2\"}"}
{"step_index":27,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-20T05:05:13Z","tool_calls":[{"name":"manage_subagents","args":{"Action":"kill","ConversationIds":"s1"}},{"name":"manage_subagents","args":{"Action":"kill_all"}}]}
{"step_index":28,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-20T05:05:14Z","content":"All killed"}
#kill_all|1||0|0|
{"step_index":29,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-20T05:06:00Z","tool_calls":[{"name":"ask_user","args":{}}]}
#ask|0|ask_user|0|0|ask_user
{"step_index":30,"type":"PLANNER_RESPONSE","status":"CANCELED","created_at":"2026-12-20T05:06:05Z"}
#cancel|1||0|0|
"#,
        );
        let cl = d.0.join("cl.jsonl");
        run_phases(
            Claude,
            &cl,
            r#"
{"type":"user","customTitle":"Claude Async","timestamp":"2026-12-20T05:00:00Z","message":{"role":"user","content":"Run"}}
{"type":"assistant","timestamp":"2026-12-20T05:00:02Z","message":{"role":"assistant","stop_reason":"tool_use","content":[{"type":"tool_use","id":"c1","name":"Bash","input":{"run_in_background":true}}]}}
{"type":"user","timestamp":"2026-12-20T05:00:03Z","toolUseResult":{"backgroundTaskId":"bg1"},"message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"c1","content":"bg"}]}}
{"type":"user","timestamp":"2026-12-20T05:00:04Z","toolUseResult":{"isAsync":true,"status":"async_launched","agentId":"sub1"},"message":{"role":"user","content":[]}}
{"type":"user","timestamp":"2026-12-20T05:00:05Z","toolUseResult":{"status":"teammate_spawned","teammate_id":"tm1@sess"},"message":{"role":"user","content":[]}}
{"type":"queue-operation","operation":"enqueue","timestamp":"2026-12-20T05:00:06Z","content":"<task-notification><task-id>bg1</task-id><status>running</status></task-notification>"}
{"type":"assistant","timestamp":"2026-12-20T05:00:08Z","message":{"role":"assistant","stop_reason":"end_turn","content":[{"type":"text","text":"Working..."}]}}
#cl_bg|0||2|1|
{"type":"queue-operation","operation":"enqueue","timestamp":"2026-12-20T05:01:00Z","content":"<task-notification><task-id>bg1</task-id><status>completed</status></task-notification>"}
{"type":"user","timestamp":"2026-12-20T05:01:02Z","message":{"role":"user","content":[{"type":"text","text":"<agent-message from=\"sub1\">[Subagent hand-back] ok</agent-message>\n<teammate-message teammate_id=\"tm1\">idle</teammate-message>"}]}}
{"type":"assistant","timestamp":"2026-12-20T05:01:03Z","message":{"role":"assistant","stop_reason":"tool_use","content":[{"type":"tool_use","id":"c2","name":"SendMessage","input":{"to":"tm1@sess"}}]}}
{"type":"user","timestamp":"2026-12-20T05:01:04Z","message":{"role":"user","content":[{"type":"tool_result","content":"Command running in background with ID: legbg1."},{"type":"tool_result","content":[{"type":"text","text":"Async agent launched successfully.\nagentId: legsub1"}]}]}}
{"type":"assistant","timestamp":"2026-12-20T05:01:05Z","message":{"role":"assistant","stop_reason":"tool_use","content":[{"type":"tool_use","id":"c3","name":"TaskStop","input":{"task_id":"legbg1"}},{"type":"tool_use","id":"c4","name":"KillShell","input":{"id":"tm1"}},{"type":"tool_use","id":"c5","name":"TaskStop","input":{"id":"legsub1"}}]}}
{"type":"assistant","timestamp":"2026-12-20T05:01:07Z","message":{"role":"assistant","stop_reason":"end_turn","content":[{"type":"text","text":"All background work finished."}]}}
#cl_done|1||0|0|
{"type":"assistant","timestamp":"2026-12-20T05:02:00Z","message":{"role":"assistant","stop_reason":"tool_use","content":[{"type":"tool_use","id":"c6","name":"AskUserQuestion","input":{}}]}}
#cl_ask|1|AskUserQuestion|0|0|AskUserQuestion
"#,
        );
        eq!(parse_live_telemetry_from_file(Claude, &cl).unwrap().title.as_deref() => Some("Claude Async"));
        let cx = d.0.join("rollout-cx.jsonl");
        run_phases(
            Codex,
            &cx,
            r#"
{"timestamp":"2026-12-20T05:00:00Z","type":"turn_context","payload":{"cwd":"/tmp/p","model":"gpt-5.4","info":{"model_context_window":400000}}}
{"timestamp":"2026-12-20T05:00:01Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<environment_context></environment_context>"}]}}
{"timestamp":"2026-12-20T05:00:02Z","type":"event_msg","payload":{"type":"task_started"}}
{"timestamp":"2026-12-20T05:00:03Z","type":"event_msg","payload":{"type":"user_message","message":"First turn"}}
{"timestamp":"2026-12-20T05:00:05Z","type":"event_msg","payload":{"type":"task_complete"}}
#cx_t1|1||0|0|
{"timestamp":"2026-12-20T05:01:00Z","type":"turn_context","payload":{"cwd":"/tmp/p"}}
{"timestamp":"2026-12-20T05:01:01Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Second turn"}]}}
{"timestamp":"2026-12-20T05:01:02Z","type":"response_item","payload":{"type":"message","role":"assistant","phase":"commentary","content":[{"type":"output_text","text":"Checking..."}]}}
{"timestamp":"2026-12-20T05:01:03Z","type":"response_item","payload":{"type":"local_shell_call"}}
{"timestamp":"2026-12-20T05:01:04Z","type":"event_msg","payload":{"type":"patch_apply_begin"}}
{"timestamp":"2026-12-20T05:01:05Z","type":"response_item","payload":{"type":"web_search_call"}}
{"timestamp":"2026-12-20T05:01:06Z","type":"response_item","payload":{"type":"function_call","name":"request_user_input","call_id":"q1","arguments":"{}"}}
#cx_t2|0|request_user_input|0|0|request_user_input
{"timestamp":"2026-12-20T05:01:07Z","type":"response_item","payload":{"type":"function_call_output","call_id":"q1","output":"ok"}}
{"timestamp":"2026-12-20T05:01:08Z","type":"response_item","payload":{"type":"custom_tool_call","name":"exec","call_id":"e1"}}
{"timestamp":"2026-12-20T05:01:09Z","type":"response_item","payload":{"type":"custom_tool_call_output","call_id":"e1","output":"Script running with cell ID g4:59\n"}}
{"timestamp":"2026-12-20T05:01:10Z","type":"response_item","payload":{"type":"function_call","name":"collaboration.spawn_agent","call_id":"sa1","arguments":{}}}
{"timestamp":"2026-12-20T05:01:11Z","type":"response_item","payload":{"type":"function_call_output","call_id":"sa1","output":"{\"agent_id\":\"sub-c1\"}"}}
{"timestamp":"2026-12-20T05:01:12Z","type":"response_item","payload":{"type":"function_call","name":"wait_agent","call_id":"wa1","arguments":{"ids":["sub-c1"]}}}
{"timestamp":"2026-12-20T05:01:13Z","type":"response_item","payload":{"type":"function_call_output","call_id":"wa1","output":"{\"status\":\"timed_out\"}"}}
#cx_bg|0||1|1|
{"timestamp":"2026-12-20T05:01:14Z","type":"response_item","payload":{"type":"function_call","name":"wait","call_id":"w1","arguments":{"cell_id":"g4:59"}}}
{"timestamp":"2026-12-20T05:01:15Z","type":"response_item","payload":{"type":"function_call_output","call_id":"w1","output":[{"text":"Done"}]}}
{"timestamp":"2026-12-20T05:01:16Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<subagent_notification>{\"agent_id\":\"sub-c1\",\"status\":\"completed\"}</subagent_notification>"}]}}
{"timestamp":"2026-12-20T05:01:17Z","type":"response_item","payload":{"type":"function_call","name":"followup_task","call_id":"fu1","arguments":{"id":"sub-c1"}}}
{"timestamp":"2026-12-20T05:01:18Z","type":"response_item","payload":{"type":"function_call","name":"close_agent","call_id":"cl1","arguments":{"id":"sub-c1"}}}
{"timestamp":"2026-12-20T05:01:19Z","type":"event_msg","payload":{"type":"collab_agent_spawn_end","new_thread_id":"sub-c2"}}
{"timestamp":"2026-12-20T05:01:20Z","type":"event_msg","payload":{"type":"collab_agent_wait_end","statuses":{"sub-c2":"running"}}}
{"timestamp":"2026-12-20T05:01:21Z","type":"event_msg","payload":{"type":"collab_agent_wait_end","statuses":{"sub-c2":"completed"}}}
{"timestamp":"2026-12-20T05:01:22Z","type":"event_msg","payload":{"type":"collab_agent_spawn_end","agent_id":"sub-c3"}}
{"timestamp":"2026-12-20T05:01:23Z","type":"event_msg","payload":{"type":"collab_agent_close_end","agent_id":"sub-c3"}}
{"timestamp":"2026-12-20T05:01:24Z","type":"event_msg","payload":{"type":"exec_approval_request","command":"git push"}}
#cx_clr|0|close_agent|0|0|git push
{"timestamp":"2026-12-20T05:01:25Z","type":"event_msg","payload":{"type":"collab_agent_spawn_end","agent_id":"sub-c4"}}
{"timestamp":"2026-12-20T05:01:26Z","type":"event_msg","payload":{"type":"task_complete","error":{"message":"quota"}}}
#cx_err|1||0|0|
"#,
        );
        let ct = parse_live_telemetry_from_file(Codex, &cx).unwrap();
        eq!((ct.context_window_capacity, ct.context_window_capacity_explicit, ct.prompt_count) => (400_000, true, 2));
    }

    #[test]
    fn live_binding_rebind_cooldown_shell_promotion_worktree_and_restored_ids() {
        let d = td("bind");
        let home = d.0.join("home");
        let valid = |k, id| is_valid_restored_native_id(k, "/tmp/p", None, id, 0);
        let snap = |k, p: &str, a: Option<&str>, mt, bt| {
            snapshot_existing_native_id_mtimes_with_birthtime(k, p, a, mt, bt)
        };
        with_home(&home, None, || {
            for k in AgentKind::ALL {
                assert!(agent_storage_root(k, &home, None).starts_with(&home));
            }
            ok!(snap(Shell, "/tmp/p", None, None, None).is_empty(); probe!(Shell, "/tmp/p").is_none(); !valid(Shell, "x"); !valid(Claude, ""));
            let old_cx = "019c0000-1111-7222-8333-444444444444";
            md(home.join(".gemini/antigravity-cli/brain/agy-dir-1"));
            files!(home;
                ".gemini/antigravity-cli/conversations/agy-pb-2.pb" => b"pb";
                format!(".codex/sessions/2026/11/01/rollout-2026-11-01T09-00-00-{old_cx}.jsonl") => "{}\n"
            );
            let d2 = home.join(".codex/sessions/2026/12/20");
            let pfx = "rollout-2026-12-20T10-00";
            for i in 0..34 {
                wf(
                    d2.join(format!(
                        "{pfx}-{i:02}-019f0000-0000-7000-8000-{i:012}.jsonl"
                    )),
                    "{}\n",
                );
            }
            ok!(valid(Agy, "agy-dir-1"); valid(Agy, "agy-pb-2"); valid(Codex, old_cx); !valid(Codex, "missing"));
            let now = Local::now().timestamp();
            let ts_s = |s| DateTime::from_timestamp(s, 0).unwrap().to_rfc3339();
            let (old_ts, new_ts) = (ts_s(now - 3600), ts_s(now));
            let agy_r = d.0.join("agy-sh");
            let oid = "aaaaaaaa-0000-0000-0000-000000000001";
            let nid = "bbbbbbbb-0000-0000-0000-000000000002";
            let mk_a = |ts: &str, txt: &str, i: u64, o: u64| {
                format!(
                    "{{\"step_index\":0,\"type\":\"USER_INPUT\",\"created_at\":\"{ts}\",\"content\":\"{txt}\"}}\n{{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"{ts}\",\"input_tokens\":{i},\"output_tokens\":{o}}}\n"
                )
            };
            agy_log(
                &agy_r,
                oid,
                "transcript.jsonl",
                &mk_a(&old_ts, "Old", 5000, 100),
            );
            agy_log(
                &agy_r,
                nid,
                "transcript.jsonl",
                &mk_a(&new_ts, "New", 12000, 400),
            );
            let agy_s = agy_r.to_string_lossy().into_owned();
            let base = snap(Agy, "/tmp/proj", Some(&agy_s), Some(now - 5), None);
            assert!(!base.contains_key(nid));
            let excl: HashSet<String> = base.keys().cloned().collect();
            let (ex2, cl2) = (HashSet::from([oid.into()]), HashSet::from([nid.into()]));
            let bs2 = HashMap::from([(oid.into(), now - 600)]);
            let p1 = probe!(Agy, "/tmp/proj", &agy_s; excl, HashSet::new(), base, now - 5).unwrap();
            let p2 = probe!(Agy, "/tmp/proj", &agy_s; ex2, cl2, bs2, now - 5).unwrap();
            eq!(p1.native_session_id => nid; p2.native_session_id => oid);
            let (main_r, cx_h) = (d.0.join("projects/Main"), d.0.join("cx-wt"));
            let wt = d.0.join("Application Support/worktrees/wt-1");
            md(&main_r);
            md(&wt);
            let wt_u = url::Url::from_directory_path(&wt).unwrap().to_string();
            let wt_id = "01a28c3b-8d8b-7200-9211-c934c99f0778";
            let wt_b = format!(
                "{{\"timestamp\":\"{new_ts}\",\"type\":\"session_meta\",\"payload\":{{\"session_id\":\"{wt_id}\",\"cwd\":\"{wt_u}\"}}}}\n{{\"timestamp\":\"{new_ts}\",\"type\":\"event_msg\",\"payload\":{{\"type\":\"task_complete\"}}}}\n"
            );
            files!(cx_h; format!("sessions/2026/12/20/rollout-2026-12-20T10-00-00-{wt_id}.jsonl") => wt_b);
            let cx_s = cx_h.to_string_lossy().into_owned();
            assert!(probe!(Codex, &main_r.to_string_lossy(), Some(&cx_s), None, 0).is_none());
            let wt_t = probe!(Codex, &wt.to_string_lossy(), Some(&cx_s), None, 0).unwrap();
            eq!((wt_t.native_session_id.as_str(), wt_t.last_event_is_done) => (wt_id, true));
            files!(home; ".codebuddy/projects/-tmp-proj-a/old_a.jsonl" => "{}\n"; ".codebuddy/projects/-tmp-proj-b/other_b.jsonl" => "{}\n"; ".codebuddy/top_cb.jsonl" => "{}\n");
            std::thread::sleep(Duration::from_millis(10));
            let pre = SystemTime::now();
            std::thread::sleep(Duration::from_millis(10));
            files!(home; ".codebuddy/projects/-tmp-proj-a/new_a.jsonl" => "{}\n"; ".grok/g1.jsonl" => "{}\n");
            let s_cb = snap(CodeBuddy, "/tmp/proj-a", None, None, Some(pre));
            ok!(s_cb.contains_key("old_a"); s_cb.contains_key("top_cb"); !s_cb.contains_key("other_b"); !s_cb.contains_key("new_a"); snap(Grok, "/tmp/p", None, None, None).contains_key("g1"));
            eq!(snap(CodeBuddy, "", None, None, None).len() => 4);
            let u = |ts: &str, c: &str| {
                format!(
                    "{{\"type\":\"user\",\"timestamp\":\"{ts}\",\"message\":{{\"role\":\"user\",\"content\":\"{c}\"}}}}\n"
                )
            };
            let rdir = home.join(".claude/projects/-tmp-rebind");
            let f1 = wf(rdir.join("bound-1.jsonl"), u(&old_ts, "first"));
            set_mt(&f1, now - 25);
            let rb = |sub| {
                probe!(Claude, "/tmp/rebind", None, Some("bound-1"), sub)
                    .unwrap()
                    .native_session_id
            };
            eq!(rb(100) => "bound-1");
            let f2 = wf(rdir.join("bound-2.jsonl"), u(&new_ts, "after new"));
            set_mt(&f2, now);
            eq!(rb(100) => "bound-1"; rb(101) => "bound-2");
        });
    }

    #[test]
    fn huge_transcript_seek_handoff_distill_touched_files_and_zst_prompt_locators() {
        let d = td("huge");
        let proj = d.0.join("repo");
        md(&proj);
        let ps = proj.to_string_lossy().into_owned();
        let agy_r = d.0.join("agy-huge");
        let nid = "12345678-1234-1234-1234-123456789abc";
        let agy_s = agy_r.to_string_lossy().into_owned();
        let huge = agy_log(&agy_r, nid, "transcript.jsonl", "");
        {
            let mut f = fs::File::create(&huge).unwrap();
            writeln!(f, r#"{{"step_index":0,"type":"USER_INPUT","created_at":"2026-12-19T12:00:00Z","content":"<USER_REQUEST>\nGiant Goal\n</USER_REQUEST>"}}"#).unwrap();
            writeln!(f, r#"{{"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-19T12:00:01Z","model":"gemini-2.5-pro","tool_calls":[{{"name":"run_command","args":{{}}}}]}}"#).unwrap();
            let x = "x".repeat(4096);
            let fill = format!(
                "{{\"step_index\":2,\"type\":\"GENERIC\",\"status\":\"DONE\",\"content\":\"{x}\"}}\n"
            );
            for _ in 0..4200 {
                f.write_all(fill.as_bytes()).unwrap();
            }
            let libp = proj.join("crates/core/src/lib.rs");
            writeln!(f, "{{\"type\":\"TOOL_CALL\",\"input\":{{\"Path\":\"{}\",\"patch\":\"*** Update File: src/ui/view.rs\\n\",\"CommandLine\":\"cargo test -- src/helper.rs\"}}}}", libp.display()).unwrap();
            writeln!(f, r#"{{"step_index":3,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-19T12:05:00Z","content":"已完成前序核心构建与签名验证。"}}"#).unwrap();
        }
        let t1 = parse_live_telemetry_from_file(Agy, &huge).unwrap();
        let tf = extract_session_touched_files(Agy, &ps, Some(&agy_s), nid);
        eq!(t1.title.as_deref() => Some("Giant Goal"));
        ok!(t1.last_event_is_done; t1.last_tool_name.is_none(); tf.transcript_available; tf.truncated_8mb; tf.structured_paths.contains("crates/core/src/lib.rs"); tf.structured_paths.contains("src/ui/view.rs"); tf.shell_hint_paths.contains("src/helper.rs"));
        let (bc, br) = snapshot_assistant_reply_state(Agy, &ps, Some(&agy_s), nid);
        let dist =
            || extract_distilled_assistant_reply(Agy, &ps, Some(&agy_s), nid, bc, br.as_deref());
        eq!(bc => 1; dist() => None);
        let handoff = "{\"step_index\":4,\"type\":\"USER_INPUT\",\"status\":\"DONE\",\"content\":\"请不要修改任何文件或执行命令，直接将当前会话压缩提炼为极简 Markdown 阶段交接摘要：1. 目标；2. 决策；3. 下一步。\"}\n{\"step_index\":5,\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"content\":\"1. 当前目标：完成阶段交接压缩。\"}\n";
        append(&huge, handoff);
        let fb = extract_handoff_fallback_context(Agy, &ps, Some(&agy_s), nid, 8, 500, 1000);
        ok!(dist().unwrap().contains("1. 当前目标"));
        eq!((fb.initial_goal_anchor.as_deref(), fb.total_user_prompts) => (Some("Giant Goal"), 1));
        let l1 = "{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"first assistant reply\"}]}}\n";
        let l2 = "{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"second assistant reply\"}]}}";
        let tail = wf(d.0.join("partial.jsonl"), format!("{l1}{l2}"));
        let rep = || reply_state_for_path(&tail);
        eq!(rep() => (2, Some("second assistant reply".into())); rep() => (2, Some("second assistant reply".into())));
        let l3 = "\n{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"third assistant reply\"}]}}\n";
        append(&tail, l3);
        eq!(rep() => (3, Some("third assistant reply".into())));
        wf(&tail, l1);
        eq!(rep() => (1, Some("first assistant reply".into())));
        let grok = d.0.join("grok-zst");
        let gs = grok.to_string_lossy().into_owned();
        let plain = "{\"type\":\"user\",\"content\":\"Alpha\"}\n{\"type\":\"user\",\"content\":\"Beta GPUI\"}\n{\"type\":\"user\",\"content\":\"Beta GPUI\"}\n{\"type\":\"user\",\"content\":\"Gamma OSC 133 jump\"}\n{\"type\":\"TOOL_CALL\",\"input\":{\"file_path\":\"src/grok.rs\"}}\n{\"type\":\"assistant\",\"message\":{\"content\":\"Grok reply ready.\"}}\n";
        let gz = wf(grok.join("grok-99.jsonl.zst"), zst(plain));
        let ents =
            read_prompt_search_entries(Grok, &ps, Some(&gs), "grok-99", "Grok", 1_700_000_000, 2);
        let zloc = ents[1].locator.as_ref().unwrap();
        let long_cn = "这是一段非常长的前置描述文本，中间包含了关键的 OSC 133 提示符锚点实现细节以及后续验证说明。";
        let ex = build_highlighted_excerpt(long_cn, "OSC 133", 24);
        let mkl = |ln| mk!(PromptSearchLocator => file_path: gz.clone(), line_number: ln, byte_offset: 0, byte_len: 0);
        eq!(
            snapshot_assistant_reply_state(Grok, &ps, Some(&gs), "grok-99") => (1, Some("Grok reply ready.".into()));
            extract_handoff_fallback_context(Grok, &ps, Some(&gs), "grok-99", 4, 100, 200).total_user_prompts => 3;
            (ents.len(), zloc.byte_offset, zloc.byte_len) => (2, 0, 0);
            build_highlighted_excerpt("short text", "short", 40) => "short text"
        );
        ok!(
            extract_session_touched_files(Grok, &ps, Some(&gs), "grok-99").structured_paths.contains("src/grok.rs");
            read_prompt_search_entries(Shell, &ps, None, "x", "t", 0, 10).is_empty();
            read_prompt_history_locator(zloc).unwrap().contains("OSC 133");
            read_prompt_history_locator(&mkl(0)).is_none();
            read_prompt_history_locator(&mkl(999)).is_none();
            ex.starts_with('…') && ex.contains("OSC 133")
        );
    }

    #[test]
    fn cli_discovery_l3_hooks_codex_trust_and_isolated_accounts_under_fake_home() {
        let d = td("hooks");
        let (home, cbin) = (d.0.join("home"), d.0.join("cbin"));
        wf(cbin.join("mock-tool"), "#!/bin/sh\n");
        let hd = |r: &str| md(home.join(r));
        with_home(&home, Some(&cbin), || {
            let lbin = home.join(".local/bin");
            wf(lbin.join("claude"), "#!/bin/sh\n");
            ok!(find_executable("claude").unwrap().starts_with(&lbin); find_executable("mock-tool").unwrap().starts_with(&cbin); find_executable("no-such-bin-xyz").is_none());
            for k in AgentKind::ALL {
                assert!(default_agent_config_path(k).starts_with(&home));
            }
            let hb = Path::new("/Applications/SnailDock.app/Contents/MacOS/snaildock-hook");
            let conn = |k, p: &Path| connect_agent_l3_hook(k, p, hb).unwrap();
            let disc = |k, p: &Path| disconnect_agent_l3_hook(k, p).unwrap();
            let rd = |p: &Path| fs::read_to_string(p).unwrap();
            let rm_b = |p: &Path| {
                for b in list_agent_config_backups(p) {
                    fs::remove_file(b).unwrap();
                }
            };
            let cl_cfg = default_agent_config_path(Claude);
            let sl_j = r#"{"statusLine":{"type":"command","command":"npx -y ccstatusline --theme 'dark'"}}"#;
            wf(&cl_cfg, sl_j);
            ok!(conn(Claude, &cl_cfg).is_some(); conn(Claude, &cl_cfg).is_some(); probe_all_agents().iter().any(|s| s.kind == Claude && s.installed && s.hook_connected && !s.backup_paths.is_empty()));
            // User edits after connecting must be preserved even when backups exist, and hooks must still be stripped!
            let mut edited = j(&rd(&cl_cfg));
            edited["userCustomKey"] = json!("keep-me");
            wf(&cl_cfg, serde_json::to_string_pretty(&edited).unwrap());
            ok!(disc(Claude, &cl_cfg));
            let after_disc = j(&rd(&cl_cfg));
            eq!(after_disc["statusLine"]["command"].as_str() => Some("npx -y ccstatusline --theme 'dark'"));
            eq!(after_disc["userCustomKey"].as_str() => Some("keep-me"));
            assert!(!rd(&cl_cfg).contains("snaildock-hook"));
            rm_b(&cl_cfg);
            let agy_cfg = default_agent_config_path(Agy);
            ok!(conn(Agy, &agy_cfg).is_none(); disc(Agy, &agy_cfg); j(&rd(&agy_cfg)).get("statusLine").is_none());
            let cx_cfg = default_agent_config_path(Codex);
            wf(
                &cx_cfg,
                "model = \"gpt-5.4\"\nnotify = [\"echo\", \"old\"]\n",
            );
            ok!(conn(Codex, &cx_cfg).is_some());
            assert!(rd(&cx_cfg).parse::<toml_edit::DocumentMut>().is_ok());
            ok!(disc(Codex, &cx_cfg); !rd(&cx_cfg).contains("snaildock-hook"); rd(&cx_cfg).contains("gpt-5.4"));
            rm_b(&cx_cfg);
            conn(Codex, &cx_cfg);
            rm_b(&cx_cfg);
            ok!(disc(Codex, &cx_cfg); !rd(&cx_cfg).contains("snaildock-hook"); conn(Shell, &home.join(".zshrc")).is_none(); !disc(Grok, &home.join("missing.json")));
            let evil_acc = mk_acct(
                "bad\"$(id)",
                Codex,
                "Evil",
                "~/.codex-\"$(id)",
                Some("../escape-shim"),
            );
            let evil_notes = provision_isolated_account(&evil_acc, hb).unwrap();
            assert!(!evil_notes.iter().any(|n| n.contains("alias")));
            assert!(!home.join(".local/escape-shim").exists());
            let quoted_acc = mk_acct(
                "id\"$x",
                Claude,
                "Q",
                "~/.claude-dir\"$x",
                Some("claude-quoted"),
            );
            let _ = provision_isolated_account(&quoted_acc, hb).unwrap();
            let shim_txt = rd(&home.join(".local/bin/claude-quoted"));
            assert!(shim_txt.contains("SNAILDOCK_AGENT_ACCOUNT_ID='id\"$x'"));
            let _ = fs::remove_dir_all(home.join(".codex-\"$(id)"));
            let _ = fs::remove_dir_all(home.join(".claude-dir\"$x"));
            let _ = fs::remove_file(home.join(".local/bin/claude-quoted"));
            for r in "plain|#snaildock-orig-hex:none#|#snaildock-orig-hex:#|#snaildock-orig-hex:abc#|#snaildock-orig-hex:zzzz#".split('|') {
                eq!(unwrap_snaildock_statusline_command(r) => None);
            }
            let trust_t = "[projects.\"/Users/luosk/trusted-repo\"]\ntrust_level = \"trusted\"\n[projects.\"/Users/luosk/untrusted\"]\ntrust_level = \"ask\"\n";
            wf(&cx_cfg, trust_t);
            table!(|p| are_codex_hooks_trusted(Path::new(p), &cx_cfg);
                "/Users/luosk/trusted-repo" => true; "/Users/luosk/trusted-repo/sub" => true;
                "/Users/luosk/trusted-repo2" => false; "/Users/luosk/untrusted" => false;
            );
            let miss = home.join("no-codex.toml");
            ok!(!are_codex_hooks_trusted(Path::new("/tmp"), &miss));
            let a1 = mk_acct("acc-1", Codex, "Work", "~/.codex-work", Some("codex-work"));
            let existing = [a1.clone()];
            let long_a = "a".repeat(33);
            table!(|a, e| validate_account_alias(a, &existing, e);
                "   ", None => Err("accounts.aliasError.empty"); long_a.as_str(), None => Err("accounts.aliasError.tooLong");
                "bad$alias", None => Err("accounts.aliasError.invalidChars"); "Codex", None => Err("accounts.aliasError.reserved");
                "codex-work", None => Err("accounts.aliasError.duplicate"); "codex-work", Some("acc-1") => Ok(()); "codex-team_2", None => Ok(());
            );
            let cl_acc = mk_acct("acc-2", Claude, "", "~/.claude-team", Some("claude-team"));
            files!(home; ".codex-work/config.toml" => "model = \"gpt-5.4\"\n");
            eq!(provision_isolated_account(&a1, hb).unwrap().len() => 2);
            ok!(home.join(".local/bin/codex-work").is_file(); !provision_isolated_account(&cl_acc, hb).unwrap().is_empty());
            for s in ".empty-cl .codebuddy-pro/projects .agy-alt/brain .codebuddy-code .claude- .codex_sec".split(' ') {
                hd(s);
            }
            files!(home;
                ".claude-team/.credentials.json" => "{\"accessToken\":\"0123456789abcdef0123\"}";
                ".codex-work/auth.json" => "{\"OPENAI_API_KEY\":\"sk-0123456789abcdef\"}";
                ".grok-dev/settings.json" => "{\"apiKey\":\"xai-123\"}"
            );
            table!(probe_account_auth_state;
                Claude, "~/.missing-dir" => NeedsLogin; Claude, "~/.empty-cl" => NeedsLogin;
                Claude, "~/.claude-team" => Authorized; Codex, "~/.codex-work" => Authorized;
                CodeBuddy, "~/.codebuddy-pro" => Authorized; Grok, "~/.grok-dev" => Authorized;
                Agy, "~/.agy-alt" => Authorized; Shell, "~/.agy-alt" => Authorized;
            );
            fs::remove_file(home.join(".claude-team/.credentials.json")).unwrap();
            let got = discover_existing_account_dirs(&existing);
            let dirs: Vec<_> = got.into_iter().map(|x| x.config_dir).collect();
            eq!(probe_account_auth_state(Claude, "~/.claude-team") => Initialized; dirs => ["~/.claude-team", "~/.codebuddy-pro", "~/.codex_sec", "~/.grok-dev"]);
            let ex_s = "ext-codex ext-gemini ext-codebuddy ext-grok ext-custom";
            let extras: Vec<_> = ex_s
                .split(' ')
                .map(|n| {
                    hd(n);
                    format!("~/{n}")
                })
                .collect();
            let all_accs = [
                a1,
                cl_acc,
                mk_acct("a3", Agy, "AgyAlt", "~/.agy-alt", None),
                mk_acct("a4", CodeBuddy, "CB", "~/.codebuddy-pro", None),
                mk_acct("a5", Grok, "Grok", "~/.grok-dev", None),
                mk_acct("a6", Shell, "Sh", "~", None),
            ];
            let store = SnailDockStorage::open_at(&d.0.join("sync-db")).unwrap();
            eq!(scan_and_sync_usage_index(&store, &all_accs, &extras) => 0);
        });
    }

    #[test]
    fn agy_wal_summaries_claude_slug_decoding_and_directory_walkers() {
        let d = td("wal slug#1");
        let mk_db = |dir: &Path, sql: &str| {
            md(dir);
            let c = Connection::open(dir.join("conversation_summaries.db")).unwrap();
            c.execute_batch(sql).unwrap();
            c
        };
        let imm = d.0.join("imm#dir 1");
        let sql_imm = "PRAGMA journal_mode = WAL; CREATE TABLE conversation_summaries (conversation_id TEXT PRIMARY KEY, title TEXT, workspace_uris TEXT, source TEXT); INSERT INTO conversation_summaries VALUES ('c-cli', 'CLI Title', '[\"file:///Users/luosk/projects/SnailDock\"]', 'cli'), ('c-desk', 'Desk', 'file:///Users/luosk/my%20app', 'desktop'), ('c-edit', '   ', '/Users/luosk/plain', 'editor'); PRAGMA wal_checkpoint(TRUNCATE);";
        drop(mk_db(&imm, sql_imm));
        for s in ["-wal", "-shm"] {
            let _ = fs::remove_file(imm.join(format!("conversation_summaries.db{s}")));
        }
        fs::set_permissions(&imm, fs::Permissions::from_mode(0o555)).unwrap();
        let s1 = load_agy_summaries(&imm, "cli");
        let s2 = load_agy_summaries(&imm, "cli");
        fs::set_permissions(&imm, fs::Permissions::from_mode(0o755)).unwrap();
        eq!(
            s1["c-cli"].project_path => "/Users/luosk/projects/SnailDock";
            (s1["c-desk"].origin.as_str(), s1["c-desk"].project_path.as_str()) => ("desktop", "/Users/luosk/my app");
            (s2["c-edit"].origin.as_str(), s2["c-edit"].title.as_deref()) => ("editor", None)
        );
        let live = d.0.join("live-wal");
        let sql_live = "PRAGMA journal_mode = WAL; PRAGMA wal_autocheckpoint = 0; CREATE TABLE conversation_summaries (conversation_id TEXT PRIMARY KEY, title TEXT, workspace_uris TEXT, source TEXT); INSERT INTO conversation_summaries VALUES ('c-live', 'Live', '/tmp/live', 'app');";
        let holder = mk_db(&live, sql_live);
        eq!(load_agy_summaries(&live, "cli")["c-live"].origin => "desktop");
        drop(holder);
        let bad = d.0.join("corrupt-wal");
        wf(bad.join("conversation_summaries.db"), b"not-sqlite");
        ok!(load_agy_summaries(&bad, "cli").is_empty(); load_agy_summaries(&bad, "cli").is_empty());
        table!(first_workspace_uri;
            r#"["file:///Users/luosk/a"]"# => Some("/Users/luosk/a".into());
            "file:///Users/luosk/a%20b,file:///o" => Some("/Users/luosk/a b".into());
            "/Users/luosk/raw\n/o" => Some("/Users/luosk/raw".into());
            "https://example.com" => None; "" => None;
        );
        let rp = d.0.join("my-cool-app/.secret-dir");
        md(&rp);
        let rs = rp.to_string_lossy().into_owned();
        let slug = encode_claude_slug(&rs);
        let pr = d.0.join("cl-proj");
        eq!(decode_claude_project_slug("relative") => "relative"; decode_claude_project_slug(&slug) => rs);
        assert!(claude_proj_dirs(&pr, "   ").is_empty());
        md(pr.join(&slug));
        eq!(claude_proj_dirs(&pr, &rs).len() => 1);
        let raw_w = d.0.join("walk");
        md(&raw_w);
        let w = fs::canonicalize(&raw_w).unwrap();
        files!(w; "node_modules/i.jsonl" => "{}\n"; "trash/i.jsonl" => "{}\n"; "cache/i.jsonl" => "{}\n"; "sub/ok.jsonl" => "{}\n");
        std::os::unix::fs::symlink(&w, w.join("sub/loop")).unwrap();
        let mut out = Vec::new();
        collect_transcripts(&w, Claude, 0, &mut out);
        assert!(out.is_empty());
        collect_transcripts(&w, Claude, 4, &mut out);
        eq!(out.len() => 1);
        let cx = d.0.join("cx-rev");
        for sub in ["2026/12/01", "2026/12/02", "2026/12/03"] {
            files!(cx.join(sub); "a.jsonl" => "{}\n"; "b.jsonl.zst" => "{}\n");
        }
        eq!(codex_rollouts_rev(&cx, Some(2), None).len() => 4; codex_rollouts_rev(&cx, None, Some(3)).len() => 3);
    }

    #[test]
    fn pure_parsers_quotas_and_subprocess_timeout_tables() {
        let chk_u = |k, st, raw| {
            let (rk, m, i, o, cr, cw, _) = parse_usage(&j(raw), k, st, 7).unwrap();
            (rk, m, i + o + cr + cw)
        };
        table!(chk_u;
            Agy, "gemini-2.5-flash", r#"{"input_tokens":100,"output_tokens":20,"cache_write_tokens":5}"# => ("line:7".into(), "gemini-2.5-flash".into(), 125);
            Claude, "", r#"{"requestId":"r9","message":{"model":"<synthetic>","usage":{"input_tokens":50,"output_tokens":10,"cache_read_tokens":40}}}"# => ("req:r9".into(), "claude".into(), 100);
            Codex, "", r#"{"payload":{"info":{"total_token_usage":{"total_tokens":0},"last_token_usage":{"input_tokens":80,"cached_input_tokens":30,"output_tokens":10}}}}"# => ("line:7".into(), "gpt-5.3-codex".into(), 90);
            Grok, "", r#"{"primaryModelId":"grok-3","tokens":{"prompt_tokens":200,"completion_tokens":50,"cached_input_tokens":20,"cacheCreationTokens":10}}"# => ("line:7".into(), "grok-3".into(), 280);
        );
        table!(|r| extract_timestamp_us(&j(r)).is_some();
            r#"{"timestamp":"2026-12-20T00:00:00Z"}"# => true; r#"{"time":1700000000000000}"# => true;
            r#"{"startedAt":1700000000000}"# => true; r#"{"updatedAt":1700000000}"# => true; r#"{"time":42}"# => false;
        );
        table!(estimate_context_window_capacity;
            "claude-opus-4-6[1m]", Claude => 1_000_000; "gpt-5.4", Claude => 272_000; "deepseek-r1", Grok => 128_000;
            "u", Agy => 1_000_000; "u", Codex => 272_000; "u", Claude => 200_000;
        );
        table!(|p| normalize_repo_rel_path(p, Path::new("/tmp/repo"));
            "https://a.com/x.rs" => None; "/etc/passwd" => None; "../o.rs" => None;
            "b/crates/a.rs" => Some("crates/a.rs".into()); "/tmp/repo/src/lib.rs" => Some("src/lib.rs".into());
        );
        let mut subs = HashMap::from([("ag-77".into(), 1i64)]);
        eq!(
            infer_agy_project(&j(r#"{"tool_calls":[{"args":{"Path":"/Users/luosk/.gemini/x"}},{"args":{"SearchPath":"/Users/luosk/projects/demo/src/main.rs"}}]}"#)).as_deref() => Some("/Users/luosk/projects/demo");
            sanitize_prompt_as_title("<system-reminder>x</system-reminder><command-name>/clear</command-name>\n[A\nFix Dashboard").as_deref() => Some("Fix Dashboard");
            sanitize_prompt_for_search_snippet("hi", 0) => None;
            codex_spawned_id("ok\nAgent ID: ag-77\n").as_deref() => Some("ag-77");
            String::from_utf8_lossy(&run_cmd("/bin/echo", "ok", 2000).unwrap().stdout).trim() => "ok";
            run_cmd("/bin/sleep", "10", 120).unwrap_err().kind() => std::io::ErrorKind::TimedOut
        );
        ok!(
            assistant_md(&j(r#"{"type":"PLANNER_RESPONSE","tool_calls":[{"name":"x"}],"content":"long enough text"}"#)).is_none();
            codex_subagent_notif(&mut subs, "<subagent_notification><agent_id>ag-77</agent_id><status>done</status></subagent_notification>") && subs.is_empty();
            run_cmd("/definitely/missing/bin-xyz", "", 1000).is_err()
        );
        let agy_q = j(r#"{"command":{"data":{"groups":[
            {"name":"Gemini","buckets":[{"id":"gemini-weekly","remaining_fraction":1.0,"reset_time":1900000000000},{"id":"gemini-5h","remaining_fraction":0.75,"reset_time":"2027-01-01T00:00:00Z"},{"id":"flash-extra","used_percent":15.0,"window":"5h","resets_at":1900000000},{"id":"pro-weekly","usedPercent":20.0,"window":"7d"}]},
            {"name":"Third Party","buckets":[{"id":"3p-weekly","remainingFraction":0.5,"resetTime":1900000000},{"id":"3p-5h","remaining_fraction":0.6,"reset_time":1900000000},{"id":"claude-sonnet","used_percent":10.0,"window":"5h"},{"id":"gpt-weekly","used_percent":30.0,"window":"week"}]}
        ]}}}"#);
        let b = extract_agy_or_generic_quota_buckets(&agy_q, Agy);
        let gq_s = r#"{"usages":[{"remaining_percent":65.0,"window":"5h","resets_at":1900000000}],"secondary":{"used_percentage":22.0,"reset_at":1900500000}}"#;
        let gb = extract_agy_or_generic_quota_buckets(&j(gq_s), Grok);
        let cq_s = r#"{"usages":[{"window":"5h","remainingFraction":0.35,"resetTime":"2026-12-25T10:00:00Z"},{"weekly":{"remaining_fraction":0.70,"reset_time":1800000000000}}]}"#;
        eq!(
            (b.len(), b[0].bucket_id.as_str(), b[0].is_third_party, b[0].used_percent) => (8, "3p-5h", true, 40);
            (b[3].bucket_id.as_str(), b[3].used_percent, b[3].resets_at_epoch) => ("gemini-weekly", 0, None);
            (gb.len(), gb[0].used_percent, gb[1].label.as_str(), gb[1].used_percent) => (2, 35, "7d", 22);
            extract_agy_or_generic_quota_buckets(&j(cq_s), Claude).len() => 2
        );
        let d = td("quotas");
        let home = d.0.join("home");
        with_home(&home, None, || {
            let now = Local::now().timestamp();
            let sd = home.join(".codex/sessions/2026/12/20");
            let (t1, t2, t3) = (now + 3600, now - 60, now + 86_400);
            let old_b = format!(
                "{{\"type\":\"event_msg\",\"payload\":{{\"rate_limits\":{{\"primary\":{{\"used_percent\":99.0,\"resets_at\":{t1}}}}}}}}}\n"
            );
            let fr_b = format!(
                "{{\"type\":\"event_msg\",\"payload\":{{\"rate_limits\":{{\"primary\":{{\"used_percent\":55.0,\"resets_at\":{t2}}},\"secondary\":{{\"used_percent\":42.0,\"resets_at\":{t3}}}}}}}}}\n"
            );
            let old_f = wf(sd.join("rollout-2026-12-01T00-00-00-old.jsonl"), old_b);
            set_mt(&old_f, now - 10 * 86_400);
            wf(sd.join("rollout-2026-12-20T10-00-00-fresh.jsonl"), fr_b);
            let cq = probe_agent_quotas_active(Codex, "", None, None);
            let sh = "#!/bin/sh\nif [ -z \"$CLI_AGENTS_AGY_HOME\" ]; then exit 2; fi\nprintf '%s\\n' '{\"groups\":[{\"name\":\"Third Party\",\"buckets\":[{\"id\":\"3p-5h\",\"remaining_fraction\":0.7,\"reset_time\":1900000000}]}]}'\n";
            let agy_bin = wf(home.join(".local/bin/agy"), sh);
            fs::set_permissions(&agy_bin, fs::Permissions::from_mode(0o755)).unwrap();
            let (ah, px) = (Some("~/.agy-custom"), Some("http://127.0.0.1:7890"));
            let aq = probe_agent_quotas_active(Agy, "", ah, px);
            eq!((cq[0].used_percent, cq[0].resets_at_epoch, cq[1].used_percent) => (0, None, 42); (aq.len(), aq[0].bucket_id.as_str(), aq[0].used_percent) => (1, "3p-5h", 30));
            assert!(probe_agent_quotas_active(Claude, "", None, None).is_empty());
            table!(|r| user_prompt(&j(r));
                r#"{"type":"USER_INPUT","content":"Fix Agy bug"}"# => Some("Fix Agy bug".into());
                r#"{"type":"user","message":{"content":[{"type":"tool_result"},{"type":"text","text":"Claude array"}]}}"# => Some("Claude array".into());
                r#"{"type":"user","content":"Claude top"}"# => Some("Claude top".into());
                r#"{"payload":{"type":"user_message","message":"Codex msg"}}"# => Some("Codex msg".into());
                r#"{"payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Codex in"}]}}"# => Some("Codex in".into());
                r#"{"payload":{"type":"other"}}"# => None;
            );
            let pd = d.0.join("my_proj");
            md(&pd);
            let ps = pd.to_string_lossy().into_owned();
            let slug = encode_claude_slug(&ps);
            let (cb, gr) = (home.join(".codebuddy"), home.join(".grok"));
            files!(home;
                format!(".codebuddy/projects/{slug}/cb-1.jsonl") => "{\"type\":\"user\",\"content\":\"CB1\"}\n";
                ".codebuddy/cb-top.jsonl" => "{\"type\":\"user\",\"content\":\"CB2\"}\n";
                ".grok/grok-1.jsonl" => "{\"type\":\"user\",\"content\":\"Grok\"}\n"
            );
            ok!(
                locate_transcript(CodeBuddy, &cb, &ps, "cb-1").is_some(); locate_transcript(CodeBuddy, &cb, "/other", "cb-top").is_some();
                project_candidates(CodeBuddy, &cb, &ps, 0).len() >= 2; !project_candidates(CodeBuddy, &cb, "", 0).is_empty();
                locate_transcript(Grok, &gr, &ps, "grok-1").is_some(); project_candidates(Grok, &gr, &ps, 0).len() == 1;
                locate_transcript(Shell, &gr, &ps, "x").is_none(); project_candidates(Shell, &gr, &ps, 0).is_empty()
            );
            let clo = home.join(".claude/projects/other-slug");
            let l1 = "{\"type\":\"user\",\"content\":\"First goal\"}\n";
            let l2 = "{\"type\":\"user\",\"content\":\"Second goal\"}\n{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"Final answer markdown\"}]}}\n";
            let clp = wf(clo.join("cl-99.jsonl"), format!("{l1}{l2}"));
            let fb = extract_handoff_fallback_context(Claude, &ps, None, "cl-99", 1, 200, 400);
            let rl = |ln, off, len| {
                let loc = mk!(PromptSearchLocator => file_path: clp.clone(), line_number: ln, byte_offset: off, byte_len: len);
                read_prompt_history_locator(&loc)
            };
            let _ = reply_state_for_path(&clp);
            let l3 = "{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"Appended reply\"}]}}\n";
            append(&clp, l3);
            eq!(
                (fb.total_user_prompts, fb.recent_user_prompts.len()) => (2, 1);
                (rl(1, 0, l1.len() as u32).as_deref(), rl(2, 999_999, 10).as_deref(), rl(0, 999_999, 10)) => (Some("First goal"), Some("Second goal"), None);
                reply_state_for_path(&clp).1.as_deref() => Some("Appended reply")
            );
            ok!(locate_transcript(Claude, &home.join(".claude"), &ps, "cl-99").is_some(); fb.initial_goal_anchor.is_some(); fb.latest_assistant_reply.is_some(); snapshot_assistant_reply_state(Claude, &ps, None, "cl-99").0 >= 1);
            let agy_r = home.join(".gemini/antigravity");
            files!(agy_r.join("brain/agy-full-1/.system_generated/logs");
                "transcript.jsonl" => "{\"type\":\"USER_INPUT\",\"content\":\"short\"}\n";
                "transcript_full.jsonl" => "{\"step_index\":0,\"type\":\"USER_INPUT\",\"created_at\":\"2026-12-20T10:00:00Z\",\"content\":\"Agy prompt\"}\n{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"2026-12-20T10:00:01Z\",\"model\":\"gemini-2.5-pro\",\"input_tokens\":400,\"output_tokens\":80,\"content\":\"Agy reply\"}\n"
            );
            let resolved = find_transcript(Agy, &agy_r, &ps, "agy-full-1").unwrap();
            ok!(resolved.ends_with("transcript_full.jsonl"); paths_match_canonical(&ps, &format!("{ps}/")); !paths_match_canonical(&ps, "/definitely/other"));
            eq!(find_transcript(Agy, &agy_r, &ps, "agy-full-1") => Some(resolved));
            {
                let c = Connection::open(agy_r.join("conversation_summaries.db")).unwrap();
                c.execute_batch("CREATE TABLE conversation_summaries (conversation_id TEXT, title TEXT, workspace_uris TEXT, source TEXT);").unwrap();
                c.execute("INSERT INTO conversation_summaries VALUES ('agy-full-1', 'SQLite Hydrated Agy', ?1, 'desktop')", rusqlite::params![format!("[\"file://{ps}\"]")]).unwrap();
            }
            let st2 = SnailDockStorage::open_at(&d.0.join("agy-db")).unwrap();
            let _ = scan_and_sync_usage_index(&st2, &[], &[]);
            ok!(!project_candidates(Agy, &agy_r, &ps, 10).is_empty(); !st2.query_indexed_prompts("SQLite Hydrated Agy", None, 10).rows.is_empty());
            let big = clo.join("big-cl.jsonl");
            {
                let mut bf = fs::File::create(&big).unwrap();
                let b1 =
                    b"{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"init\"}}\n";
                let b2 = b"\n{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"recent\"}}\n{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"final conclusion\"}]}}\n";
                bf.write_all(b1).unwrap();
                bf.seek(SeekFrom::Start(16 * 1024 * 1024 + 2048)).unwrap();
                bf.write_all(b2).unwrap();
            }
            eq!(
                extract_handoff_fallback_context(Claude, &ps, None, "big-cl", 5, 200, 400).latest_assistant_reply.as_deref() => Some("final conclusion");
                assistant_md(&j(r#"{"type":"event_msg","payload":{"type":"agent_message","message":"Direct payload reply"}}"#)).as_deref() => Some("Direct payload reply")
            );
            let two_p = json!({"type":"assistant","message":{"content":[{"type":"text","text":"First paragraph detail."},{"type":"text","text":"Second paragraph conclusion."}]}});
            ok!(assistant_md(&two_p).unwrap().contains("\n\n"));

            // Non-ASCII multibyte Codex filename must not panic on UTF-8 boundary slicing
            let cjk_codex =
                home.join(".codex/sessions/2026/12/22/中文测试会话名称很长很长很长很长很长.jsonl");
            let extracted = extract_native_session_id(&cjk_codex, Codex);
            assert!(!extracted.is_empty());

            // Claude prompt_count and prompt index must exclude isMeta / isSidechain / toolUseResult / pure tool_result
            let cl_noise = clo.join("cl-noise-filter.jsonl");
            wf(
                &cl_noise,
                concat!(
                    "{\"type\":\"user\",\"timestamp\":\"2026-12-22T01:00:00Z\",\"cwd\":\"/tmp/p\",\"message\":{\"role\":\"user\",\"content\":\"UniqueRealPromptToken991\"}}\n",
                    "{\"type\":\"user\",\"isMeta\":true,\"timestamp\":\"2026-12-22T01:00:01Z\",\"cwd\":\"/tmp/p\",\"message\":{\"role\":\"user\",\"content\":\"UniqueMetaNoise992\"}}\n",
                    "{\"type\":\"user\",\"isSidechain\":true,\"timestamp\":\"2026-12-22T01:00:02Z\",\"cwd\":\"/tmp/p\",\"message\":{\"role\":\"user\",\"content\":\"UniqueSidechainNoise993\"}}\n",
                    "{\"type\":\"user\",\"toolUseResult\":{\"stdout\":\"ok\"},\"timestamp\":\"2026-12-22T01:00:03Z\",\"cwd\":\"/tmp/p\",\"message\":{\"role\":\"user\",\"content\":\"UniqueToolWrapperNoise994\"}}\n",
                    "{\"type\":\"user\",\"timestamp\":\"2026-12-22T01:00:04Z\",\"cwd\":\"/tmp/p\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"tool_result\",\"tool_use_id\":\"tu_1\",\"content\":\"UniqueToolResult995\"}]}}\n"
                ),
            );
            let st_noise = SnailDockStorage::open_at(&d.0.join("noise-db")).unwrap();
            let _ = scan_and_sync_usage_index(&st_noise, &[], &[]);
            assert_eq!(
                st_noise
                    .query_indexed_prompts("UniqueRealPromptToken991", None, 10)
                    .rows
                    .len(),
                1
            );
            assert!(st_noise
                .query_indexed_prompts("UniqueMetaNoise992", None, 10)
                .rows
                .is_empty());
            assert!(st_noise
                .query_indexed_prompts("UniqueSidechainNoise993", None, 10)
                .rows
                .is_empty());
            assert!(st_noise
                .query_indexed_prompts("UniqueToolWrapperNoise994", None, 10)
                .rows
                .is_empty());
            assert!(st_noise
                .query_indexed_prompts("UniqueToolResult995", None, 10)
                .rows
                .is_empty());
        });
    }

    #[test]
    fn agy_subagent_isolation_lazy_full_birthtime_and_canceled_error_completion() {
        let d = td("agy-sub-iso");
        let agy_r = d.0.join("agy-home");
        let agy_s = agy_r.to_string_lossy().into_owned();
        let now = Local::now().timestamp();
        let ts_s = |s| DateTime::from_timestamp(s, 0).unwrap().to_rfc3339();
        let t_old = ts_s(now - 20);
        let t_now = ts_s(now);

        // 1) Parent transcript spawns plural subagents; subagent transcript starts with SYSTEM_MESSAGE
        //    or non-USER_EXPLICIT USER_INPUT and must be flagged `is_subagent_transcript` so unbound
        //    idle sessions never steal it.
        let parent_id = "11111111-1111-1111-1111-111111111111";
        let sub_id_1 = "22222222-2222-2222-2222-222222222222";
        let sub_id_2 = "33333333-3333-3333-3333-333333333333";
        let parent_p = agy_log(
            &agy_r,
            parent_id,
            "transcript.jsonl",
            &format!(
                concat!(
                    "{{\"step_index\":0,\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"created_at\":\"{0}\",\"content\":\"<USER_REQUEST>\\nBug 修复\\n</USER_REQUEST>\"}}\n",
                    "{{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"{0}\",\"model\":\"gemini-4-carbon-high\",\"tool_calls\":[{{\"name\":\"invoke_subagent\",\"args\":{{}}}}]}}\n",
                    "{{\"step_index\":2,\"type\":\"GENERIC\",\"status\":\"DONE\",\"created_at\":\"{0}\",\"content\":\"Created the following subagents:\\n{{\\\"conversationId\\\": \\\"{1}\\\"}}\\n{{\\\"conversationId\\\": \\\"{2}\\\"}}\"}}\n"
                ),
                t_old, sub_id_1, sub_id_2
            ),
        );
        let sub1_p = agy_log(
            &agy_r,
            sub_id_1,
            "transcript.jsonl",
            &format!(
                concat!(
                    "{{\"step_index\":0,\"type\":\"SYSTEM_MESSAGE\",\"created_at\":\"{0}\",\"content\":\"[Message] sender={1} content=Inspect files\"}}\n",
                    "{{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"{0}\",\"model\":\"gemini-4-carbon-high\",\"tool_calls\":[{{\"name\":\"run_command\",\"args\":{{}}}}]}}\n"
                ),
                t_now, parent_id
            ),
        );
        let sub2_p = agy_log(
            &agy_r,
            sub_id_2,
            "transcript.jsonl",
            &format!(
                concat!(
                    "{{\"step_index\":0,\"source\":\"USER_IMPLICIT\",\"type\":\"USER_INPUT\",\"created_at\":\"{0}\",\"content\":\"<SYSTEM_MESSAGE>\\nsubagent brief\\n</SYSTEM_MESSAGE>\"}}\n",
                    "{{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"{0}\",\"model\":\"gemini-4-carbon-high\",\"tool_calls\":[{{\"name\":\"read_file\",\"args\":{{}}}}]}}\n"
                ),
                t_now
            ),
        );
        let pt = parse_live_telemetry_from_file(Agy, &parent_p).unwrap();
        let st1 = parse_live_telemetry_from_file(Agy, &sub1_p).unwrap();
        let st2 = parse_live_telemetry_from_file(Agy, &sub2_p).unwrap();
        eq!(
            pt.subagent_session_ids => vec![sub_id_1.to_string(), sub_id_2.to_string()];
            (pt.is_subagent_transcript, pt.prompt_count) => (false, 1);
            (st1.is_subagent_transcript, st1.prompt_count, st1.title.as_deref()) => (true, 0, None);
            (st2.is_subagent_transcript, st2.prompt_count, st2.title.as_deref()) => (true, 0, None)
        );

        let home = d.0.join("home");
        with_home(&home, None, || {
            let excl = HashSet::from([parent_id.to_string()]);
            let claimed = HashSet::from([parent_id.to_string()]);
            assert!(
                probe!(Agy, "/tmp/proj", &agy_s; excl, claimed, HashMap::new(), now - 5).is_none()
            );

            // 2) Lazy creation of `transcript_full.jsonl` after `max_birth` must NOT let an older
            //    conversation escape baseline exclusion when `brain/<id>` & `transcript.jsonl` existed earlier.
            let old_lazy_id = "44444444-4444-4444-4444-444444444444";
            let _ = agy_log(
                &agy_r,
                old_lazy_id,
                "transcript.jsonl",
                &format!(
                    "{{\"step_index\":0,\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"created_at\":\"{t_old}\",\"content\":\"Old running session\"}}\n"
                ),
            );
            std::thread::sleep(Duration::from_millis(20));
            let spawn_cutoff = SystemTime::now();
            std::thread::sleep(Duration::from_millis(20));
            let _ = agy_log(
                &agy_r,
                old_lazy_id,
                "transcript_full.jsonl",
                &format!(
                    "{{\"step_index\":0,\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"created_at\":\"{t_old}\",\"content\":\"Old running session\"}}\n{{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"{t_now}\",\"tool_calls\":[{{\"name\":\"run_command\"}}]}}\n"
                ),
            );
            let base = snapshot_existing_native_id_mtimes_with_birthtime(
                Agy,
                "/tmp/proj",
                Some(&agy_s),
                None,
                Some(spawn_cutoff),
            );
            assert!(base.contains_key(old_lazy_id));
        });

        // 3) Canceled tool execution (`GENERIC` status CANCELED) and `ERROR_MESSAGE` mark turn done.
        let cancel_id = "55555555-5555-5555-5555-555555555555";
        let cancel_p = agy_log(
            &agy_r,
            cancel_id,
            "transcript.jsonl",
            &format!(
                concat!(
                    "{{\"step_index\":0,\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"created_at\":\"{0}\",\"content\":\"Run check\"}}\n",
                    "{{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"{0}\",\"tool_calls\":[{{\"name\":\"run_command\"}}]}}\n",
                    "{{\"step_index\":2,\"type\":\"GENERIC\",\"status\":\"CANCELED\",\"created_at\":\"{0}\",\"content\":\"Interrupted\"}}\n"
                ),
                t_now
            ),
        );
        let tc = parse_live_telemetry_from_file(Agy, &cancel_p).unwrap();
        ok!(tc.last_event_is_done; tc.last_tool_name.is_none());

        append(
            &cancel_p,
            &format!(
                "{{\"step_index\":3,\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"{t_now}\",\"tool_calls\":[{{\"name\":\"run_command\"}}]}}\n{{\"step_index\":4,\"type\":\"ERROR_MESSAGE\",\"created_at\":\"{t_now}\",\"content\":\"API error\"}}\n"
            ),
        );
        let te = parse_live_telemetry_from_file(Agy, &cancel_p).unwrap();
        ok!(te.last_event_is_done; te.last_tool_name.is_none());
    }
}
