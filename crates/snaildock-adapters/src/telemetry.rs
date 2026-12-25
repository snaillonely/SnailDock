use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufReader, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use chrono::Local;
use snaildock_domain::{canonicalize_model_id, AgentKind, PricingCatalog};
use serde_json::Value;

use crate::hooks::agent_storage_root;
use crate::quotas::{estimate_context_window_capacity, pct_u8, simple_quota, QuotaWindowSample};
use crate::scan::{
    assistant_md, content_text, extract_native_session_id, extract_timestamp_us, file_mtime_secs,
    find_transcript, is_codex_bootstrap, is_non_user_prompt, is_zst_path, parse_usage,
    prefer_agy_full, project_candidates, sanitize_prompt_as_title, scan_jsonl,
    scoped_project_files, stream_head_tail, transcript_signature,
};
use crate::{
    any_pat, any_pfx, between, evict_oldest, has_word, jarr, jbool, jget2, jparse_obj, jparse_str,
    jstr, jstr_any, jstr_ne, jstr_or, jstr_q, jstr_t, lock_or_recover, put, trim_ne,
};

records! {
    pub LiveTranscriptTelemetry [Debug, Clone, Default] {
        native_session_id: String; agent_kind: Option<AgentKind>;
        model, title, last_tool_name, waiting_approval_tool, latest_assistant_reply: Option<String>;
        input_tokens, output_tokens, cache_read_tokens, cache_write_tokens,
        last_turn_context_tokens, last_turn_cache_read, last_turn_output_tokens,
        context_window_capacity, cost_microusd: u64;
        context_window_capacity_explicit, async_subagents_pending, async_tasks_pending,
        last_event_is_done, is_subagent_transcript: bool;
        prompt_count, subagent_running_count, background_task_running_count: usize;
        quota_5h, quota_7d: Option<QuotaWindowSample>; user_prompts: Vec<(i64, String)>;
        subagent_session_ids: Vec<String>;
        measured_turn_tps: f32; first_event_epoch: Option<i64>; updated_at_epoch: i64;
    }
    local TailState [Default] {
        id: (u64, u64); off, len: u64; mtime_ns: i64; line_idx, daemon_bg, non_daemon_bg: usize;
        sticky_model: String; events: HashMap<String, (u64, u64, u64, u64, String)>;
        seen_cx, known_subs: HashSet<String>; subs, tasks: HashMap<String, i64>;
        daemon_hints: Vec<String>; cx_targets: HashMap<String, String>; telem: LiveTranscriptTelemetry;
    }
}

pub fn snapshot_existing_native_id_mtimes_with_birthtime(
    kind: AgentKind,
    proj: &str,
    acct: Option<&str>,
    max_mt: Option<i64>,
    max_birth: Option<SystemTime>,
) -> HashMap<String, i64> {
    let mut map = HashMap::new();
    let Some(home) = (kind != AgentKind::Shell).then(dirs::home_dir).flatten() else {
        return map;
    };
    let root = agent_storage_root(kind, &home, acct);
    for p in scoped_project_files(kind, &root, proj) {
        let nid = extract_native_session_id(&p, kind);
        if nid.is_empty() {
            continue;
        }
        let full_p = prefer_agy_full(&p, kind);
        let meta = fs::metadata(&full_p).or_else(|_| fs::metadata(&p)).ok();
        let birth_of = |q: &Path| {
            fs::metadata(q)
                .ok()
                .and_then(|m| m.created().or_else(|_| m.modified()).ok())
        };
        let mut birth = meta
            .as_ref()
            .and_then(|m| m.created().or_else(|_| m.modified()).ok());
        for cand in [
            Some(p.as_path()),
            (kind == AgentKind::Agy).then(|| p.with_file_name("transcript.jsonl")).as_deref(),
            (kind == AgentKind::Agy).then(|| p.ancestors().nth(3)).flatten(),
        ]
        .into_iter()
        .flatten()
        {
            if let Some(b) = birth_of(cand) {
                birth = Some(birth.map_or(b, |cur| cur.min(b)));
            }
        }
        let mt = meta
            .as_ref()
            .map_or(0, MetadataExt::mtime)
            .max(fs::metadata(&p).map_or(0, |m| m.mtime()));
        if birth.zip(max_birth).is_some_and(|(t, c)| t > c) || max_mt.is_some_and(|c| mt >= c) {
            continue;
        }
        map.entry(nid)
            .and_modify(|prev| *prev = (*prev).max(mt))
            .or_insert(mt);
    }
    map
}

fn should_scan_rebind(k: AgentKind, r: &Path, tgt: &str, sub: i64) -> bool {
    let mut g = lock_or_recover(static_map!((AgentKind, PathBuf, String) => (Instant, i64, bool)));
    if g.len() > 256 {
        g.retain(|_, (ts, _, _)| ts.elapsed() < Duration::from_secs(300));
    }
    let (now, key) = (Instant::now(), (k, r.to_owned(), tgt.into()));
    let Some((t, seen, fl)) = g.get_mut(&key) else {
        g.insert(key, (now, sub, sub > 0));
        return true;
    };
    let el = t.elapsed();
    if sub > *seen {
        (*t, *seen, *fl) = (now, sub, true);
        true
    } else if *fl && el >= Duration::from_millis(2500) {
        (*t, *fl) = (now, false);
        true
    } else if el >= Duration::from_secs(30) {
        *t = now;
        true
    } else {
        false
    }
}

#[allow(clippy::too_many_arguments)]
pub fn probe_session_telemetry_for_live_session_with_submit(
    kind: AgentKind,
    proj: &str,
    acct: Option<&str>,
    bound_nid: Option<&str>,
    excluded: &HashSet<String>,
    claimed: &HashSet<String>,
    baselines: Option<&HashMap<String, i64>>,
    min_mt: i64,
    allow_rebind: bool,
    submit_epoch: i64,
) -> Option<LiveTranscriptTelemetry> {
    if kind == AgentKind::Shell {
        return None;
    }
    let root = agent_storage_root(kind, &dirs::home_dir()?, acct);
    let parse = |p: &Path| parse_live_telemetry_from_file(kind, p);
    let nid_of = |p: &Path| extract_native_session_id(p, kind);
    let free = |nid: &str| !nid.is_empty() && !excluded.contains(nid) && !claimed.contains(nid);
    if let Some(tgt) = bound_nid.filter(|s| !s.is_empty()) {
        let exact = find_transcript(kind, &root, proj, tgt);
        let emt = exact.as_deref().and_then(file_mtime_secs).unwrap_or(0);
        let now = Local::now().timestamp();
        let stale = emt == 0 || now.saturating_sub(emt) >= 10;
        if allow_rebind && stale && should_scan_rebind(kind, &root, tgt, submit_epoch) {
            let cs = project_candidates(kind, &root, proj, emt.max(min_mt));
            let rebind = cs.into_iter().find_map(|(cmt, cp)| {
                let nid = nid_of(&cp);
                let ok =
                    free(&nid) && nid != tgt && cmt > emt + 2 && now.saturating_sub(cmt) <= 120;
                ok.then(|| parse(&cp))?.filter(|t| {
                    !t.is_subagent_transcript
                        && t.first_event_epoch
                            .is_some_and(|fe| fe >= emt.saturating_sub(2))
                })
            });
            if rebind.is_some() {
                return rebind;
            }
        }
        return parse(&exact?);
    }
    let cands = project_candidates(kind, &root, proj, min_mt);
    let fresh = cands.iter().find_map(|(_, p)| {
        free(&nid_of(p))
            .then(|| parse(p))?
            .filter(|t| {
                !t.is_subagent_transcript
                    && t.first_event_epoch.is_none_or(|fe| fe >= min_mt.saturating_sub(2))
            })
    });
    fresh.or_else(|| {
        let base = baselines?;
        cands.iter().find_map(|(mt, p)| {
            let nid = nid_of(p);
            let newer = base.get(&nid).is_none_or(|&b| *mt > b);
            (!nid.is_empty() && !claimed.contains(&nid) && newer)
                .then(|| parse(p))?
                .filter(|t| !t.is_subagent_transcript)
        })
    })
}

pub fn is_valid_restored_native_id(
    k: AgentKind,
    pr: &str,
    acct: Option<&str>,
    nid: &str,
    _c: i64,
) -> bool {
    let Some(nid) = (k != AgentKind::Shell).then(|| trim_ne(nid)).flatten() else {
        return false;
    };
    let Some(home) = dirs::home_dir() else {
        return true;
    };
    let r = agent_storage_root(k, &home, acct);
    let tr_path = find_transcript(k, &r, pr, nid);
    if k == AgentKind::Agy
        && tr_path
            .as_deref()
            .and_then(|p| parse_live_telemetry_from_file(k, p))
            .is_some_and(|t| t.is_subagent_transcript)
    {
        return false;
    }
    let tr = tr_path.is_some_and(|p| fs::metadata(p).is_ok_and(|m| m.len() > 0));
    tr || (k == AgentKind::Agy
        && (r.join("brain").join(nid).is_dir()
            || r.join(format!("conversations/{nid}.pb")).is_file()))
}

impl TailState {
    fn sync_async(&mut self, ts: i64, p_sub: bool, p_task: bool, keep_min: bool) {
        if p_sub {
            prune_stale(&mut self.subs, ts);
        }
        if p_task {
            prune_stale(&mut self.tasks, ts);
        }
        let (sn, tn, t) = (self.subs.len(), self.tasks.len(), &mut self.telem);
        t.async_subagents_pending = sn > 0;
        t.subagent_running_count = if keep_min {
            t.subagent_running_count.max(sn)
        } else {
            sn
        };
        (t.background_task_running_count, t.async_tasks_pending) = (tn, tn > 0);
    }
    fn finish_step(&mut self, ts: i64, p_sub: bool, p_task: bool) {
        let t = &mut self.telem;
        t.last_event_is_done = false;
        t.last_tool_name = None;
        t.waiting_approval_tool = None;
        self.sync_async(ts, p_sub, p_task, false);
    }
    fn bump_sub(&mut self) {
        self.telem.subagent_running_count = self.telem.subagent_running_count.saturating_add(1);
    }
    fn add_sub(&mut self, id: Option<String>, ts: i64) -> bool {
        let Some(id) = id else { return false };
        self.known_subs.insert(id.clone());
        self.subs.insert(id, ts);
        true
    }
    fn rm_sub(&mut self, id: Option<&str>) {
        if let Some(s) = id {
            remove_sub(&mut self.subs, s);
        }
    }
    fn wake_sub(&mut self, id: Option<&str>, ts: i64) {
        if let Some(id) = id.filter(|i| self.known_subs.contains(*i)) {
            self.subs.insert(id.into(), ts);
        }
    }
    fn track(&mut self, cid: Option<String>, v: Option<String>) {
        if let (Some(c), Some(v)) = (cid, v) {
            self.cx_targets.insert(c, v);
        }
    }
    fn clear_bg_hints(&mut self) {
        (self.daemon_bg, self.non_daemon_bg) = (0, 0);
        self.daemon_hints.clear();
    }
    fn clear_turn(&mut self) {
        self.tasks.clear();
        self.cx_targets.clear();
    }
    fn reset_in_flight(&mut self) {
        self.subs.clear();
        self.clear_turn();
        self.clear_bg_hints();
        self.finish_step(0, false, false);
    }
    fn record_prompt(&mut self, raw: &str, ts: i64, count: bool) -> bool {
        let Some(p) = sanitize_prompt_as_title(raw) else {
            return false;
        };
        let t = &mut self.telem;
        t.title.get_or_insert_with(|| p.clone());
        if t.user_prompts.last().is_none_or(|(_, last)| last != &p) {
            if count {
                t.prompt_count += 1;
            }
            t.user_prompts.push((ts, p));
        }
        true
    }
}

fn tail_slot(p: &Path, k: AgentKind) -> Arc<Mutex<Option<TailState>>> {
    type Slot = Arc<Mutex<Option<TailState>>>;
    let mut slots = lock_or_recover(static_map!((PathBuf, AgentKind) => (Instant, Slot)));
    let (key, now) = ((p.to_owned(), k), Instant::now());
    if let Some((t, s)) = slots.get_mut(&key) {
        *t = now;
        return s.clone();
    }
    while slots.len() >= 32 && evict_oldest(&mut slots, |s| Arc::strong_count(s) == 1) {}
    let s = Arc::new(Mutex::new(None));
    slots.insert(key, (now, s.clone()));
    s
}
fn prune_stale(m: &mut HashMap<String, i64>, ref_ts: i64) {
    if ref_ts > 0 && !m.is_empty() {
        m.retain(|_, &mut ts| ts <= 0 || ref_ts.saturating_sub(ts) <= 1800);
    }
}
fn is_ask_tool(name: &str) -> bool {
    has_word(
        "request_user_input request_user_input_async AskUserQuestion ask_question ask_user",
        name,
    )
}
fn arg_is_true(args: &Value, k: &str) -> bool {
    match args.get(k) {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => s.trim().trim_matches('"').eq_ignore_ascii_case("true"),
        _ => false,
    }
}
fn xml_tag<'a>(t: &'a str, tag: &str) -> Option<&'a str> {
    between(t, &format!("<{tag}>"), &format!("</{tag}>")).and_then(trim_ne)
}
fn xml_attr<'a>(t: &'a str, open: &str, attr: &str) -> Option<&'a str> {
    between(between(t, open, ">")?, &format!("{attr}=\""), "\"").and_then(trim_ne)
}
fn remove_sub(active: &mut HashMap<String, i64>, raw: &str) {
    let Some(clean) = trim_ne(raw.trim().trim_matches('"')) else {
        return;
    };
    let short = clean.split('@').next().unwrap_or(clean);
    let pref = format!("{short}@");
    active.retain(|k, _| k != clean && k != short && !k.starts_with(&pref));
}
fn arg_id(v: &Value, ks: &str) -> Option<String> {
    ks.split(' ').find_map(|k| match v.get(k) {
        Some(Value::String(s)) => trim_ne(s.trim().trim_matches('"')).map(str::to_string),
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    })
}
fn line_token_after<'a>(t: &'a str, max_l: usize, pfxs: &str) -> Option<&'a str> {
    t.lines().take(max_l).map(str::trim).find_map(|l| {
        pfxs.split('|')
            .find_map(|p| l.strip_prefix(p)?.split_whitespace().next())
    })
}
fn visit_texts<'a>(v: &'a Value, mut f: impl FnMut(&'a str)) {
    if let Some(s) = v.as_str() {
        f(s);
    } else if let Some(a) = v.as_array() {
        a.iter().filter_map(|x| jstr(x, "text")).for_each(f);
    }
}
fn join_texts(v: &Value) -> String {
    let mut parts = Vec::new();
    visit_texts(v, |x| parts.push(x));
    parts.join("\n")
}

fn handle_claude_notif(s: &mut TailState, t: &str) -> bool {
    let mut hit = false;
    if t.contains("<task-notification>") {
        if let Some(tid) = xml_tag(t, "task-id") {
            let st = xml_tag(t, "status").unwrap_or("").to_ascii_lowercase();
            if !matches!(st.as_str(), "running" | "in_progress") {
                s.tasks.remove(tid);
                remove_sub(&mut s.subs, tid);
            }
            hit = true;
        }
    }
    let tags = [
        ("<agent-message ", "from", true),
        ("<teammate-message ", "teammate_id", false),
    ];
    for (open, attr, req) in tags {
        let ok = |f: &&str| !req || t.contains("[Subagent hand-back]") || s.subs.contains_key(*f);
        if let Some(id) = xml_attr(t, open, attr).filter(ok) {
            remove_sub(&mut s.subs, id);
            hit = true;
        }
    }
    hit
}

fn ingest_claude_result(s: &mut TailState, v: &Value, ts: i64) {
    let mut structured = false;
    if let Some(tr) = v.get("toolUseResult") {
        if let Some(bg) = arg_id(tr, "backgroundTaskId") {
            s.tasks.insert(bg, ts);
            structured = true;
        }
        let st = jstr_or(tr, "status");
        let sub = if st == "async_launched" || jbool(tr, "isAsync") {
            arg_id(tr, "agentId agent_id")
        } else if st == "teammate_spawned" {
            let tm = || trim_ne(jstr(tr, "teammate_id")?.split('@').next()?).map(str::to_string);
            arg_id(tr, "name")
                .or_else(tm)
                .or_else(|| arg_id(tr, "agentId agent_id"))
        } else {
            None
        };
        structured |= s.add_sub(sub, ts);
    }
    if structured {
        return;
    }
    let blocks = v.get("message").map_or(&[][..], |m| jarr(m, "content"));
    let trs = blocks
        .iter()
        .filter(|b| jstr(b, "type") == Some("tool_result"));
    for b in trs {
        let Some(c) = b.get("content") else {
            continue;
        };
        visit_texts(c, |txt| {
            let pfx = txt.strip_prefix("Command running in background with ID:");
            let bg = pfx
                .and_then(|a| a.split_whitespace().next())
                .and_then(|x| trim_ne(x.trim_end_matches('.')));
            if let Some(id) = bg {
                s.tasks.insert(id.into(), ts);
            } else if txt.contains("Async agent launched successfully.") {
                for l in txt.lines().take(5) {
                    let t = l.trim().strip_prefix("agentId:");
                    s.add_sub(
                        t.and_then(|a| a.split_whitespace().next())
                            .map(str::to_string),
                        ts,
                    );
                }
            }
        });
    }
}

pub(crate) fn codex_spawned_id(out: &str) -> Option<String> {
    let t = out.trim();
    jparse_str(t)
        .and_then(|v| arg_id(&v, "agent_id id thread_id conversation_id"))
        .or_else(|| line_token_after(t, 6, "agent_id:|agentId:|Agent ID:").map(str::to_string))
}

pub(crate) fn codex_subagent_notif(subs: &mut HashMap<String, i64>, t: &str) -> bool {
    let Some(body) = xml_tag(t, "subagent_notification") else {
        return false;
    };
    let running = any_pat(&body.to_ascii_lowercase(), "\"running\"|\"pending\"");
    if let Some(aid) = jparse_str(body).and_then(|v| arg_id(&v, "agent_id id")) {
        if !running {
            remove_sub(subs, &aid);
        }
        return true;
    }
    if let Some(aid) = (!running).then(|| xml_tag(body, "agent_id")).flatten() {
        remove_sub(subs, aid);
        return true;
    }
    false
}

fn ingest_agy_planner(s: &mut TailState, v: &Value, ts: i64) {
    let calls = jarr(v, "tool_calls");
    s.clear_bg_hints();
    if calls.is_empty() {
        s.telem.waiting_approval_tool = None;
        let st = jstr_or(v, "status");
        if matches!(st, "CANCELED" | "CANCELLED") {
            s.subs.clear();
            s.tasks.clear();
        }
        s.sync_async(ts, true, true, false);
        let has_rep =
            jstr_any(v, "content response text markdown").is_some_and(|x| !x.trim().is_empty());
        let pend = s.telem.async_subagents_pending || s.telem.async_tasks_pending;
        let fin =
            has_word("DONE COMPLETED ERROR CANCELED CANCELLED", st) || (st.is_empty() && has_rep);
        if pend || fin {
            s.telem.last_tool_name = None;
        }
        s.telem.last_event_is_done = !pend && fin;
        return;
    }
    s.telem.last_event_is_done = false;
    let mut ask = None;
    for c in calls {
        let Some(name) = jstr_ne(c, "name") else {
            continue;
        };
        s.telem.last_tool_name = Some(name.into());
        if is_ask_tool(name) {
            ask = Some(name.into());
        }
        let args = c.get("args");
        let aq = |k| args.and_then(|a| jstr_q(a, k));
        match name {
            "invoke_subagent" | "Task" | "Agent" => s.bump_sub(),
            "run_command" | "schedule" | "run_workflow" => {
                if let Some(a) = args.filter(|a| arg_is_true(a, "IsDaemon")) {
                    s.daemon_bg = s.daemon_bg.saturating_add(1);
                    for k in ["CommandLine", "toolSummary", "Prompt"] {
                        s.daemon_hints.extend(jstr_q(a, k).map(str::to_string));
                    }
                } else {
                    s.non_daemon_bg = s.non_daemon_bg.saturating_add(1);
                }
            }
            "manage_task" if aq("Action") == Some("kill") => {
                if let Some(tid) = aq("TaskId") {
                    let suf = format!("/{tid}");
                    s.tasks.retain(|k, _| k != tid && !k.ends_with(&suf));
                }
            }
            "manage_subagents" => match aq("Action").unwrap_or("") {
                "kill_all" => s.subs.clear(),
                "kill" => {
                    if let Some(a) = args {
                        if let Some(arr) = a.get("ConversationIds").and_then(Value::as_array) {
                            for id in arr.iter().filter_map(Value::as_str) {
                                s.subs.remove(id.trim_matches('"'));
                            }
                        } else if let Some(raw) = jstr(a, "ConversationIds") {
                            s.subs.retain(|id, _| !raw.contains(id.as_str()));
                        }
                    }
                }
                _ => {}
            },
            "send_message" => s.wake_sub(aq("Recipient"), ts),
            _ => {}
        }
    }
    s.telem.waiting_approval_tool = ask;
    s.sync_async(ts, true, true, true);
}

fn ingest_agy_generic(s: &mut TailState, v: &Value, ts: i64) {
    const P: &str = "Tool is running as a background task with task id:";
    const STOP: &str = "Command exited with code|Showing lines |Completed At:";
    let st = jstr_or(v, "status");
    let canceled = matches!(st, "CANCELED" | "CANCELLED");
    let aborted = canceled || st == "ERROR";
    if let Some(c) = jstr(v, "content") {
        if let Some((_, mut rest)) = c.split_once("Created the following subagent") {
            while let Some((_, after)) = rest.split_once("\"conversationId\"") {
                rest = after;
                let id = after
                    .trim_start()
                    .strip_prefix(':')
                    .and_then(|x| x.trim_start().strip_prefix('"'))
                    .and_then(|q| q.find('"').and_then(|e| trim_ne(&q[..e])));
                s.add_sub(id.map(str::to_string), ts);
            }
        }
        let ok_b = |b: u8| b.is_ascii_alphanumeric() || b"-_/.:".contains(&b);
        let ok_t =
            |t: &&str| t.len() >= 4 && t.bytes().any(|b| b.is_ascii_digit()) && t.bytes().all(ok_b);
        let tid = (!aborted)
            .then(|| {
                let it = c.lines().take(5).map(str::trim);
                let mut ls = it.take_while(|l| !any_pfx(l, STOP));
                ls.find_map(|l| l.strip_prefix(P)?.split_whitespace().next())
                    .filter(ok_t)
            })
            .flatten();
        if let Some(tid) = tid {
            let d = c
                .lines()
                .take(6)
                .find_map(|l| l.trim().strip_prefix("Task Description:"));
            let desc = d.unwrap_or("").trim();
            let hit = |h: &String| !h.is_empty() && (desc.contains(h.as_str()) || h.contains(desc));
            if s.daemon_bg > 0
                && (s.non_daemon_bg == 0 || (!desc.is_empty() && s.daemon_hints.iter().any(hit)))
            {
                s.daemon_bg = s.daemon_bg.saturating_sub(1);
            } else {
                s.non_daemon_bg = s.non_daemon_bg.saturating_sub(1);
                s.tasks.insert(tid.into(), ts);
            }
        }
    }
    if canceled {
        s.subs.clear();
        s.tasks.clear();
    }
    s.finish_step(ts, false, false);
    if canceled {
        s.telem.last_event_is_done = true;
    }
}

fn ingest_agy_sysmsg(s: &mut TailState, v: &Value, ts: i64) {
    const TERM: &str =
        "finished|completed|exited|failed|killed|terminated|stopped|canceled|cancelled|timed out";
    let ls = jstr_or(v, "content")
        .lines()
        .filter_map(|l| l.trim_start().strip_prefix("[Message] "));
    for l in ls {
        let Some((_, after)) = l.split_once(" sender=") else {
            continue;
        };
        let end = after.find(char::is_whitespace).unwrap_or(after.len());
        let sender = &after[..end];
        if sender.is_empty() {
            continue;
        }
        let rest = after[end..].split_once(" content=").map_or("", |x| x.1);
        let head = rest.to_ascii_lowercase();
        s.subs.remove(sender);
        if s.tasks.contains_key(sender) && (any_pat(&head, TERM) || !head.contains("still running"))
        {
            s.tasks.remove(sender);
        }
    }
    s.finish_step(ts, true, true);
}

fn ingest_codex_call(s: &mut TailState, pl: &Value, pt: &str, ts: i64) {
    let fb = match pt {
        "local_shell_call" | "exec_command_begin" => "shell",
        "patch_apply_begin" => "apply_patch",
        "web_search_call" | "web_search_begin" => "web_search",
        _ => "tool",
    };
    let inv = || jget2(pl, "invocation", "tool")?.as_str();
    let raw_n = jstr_ne(pl, "name tool_name")
        .or_else(inv)
        .filter(|x| !x.is_empty());
    let name = raw_n.unwrap_or(fb).to_string();
    let short = name.rsplit('.').next().unwrap_or(&name);
    let cid = jstr_t(pl, "call_id").map(str::to_string);
    let av = pl.get("arguments");
    let parsed = av.and_then(Value::as_str).and_then(jparse_str);
    let args = parsed.or_else(|| av.filter(|v| v.is_object()).cloned());
    let arg = |k| args.as_ref().and_then(|a| arg_id(a, k));
    match short {
        "spawn_agent" => s.track(cid, Some("__spawn__".into())),
        "wait" | "write_stdin" => {
            s.track(cid, arg("cell_id session_id").map(|t| format!("task:{t}")))
        }
        "wait_agent" => {
            if let Some(a) = args.as_ref() {
                let mut ids: Vec<_> = arg_id(a, "id agent_id").into_iter().collect();
                if let Some(arr) = a
                    .get("ids")
                    .or_else(|| a.get("agent_ids"))
                    .and_then(Value::as_array)
                {
                    ids.extend(
                        arr.iter()
                            .filter_map(|v| trim_ne(v.as_str()?).map(str::to_string)),
                    );
                }
                s.track(
                    cid,
                    (!ids.is_empty()).then(|| format!("wait:{}", ids.join(","))),
                );
            }
        }
        "close_agent" | "interrupt_agent" => s.rm_sub(arg("id agent_id").as_deref()),
        "followup_task" | "send_message" => s.wake_sub(arg("id agent_id recipient").as_deref(), ts),
        _ => {}
    }
    let spawn = has_word("spawn_agent Task Agent invoke_subagent", short);
    if spawn {
        s.bump_sub();
    }
    s.sync_async(ts, false, false, spawn);
    let t = &mut s.telem;
    t.last_event_is_done = false;
    t.waiting_approval_tool = is_ask_tool(short).then(|| name.clone());
    t.last_tool_name = Some(name);
}

fn ingest_codex_payload(s: &mut TailState, pl: &Value, top: &str, ts: i64) {
    const REASONING: &str = "reasoning agent_reasoning agent_reasoning_delta agent_reasoning_raw_content agent_reasoning_section_break agent_message";
    const CALL_BEGIN: &str = "function_call custom_tool_call local_shell_call web_search_call exec_command_begin mcp_tool_call_begin patch_apply_begin web_search_begin tool_call_begin";
    const CALL_END: &str = "function_call_output custom_tool_call_output exec_command_end mcp_tool_call_end patch_apply_end web_search_end tool_call_end";
    const BG_PFX: &str = "Script running with cell ID |Process running with session ID ";
    let pt = jstr_or(pl, "type");
    if top == "turn_context" && s.telem.prompt_count > 0 {
        (s.telem.last_event_is_done, s.telem.last_tool_name) = (false, None);
    }
    match pt {
        "task_started" | "turn_started" => {
            s.clear_turn();
            s.finish_step(ts, true, false);
        }
        "user_message" => {
            if let Some(m) = jstr(pl, "message") {
                codex_subagent_notif(&mut s.subs, m);
                s.record_prompt(m, ts, false);
            }
            s.telem.prompt_count += 1;
            s.finish_step(ts, true, true);
        }
        "message" => match jstr_or(pl, "role") {
            "user" => {
                let raw = pl
                    .get("content")
                    .and_then(|c| content_text(c, &["input_text", "text"], "\n", false));
                if let Some(raw) = raw {
                    if codex_subagent_notif(&mut s.subs, &raw) {
                        s.finish_step(ts, true, false);
                    } else if !is_codex_bootstrap(&raw) && s.record_prompt(&raw, ts, true) {
                        s.finish_step(ts, true, true);
                    }
                }
            }
            "assistant" if jstr(pl, "phase") == Some("commentary") => {
                s.telem.last_event_is_done = false
            }
            _ => {}
        },
        _ if has_word(REASONING, pt) => s.telem.last_event_is_done = false,
        _ if has_word(CALL_BEGIN, pt) => ingest_codex_call(s, pl, pt, ts),
        _ if has_word(CALL_END, pt) => {
            let out = pl.get("output").map(join_texts).unwrap_or_default();
            let cid = jstr_t(pl, "call_id");
            let bg = line_token_after(&out, 5, BG_PFX)
                .and_then(|x| trim_ne(x.trim_end_matches(['.', ',', ')'])));
            if let Some(bg) = bg {
                s.tasks.insert(bg.into(), ts);
                if let Some(c) = cid {
                    s.cx_targets.remove(c);
                }
            } else if let Some(tgt) = cid.and_then(|c| s.cx_targets.remove(c)) {
                if tgt == "__spawn__" {
                    s.add_sub(codex_spawned_id(&out), ts);
                } else if let Some(tid) = tgt.strip_prefix("task:") {
                    s.tasks.remove(tid);
                } else if let Some(aids) = tgt.strip_prefix("wait:") {
                    if !any_pat(&out.to_ascii_lowercase(), "\"timed_out\"|timed out") {
                        aids.split(',')
                            .filter(|x| !x.is_empty())
                            .for_each(|a| remove_sub(&mut s.subs, a));
                    }
                }
            }
            s.finish_step(ts, true, true);
        }
        "collab_agent_spawn_end" => {
            s.add_sub(
                arg_id(pl, "new_thread_id receiver_thread_id agent_id id"),
                ts,
            );
            s.telem.last_event_is_done = false;
            s.sync_async(ts, false, false, false);
        }
        "collab_agent_close_end" => {
            s.rm_sub(arg_id(pl, "receiver_thread_id agent_id id").as_deref());
            s.sync_async(ts, false, false, false);
        }
        "collab_agent_wait_end" => {
            if let Some(m) = pl.get("statuses").and_then(Value::as_object) {
                for (aid, v) in m {
                    if !any_pat(&v.to_string().to_ascii_lowercase(), "running|pending_init") {
                        remove_sub(&mut s.subs, aid);
                    }
                }
            }
            s.sync_async(ts, false, false, false);
        }
        "exec_approval_request" | "apply_patch_approval_request" | "request_user_input" => {
            s.telem.last_event_is_done = false;
            s.telem.waiting_approval_tool =
                Some(jstr_any(pl, "command tool_name").unwrap_or(pt).into());
        }
        "task_complete" | "turn_complete" | "turn_aborted" => {
            s.clear_turn();
            if pt == "turn_aborted" || pl.get("error").is_some_and(|v| !v.is_null()) {
                s.subs.clear();
            }
            s.finish_step(ts, true, false);
            s.telem.last_event_is_done = !s.telem.async_subagents_pending;
        }
        _ => {}
    }
    let t = &mut s.telem;
    if let Some(m) = jstr(pl, "model") {
        s.sticky_model = canonicalize_model_id(m);
        t.model = Some(s.sticky_model.clone());
    }
    let cw = jget2(pl, "info", "model_context_window").and_then(Value::as_u64);
    if let Some(cw) = cw.filter(|&w| w > 0) {
        t.context_window_capacity = cw;
        t.context_window_capacity_explicit = true;
    }
    if let Some(rl) = pl.get("rate_limits") {
        for (k, lbl, slot) in [
            ("primary", "5h", &mut t.quota_5h),
            ("secondary", "7d", &mut t.quota_7d),
        ] {
            let q = rl.get(k).and_then(|o| {
                let u = pct_u8(o.get("used_percent")?.as_f64()?);
                Some(simple_quota(
                    AgentKind::Codex,
                    lbl,
                    u,
                    o.get("resets_at").and_then(Value::as_i64),
                ))
            });
            put(slot, q);
        }
    }
}

fn ingest_line(s: &mut TailState, kind: AgentKind, raw: &[u8]) {
    let Some(v) = jparse_obj(raw) else { return };
    s.line_idx += 1;
    let ts_opt = extract_timestamp_us(&v).map(|u| u / 1_000_000);
    let ts = ts_opt.unwrap_or(s.telem.updated_at_epoch);
    s.telem.first_event_epoch = s.telem.first_event_epoch.or(ts_opt);
    put(
        &mut s.telem.title,
        jstr_t(&v, "customTitle").map(str::to_string),
    );
    let top = jstr_or(&v, "type");
    if top == "queue-operation" && jstr(&v, "content").is_some_and(|c| handle_claude_notif(s, c)) {
        s.sync_async(ts, true, true, false);
        if jstr(&v, "operation") == Some("enqueue") {
            s.telem.last_event_is_done = false;
        }
    }
    if matches!(top, "user" | "USER_INPUT") {
        let mc = jget2(&v, "message", "content");
        if kind == AgentKind::Agy {
            s.clear_bg_hints();
        } else {
            ingest_claude_result(s, &v, ts);
            if let Some(mc) = mc {
                visit_texts(mc, |t| {
                    handle_claude_notif(s, t);
                });
            }
        }
        s.finish_step(ts, true, true);
        let is_tool_res = v.get("toolUseResult").is_some()
            || mc.and_then(Value::as_array).is_some_and(|a| {
                !a.is_empty() && a.iter().all(|b| jstr(b, "type") == Some("tool_result"))
            });
        let first_txt = || {
            mc?.as_array()?
                .iter()
                .find_map(|b| (jstr(b, "type") == Some("text")).then(|| jstr(b, "text"))?)
        };
        let rp = jstr(&v, "content")
            .or_else(|| mc?.as_str())
            .or_else(first_txt);
        if !is_non_user_prompt(&v) && !is_tool_res && (kind == AgentKind::Agy || rp.is_some()) {
            s.telem.prompt_count += 1;
            if let Some(rp) = rp {
                s.record_prompt(rp, ts, false);
            }
        }
    }
    put(&mut s.telem.latest_assistant_reply, assistant_md(&v));
    if let Some(arr) = jget2(&v, "message", "content").and_then(Value::as_array) {
        let mut saw_tool = false;
        for b in arr {
            match jstr_or(b, "type") {
                "tool_use" => {
                    saw_tool = true;
                    let Some(name) = jstr(b, "name") else {
                        continue;
                    };
                    s.telem.last_tool_name = Some(name.into());
                    s.telem.waiting_approval_tool = is_ask_tool(name).then(|| name.into());
                    let inp = |k| b.get("input").and_then(|i| arg_id(i, k));
                    match name {
                        "Task" | "Agent" => s.bump_sub(),
                        "TaskStop" | "KillShell" | "KillBash" => {
                            if let Some(tid) = inp("task_id shell_id id") {
                                s.tasks.remove(&tid);
                                remove_sub(&mut s.subs, &tid);
                            }
                        }
                        "SendMessage" => {
                            let r = inp("to recipient agent_id");
                            s.wake_sub(r.as_deref().and_then(|x| x.split('@').next()), ts);
                        }
                        _ => {}
                    }
                }
                "tool_result" => s.telem.waiting_approval_tool = None,
                _ => {}
            }
        }
        if saw_tool {
            s.sync_async(ts, true, true, true);
        } else if jget2(&v, "message", "stop_reason").and_then(Value::as_str) == Some("end_turn") {
            s.finish_step(ts, true, true);
            s.telem.last_event_is_done =
                !s.telem.async_subagents_pending && !s.telem.async_tasks_pending;
        }
    }
    match top {
        "PLANNER_RESPONSE" => ingest_agy_planner(s, &v, ts),
        "GENERIC" if kind == AgentKind::Agy => ingest_agy_generic(s, &v, ts),
        "SYSTEM_MESSAGE" if kind == AgentKind::Agy => ingest_agy_sysmsg(s, &v, ts),
        "ERROR_MESSAGE" if kind == AgentKind::Agy => {
            s.finish_step(ts, true, true);
            s.telem.last_event_is_done =
                !s.telem.async_subagents_pending && !s.telem.async_tasks_pending;
        }
        _ => {}
    }
    if let Some(pl) = v.get("payload") {
        ingest_codex_payload(s, pl, top, ts);
    }
    if let Some((key, m, inp, outp, cr, cw, is_cx)) =
        parse_usage(&v, kind, &s.sticky_model, s.line_idx)
    {
        if !m.is_empty() {
            s.sticky_model = m.clone();
            s.telem.model = Some(m.clone());
        }
        if is_cx && !s.seen_cx.insert(key.clone()) {
            return;
        }
        let t = &mut s.telem;
        t.last_turn_context_tokens = inp + cr + cw;
        t.last_turn_cache_read = cr;
        t.last_turn_output_tokens = outp;
        let prev = s.events.get(&key).map_or(0, |e| e.0 + e.1 + e.2 + e.3);
        if inp + outp + cr + cw >= prev {
            s.events.insert(key, (inp, outp, cr, cw, m));
        }
    }
}

fn finalize_totals(s: &mut TailState, k: AgentKind) {
    let mut a = [0u64; 5];
    for (i, o, cr, cw, m) in s.events.values() {
        let c = PricingCatalog::global()
            .estimate_microusd(m, *i, *o, *cr, *cw)
            .0;
        for (x, v) in a.iter_mut().zip([*i, *o, *cr, *cw, c]) {
            *x += v;
        }
    }
    let t = &mut s.telem;
    [
        t.input_tokens,
        t.output_tokens,
        t.cache_read_tokens,
        t.cache_write_tokens,
        t.cost_microusd,
    ] = a;
    if t.context_window_capacity == 0 {
        let m = t.model.as_deref().unwrap_or(k.id());
        t.context_window_capacity = estimate_context_window_capacity(m, k);
    }
    let mut sub_ids: Vec<String> = s.known_subs.iter().cloned().collect();
    sub_ids.sort();
    t.subagent_session_ids = sub_ids;
    t.is_subagent_transcript = k == AgentKind::Agy && s.line_idx > 0 && t.prompt_count == 0;
}

pub fn parse_live_telemetry_from_file(
    kind: AgentKind,
    raw: &Path,
) -> Option<LiveTranscriptTelemetry> {
    let eff = prefer_agy_full(raw, kind);
    let path = eff.as_path();
    let slot = tail_slot(path, kind);
    let mut cache = slot.lock().ok()?;
    let (len, mtime_ns, id) = transcript_signature(path)?;
    let hit = cache
        .as_ref()
        .filter(|s| s.id == id && s.len == len && s.mtime_ns == mtime_ns);
    if let Some(st) = hit {
        return Some(st.telem.clone());
    }
    let mt = file_mtime_secs(path).unwrap_or_else(|| Local::now().timestamp());
    let inc = (!is_zst_path(path))
        .then(|| {
            cache
                .as_mut()
                .filter(|s| s.id == id && len > s.len && s.off > 0)
        })
        .flatten();
    if let Some(st) = inc {
        let mut f = fs::File::open(path).ok()?;
        f.seek(SeekFrom::Start(st.off)).ok()?;
        let mut pos = st.off;
        scan_jsonl(&mut BufReader::new(f), |b, n, nl, ov| {
            if !nl {
                return false;
            }
            pos = pos.saturating_add(n);
            if !ov {
                ingest_line(st, kind, b);
            }
            true
        });
        (st.off, st.len, st.mtime_ns, st.telem.updated_at_epoch) = (pos, len, mtime_ns, mt);
        finalize_totals(st, kind);
        return Some(st.telem.clone());
    }
    let nid = extract_native_session_id(path, kind);
    let telem = mk!(LiveTranscriptTelemetry => native_session_id: nid, agent_kind: Some(kind), updated_at_epoch: mt ; ..);
    let mut state = mk!(TailState => id, len, mtime_ns, telem ; ..);
    let off = stream_head_tail(
        path,
        len,
        (16 << 20, 256 << 10, 12 << 20, true),
        |ev| match ev {
            Some(b) => ingest_line(&mut state, kind, b),
            None => state.reset_in_flight(),
        },
    )?;
    state.off = off;
    finalize_totals(&mut state, kind);
    let res = state.telem.clone();
    *cache = Some(state);
    Some(res)
}
