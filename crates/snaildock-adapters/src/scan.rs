use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::fs;
use std::io::{BufRead, BufReader, Read, Result as IoResult, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};

use anyhow::Result;
use chrono::{Local, TimeZone};
use snaildock_domain::{canonicalize_model_id, AgentAccount, AgentKind, PricingCatalog};
use snaildock_storage::{
    sha256_bytes_hex, sha256_hex, SnailDockStorage, IndexedFileBundle, IndexedFileCheckpoint,
    IndexedPromptRecord, IndexedUsageEvent, KnownIndexedFileState, RecentNativeSessionRecord,
};
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use walkdir::WalkDir;

use crate::hooks::{agent_storage_root, expand_tilde};
use crate::{
    any_pat, any_pfx, between, evict_oldest, has_word, is_dir_entry, jarr, jbool, jget2,
    jparse_obj, jparse_str, jstr, jstr_any, jstr_ne, jstr_or, jstr_t, ju64, lock_or_recover,
    parse_ts_us, put, read_dir_entries, trim_ne,
};

const ANCHOR_BYTES: usize = 4096;
const MAX_LINE_BYTES: usize = 4 * 1024 * 1024;
type AgyMap = HashMap<String, AgySummaryMeta>;
type AgySummaries = Arc<AgyMap>;
type LineRes = IoResult<(u64, bool, bool)>;
pub(crate) type TimedPath = (i64, PathBuf);
pub(crate) type UsageTuple = (String, String, u64, u64, u64, u64, bool);

records! {
    pub DiscoveredNativeSession [Debug, Clone] {
        native_session_id, project_path, title, model: String; agent_kind: AgentKind;
        total_tokens, cost_microusd: u64; updated_at_epoch: i64;
    }
    pub SessionTouchedFiles [Debug, Clone, Default, PartialEq, Eq] {
        transcript_available, truncated_8mb: bool;
        structured_paths, shell_hint_paths: HashSet<String>;
    }
    pub HandoffFallbackContext [Debug, Clone, Default] {
        initial_goal_anchor, latest_assistant_reply: Option<String>; total_user_prompts: usize;
        recent_user_prompts: Vec<(usize, String)>; transcript_path: Option<PathBuf>;
    }
    pub PromptSearchLocator [Debug, Clone, PartialEq, Eq] {
        file_path: PathBuf; line_number: usize; byte_offset: u64; byte_len: u32;
    }
    pub PromptSearchEntry [Debug, Clone] {
        session_key, project_path, session_title, prompt_text: String; is_live: bool;
        agent_kind: AgentKind; timestamp: i64; turn_index: usize; locator: Option<PromptSearchLocator>;
    }
    local pub(crate) ScanRootSpec [Debug, Clone] {
        pub kind: AgentKind; pub storage_root, pub scan_dir: PathBuf;
        pub account_label, pub origin: String; pub max_depth: usize;
    }
    local pub(crate) AgySummaryMeta [Debug, Clone, Default] {
        pub title: Option<String>; pub project_path, pub origin: String;
    }
    local SummaryCache [Default] {
        sig: Vec<Option<(u64, i64, (u64, u64))>>; failures: u32;
        retry_at: Option<Instant>; last_good: AgySummaries;
    }
    local ReplyTailCache [Clone, Debug] {
        sig: (u64, u64, u64, i64); off: u64; c_cnt, cnt: usize; c_last, last: Option<String>;
    }
}

fn buf_r<R: Read>(r: R) -> BufReader<R> {
    BufReader::with_capacity(65_536, r)
}
fn byte_span(zst: bool, off: u64, n: u64) -> (u64, u32) {
    if zst {
        (0, 0)
    } else {
        (off, n.min(u32::MAX as u64) as u32)
    }
}
pub(crate) fn is_zst_path(p: &Path) -> bool {
    p.to_string_lossy().ends_with(".zst")
}
pub(crate) fn is_supported_tr(f: &str, k: AgentKind) -> bool {
    if k == AgentKind::Agy {
        matches!(f, "transcript.jsonl" | "transcript_full.jsonl")
    } else {
        f.ends_with(".jsonl") || f.ends_with(".jsonl.zst")
    }
}
fn agy_logs_tr(dir: &Path) -> Option<PathBuf> {
    let l = dir.join(".system_generated/logs");
    ["transcript_full.jsonl", "transcript.jsonl"]
        .into_iter()
        .map(|n| l.join(n))
        .find(|p| p.is_file())
}
pub(crate) fn prefer_agy_full(p: &Path, k: AgentKind) -> PathBuf {
    if k == AgentKind::Agy && p.file_name().is_some_and(|s| s == "transcript.jsonl") {
        let full = p.with_file_name("transcript_full.jsonl");
        if full.is_file() {
            return full;
        }
    }
    p.to_path_buf()
}
fn mtime_dur(m: &fs::Metadata) -> Option<Duration> {
    m.modified().ok()?.duration_since(UNIX_EPOCH).ok()
}
pub(crate) fn file_mtime_secs(p: &Path) -> Option<i64> {
    Some(mtime_dur(&fs::metadata(p).ok()?)?.as_secs() as i64)
}
fn file_sig(m: &fs::Metadata) -> (u64, u64, u64, i64) {
    let ns = mtime_dur(m).map_or(0, |d| d.as_nanos().min(i64::MAX as u128) as i64);
    #[cfg(unix)]
    let (dev, ino) = {
        use std::os::unix::fs::MetadataExt;
        (m.dev(), m.ino())
    };
    #[cfg(not(unix))]
    let (dev, ino) = (0, 0);
    (dev, ino, m.len(), ns)
}
pub(crate) fn transcript_signature(p: &Path) -> Option<(u64, i64, (u64, u64))> {
    let (dev, ino, len, ns) = file_sig(&fs::metadata(p).ok()?);
    Some((len, ns, (dev, ino)))
}
fn open_buf(p: &Path) -> Result<Box<dyn BufRead>> {
    let f = fs::File::open(p)?;
    Ok(if is_zst_path(p) {
        Box::new(buf_r(zstd::stream::read::Decoder::new(f)?))
    } else {
        Box::new(buf_r(f))
    })
}
fn read_line<R: BufRead + ?Sized>(r: &mut R, out: &mut Vec<u8>, cap: usize) -> LineRes {
    out.clear();
    let (mut tot, mut ov) = (0u64, false);
    loop {
        let av = r.fill_buf()?;
        if av.is_empty() {
            return Ok((tot, false, ov));
        }
        let pos = av.iter().position(|&b| b == b'\n');
        let (take, nl) = pos.map_or((av.len(), false), |p| (p + 1, true));
        if !ov && out.len() + take <= cap {
            out.extend_from_slice(&av[..take]);
        } else if !ov {
            out.clear();
            ov = true;
        }
        r.consume(take);
        tot += take as u64;
        if nl {
            return Ok((tot, true, ov));
        }
    }
}
pub(crate) fn scan_jsonl(r: &mut dyn BufRead, mut on: impl FnMut(&[u8], u64, bool, bool) -> bool) {
    let mut buf = Vec::with_capacity(4096);
    while let Ok((n, nl, ov)) = read_line(r, &mut buf, MAX_LINE_BYTES) {
        if n == 0 || !on(&buf, n, nl, ov) {
            break;
        }
    }
}
fn scan_path(p: &Path, on: impl FnMut(&[u8], u64, bool, bool) -> bool) -> bool {
    let Ok(mut r) = open_buf(p) else { return false };
    scan_jsonl(r.as_mut(), on);
    true
}
fn seek_after_nl(f: &mut fs::File, pos: u64) -> Option<u64> {
    f.seek(SeekFrom::Start(pos)).ok()?;
    let Ok((sk, true, _)) = read_line(&mut buf_r(f.by_ref()), &mut Vec::new(), 0) else {
        return None;
    };
    let off = (sk > 0).then(|| pos.saturating_add(sk))?;
    f.seek(SeekFrom::Start(off)).ok()?;
    Some(off)
}
pub(crate) fn stream_head_tail(
    p: &Path,
    len: u64,
    (full, head, tail, req_nl): (u64, u64, u64, bool),
    mut on: impl FnMut(Option<&[u8]>),
) -> Option<u64> {
    if is_zst_path(p) {
        return scan_path(p, |b, _, _, ov| {
            if !ov {
                on(Some(b));
            }
            true
        })
        .then_some(len);
    }
    let mut f = fs::File::open(p).ok()?;
    fn run(
        r: &mut dyn BufRead,
        mut pos: u64,
        lim: Option<u64>,
        rnl: bool,
        on: &mut impl FnMut(Option<&[u8]>),
    ) -> u64 {
        scan_jsonl(r, |b, n, nl, ov| {
            if !nl && rnl && (lim.is_some() || pos > 0) {
                return false;
            }
            pos = pos.saturating_add(n);
            if !ov {
                on(Some(b));
            }
            lim.is_none_or(|l| pos < l)
        });
        pos
    }
    if len <= full {
        return Some(run(&mut buf_r(f), 0, None, req_nl, &mut on));
    }
    let pos = run(&mut buf_r(&mut f), 0, Some(head), true, &mut on);
    on(None);
    let seek_pos = len.saturating_sub(tail).max(pos);
    let start = if seek_pos > pos {
        let Some(off) = seek_after_nl(&mut f, seek_pos) else {
            return Some(seek_pos);
        };
        off
    } else {
        f.seek(SeekFrom::Start(seek_pos)).ok()?;
        seek_pos
    };
    Some(run(&mut buf_r(f), start, None, req_nl, &mut on))
}

fn default_scan_roots(accounts: &[AgentAccount], extra_roots: &[String]) -> Vec<ScanRootSpec> {
    use AgentKind::*;
    const EXTRA: &[(&str, AgentKind)] = &[
        ("codex", Codex),
        ("antigravity", Agy),
        ("gemini", Agy),
        ("codebuddy", CodeBuddy),
        ("grok", Grok),
    ];
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    let mut specs: Vec<ScanRootSpec> = Vec::new();
    let fname = |p: &Path| p.file_name().map(|s| s.to_string_lossy().into_owned());
    let push = |specs: &mut Vec<ScanRootSpec>, k, root: PathBuf, lbl: String, orig: &str| {
        let subs: &[(&str, usize)] = match k {
            Claude => &[("projects", 4)],
            Codex => &[("sessions", 5), ("archived_sessions", 5)],
            Agy => &[("brain", 4)],
            CodeBuddy => &[("", 6)],
            Grok => &[("", 5)],
            Shell => &[],
        };
        for &(sub, max_depth) in subs {
            let scan_dir = if !sub.is_empty() {
                root.join(sub)
            } else {
                root.clone()
            };
            if !specs.iter().any(|s| s.scan_dir == scan_dir) {
                specs.push(mk!(ScanRootSpec => kind: k, storage_root: root.clone(), scan_dir, account_label: lbl.clone(), origin: orig.into(), max_depth));
            }
        }
    };
    for (k, rel, lbl, orig) in [
        (Claude, ".claude", ".claude", "cli"),
        (Codex, ".codex", ".codex", "cli"),
        (Agy, ".gemini/antigravity-cli", "antigravity-cli", "cli"),
        (Agy, ".gemini/antigravity", "antigravity", "desktop"),
        (CodeBuddy, ".codebuddy", ".codebuddy", "cli"),
        (Grok, ".grok", ".grok", "cli"),
    ] {
        push(&mut specs, k, home.join(rel), lbl.into(), orig);
    }
    let cd = home.join("Library/Application Support/Claude");
    specs.push(mk!(ScanRootSpec => kind: Claude, storage_root: cd.clone(), scan_dir: cd.join("claude-code-sessions"), account_label: "Claude Desktop".into(), origin: "desktop".into(), max_depth: 5));
    for acc in accounts {
        let r = expand_tilde(&acc.config_dir);
        let a = trim_ne(&acc.label).map(str::to_string);
        let lbl = a.or_else(|| fname(&r)).unwrap_or_else(|| acc.id.clone());
        push(&mut specs, acc.agent_kind, r, lbl, "cli");
    }
    for extra in extra_roots {
        let r = expand_tilde(extra);
        if !r.is_dir() || specs.iter().any(|sp| sp.scan_dir == r) {
            continue;
        }
        let s = r.to_string_lossy().to_ascii_lowercase();
        let kind = EXTRA
            .iter()
            .find(|&&(p, _)| s.contains(p))
            .map_or(Claude, |x| x.1);
        let lbl = fname(&r).unwrap_or_else(|| "custom".into());
        specs.push(mk!(ScanRootSpec => kind, storage_root: r.clone(), scan_dir: r, account_label: lbl, origin: "cli".into(), max_depth: 5));
    }
    specs
}
pub fn scan_and_sync_usage_index(
    storage: &SnailDockStorage,
    accounts: &[AgentAccount],
    extra_roots: &[String],
) -> usize {
    scan_specs_into_storage(storage, &default_scan_roots(accounts, extra_roots))
}
pub(crate) fn scan_specs_into_storage(storage: &SnailDockStorage, specs: &[ScanRootSpec]) -> usize {
    let known = storage.known_indexed_file_states();
    let mut agy_c: HashMap<PathBuf, AgySummaries> = HashMap::new();
    let (mut seen_p, mut seen_i) = (HashSet::new(), HashSet::new());
    let (mut total, mut batch) = (0usize, Vec::with_capacity(64));
    for sp in specs.iter().filter(|s| s.scan_dir.is_dir()) {
        if sp.kind == AgentKind::Agy {
            agy_c
                .entry(sp.storage_root.clone())
                .or_insert_with(|| load_agy_summaries(&sp.storage_root, &sp.origin));
        }
        let mut cands: Vec<_> = walk_tr(&sp.scan_dir, sp.kind, sp.max_depth)
            .into_iter()
            .filter_map(|p| {
                let sig = file_sig(&fs::metadata(&p).ok()?);
                (sig.2 > 0 && sig.2 <= 256 << 20).then_some((p, sig))
            })
            .collect();
        cands.sort_unstable_by_key(|a| std::cmp::Reverse(a.1 .3));
        for (raw, sig) in cands.into_iter().take(1500) {
            let (dev, ino, sz, ns) = sig;
            if !seen_i.insert((dev, ino)) {
                continue;
            }
            let path = fs::canonicalize(&raw).unwrap_or(raw);
            if !seen_p.insert(path.clone()) {
                continue;
            }
            let prev = known.get(path.to_string_lossy().as_ref());
            let same = prev.is_some_and(|p| {
                (p.file_dev, p.file_ino, p.file_size, p.file_mtime_ns)
                    == (Some(dev), Some(ino), sz, ns)
            });
            if same {
                continue;
            }
            let agy = agy_c.get(&sp.storage_root).map(Arc::as_ref);
            if let Some(b) = parse_incremental(sp, &path, sig, prev, agy) {
                batch.push(b);
                if batch.len() >= 64 {
                    total += storage.ingest_indexed_files(&batch).unwrap_or(0);
                    batch.clear();
                }
            }
        }
    }
    if !batch.is_empty() {
        total += storage.ingest_indexed_files(&batch).unwrap_or(0);
    }
    total
}

fn sqlite_immutable_uri(db: &Path) -> String {
    #[cfg(unix)]
    let raw = std::os::unix::ffi::OsStrExt::as_bytes(db.as_os_str());
    #[cfg(not(unix))]
    let raw = db.to_string_lossy().into_bytes();
    let mut uri = String::from("file:");
    for b in raw.iter().copied() {
        if b.is_ascii_alphanumeric() || b"-_.~/".contains(&b) {
            uri.push(b as char);
        } else {
            let _ = write!(&mut uri, "%{b:02X}");
        }
    }
    uri + "?immutable=1"
}
fn query_agy(c: &Connection, def: &str, st: &mut &'static str) -> rusqlite::Result<AgyMap> {
    *st = "prepare";
    let mut stmt = c.prepare(
        "SELECT conversation_id, title, workspace_uris, source FROM conversation_summaries",
    )?;
    *st = "query";
    let mut rows = stmt.query([])?;
    let mut map = HashMap::new();
    *st = "row";
    while let Some(r) = rows.next()? {
        let (cid, title, uris, src): (String, Option<String>, Option<String>, Option<String>) =
            (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?);
        let orig = match src.as_deref().unwrap_or("").to_ascii_lowercase().as_str() {
            "desktop" | "app" => "desktop",
            "editor" => "editor",
            _ => def,
        };
        let proj = uris
            .as_deref()
            .and_then(first_workspace_uri)
            .unwrap_or_default();
        map.insert(cid, mk!(AgySummaryMeta => title: title.filter(|t| !t.trim().is_empty()), project_path: proj, origin: orig.into()));
    }
    Ok(map)
}
pub(crate) fn load_agy_summaries(root: &Path, def_orig: &str) -> AgySummaries {
    let m = static_map!((PathBuf, String) => Arc<Mutex<SummaryCache>>);
    let slot = lock_or_recover(m)
        .entry((root.to_owned(), def_orig.to_owned()))
        .or_default()
        .clone();
    let mut cache = lock_or_recover(&slot);
    let dbp = |s| root.join(format!("conversation_summaries.db{s}"));
    let sig: Vec<_> = ["", "-wal", "-shm", "-journal"]
        .map(|s| transcript_signature(&dbp(s)))
        .into();
    if sig[0].is_none() {
        cache.sig.clear();
        return cache.last_good.clone();
    }
    if cache.sig == sig {
        if cache.retry_at.is_none_or(|d| Instant::now() < d) {
            return cache.last_good.clone();
        }
    } else {
        cache.failures = 0;
    }
    let (has_wal, has_j) = (sig[1].is_some(), sig[3].is_some());
    cache.sig = sig;
    let (db, mut st) = (dbp(""), "open");
    let ro = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let run = |imm: bool, st: &mut &'static str| -> rusqlite::Result<_> {
        let c = if imm {
            *st = "open_immutable";
            Connection::open_with_flags(sqlite_immutable_uri(&db), ro | OpenFlags::SQLITE_OPEN_URI)?
        } else {
            let c = Connection::open_with_flags(&db, ro)?;
            c.busy_timeout(Duration::from_millis(150))?;
            c
        };
        query_agy(&c, def_orig, st)
    };
    let read = if !has_wal && !has_j {
        run(true, &mut st)
    } else {
        let can_imm = |e: &rusqlite::Error| {
            e.sqlite_error()
                .is_some_and(|s| s.code == rusqlite::ErrorCode::CannotOpen)
                && fs::metadata(dbp("-wal")).map_or(true, |m| m.len() == 0)
                && !dbp("-journal").exists()
        };
        match run(false, &mut st) {
            Err(e) if can_imm(&e) => run(true, &mut st),
            other => other,
        }
    };
    match read {
        Ok(m) => (cache.last_good, cache.failures, cache.retry_at) = (Arc::new(m), 0, None),
        Err(e) => {
            cache.failures = (cache.failures + 1).min(8);
            let d = 1u64 << cache.failures;
            cache.retry_at = Some(Instant::now() + Duration::from_secs(d));
            eprintln!(
                "Agy summaries stage={st} sqlite={:?} retry={d}s",
                e.sqlite_error().map(|s| s.extended_code)
            );
        }
    }
    cache.last_good.clone()
}

fn file_url_to_path(u: &str) -> Option<String> {
    let url = url::Url::parse(u).ok().filter(|x| x.scheme() == "file")?;
    Some(url.to_file_path().ok()?.to_string_lossy().into_owned())
}
pub(crate) fn first_workspace_uri(raw: &str) -> Option<String> {
    let strip =
        |u: &str| file_url_to_path(u).or_else(|| u.strip_prefix("file://").map(str::to_string));
    if let Ok(arr) = serde_json::from_str::<Vec<String>>(raw) {
        if let Some(p) = arr.iter().find_map(|s| strip(s)) {
            return Some(p);
        }
    }
    raw.split([',', '\n', '"', '[', ']'])
        .map(str::trim)
        .find_map(|t| {
            if t.starts_with("file://") {
                strip(t)
            } else {
                t.starts_with('/').then(|| t.into())
            }
        })
}
fn agy_brain_tr(brain: &Path) -> Vec<PathBuf> {
    read_dir_entries(brain)
        .filter_map(|e| {
            let p = e.path();
            is_dir_entry(&e, &p).then(|| agy_logs_tr(&p)).flatten()
        })
        .collect()
}
fn push_dir_tr(dir: &Path, k: AgentKind, req_f: bool, strict: bool, out: &mut Vec<PathBuf>) {
    for e in read_dir_entries(dir) {
        let p = e.path();
        let ok = if strict {
            p.extension().is_some_and(|x| x == "jsonl")
        } else {
            (!req_f || p.is_file()) && is_supported_tr(&e.file_name().to_string_lossy(), k)
        };
        if ok {
            out.push(p);
        }
    }
}
fn walk_tr(dir: &Path, k: AgentKind, depth: usize) -> Vec<PathBuf> {
    let mut out = Vec::new();
    collect_transcripts(dir, k, depth, &mut out);
    out
}
pub(crate) fn collect_transcripts(dir: &Path, k: AgentKind, depth: usize, out: &mut Vec<PathBuf>) {
    if depth == 0 || !dir.is_dir() {
        return;
    }
    if k == AgentKind::Agy {
        out.extend(agy_brain_tr(dir));
        push_dir_tr(dir, k, true, false, out);
        return;
    }
    let keep = |e: &walkdir::DirEntry| {
        e.depth() == 0
            || !e.file_type().is_dir()
            || !matches!(
                e.file_name().to_str(),
                Some("node_modules" | "trash" | "cache")
            )
    };
    let wd = WalkDir::new(dir).follow_links(true).max_depth(depth);
    for e in wd.into_iter().filter_entry(keep).flatten() {
        let f = e.file_name().to_string_lossy();
        if e.depth() > 0 && e.file_type().is_file() && is_supported_tr(&f, k) {
            out.push(e.into_path());
        }
    }
}
pub(crate) fn codex_rollouts_rev(sd: &Path, d: Option<usize>, n: Option<usize>) -> Vec<PathBuf> {
    fn walk(dir: &Path, d: usize, caps: (usize, usize), dn: &mut usize, out: &mut Vec<PathBuf>) {
        let mut ents: Vec<_> = read_dir_entries(dir).collect();
        ents.sort_by_key(|a| std::cmp::Reverse(a.file_name()));
        let (mut subs, mut files) = (Vec::new(), Vec::new());
        for e in ents {
            let p = e.path();
            if is_dir_entry(&e, &p) {
                subs.push(p);
            } else if is_supported_tr(&e.file_name().to_string_lossy(), AgentKind::Codex) {
                files.push(p);
            }
        }
        if d == 3 && !files.is_empty() {
            *dn += 1;
        }
        out.extend(files.into_iter().take(caps.1.saturating_sub(out.len())));
        if d < 3 {
            for sub in subs {
                if out.len() >= caps.1 || *dn >= caps.0 {
                    return;
                }
                walk(&sub, d + 1, caps, dn, out);
            }
        }
    }
    let mut out = Vec::new();
    if sd.is_dir() {
        let caps = (d.unwrap_or(usize::MAX), n.unwrap_or(usize::MAX));
        walk(sd, 0, caps, &mut 0, &mut out);
    }
    out
}
fn mtime_desc(files: Vec<PathBuf>, min_mt: i64) -> Vec<TimedPath> {
    let mut out: Vec<_> = files
        .into_iter()
        .filter_map(|p| file_mtime_secs(&p).filter(|&t| t >= min_mt).map(|t| (t, p)))
        .collect();
    out.sort_by_key(|(t, _)| Reverse(*t));
    out
}
pub(crate) fn codex_recent(
    sd: &Path,
    d: Option<usize>,
    n: Option<usize>,
    mt: i64,
) -> Vec<TimedPath> {
    let mut files = codex_rollouts_rev(sd, d, n);
    if files.is_empty() {
        collect_transcripts(sd, AgentKind::Codex, 5, &mut files);
    }
    mtime_desc(files, mt)
}
pub(crate) fn encode_claude_slug(p: &str) -> String {
    p.replace(['/', '.'], "-")
}
pub(crate) fn claude_proj_dirs(root: &Path, proj: &str) -> Vec<PathBuf> {
    let Some(t) = trim_ne(proj) else {
        return Vec::new();
    };
    let direct = root.join(encode_claude_slug(t));
    if direct.is_dir() {
        return vec![direct];
    }
    read_dir_entries(root)
        .filter_map(|e| {
            let p = e.path();
            (is_dir_entry(&e, &p)
                && decode_claude_project_slug(&e.file_name().to_string_lossy()) == t)
                .then_some(p)
        })
        .collect()
}
pub fn decode_claude_project_slug(slug: &str) -> String {
    let Some(raw) = slug.strip_prefix('-') else {
        return slug.into();
    };
    let parts: Vec<&str> = raw.split('-').collect();
    let (mut cur, mut i) = (PathBuf::from("/"), 0usize);
    while i < parts.len() {
        let hidden = parts[i].is_empty();
        if hidden {
            i += 1;
            if i >= parts.len() {
                break;
            }
        }
        let mk = |s: String| if hidden { format!(".{s}") } else { s };
        let (seg, next) = (1..=(parts.len() - i).min(6))
            .rev()
            .find_map(|sp| {
                let seg = mk(parts[i..i + sp].join("-"));
                cur.join(&seg).exists().then_some((seg, i + sp))
            })
            .unwrap_or_else(|| (mk(parts[i].into()), i + 1));
        cur.push(seg);
        i = next;
    }
    cur.to_string_lossy().into_owned()
}
pub fn extract_native_session_id(path: &Path, kind: AgentKind) -> String {
    if kind == AgentKind::Agy {
        if let Some(id) = path.ancestors().nth(3).and_then(Path::file_name) {
            return id.to_string_lossy().into_owned();
        }
    }
    let fname = path
        .file_name()
        .map_or_else(|| "session".into(), |s| s.to_string_lossy().into_owned());
    let s = fname
        .strip_suffix(".jsonl.zst")
        .or_else(|| fname.strip_suffix(".jsonl"));
    let stem = s.unwrap_or(&fname);
    if kind == AgentKind::Codex && stem.len() > 36 {
        let idx = stem.len() - 36;
        if stem.is_char_boundary(idx) {
            let tail = &stem[idx..];
            if tail.bytes().filter(|&b| b == b'-').count() == 4 {
                return tail.into();
            }
        }
    }
    stem.into()
}

fn user_req_inner(raw: &str) -> &str {
    raw.split_once("<USER_REQUEST>").map_or(raw, |(_, r)| {
        r.split("</USER_REQUEST>").next().unwrap_or("")
    })
}
fn strip_xml(raw: &str) -> String {
    const TAGS: &str = "system-reminder local-command-caveat local-command-stdout local-command-stderr command-name command-message command-args environment_context instructions user_instructions ide_opened_file";
    let mut s = user_req_inner(raw).to_string();
    for tag in TAGS.split(' ') {
        let (open, close) = (format!("<{tag}"), format!("</{tag}>"));
        while let Some(st) = s.find(&open) {
            let Some(rel) = s[st..].find(&close) else {
                break;
            };
            s.replace_range(st..st + rel + close.len(), " ");
        }
    }
    s
}
fn clean_line(line: &str) -> Option<String> {
    let t = trim_ne(line).filter(|s| !s.starts_with('<'))?;
    let mut s = t.replace("^[[", "[").replace("\x1b[", "[");
    for f in ["[A", "[B", "[C", "[D", "[H", "[F", "[200~", "[201~"] {
        s = s.replace(f, "");
    }
    trim_ne(&s)
        .filter(|s| !(s.len() <= 4 && (s.starts_with('[') || s.contains('\x1b'))))
        .map(str::to_string)
}
pub fn sanitize_prompt_for_search_snippet(raw: &str, max: usize) -> Option<String> {
    if max == 0 {
        return None;
    }
    let (mut out, mut n) = (String::new(), 0usize);
    'o: for s in strip_xml(raw).lines().filter_map(clean_line) {
        if n >= max {
            break;
        }
        if !out.is_empty() && !out.ends_with(' ') {
            out.push(' ');
            n += 1;
        }
        for ch in s.chars().filter(|c| !c.is_control()) {
            if n >= max {
                break 'o;
            }
            if n > 0 && out.ends_with(' ') && ch.is_whitespace() {
                continue;
            }
            out.push(if ch.is_whitespace() { ' ' } else { ch });
            n += 1;
        }
    }
    trim_ne(&out).map(str::to_string)
}
pub fn sanitize_prompt_as_title(raw: &str) -> Option<String> {
    strip_xml(raw).lines().filter_map(clean_line).find_map(|s| {
        let c: String = s.chars().filter(|c| !c.is_control()).take(44).collect();
        trim_ne(&c).map(str::to_string)
    })
}
pub(crate) fn is_non_user_prompt(v: &Value) -> bool {
    let agy_sys = || {
        jstr(v, "source").is_some_and(|s| !s.is_empty() && s != "USER_EXPLICIT")
            || jstr(v, "content").is_some_and(|c| {
                let t = c.trim_start();
                (t.starts_with("<CONTEXT_SUMMARY>")
                    || t.starts_with("<SYSTEM_MESSAGE>")
                    || t.starts_with("The following is a <SYSTEM_MESSAGE>"))
                    && !c.contains("<USER_REQUEST>")
            })
    };
    jbool(v, "isMeta")
        || jbool(v, "isSidechain")
        || v.get("toolUseResult").is_some_and(|x| !x.is_null())
        || (jstr(v, "type") == Some("USER_INPUT") && agy_sys())
}
pub(crate) fn is_codex_bootstrap(raw: &str) -> bool {
    const P: &str = "<environment_context>|<permissions|<INSTRUCTIONS>|<user_instructions>|<collaboration_mode>|<skills_instructions>|# AGENTS.md";
    any_pfx(raw.trim_start(), P)
}
fn is_distill_prompt(text: &str) -> bool {
    const M: &str = "直接用极简 Markdown 输出 3 段阶段交接摘要|直接将当前会话压缩提炼为极简 Markdown 阶段交接摘要|直接将当前会话上下文压缩提炼为极简 Markdown 摘要|Reply directly with a concise 3-section phase handoff summary in Markdown|Compress and distill this session into a concise 3-section Markdown phase handoff summary|Compress and distill this session's context into a concise 3-section Markdown summary";
    any_pat(text.trim(), M)
}
fn clean_user_req(raw: &str) -> String {
    let t = raw.trim();
    if let Some(inner) = between(t, "<USER_REQUEST>", "</USER_REQUEST>") {
        return inner.trim().into();
    }
    let c = t
        .find("<ADDITIONAL_METADATA>")
        .or_else(|| t.find("<SYSTEM_MESSAGE>"));
    t[..c.unwrap_or(t.len())].trim().into()
}
pub(crate) fn content_text(c: &Value, types: &[&str], sep: &str, trim: bool) -> Option<String> {
    if let Some(s) = c.as_str() {
        let s = if trim { s.trim() } else { s };
        return (!trim || !s.is_empty()).then(|| s.into());
    }
    let parts: Vec<&str> = c
        .as_array()?
        .iter()
        .filter_map(|b| {
            let s = jstr(b, "type")
                .filter(|t| types.contains(t))
                .and_then(|_| jstr(b, "text"))?;
            let s = if trim { s.trim() } else { s };
            (!trim || !s.is_empty()).then_some(s)
        })
        .collect();
    (!parts.is_empty()).then(|| parts.join(sep))
}
pub(crate) fn user_prompt(v: &Value) -> Option<String> {
    match jstr_or(v, "type") {
        "USER_INPUT" => jstr(v, "content").map(clean_user_req),
        "user" => jget2(v, "message", "content")
            .and_then(|c| content_text(c, &["text"], "\n", false))
            .map(|s| clean_user_req(&s))
            .or_else(|| jstr(v, "content").map(clean_user_req)),
        _ => {
            let p = v.get("payload")?;
            match jstr_or(p, "type") {
                "user_message" => jstr(p, "message").map(clean_user_req),
                "message" if jstr(p, "role") == Some("user") => {
                    content_text(p.get("content")?, &["input_text", "text"], "\n", false)
                        .map(|s| clean_user_req(&s))
                }
                _ => None,
            }
        }
    }
}
fn clean_prompt(v: &Value) -> Option<String> {
    let p = (!is_non_user_prompt(v)).then(|| user_prompt(v))??;
    (!is_codex_bootstrap(&p) && !is_distill_prompt(&p)).then_some(p)
}
pub(crate) fn assistant_md(v: &Value) -> Option<String> {
    let min12 = |s: &str| trim_ne(s).filter(|t| t.len() >= 12).map(str::to_string);
    let ev = jstr_or(v, "type");
    let from_c = |o: &Value, ts| {
        o.get("content")
            .and_then(|c| content_text(c, ts, "\n\n", true))
            .filter(|s| s.len() >= 12)
    };
    (ev == "assistant")
        .then(|| v.get("message").and_then(|m| from_c(m, &["text"])))
        .flatten()
        .or_else(|| {
            let p = v.get("payload")?;
            match jstr_or(p, "type") {
                "agent_message" => jstr(p, "message").and_then(min12),
                "message" if jstr(p, "role") == Some("assistant") => {
                    from_c(p, &["output_text", "text"])
                }
                _ => None,
            }
        })
        .or_else(|| {
            (ev == "PLANNER_RESPONSE" && jarr(v, "tool_calls").is_empty())
                .then(|| jstr_any(v, "response content text markdown").and_then(min12))
                .flatten()
        })
}
pub(crate) fn extract_timestamp_us(v: &Value) -> Option<i64> {
    "timestamp created_at time startedAt updatedAt"
        .split(' ')
        .find_map(|k| v.get(k).and_then(parse_ts_us))
}
pub(crate) fn infer_agy_project(v: &Value) -> Option<String> {
    jarr(v, "tool_calls")
        .iter()
        .filter_map(|c| c.get("args"))
        .find_map(|a| {
            ["Path", "DirectoryPath", "SearchPath"]
                .into_iter()
                .filter_map(|k| jstr(a, k))
                .find_map(|raw| {
                    let c = raw.trim_matches('"');
                    let cp: Vec<_> = c.split('/').collect();
                    (c.starts_with("/Users/") && !c.contains("/.gemini/") && cp.len() >= 5)
                        .then(|| format!("/{}/{}/{}/{}", cp[1], cp[2], cp[3], cp[4]))
                })
        })
}
pub(crate) fn parse_usage(v: &Value, k: AgentKind, st: &str, li: usize) -> Option<UsageTuple> {
    const CR_K: &str = "cache_read_input_tokens cache_read_tokens cached_input_tokens";
    const CW_K: &str = "cache_creation_input_tokens cache_write_tokens cacheCreationTokens";
    let fb = |def: &'static str| if !st.is_empty() { st } else { def };
    let lk = || format!("line:{li}");
    let quad = |u, key, m: String| {
        let i = ju64(u, "input_tokens prompt_tokens inputTokens");
        let o = ju64(u, "output_tokens completion_tokens outputTokens");
        Some((key, m, i, o, ju64(u, CR_K), ju64(u, CW_K), false))
    };
    if v.get("input_tokens").is_some() || v.get("output_tokens").is_some() {
        let m = jstr_ne(v, "model").unwrap_or_else(|| fb(k.id()));
        let stp = v.get("step_index").and_then(Value::as_u64);
        return quad(
            v,
            stp.map_or_else(lk, |s| format!("step:{s}")),
            canonicalize_model_id(m),
        );
    }
    if let Some(u) = jget2(v, "message", "usage") {
        let msg = &v["message"];
        let m = jstr_ne(msg, "model")
            .filter(|&s| s != "<synthetic>")
            .unwrap_or_else(|| fb(k.id()));
        let req = || jstr_any(v, "requestId request_id").map(|r| format!("req:{r}"));
        let key = jstr(msg, "id")
            .map(|i| format!("msg:{i}"))
            .or_else(req)
            .unwrap_or_else(lk);
        return quad(u, key, m.into());
    }
    if let Some(u) = jget2(v, "payload", "info").and_then(|i| i.get("last_token_usage")) {
        let p = &v["payload"];
        let m = jstr_ne(p, "model")
            .or_else(|| jstr_ne(v, "model"))
            .unwrap_or_else(|| fb("gpt-5.3-codex"));
        let (ri, o) = (ju64(u, "input_tokens"), ju64(u, "output_tokens"));
        let cr = ju64(u, "cached_input_tokens cache_read_tokens");
        let cnt = jget2(p, "info", "total_token_usage").map_or(0, |t| ju64(t, "total_tokens"));
        let key = if cnt > 0 {
            format!("counter:{cnt}")
        } else {
            lk()
        };
        return Some((key, m.into(), ri.saturating_sub(cr), o, cr, 0, cnt > 0));
    }
    let u = v.get("usage").or_else(|| v.get("tokens"))?;
    if !u.is_object() {
        return None;
    }
    let m = jstr_ne(v, "model primaryModelId").unwrap_or_else(|| fb(k.id()));
    quad(u, lk(), m.into())
}

fn set_s(dst: &mut String, src: Option<&str>) {
    if let Some(s) = src.filter(|s| !s.is_empty()) {
        *dst = s.into();
    }
}
fn fill_empty(dst: &mut String, src: &str) {
    if dst.is_empty() && !src.is_empty() {
        *dst = src.into();
    }
}

fn parse_incremental(
    sp: &ScanRootSpec,
    path: &Path,
    (dev, ino, sz, ns): (u64, u64, u64, i64),
    prev: Option<&KnownIndexedFileState>,
    agy: Option<&AgyMap>,
) -> Option<IndexedFileBundle> {
    const META_P: &str = "\"cwd\"|\"originCwd\"|\"customTitle\"|\"turn_context\"|\"session_meta\"";
    let (k, zst) = (sp.kind, is_zst_path(path));
    let loc = path.to_string_lossy().into_owned();
    let (mut hb, mut app, mut off0, mut cp) =
        (Vec::new(), false, 0u64, IndexedFileCheckpoint::default());
    let (mut rdr, fmt): (Box<dyn BufRead>, &'static str) = if zst {
        (open_buf(path).ok()?, "jsonl_zst")
    } else {
        let mut f = fs::File::open(path).ok()?;
        hb.reserve(ANCHOR_BYTES);
        let _ = f.by_ref().take(ANCHOR_BYTES as u64).read_to_end(&mut hb);
        let can_app = prev.filter(|p| {
            let al = (p.byte_offset as usize).min(ANCHOR_BYTES);
            (p.file_dev, p.file_ino) == (Some(dev), Some(ino))
                && p.byte_offset > 0
                && sz >= p.byte_offset
                && hb.len() >= al
                && p.anchor_sha256.as_deref() == Some(sha256_bytes_hex(&hb[..al]).as_str())
        });
        if let Some(p) = can_app {
            f.seek(SeekFrom::Start(p.byte_offset)).ok()?;
            (app, off0, cp) = (true, p.byte_offset, p.checkpoint.clone());
        } else {
            f.seek(SeekFrom::Start(0)).ok()?;
        }
        (Box::new(buf_r(f)), "jsonl")
    };
    let fb_ts = if ns > 0 {
        ns / 1000
    } else {
        Local::now().timestamp_micros()
    };
    let def_nid = extract_native_session_id(path, k);
    let mut def_pr = String::new();
    if k == AgentKind::Claude {
        if let Some(n) = path.parent().and_then(Path::file_name) {
            def_pr = decode_claude_project_slug(&n.to_string_lossy());
        }
    }
    fill_empty(&mut cp.native_session_id, &def_nid);
    fill_empty(&mut cp.origin, &sp.origin);
    fill_empty(&mut cp.project_path, &def_pr);
    (cp.confirmed, cp.rejected) = (true, false);
    let mut model = cp.model.take().unwrap_or_default();
    if k == AgentKind::Agy {
        if let Some(m) = agy.and_then(|s| s.get(&cp.native_session_id)) {
            put(&mut cp.title, m.title.clone());
            set_s(&mut cp.project_path, Some(&m.project_path));
            set_s(&mut cp.origin, Some(&m.origin));
        }
    }
    let mut ev_map: BTreeMap<String, IndexedUsageEvent> = BTreeMap::new();
    let mut seen_cx = HashSet::new();
    if cp.last_codex_total > 0 {
        seen_cx.insert(format!("counter:{}", cp.last_codex_total));
    }
    let (mut prompts, mut consumed) = (Vec::new(), off0);
    scan_jsonl(rdr.as_mut(), |buf, raw_n, has_nl, ov| {
        let (loff, mut pre) = (consumed, None);
        if !zst && !has_nl {
            let tb = buf.trim_ascii();
            if ov || !tb.starts_with(b"{") {
                return false;
            }
            let Ok(v) = serde_json::from_slice::<Value>(tb) else {
                return false;
            };
            pre = Some(v);
        }
        consumed = consumed.saturating_add(raw_n);
        cp.line_count += 1;
        let li = cp.line_count as usize;
        if ov {
            return true;
        }
        let line = String::from_utf8_lossy(buf);
        let t = line.trim();
        let hu = any_pat(t, "tokens|usage");
        let hp = any_pat(t, "USER_INPUT|\"user_message\"|\"user\"");
        if !t.starts_with('{') || !(hu || hp || any_pat(t, META_P)) {
            return true;
        }
        let Some(v) = pre.or_else(|| jparse_str(t)) else {
            return true;
        };
        let ts_us = extract_timestamp_us(&v).unwrap_or(fb_ts);
        cp.native_created_at_us.get_or_insert(ts_us);
        set_s(&mut cp.project_path, jstr_ne(&v, "cwd originCwd"));
        put(&mut cp.title, jstr_t(&v, "customTitle").map(str::to_string));
        if k != AgentKind::Agy && !jbool(&v, "isSidechain") {
            set_s(
                &mut cp.native_session_id,
                jstr_ne(&v, "sessionId cliSessionId"),
            );
        }
        if let Some(pl) = v.get("payload") {
            set_s(&mut cp.project_path, jstr_ne(pl, "cwd"));
            set_s(&mut model, jstr_ne(pl, "model"));
            if jstr(&v, "type") == Some("session_meta") {
                set_s(&mut cp.native_session_id, jstr_ne(pl, "id"));
            }
        }
        if k == AgentKind::Agy
            && cp.title.is_none()
            && jstr(&v, "type") == Some("USER_INPUT")
            && !is_non_user_prompt(&v)
        {
            let first =
                jstr(&v, "content").and_then(|c| user_req_inner(c).lines().find_map(trim_ne));
            cp.title = first.map(|l| l.chars().take(48).collect());
        }
        if let Some(rp) = hp.then(|| clean_prompt(&v)).flatten() {
            if cp.title.is_none() {
                cp.title = sanitize_prompt_as_title(&rp);
            }
            let snip = sanitize_prompt_for_search_snippet(&rp, 320);
            if let Some(snip) =
                snip.filter(|s| cp.last_prompt_snippet.as_deref() != Some(s.as_str()))
            {
                let (seq, (bo, bl)) = (cp.prompt_count, byte_span(zst, loff, raw_n));
                cp.prompt_count = seq.saturating_add(1);
                cp.last_prompt_snippet = Some(snip.clone());
                prompts.push(mk!(IndexedPromptRecord => prompt_seq: seq, byte_offset: bo, byte_len: bl, line_number: li, created_at_us: ts_us, project_path: cp.project_path.clone(), snippet: snip));
            }
        }
        let Some((key, ev_m, inp, outp, cr, cw, is_cx)) =
            hu.then(|| parse_usage(&v, k, &model, li)).flatten()
        else {
            return true;
        };
        set_s(&mut model, Some(&ev_m));
        if k == AgentKind::Agy && cp.project_path.is_empty() {
            set_s(&mut cp.project_path, infer_agy_project(&v).as_deref());
        }
        let tot = inp + outp + cr + cw;
        if tot == 0 || (is_cx && !seen_cx.insert(key.clone())) {
            return true;
        }
        if is_cx {
            if let Some(s) = key.strip_prefix("counter:") {
                cp.last_codex_total = cp.last_codex_total.max(s.parse::<u64>().unwrap_or(0));
            }
        }
        let (cost, known_p) = PricingCatalog::global().estimate_microusd(&ev_m, inp, outp, cr, cw);
        let d = Local.timestamp_micros(ts_us).single();
        let day = d.unwrap_or_else(Local::now).format("%Y-%m-%d").to_string();
        if ev_map.get(&key).is_none_or(|e| e.total_tokens <= tot) {
            let ev = mk!(IndexedUsageEvent => record_key: key.clone(), usage_at_us: ts_us, day, model: ev_m, project_path: cp.project_path.clone(), input_tokens: inp, output_tokens: outp, cache_read_tokens: cr, cache_write_tokens: cw, total_tokens: tot, cost_microusd: cost, price_fallback: !known_p);
            ev_map.insert(key, ev);
        }
        true
    });
    let (mut events, pp): (Vec<_>, &str) = (ev_map.into_values().collect(), &cp.project_path);
    events
        .iter_mut()
        .for_each(|e| fill_empty(&mut e.project_path, pp));
    prompts
        .iter_mut()
        .for_each(|p| fill_empty(&mut p.project_path, pp));
    events.sort_by_key(|e| e.usage_at_us);
    let eff_off = if zst { sz } else { consumed };
    let al = if !zst && eff_off > 0 {
        (eff_off as usize).min(hb.len()).min(ANCHOR_BYTES)
    } else {
        0
    };
    let anchor = (al > 0).then(|| sha256_bytes_hex(&hb[..al]));
    let m = (!model.is_empty()).then_some(model);
    cp.model = m.or_else(|| events.last().map(|e| e.model.clone()));
    Some(mk!(IndexedFileBundle =>
        file_id: sha256_hex(&loc), agent_kind: k.id().into(), storage_root: sp.storage_root.to_string_lossy().into(),
        account_label: sp.account_label.clone(), native_session_id: cp.native_session_id.clone(), locator: loc, format: fmt.into(),
        origin: cp.origin.clone(), project_path: cp.project_path.clone(), title: cp.title.clone(),
        native_created_at_us: cp.native_created_at_us, byte_offset: eff_off, file_dev: Some(dev), file_ino: Some(ino),
        file_size: sz.max(eff_off), file_mtime_ns: ns, anchor_sha256: anchor, checkpoint: Some(cp), append_only: app, events, prompts
    ))
}

pub(crate) fn paths_match_canonical(a: &str, b: &str) -> bool {
    let (at, bt) = (a.trim_end_matches('/'), b.trim_end_matches('/'));
    at == bt || matches!((fs::canonicalize(at), fs::canonicalize(bt)), (Ok(ac), Ok(bc)) if ac == bc)
}
fn codex_matches_proj(path: &Path, proj: &str) -> bool {
    let norm = |s: &str| file_url_to_path(s.trim()).unwrap_or_else(|| s.trim().into());
    let (mut n, mut hit) = (0usize, false);
    scan_path(path, |b, _, _, ov| {
        n += 1;
        if !ov && b.windows(5).any(|w| w == b"\"cwd\"") {
            if let Some(v) = jparse_obj(b) {
                let cwd = v
                    .get("payload")
                    .and_then(|p| jstr(p, "cwd"))
                    .or_else(|| jstr(&v, "cwd"));
                if let Some(cwd) = cwd {
                    hit = paths_match_canonical(&norm(cwd), &norm(proj));
                    return false;
                }
            }
        }
        n < 25
    });
    hit
}
pub(crate) fn scoped_project_files(k: AgentKind, root: &Path, proj: &str) -> Vec<PathBuf> {
    use AgentKind::*;
    let mut files = Vec::new();
    match k {
        Claude | CodeBuddy => {
            let proot = root.join("projects");
            if !proj.trim().is_empty() && (k == Claude || proot.is_dir()) {
                for d in claude_proj_dirs(&proot, proj) {
                    push_dir_tr(&d, k, false, k == Claude, &mut files);
                }
                if k == CodeBuddy {
                    push_dir_tr(root, k, true, false, &mut files);
                }
            } else {
                collect_transcripts(if k == Claude { &proot } else { root }, k, 4, &mut files);
            }
        }
        Grok => collect_transcripts(root, k, 4, &mut files),
        Agy => files = agy_brain_tr(&root.join("brain")),
        Codex => files = codex_rollouts_rev(&root.join("sessions"), Some(4), Some(96)),
        Shell => {}
    }
    files
}
pub(crate) fn find_transcript(k: AgentKind, r: &Path, pr: &str, nid: &str) -> Option<PathBuf> {
    let paths = static_map!((AgentKind, PathBuf, String, String) => (Instant, PathBuf));
    let key = (k, r.to_owned(), pr.to_owned(), nid.to_owned());
    let hit = paths.lock().ok().and_then(|mut c| {
        let (t, p) = c.get_mut(&key).filter(|(_, p)| p.is_file())?;
        *t = Instant::now();
        Some(p.clone())
    });
    if let Some(p) = hit {
        return Some(prefer_agy_full(&p, k));
    }
    let path = locate_transcript(k, r, pr, nid)?;
    if let Ok(mut c) = paths.lock() {
        if c.len() >= 512 {
            c.retain(|_, (t, p)| t.elapsed() < Duration::from_secs(600) && p.is_file());
            if c.len() >= 512 {
                evict_oldest(&mut c, |_| true);
            }
        }
        c.insert(key, (Instant::now(), path.clone()));
    }
    Some(path)
}
pub(crate) fn locate_transcript(k: AgentKind, r: &Path, pr: &str, nid: &str) -> Option<PathBuf> {
    use AgentKind::*;
    let has_id = |p: &PathBuf| extract_native_session_id(p, k) == nid;
    let find_in = |dir: &Path, d| walk_tr(dir, k, d).into_iter().find(has_id);
    match k {
        Agy => agy_logs_tr(&r.join("brain").join(nid)).or_else(|| {
            project_candidates(k, r, pr, 0)
                .into_iter()
                .map(|(_, p)| p)
                .find(has_id)
                .map(|p| prefer_agy_full(&p, k))
        }),
        Claude | CodeBuddy => {
            let (proot, fname) = (r.join("projects"), format!("{nid}.jsonl"));
            let dir = proot.join(encode_claude_slug(pr)).join(&fname);
            dir.is_file()
                .then_some(dir)
                .or_else(|| {
                    claude_proj_dirs(&proot, pr)
                        .into_iter()
                        .map(|d| d.join(&fname))
                        .find(|c| c.is_file())
                })
                .or_else(|| find_in(if k == Claude { &proot } else { r }, 4))
        }
        Codex => {
            let sd = r.join("sessions");
            codex_rollouts_rev(&sd, None, None)
                .into_iter()
                .find(has_id)
                .or_else(|| find_in(&sd, 5))
        }
        Grok => find_in(r, 4),
        Shell => None,
    }
}
pub(crate) fn project_candidates(k: AgentKind, r: &Path, pr: &str, mt: i64) -> Vec<TimedPath> {
    use AgentKind::*;
    match k {
        Codex => {
            let days = Some(if mt > 0 { 3 } else { 14 });
            codex_recent(&r.join("sessions"), days, Some(48), mt)
                .into_iter()
                .take(24)
                .filter(|(_, p)| codex_matches_proj(p, pr))
                .collect()
        }
        Agy => {
            let sums = load_agy_summaries(r, "cli");
            let mut cs: Vec<_> = agy_brain_tr(&r.join("brain"))
                .into_iter()
                .filter_map(|p| {
                    let eff = prefer_agy_full(&p, k);
                    let t = file_mtime_secs(&eff)
                        .or_else(|| file_mtime_secs(&p))
                        .filter(|&t| t >= mt)?;
                    let ok = sums.get(&extract_native_session_id(&p, k)).is_none_or(|m| {
                        m.project_path.is_empty() || paths_match_canonical(&m.project_path, pr)
                    });
                    ok.then_some((t, eff))
                })
                .collect();
            cs.sort_by_key(|(t, _)| Reverse(*t));
            cs
        }
        Claude | CodeBuddy | Grok if !(k == Claude && pr.trim().is_empty()) => {
            mtime_desc(scoped_project_files(k, r, pr), mt)
        }
        _ => Vec::new(),
    }
}
pub fn resolve_session_transcript_path(
    k: AgentKind,
    pr: &str,
    acct: Option<&str>,
    nid: &str,
) -> Option<PathBuf> {
    let nid = (k != AgentKind::Shell).then(|| trim_ne(nid)).flatten()?;
    let root = agent_storage_root(k, &dirs::home_dir()?, acct);
    find_transcript(k, &root, pr, nid)
}

fn truncate_chars(s: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    let mut it = s.chars();
    let head: String = it.by_ref().take(max).collect();
    if it.next().is_some() {
        format!("{}…", head.trim_end())
    } else {
        head
    }
}
pub(crate) fn normalize_repo_rel_path(raw: &str, root: &Path) -> Option<String> {
    let raw = raw
        .trim()
        .trim_matches(['"', '\'', '`', ',', ';', ')', '(']);
    let t = trim_ne(raw)?;
    if any_pfx(t, "http://|https://") {
        return None;
    }
    let clean = t
        .strip_prefix("a/")
        .unwrap_or_else(|| t.strip_prefix("b/").unwrap_or(t));
    let p = Path::new(clean);
    let rel = if p.is_absolute() {
        let canon = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        p.strip_prefix(root)
            .or_else(|_| p.strip_prefix(&canon))
            .ok()?
            .to_path_buf()
    } else {
        PathBuf::from(clean.trim_start_matches("./"))
    };
    let s = rel.to_string_lossy().replace('\\', "/");
    let s = s.trim_start_matches("./").trim_end_matches('/').to_string();
    (!s.is_empty() && !s.starts_with("..")).then_some(s)
}
fn collect_paths(v: &Value, root: &Path, st: &mut HashSet<String>, hi: &mut HashSet<String>) {
    const KEYS: &str =
        "path file_path filepath target_file targetfile absolute_path absolutepath filename file";
    const PFX: &str = "+++ b/|*** Update File: |*** Add File: |*** Delete File: ";
    let norm = |r: &str| normalize_repo_rel_path(r, root);
    match v {
        Value::Object(map) => {
            for (k, val) in map {
                if let Some(s) = val.as_str() {
                    let kl = k.to_ascii_lowercase();
                    if has_word(KEYS, &kl) {
                        st.extend(norm(s));
                    } else if matches!(kl.as_str(), "patch" | "diff" | "input") {
                        fn pfx(l: &str) -> Option<&str> {
                            PFX.split('|').find_map(|p| l.strip_prefix(p))
                        }
                        st.extend(s.lines().filter_map(pfx).filter_map(norm));
                    } else if matches!(kl.as_str(), "command" | "commandline" | "cmd") {
                        let toks = s
                            .split_whitespace()
                            .filter(|t| t.contains('/') || t.contains('.'));
                        hi.extend(toks.filter_map(norm));
                    }
                }
                collect_paths(val, root, st, hi);
            }
        }
        Value::Array(arr) => arr.iter().for_each(|i| collect_paths(i, root, st, hi)),
        _ => {}
    }
}
pub fn extract_session_touched_files(
    k: AgentKind,
    pr: &str,
    acct: Option<&str>,
    nid: &str,
) -> SessionTouchedFiles {
    const CAP: u64 = 8 << 20;
    let Some(path) = resolve_session_transcript_path(k, pr, acct, nid) else {
        return SessionTouchedFiles::default();
    };
    let mut out = mk!(SessionTouchedFiles => transcript_available: true ; ..);
    let (len, mut buf) = (fs::metadata(&path).map_or(0, |m| m.len()), Vec::new());
    let ext = path.extension().and_then(|e| e.to_str());
    let plain = !matches!(ext, Some("zst" | "zstd" | "gz"));
    if plain && len > CAP {
        out.truncated_8mb = true;
        if let Ok(mut f) = fs::File::open(&path) {
            let _ = f.seek(SeekFrom::End(-(CAP as i64)));
            let _ = f.read_to_end(&mut buf);
        }
    } else if let Ok(mut r) = open_buf(&path) {
        let _ = r.by_ref().take(CAP + 1).read_to_end(&mut buf);
        if buf.len() as u64 > CAP {
            out.truncated_8mb = true;
            buf.truncate(CAP as usize);
        }
    } else {
        out.transcript_available = false;
        return out;
    }
    let root = Path::new(pr);
    let (st, hi) = (&mut out.structured_paths, &mut out.shell_hint_paths);
    for v in buf.split(|&b| b == b'\n').filter_map(jparse_obj) {
        collect_paths(&v, root, st, hi);
    }
    out
}
pub fn build_highlighted_excerpt(text: &str, query: &str, max_chars: usize) -> String {
    let clean = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let chars: Vec<char> = clean.chars().collect();
    if chars.len() <= max_chars || max_chars == 0 {
        return clean;
    }
    let idx = trim_ne(query)
        .and_then(|q| clean.to_ascii_lowercase().find(&q.to_ascii_lowercase()))
        .map_or(0, |b| clean[..b].chars().count());
    let end = (idx.saturating_sub(max_chars / 2) + max_chars).min(chars.len());
    let start = end.saturating_sub(max_chars);
    let mut out = String::from(if start > 0 { "…" } else { "" });
    out.extend(&chars[start..end]);
    if end < chars.len() {
        out.push('…');
    }
    out
}
pub fn read_prompt_search_entries(
    k: AgentKind,
    pr: &str,
    acct: Option<&str>,
    nid: &str,
    title: &str,
    def_ts: i64,
    max: usize,
) -> Vec<PromptSearchEntry> {
    let Some(path) = resolve_session_transcript_path(k, pr, acct, nid) else {
        return Vec::new();
    };
    let zst = is_zst_path(&path);
    let (mut ents, mut ln, mut turn, mut sc, mut last) =
        (Vec::new(), 0usize, 0usize, 0u64, None::<String>);
    scan_path(&path, |buf, n, _, ov| {
        let start = sc;
        ln += 1;
        sc = sc.saturating_add(n);
        if sc > 2 << 20 {
            return false;
        }
        let Some(val) = (!ov).then(|| jparse_obj(buf)).flatten() else {
            return true;
        };
        let snip = clean_prompt(&val)
            .and_then(|p| sanitize_prompt_for_search_snippet(&p, 320))
            .filter(|s| last.as_deref() != Some(s.as_str()));
        let Some(snip) = snip else { return true };
        last = Some(snip.clone());
        turn += 1;
        let ts = extract_timestamp_us(&val).map_or(def_ts, |u| u / 1_000_000);
        let (bo, bl) = byte_span(zst, start, n);
        let loc = mk!(PromptSearchLocator => file_path: path.clone(), line_number: ln, byte_offset: bo, byte_len: bl);
        ents.push(mk!(PromptSearchEntry => session_key: nid.into(), is_live: false, agent_kind: k, project_path: pr.into(), session_title: title.into(), timestamp: ts, turn_index: turn, prompt_text: snip, locator: Some(loc)));
        true
    });
    if ents.len() > max {
        ents.drain(0..ents.len() - max);
    }
    ents
}
pub fn read_prompt_history_locator(loc: &PromptSearchLocator) -> Option<String> {
    if !is_zst_path(&loc.file_path) && loc.byte_len > 0 {
        let fast = (|| -> Option<String> {
            let mut f = fs::File::open(&loc.file_path).ok()?;
            f.seek(SeekFrom::Start(loc.byte_offset)).ok()?;
            let mut buf = vec![0u8; (loc.byte_len as usize).min(MAX_LINE_BYTES)];
            f.read_exact(&mut buf).ok()?;
            Some(user_prompt(&jparse_obj(&buf)?)?.trim().into())
        })();
        if fast.is_some() {
            return fast;
        }
    }
    if loc.line_number == 0 {
        return None;
    }
    let (mut no, mut out) = (0usize, None);
    scan_path(&loc.file_path, |buf, _, _, ov| {
        no += 1;
        if no < loc.line_number {
            return true;
        }
        if !ov {
            let s = String::from_utf8_lossy(buf);
            let t = s.trim();
            let parsed = jparse_str(t).and_then(|v| user_prompt(&v));
            out = Some(parsed.map_or_else(|| t.into(), |x| x.trim().into()));
        }
        false
    });
    out
}

pub(crate) fn reply_state_for_path(path: &Path) -> (usize, Option<String>) {
    (|| -> Option<(usize, Option<String>)> {
        let cache = static_map!(PathBuf => ReplyTailCache);
        let sig = file_sig(&fs::metadata(path).ok()?);
        let ((dev, ino, flen, _), zst) = (sig, is_zst_path(path));
        let cached = cache.lock().ok().and_then(|g| g.get(path).cloned());
        if let Some(c) = cached.as_ref().filter(|c| c.sig == sig) {
            return Some((c.cnt, c.last.clone()));
        }
        let (mut off, mut c_cnt, mut c_last) = match cached {
            Some(c) if !zst && (c.sig.0, c.sig.1) == (dev, ino) && flen >= c.off => {
                (c.off, c.c_cnt, c.c_last)
            }
            _ => (0, 0, None),
        };
        let (mut cnt, mut last) = (c_cnt, c_last.clone());
        let mut rdr: Box<dyn BufRead> = if zst {
            open_buf(path).ok()?
        } else {
            let mut f = fs::File::open(path).ok()?;
            if off == 0 && flen > 12 << 20 {
                if let Some(n) = seek_after_nl(&mut f, flen.saturating_sub(8 << 20)) {
                    off = n;
                } else {
                    let _ = f.seek(SeekFrom::Start(0));
                }
            } else if off > 0 && f.seek(SeekFrom::Start(off)).is_err() {
                (off, c_cnt, c_last, cnt, last) = (0, 0, None, 0, None);
                let _ = f.seek(SeekFrom::Start(0));
            }
            Box::new(buf_r(f))
        };
        scan_jsonl(rdr.as_mut(), |buf, n, nl, ov| {
            let rep = (!ov)
                .then(|| jparse_obj(buf).and_then(|v| assistant_md(&v)))
                .flatten();
            if let Some(r) = rep.as_deref().and_then(trim_ne) {
                cnt += 1;
                last = Some(r.into());
            }
            if !zst && nl {
                off = off.saturating_add(n);
                (c_cnt, c_last) = (cnt, last.clone());
            }
            true
        });
        if zst {
            (c_cnt, c_last) = (cnt, last.clone());
        }
        if let Ok(mut g) = cache.lock() {
            if g.len() >= 64 && !g.contains_key(path) {
                g.clear();
            }
            let val = mk!(ReplyTailCache => sig, off, c_cnt, c_last, cnt, last: last.clone());
            g.insert(path.to_path_buf(), val);
        }
        Some((cnt, last))
    })()
    .unwrap_or((0, None))
}
pub fn snapshot_assistant_reply_state(
    k: AgentKind,
    pr: &str,
    acct: Option<&str>,
    nid: &str,
) -> (usize, Option<String>) {
    resolve_session_transcript_path(k, pr, acct, nid)
        .map_or((0, None), |p| reply_state_for_path(&p))
}
pub fn extract_distilled_assistant_reply(
    k: AgentKind,
    pr: &str,
    acct: Option<&str>,
    nid: &str,
    bc: usize,
    bl: Option<&str>,
) -> Option<String> {
    let (cnt, latest) = snapshot_assistant_reply_state(k, pr, acct, nid);
    let rep = latest?;
    let t = trim_ne(&rep)?;
    (!is_distill_prompt(t) && (cnt > bc || bl != Some(t))).then(|| t.into())
}
pub fn extract_handoff_fallback_context(
    k: AgentKind,
    pr: &str,
    acct: Option<&str>,
    nid: &str,
    max_r: usize,
    max_p: usize,
    max_rep: usize,
) -> HandoffFallbackContext {
    let Some(path) = resolve_session_transcript_path(k, pr, acct, nid) else {
        return HandoffFallbackContext::default();
    };
    let (mut prompts, mut reply) = (Vec::<String>::new(), None::<String>);
    let len = fs::metadata(&path).map_or(0, |m| m.len());
    let ok_s = |s: String| {
        trim_ne(&s)
            .filter(|t| !is_distill_prompt(t))
            .map(str::to_string)
    };
    let _ = stream_head_tail(&path, len, (16 << 20, 256 << 10, 8 << 20, false), |ev| {
        let Some(v) = ev.and_then(jparse_obj) else {
            return;
        };
        if let Some(t) = user_prompt(&v).and_then(ok_s) {
            if prompts.last() != Some(&t) {
                prompts.push(t);
            }
        } else if let Some(t) = assistant_md(&v).and_then(ok_s) {
            reply = Some(t);
        }
    });
    let tot = prompts.len();
    let it = prompts.iter().enumerate().skip(tot.saturating_sub(max_r));
    let recent = it.map(|(i, p)| (i + 1, truncate_chars(p, max_p))).collect();
    let goal = prompts.first().map(|s| truncate_chars(s, max_p));
    let last_r = reply.map(|r| truncate_chars(&r, max_rep));
    mk!(HandoffFallbackContext => initial_goal_anchor: goal, total_user_prompts: tot, recent_user_prompts: recent, latest_assistant_reply: last_r, transcript_path: Some(path))
}
pub fn discover_recent_native_sessions(
    storage: &SnailDockStorage,
    limit: usize,
) -> Vec<DiscoveredNativeSession> {
    storage.query_recent_native_sessions(None, limit).into_iter().map(|r: RecentNativeSessionRecord| {
        let kind = AgentKind::from_id(&r.agent_kind);
        let short: String = r.native_session_id.chars().take(8).collect();
        let title = r.title.unwrap_or_else(|| format!("{} · {short}", kind.short_name()));
        mk!(DiscoveredNativeSession => native_session_id: r.native_session_id, agent_kind: kind, project_path: r.project_path, title, model: r.model, total_tokens: r.total_tokens, cost_microusd: r.cost_microusd, updated_at_epoch: r.updated_at_epoch)
    }).collect()
}
