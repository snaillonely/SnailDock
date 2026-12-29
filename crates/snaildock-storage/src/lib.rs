use anyhow::Result;
use chrono::{Datelike, Duration, Local, NaiveDate, TimeZone, Timelike};
use snaildock_domain::{
    format_model_display_name, AgentKind, OrchestrationStoreFile, PricingCatalog, Settings,
    StoredFrecencyIndex, TrustedWorktreeConfigs, WorktreeStoreFile,
    ORCHESTRATION_STORE_SCHEMA_VERSION as ORCH_VER,
};
use snaildock_sys::{app_data_dir, write_atomic, SHELL_JUMP_DB_FILENAME};
use parking_lot::Mutex;
use rusqlite::{params, Connection, OpenFlags, Params, Row, ToSql};
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrd};
use std::sync::{mpsc, Arc, OnceLock};
use std::time::UNIX_EPOCH;
pub const USAGE_PARSER_VERSION: &str = "local-usage-v3-snaildock";
pub use snaildock_domain::{sha256_hex, sha256_hex_bytes as sha256_bytes_hex};
const ORCH_FILE: &str = "orchestration_runs.json";

static STORAGE_STANDBY_READONLY: AtomicBool = AtomicBool::new(false);

/// Configure process-wide read-only storage fencing for Standby App warmup (`true`) or
/// post-quiesce Old App freeze (`true`). While enabled, SQLite opens strictly read-only with
/// zero DDL/writes, and all JSON/history/frecency/usage writes are suppressed.
pub fn set_storage_standby_readonly(readonly: bool) {
    STORAGE_STANDBY_READONLY.store(readonly, AtomicOrd::SeqCst);
}

pub fn is_storage_standby_readonly() -> bool {
    STORAGE_STANDBY_READONLY.load(AtomicOrd::Acquire)
}

macro_rules! row_struct {
    ($ty:ident => $($f:ident: $v:expr),* $(,)?) => { $ty { $($f: $v,)* } };
    ($ty:ident => $($f:ident: $v:expr),* ; ..) => { $ty { $($f: $v,)* ..Default::default() } };
}
macro_rules! sql_exec {
    ($c:expr, $sql:expr $(=> $($p:expr),+ $(,)?)?) => {
        $c.prepare_cached($sql)?.execute(params![$($($p),+)?])
    };
}
macro_rules! for_rows {
    ($c:expr, $sql:expr, $p:expr => |$r:ident| $body:block) => {
        if let Ok(mut st) = $c.prepare_cached($sql) {
            if let Ok(mut rows) = st.query($p) {
                while let Ok(Some($r)) = rows.next() {
                    let _: rusqlite::Result<()> = (|| { $body Ok(()) })();
                }
            }
        }
    };
}
fn sort_vec<T, K: Ord>(mut v: Vec<T>, t: impl Fn(&T) -> u64, k: impl Fn(&T) -> &K) -> Vec<T> {
    v.sort_by(|a, b| t(b).cmp(&t(a)).then_with(|| k(a).cmp(k(b))));
    v
}
macro_rules! sorted_vec {
    ($it:expr => |$p:pat_param| $e:expr; by $t:expr, $k:expr) => {
        sort_vec($it.into_iter().map(|$p| $e).collect(), $t, $k)
    };
}
macro_rules! records {
    () => {};
    (pub $name:ident [$($d:path),*] $(@$a:meta)? { $($($f:ident),+ : $t:ty);* $(;)? } $($rest:tt)*) => {
        #[derive($($d),*)] $(#[$a])? pub struct $name { $($(pub $f: $t,)+)* }
        records!($($rest)*);
    };
    (pub default $name:ident [$($d:path),*] $(@$a:meta)? { $($df:ident : $dt:ty = $v:expr),+ => $($($f:ident),+ : $t:ty);* $(;)? } $($rest:tt)*) => {
        #[derive($($d),*)] $(#[$a])? pub struct $name { $(pub $df: $dt,)+ $($(pub $f: $t,)+)* }
        impl Default for $name { fn default() -> Self { Self { $($df: $v,)+ $($($f: Default::default(),)+)* } } }
        records!($($rest)*);
    };
    (local $vis:vis $name:ident $(<$lt:lifetime>)? $([$($d:path),*])? { $($($fv:vis $f:ident),+ : $t:ty);* $(;)? } $($rest:tt)*) => {
        $(#[derive($($d),*)])? $vis struct $name $(<$lt>)? { $($($fv $f: $t,)+)* }
        records!($($rest)*);
    };
}

pub fn heatmap_start_date(today: NaiveDate) -> NaiveDate {
    today - Duration::days(52 * 7 + today.weekday().num_days_from_sunday() as i64)
}
pub fn event_dedup_key(k: &str, ts: i64, m: &str, i: u64, o: u64, cr: u64, cw: u64) -> String {
    let pfx = ["msg:", "req:", "step:", "counter:"];
    if pfx.iter().any(|p| k.starts_with(p)) {
        k.to_string()
    } else {
        format!("{k}|{ts}|{m}|{i}|{o}|{cr}|{cw}")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DashboardPeriod {
    Today,
    Yesterday,
    Days7,
    Days30,
    Year1,
    Overview,
}
impl DashboardPeriod {
    pub const ALL: [Self; 6] = {
        use DashboardPeriod::*;
        [Overview, Today, Yesterday, Days7, Days30, Year1]
    };
    pub fn i18n_key(self) -> &'static str {
        const K: [&str; 6] = [
            "dashboard.period.today",
            "dashboard.period.yesterday",
            "dashboard.period.week",
            "dashboard.period.month",
            "dashboard.period.year",
            "dashboard.period.overview",
        ];
        K[self as usize]
    }
    pub fn date_bounds(self, today: NaiveDate) -> (Option<NaiveDate>, NaiveDate) {
        const B: [(i64, i64); 5] = [(0, 0), (1, 1), (6, 0), (29, 0), (364, 0)];
        if self == Self::Overview {
            return (None, today);
        }
        let (s, e) = B[self as usize];
        (Some(today - Duration::days(s)), today - Duration::days(e))
    }
}

type Slot = (u64, u64, HashSet<String>);
type SessionMap<K> = BTreeMap<K, Slot>;
type ModelMap = BTreeMap<String, (u64, u64, u64)>;
type HourlyBars = Vec<(u8, u64, u64, u64)>;
type AgHourly = Vec<(String, HourlyBars)>;
type HourSlots = [Slot; 24];
type OrchRes = std::result::Result<OrchestrationStoreFile, (bool, String)>;

records! {
    pub IndexedUsageEvent [Debug, Clone] {
        record_key, day, model, project_path: String; usage_at_us: i64; price_fallback: bool;
        input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, total_tokens, cost_microusd: u64; }
    pub IndexedPromptRecord [Debug, Clone, Default] {
        prompt_seq, byte_len: u32; byte_offset: u64; line_number: usize; created_at_us: i64; project_path, snippet: String; }
    pub IndexedFileCheckpoint [Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize] @serde(default) {
        model, title, last_prompt_snippet: Option<String>; project_path, origin, native_session_id: String;
        native_created_at_us: Option<i64>; line_count, last_codex_total: u64; prompt_count: u32; confirmed, rejected: bool; }
    pub KnownIndexedFileState [Debug, Clone] {
        file_id: String; byte_offset, file_size: u64; file_dev, file_ino: Option<u64>;
        file_mtime_ns: i64; anchor_sha256: Option<String>; checkpoint: IndexedFileCheckpoint; }
    pub IndexedPromptSearchRow [Debug, Clone] {
        native_session_id, agent_kind, locator, project_path, snippet: String; session_title: Option<String>;
        prompt_seq, byte_len: u32; byte_offset: u64; line_number: usize; created_at_us: i64; }
    pub IndexedPromptQueryOutput [Debug, Clone, Default] {
        has_v3_indexed_files: bool; total_indexed_sessions, total_indexed_prompts: usize; rows: Vec<IndexedPromptSearchRow>; }
    pub IndexedFileBundle [Debug, Clone, Default] {
        file_id, agent_kind, storage_root, account_label, native_session_id, locator, format, origin, project_path: String;
        title, anchor_sha256: Option<String>; native_created_at_us: Option<i64>; byte_offset, file_size: u64;
        file_dev, file_ino: Option<u64>; file_mtime_ns: i64; checkpoint: Option<IndexedFileCheckpoint>;
        append_only: bool; events: Vec<IndexedUsageEvent>; prompts: Vec<IndexedPromptRecord>; }
    pub SessionUsageSummary [Debug, Clone, Default] {
        session_key, native_session_id, day, agent_kind, account_label, origin, model, project_path: String;
        title: Option<String>; models: Vec<(String, u64, u64, u64)>; total_tokens, cost_microusd, request_count: u64; }
    pub RecentNativeSessionRecord [Debug, Clone, Default] {
        native_session_id, agent_kind, project_path, model: String; title: Option<String>;
        total_tokens, cost_microusd: u64; updated_at_epoch: i64; }
    pub DashboardSnapshot [Debug, Clone, Default] {
        total_tokens, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, cost_microusd, unpriced_tokens: u64;
        unpriced_model_count, session_count, active_days: usize; cache_hit_rate: f64;
        heatmap_days: Vec<(String, u64, u64)>; daily_bars, by_agent, by_project: Vec<(String, u64, u64, usize)>;
        daily_bars_by_agent: Vec<(String, Vec<(String, u64, u64, usize)>)>; hourly_bars: HourlyBars;
        hourly_bars_by_agent: AgHourly; by_model: Vec<(String, u64, u64, u64)>;
        by_account: Vec<(String, String, u64, u64, usize)>; by_session: Vec<SessionUsageSummary>; }
    pub default PersistedSessionRecord [Debug, Clone, Serialize, Deserialize] @serde(default) {
        agent_kind: AgentKind = AgentKind::Shell => id, project_path, title, model: String;
        custom_title, model_display_name, account_id, native_session_id, lineage_note, handoff_doc_path,
        review_parent_id, review_fallback_reason, parent_session_id, parent_native_session_id,
        parent_account_id, parent_title, base_head_oid, last_cwd, worktree_id, work_root_override,
        readonly_repo_root: Option<String>; parent_agent_kind, dynamic_agent_override: Option<AgentKind>;
        created_at, updated_at: i64; review_sent_back_at: Option<i64>; handoff_leg: usize; manual_unread: bool;
        prompts: Vec<(i64, String)>; }
    pub WorkspacePersistState [Debug, Clone, Default, Serialize, Deserialize] {
        projects, recent_projects: Vec<String>; sessions: Vec<PersistedSessionRecord>; active_session_id: Option<String>; }
    local WriterHandle { tx: Option<mpsc::Sender<WriteCmd>>; join: Option<std::thread::JoinHandle<()>>; }
    local DedupEvent {
        origin, proj, model, agent, root, sid, account: String; title: Option<String>;
        usage_us: i64; c: Counts; is_fallback: bool; }
    local UsageFilter<'a> [Default] { agent, account, project: Option<&'a str>; q_lower: String; }
    local DashAcc [Default] {
        tot: Counts; unpriced_tokens: u64; heat: BTreeMap<String, (u64, u64)>; unpriced: HashSet<String>;
        by_day, by_agent, by_proj: SessionMap<String>; by_ag_day: BTreeMap<String, SessionMap<String>>;
        by_acct: SessionMap<(String, String)>; by_model: ModelMap;
        by_sess: HashMap<String, (SessionUsageSummary, ModelMap)>; }
    local pub SnailDockStorage {
        data_dir: PathBuf; pub(crate) usage_conn: Arc<Mutex<Connection>>; usage_reader: Arc<Mutex<Connection>>;
        orchestration_file_sig: Arc<Mutex<Option<(u64, u64, i64, u64)>>>; async_writer: OnceLock<WriterHandle>;
        standby_opened_readonly: Arc<AtomicBool>; }
}

pub(crate) fn r_str(r: &Row<'_>, i: usize) -> rusqlite::Result<String> {
    r.get(i)
}
pub(crate) fn r_opt(r: &Row<'_>, i: usize) -> rusqlite::Result<Option<String>> {
    r.get(i)
}
pub(crate) fn r_ne(r: &Row<'_>, i: usize) -> rusqlite::Result<Option<String>> {
    Ok(r_opt(r, i)?.filter(|s| !s.trim().is_empty()))
}
fn r_u64(r: &Row<'_>, i: usize) -> rusqlite::Result<u64> {
    Ok(r.get::<_, Option<i64>>(i)?.unwrap_or(0).max(0) as u64)
}

type WriteFn = Box<dyn FnOnce(&SnailDockStorage) + Send>;
enum WriteCmd {
    Coalesced(&'static str, WriteFn),
    Task(WriteFn),
    Flush(mpsc::Sender<()>),
}
impl Drop for WriterHandle {
    fn drop(&mut self) {
        self.tx.take();
        let cur = std::thread::current().id();
        if let Some(jh) = self.join.take().filter(|j| j.thread().id() != cur) {
            let _ = jh.join();
        }
    }
}
fn drain_writer(worker: SnailDockStorage, rx: mpsc::Receiver<WriteCmd>) {
    while let Ok(first) = rx.recv() {
        let (mut seg, mut next) = (Vec::with_capacity(16), Some(first));
        while let Some(cmd) = next.take() {
            let mut ack = None;
            match cmd {
                WriteCmd::Flush(a) => ack = Some(a),
                other => seg.push(other),
            }
            if ack.is_none() && seg.len() < 128 {
                if let Ok(c) = rx.try_recv() {
                    next = Some(c);
                    continue;
                }
            }
            let (mut seen, mut todo) = (HashSet::new(), Vec::with_capacity(seg.len()));
            for c in seg.drain(..).rev() {
                match c {
                    WriteCmd::Coalesced(k, f) if seen.insert(k) => todo.push(f),
                    WriteCmd::Task(f) => todo.push(f),
                    _ => {}
                }
            }
            for f in todo.into_iter().rev() {
                if !is_storage_standby_readonly() {
                    f(&worker);
                }
            }
            if let Some(a) = ack {
                let _ = a.send(());
                next = rx.try_recv().ok();
            }
        }
    }
}

/// `[inp, outp, cread, cwrite, tot, cost]`
#[derive(Clone, Copy, Default)]
struct Counts([u64; 6]);
impl Counts {
    fn from_row(r: &Row<'_>, off: usize) -> rusqlite::Result<Self> {
        let mut a = [0; 6];
        for (k, s) in a.iter_mut().enumerate() {
            *s = r_u64(r, off + k)?;
        }
        Ok(Self(a))
    }
    fn add(&mut self, o: Self) {
        for i in 0..6 {
            self.0[i] += o.0[i];
        }
    }
}

impl UsageFilter<'_> {
    fn matches(&self, ag: &str, ac: &str, pr: &str, model: &str, title: &str) -> bool {
        let checks = [(self.agent, ag), (self.account, ac), (self.project, pr)];
        if checks.iter().any(|(f, v)| f.is_some_and(|x| *v != x)) {
            return false;
        }
        let hit = |s: &str| s.to_ascii_lowercase().contains(&self.q_lower);
        let disp = || format_model_display_name(model, None);
        self.q_lower.is_empty() || [model, pr, ag, title].into_iter().any(hit) || hit(&disp())
    }
}

fn query_count(c: &Connection, sql: &str, p: &[&dyn ToSql]) -> usize {
    let n: i64 = c.query_row(sql, p, |r| r.get(0)).unwrap_or(0);
    n.max(0) as usize
}
fn non_empty_or<'a>(a: &'a str, b: &'a str) -> &'a str {
    if !a.is_empty() {
        a
    } else {
        b
    }
}
fn fill_empty(dst: &mut String, src: String) {
    if dst.is_empty() {
        *dst = src;
    }
}
fn local_us(d: NaiveDate, h: u32, m: u32) -> Option<i64> {
    let dt = d.and_hms_opt(h, m, 0)?;
    Some(
        Local
            .from_local_datetime(&dt)
            .earliest()?
            .timestamp_micros(),
    )
}
fn label_for<'a>(m: &'a HashMap<String, String>, r: &'a str) -> &'a str {
    let f = || Path::new(r).file_name().and_then(|s| s.to_str());
    m.get(r).map(String::as_str).or_else(f).unwrap_or(r)
}
fn read_json<T: for<'de> Deserialize<'de> + Default>(p: &Path) -> T {
    let b = std::fs::read(p).unwrap_or_default();
    serde_json::from_slice(&b).unwrap_or_default()
}
fn sanitize_component(raw: &str) -> String {
    let ok = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-');
    raw.chars().map(|c| if ok(c) { c } else { '_' }).collect()
}
fn file_sig(path: &Path) -> Option<(u64, u64, i64, u64)> {
    let m = std::fs::metadata(path).ok()?;
    let t = m.modified().ok();
    let d = t.and_then(|t| t.duration_since(UNIX_EPOCH).ok());
    let ns = d.map_or(0, |x| x.as_nanos().min(i64::MAX as u128) as i64);
    #[cfg(unix)]
    return Some((m.dev(), m.ino(), ns, m.len()));
    #[cfg(not(unix))]
    Some((0, 0, ns, m.len()))
}
fn add_bk<K: Ord>(map: &mut SessionMap<K>, key: K, c: Counts, skey: &str) {
    let e = map.entry(key).or_default();
    (e.0, e.1) = (e.0 + c.0[4], e.1 + c.0[5]);
    e.2.insert(skey.to_string());
}
fn add_m(map: &mut ModelMap, key: String, c: Counts, reqs: u64) {
    let e = map.entry(key).or_default();
    (e.0, e.1, e.2) = (e.0 + c.0[4], e.1 + c.0[5], e.2 + reqs);
}
fn sorted_models(m: ModelMap, tie_cost: bool) -> Vec<(String, u64, u64, u64)> {
    let mut out: Vec<_> = m.into_iter().map(|(k, v)| (k, v.0, v.1, v.2)).collect();
    let k = |x: &(String, u64, u64, u64)| (Reverse(x.1), Reverse(if tie_cost { x.2 } else { 0 }));
    out.sort_by(|a, b| k(a).cmp(&k(b)).then_with(|| a.0.cmp(&b.0)));
    out
}
fn day_bar(map: &SessionMap<String>, k: &str) -> (String, u64, u64, usize) {
    let (t, c, s) = map.get(k).map_or((0, 0, 0), |(t, c, s)| (*t, *c, s.len()));
    (k.to_string(), t, c, s)
}

fn fetch_events<P: Params>(
    c: &Connection,
    wc: &str,
    p: P,
    fb: i64,
    dm: &str,
) -> rusqlite::Result<Vec<DedupEvent>> {
    let sql = format!("SELECT f.origin, COALESCE(f.title, ''), COALESCE(NULLIF(e.project_path, ''), f.project_path, ''), e.record_key, e.usage_at_us, e.model, f.agent_kind, f.storage_root, f.native_session_id, f.account_label, e.input_tokens, e.output_tokens, e.cache_read_tokens, e.cache_write_tokens, e.total_tokens, COALESCE(e.cost_microusd, 0), e.price_fallback FROM usage_index_events e JOIN usage_index_files f ON f.file_id = e.file_id WHERE {wc}");
    let (mut map, mut titles) = (HashMap::<_, DedupEvent>::new(), HashMap::new());
    let mut st = c.prepare_cached(&sql)?;
    let mut rows = st.query(p)?;
    while let Some(r) = rows.next()? {
        let title = Some(r_str(r, 1)?).filter(|s| !s.is_empty());
        let (rkey, sk3) = (r_str(r, 3)?, [r_str(r, 6)?, r_str(r, 7)?, r_str(r, 8)?]);
        let mut cand = row_struct!(DedupEvent =>
            origin: r_str(r, 0)?, title: title.clone(), proj: r_str(r, 2)?,
            usage_us: r.get::<_, Option<i64>>(4)?.unwrap_or(fb),
            model: r_opt(r, 5)?.unwrap_or_else(|| dm.into()),
            agent: sk3[0].clone(), root: sk3[1].clone(), sid: sk3[2].clone(),
            account: r_str(r, 9)?, c: Counts::from_row(r, 10)?, is_fallback: r.get::<_, i64>(16)? != 0
        );
        if let Some(t) = title {
            titles.entry(sk3.clone()).or_insert(t);
        }
        let d = cand.c.0;
        let key = (
            sk3,
            event_dedup_key(&rkey, cand.usage_us, &cand.model, d[0], d[1], d[2], d[3]),
        );
        if let Some(ex) = map.get_mut(&key) {
            if cand.c.0[4] > ex.c.0[4] {
                std::mem::swap(ex, &mut cand);
            }
            ex.title = ex.title.take().or(cand.title);
            fill_empty(&mut ex.proj, cand.proj);
            fill_empty(&mut ex.origin, cand.origin);
        } else {
            map.insert(key, cand);
        }
    }
    let mut out = Vec::with_capacity(map.len());
    for ((sk3, _), mut ev) in map {
        ev.title = ev.title.or_else(|| titles.get(&sk3).cloned());
        out.push(ev);
    }
    Ok(out)
}

fn query_hourly(c: &Connection, day: &str, f: &UsageFilter<'_>) -> (HourlyBars, AgHourly) {
    let mk = || std::array::from_fn(|_| Default::default());
    let (mut all, mut by_ag): (HourSlots, BTreeMap<String, HourSlots>) = (mk(), BTreeMap::new());
    if let Ok(d) = NaiveDate::parse_from_str(day, "%Y-%m-%d") {
        let s0 = local_us(d, 0, 0).unwrap_or(0);
        let s1 = d
            .succ_opt()
            .and_then(|nd| local_us(nd, 0, 0))
            .unwrap_or(s0 + 86_400_000_000);
        let wc = "e.usage_at_us >= ?1 AND e.usage_at_us < ?2";
        let mut events = fetch_events(c, wc, params![s0, s1], 0, "").unwrap_or_default();
        events.sort_by(|a, b| {
            a.usage_us
                .cmp(&b.usage_us)
                .then_with(|| a.model.cmp(&b.model))
                .then_with(|| a.proj.cmp(&b.proj))
        });
        for ev in events {
            let t = ev.title.as_deref().unwrap_or("");
            if !f.matches(&ev.agent, &ev.account, &ev.proj, &ev.model, t) {
                continue;
            }
            let eff = ev.c;
            let Some(dt) = Local.timestamp_micros(ev.usage_us).single() else {
                continue;
            };
            if dt.date_naive().to_string() != day {
                continue;
            }
            let h = (dt.hour() as usize).min(23);
            let sk = format!("{}\x1f{}\x1f{}", ev.agent, ev.root, ev.sid);
            let ag_s = by_ag.entry(ev.agent).or_insert_with(mk);
            for s in [&mut all[h], &mut ag_s[h]] {
                (s.0, s.1) = (s.0 + eff.0[4], s.1 + eff.0[5]);
                s.2.insert(sk.clone());
            }
        }
    }
    let bars = |s: HourSlots| -> HourlyBars {
        let f = |(h, v): (usize, Slot)| (h as u8, v.0, v.1, v.2.len() as u64);
        s.into_iter().enumerate().map(f).collect()
    };
    let ags = sorted_vec!(by_ag => |(a, s)| (a, bars(s)); by |x| x.1.iter().map(|b| b.1).sum::<u64>(), |x| &x.0);
    (bars(all), ags)
}

fn ingest_bundles(conn: &mut Connection, bundles: &[IndexedFileBundle]) -> Result<usize> {
    let now = Local::now();
    let (tz, now_us) = (now.format("%:z").to_string(), now.timestamp_micros());
    let tx = conn.transaction()?;
    let rev_q = "SELECT CAST(value AS INTEGER) FROM usage_index_meta WHERE key = 'index_revision'";
    let rev = query_count(&tx, rev_q, &[]) + 1;
    sql_exec!(&tx, "INSERT OR REPLACE INTO usage_index_meta (key, value) VALUES ('schema_version', '1'), ('rollup_tz', ?1), ('index_revision', ?2)" => tz, rev.to_string())?;
    let prev_q = "SELECT agent_kind, storage_root, native_session_id, COALESCE(project_path, ''), COALESCE(title, '') FROM usage_index_files WHERE file_id = ?1";
    let mut aff = HashSet::new();
    for b in bundles {
        let mut prev = None;
        for_rows!(&tx, prev_q, params![b.file_id] => |r| {
            prev = Some(([r_str(r, 0)?, r_str(r, 1)?, r_str(r, 2)?], r_str(r, 3)?, r_str(r, 4)?));
        });
        let has_off = b.checkpoint.is_some() || b.byte_offset > 0;
        let off = if has_off { b.byte_offset } else { b.file_size };
        let cp = b.checkpoint.clone().unwrap_or_else(|| {
            row_struct!(IndexedFileCheckpoint =>
                model: b.events.last().map(|e| e.model.clone()), project_path: b.project_path.clone(),
                title: b.title.clone(), origin: b.origin.clone(), native_session_id: b.native_session_id.clone(),
                native_created_at_us: b.native_created_at_us, prompt_count: b.prompts.len() as u32,
                last_prompt_snippet: b.prompts.last().map(|p| p.snippet.clone()), confirmed: true ; ..
            )
        });
        let cp_json = serde_json::to_string(&cp).unwrap_or_else(|_| "{}".into());
        sql_exec!(&tx, "INSERT INTO usage_index_files (file_id, agent_kind, storage_root, account_label, native_session_id, locator, format, origin, project_path, title, native_created_at_us, generation, published_generation, byte_offset, file_dev, file_ino, file_size, file_mtime_ns, anchor_sha256, parser_version, checkpoint_json, scan_state, error_code, scanned_at_us) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,1,1,?12,?13,?14,?15,?16,?17,?18,?19,'ready',NULL,?20) ON CONFLICT(file_id) DO UPDATE SET agent_kind=excluded.agent_kind, storage_root=excluded.storage_root, account_label=excluded.account_label, native_session_id=excluded.native_session_id, locator=excluded.locator, format=excluded.format, origin=IIF(excluded.origin != '' AND excluded.origin != 'unknown', excluded.origin, usage_index_files.origin), project_path=IIF(excluded.project_path IS NOT NULL AND excluded.project_path != '', excluded.project_path, usage_index_files.project_path), title=COALESCE(NULLIF(excluded.title, ''), usage_index_files.title), native_created_at_us=COALESCE(excluded.native_created_at_us, usage_index_files.native_created_at_us), generation=1, published_generation=1, byte_offset=excluded.byte_offset, file_dev=excluded.file_dev, file_ino=excluded.file_ino, file_size=excluded.file_size, file_mtime_ns=excluded.file_mtime_ns, anchor_sha256=COALESCE(excluded.anchor_sha256, usage_index_files.anchor_sha256), parser_version=excluded.parser_version, checkpoint_json=excluded.checkpoint_json, scan_state='ready', error_code=NULL, scanned_at_us=excluded.scanned_at_us" =>
            b.file_id, b.agent_kind, b.storage_root, b.account_label, b.native_session_id, b.locator, b.format, b.origin, b.project_path, b.title, b.native_created_at_us, off as i64, b.file_dev.map(|v| v as i64), b.file_ino.map(|v| v as i64), b.file_size as i64, b.file_mtime_ns, b.anchor_sha256, USAGE_PARSER_VERSION, cp_json, now_us)?;
        let is_append = b.append_only && prev.is_some();
        if !is_append {
            sql_exec!(&tx, "DELETE FROM usage_index_events WHERE file_id = ?1" => b.file_id)?;
            sql_exec!(&tx, "DELETE FROM usage_index_prompts WHERE file_id = ?1" => b.file_id)?;
        }
        for e in &b.events {
            sql_exec!(&tx, "INSERT INTO usage_index_events (file_id, generation, record_key, usage_at_us, model, project_path, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, total_tokens, cost_microusd, price_version, price_model, price_fallback, quality) VALUES (?1,1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,'snaildock-v1',?4,?12,'complete') ON CONFLICT(file_id, generation, record_key) DO UPDATE SET usage_at_us=IIF(excluded.total_tokens >= usage_index_events.total_tokens, excluded.usage_at_us, usage_index_events.usage_at_us), model=IIF(excluded.total_tokens >= usage_index_events.total_tokens AND excluded.model IS NOT NULL AND excluded.model != '', excluded.model, COALESCE(NULLIF(usage_index_events.model, ''), excluded.model)), project_path=IIF(excluded.project_path IS NOT NULL AND excluded.project_path != '', excluded.project_path, usage_index_events.project_path), input_tokens=IIF(excluded.total_tokens >= usage_index_events.total_tokens, excluded.input_tokens, usage_index_events.input_tokens), output_tokens=IIF(excluded.total_tokens >= usage_index_events.total_tokens, excluded.output_tokens, usage_index_events.output_tokens), cache_read_tokens=IIF(excluded.total_tokens >= usage_index_events.total_tokens, excluded.cache_read_tokens, usage_index_events.cache_read_tokens), cache_write_tokens=IIF(excluded.total_tokens >= usage_index_events.total_tokens, excluded.cache_write_tokens, usage_index_events.cache_write_tokens), total_tokens=IIF(excluded.total_tokens >= usage_index_events.total_tokens, excluded.total_tokens, usage_index_events.total_tokens), cost_microusd=IIF(excluded.total_tokens >= usage_index_events.total_tokens, excluded.cost_microusd, usage_index_events.cost_microusd), price_model=IIF(excluded.total_tokens >= usage_index_events.total_tokens, excluded.price_model, usage_index_events.price_model), price_fallback=IIF(excluded.total_tokens >= usage_index_events.total_tokens, excluded.price_fallback, usage_index_events.price_fallback)" =>
                b.file_id, e.record_key, e.usage_at_us, e.model, e.project_path, e.input_tokens as i64, e.output_tokens as i64, e.cache_read_tokens as i64, e.cache_write_tokens as i64, e.total_tokens as i64, e.cost_microusd as i64, i64::from(e.price_fallback))?;
        }
        for p in &b.prompts {
            let pp = non_empty_or(&p.project_path, &b.project_path);
            sql_exec!(&tx, "INSERT OR REPLACE INTO usage_index_prompts (file_id, prompt_seq, byte_offset, byte_len, line_number, created_at_us, project_path, snippet) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)" =>
                b.file_id, p.prompt_seq as i64, p.byte_offset as i64, p.byte_len as i64, p.line_number as i64, p.created_at_us, pp, p.snippet)?;
        }
        let mut rollup = !is_append || !b.events.is_empty();
        if b.agent_kind == "agy" && b.locator.ends_with("/transcript_full.jsonl") {
            let q = "DELETE FROM usage_index_files WHERE agent_kind = 'agy' AND storage_root = ?1 AND native_session_id = ?2 AND file_id != ?3 AND locator LIKE '%/transcript.jsonl'";
            rollup |= sql_exec!(&tx, q => b.storage_root, b.native_session_id, b.file_id)? > 0;
        }
        if !b.project_path.is_empty() {
            let q1 = "UPDATE usage_index_events SET project_path = ?2 WHERE file_id = ?1 AND (project_path IS NULL OR project_path = '')";
            let q2 = "UPDATE usage_index_prompts SET project_path = ?2 WHERE file_id = ?1 AND project_path = ''";
            rollup |= sql_exec!(&tx, q1 => b.file_id, b.project_path)? > 0;
            let _ = sql_exec!(&tx, q2 => b.file_id, b.project_path);
        }
        let key = [&b.agent_kind, &b.storage_root, &b.native_session_id].map(String::clone);
        if let Some((ok, op, ot)) = prev {
            if ok != key {
                aff.insert(ok);
                rollup = true;
            } else {
                let tc = b.title.as_deref().is_some_and(|t| !t.is_empty() && ot != t);
                rollup |= (!b.project_path.is_empty() && op != b.project_path) || tc;
            }
        }
        if rollup {
            aff.insert(key);
        }
    }
    #[derive(Default)]
    struct SessionDayRollup {
        origin: String,
        title: Option<String>,
        counts: Counts,
        priced_records: u64,
        fallback_records: u64,
        request_count: u64,
        last_usage_at_us: i64,
    }
    let ev_w = "f.agent_kind = ?1 AND f.storage_root = ?2 AND f.native_session_id = ?3";
    for [ag, root, sid] in aff {
        let skey = format!("{ag}\x1f{root}\x1f{sid}");
        sql_exec!(&tx, "DELETE FROM usage_index_session_days WHERE session_key = ?1" => skey)?;
        let mut rollups: HashMap<(String, String, String), SessionDayRollup> = HashMap::new();
        for ev in fetch_events(&tx, ev_w, params![ag, root, sid], now_us, "unknown")? {
            let dt = Local.timestamp_micros(ev.usage_us).single().unwrap_or(now);
            let day = dt.date_naive().to_string();
            let ru = rollups.entry((day, ev.model, ev.proj)).or_default();
            fill_empty(&mut ru.origin, ev.origin);
            ru.title = ru.title.take().or(ev.title);
            ru.counts.add(ev.c);
            ru.request_count += 1;
            ru.last_usage_at_us = ru.last_usage_at_us.max(ev.usage_us);
            ru.fallback_records += u64::from(ev.is_fallback);
            ru.priced_records += u64::from(!ev.is_fallback && ev.c.0[5] > 0);
        }
        for ((day, model, proj), ru) in rollups {
            let (o, d) = (non_empty_or(&ru.origin, "cli"), ru.counts.0);
            sql_exec!(&tx, "INSERT OR REPLACE INTO usage_index_session_days (timezone, session_key, day, model, project_path, agent_kind, storage_root, native_session_id, origin, title, total_tokens, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, cost_microusd, priced_records, fallback_records, request_count, last_usage_at_us) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20)" =>
                tz, skey, day, model, proj, ag, root, sid, o, ru.title, d[4] as i64, d[0] as i64, d[1] as i64, d[2] as i64, d[3] as i64, d[5] as i64, ru.priced_records as i64, ru.fallback_records as i64, ru.request_count.max(1) as i64, ru.last_usage_at_us)?;
        }
    }
    tx.commit()?;
    let _ = conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
    Ok(bundles.len())
}

macro_rules! json_store_accessors {
    ($($load:ident / $save:ident / $enq:ident : $ty:ty => $file:literal;)*) => {$(
        pub fn $load(&self) -> $ty { self.load_json_or_default($file) }
        pub fn $save(&self, v: &$ty) -> Result<()> { self.save_json_atomic($file, v) }
        pub fn $enq(&self, v: $ty) {
            self.enqueue(WriteCmd::Coalesced($file, Box::new(move |w| { let _ = w.save_json_atomic($file, &v); })));
        }
    )*};
}

impl SnailDockStorage {
    pub fn open_default() -> Result<Self> {
        Self::open_at(&app_data_dir())
    }
    pub fn open_at(dir: &Path) -> Result<Self> {
        let db = dir.join("usage-index.db");
        if is_storage_standby_readonly() {
            let open_ro = || -> Result<Connection> {
                if db.is_file() {
                    let c = Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
                    c.set_prepared_statement_cache_capacity(64);
                    c.execute_batch(
                        "PRAGMA query_only=ON; PRAGMA busy_timeout=2500; PRAGMA cache_size=-2048;",
                    )?;
                    Ok(c)
                } else {
                    let c = Connection::open_in_memory()?;
                    c.execute_batch(include_str!("schema_usage_index.sql"))?;
                    c.execute_batch("PRAGMA query_only=ON;")?;
                    Ok(c)
                }
            };
            let w = open_ro()?;
            let r = open_ro()?;
            return Ok(row_struct!(Self =>
                data_dir: dir.to_path_buf(), usage_conn: Arc::new(Mutex::new(w)),
                usage_reader: Arc::new(Mutex::new(r)),
                orchestration_file_sig: Default::default(), async_writer: Default::default(),
                standby_opened_readonly: Arc::new(AtomicBool::new(true))
            ));
        }
        let (w, r) = Self::open_rw_connections(dir)?;
        Ok(row_struct!(Self =>
            data_dir: dir.to_path_buf(), usage_conn: Arc::new(Mutex::new(w)),
            usage_reader: Arc::new(Mutex::new(r)),
            orchestration_file_sig: Default::default(), async_writer: Default::default(),
            standby_opened_readonly: Arc::new(AtomicBool::new(false))
        ))
    }

    fn open_rw_connections(dir: &Path) -> Result<(Connection, Connection)> {
        std::fs::create_dir_all(dir)?;
        let db = dir.join("usage-index.db");
        let w = Connection::open(&db)?;
        w.set_prepared_statement_cache_capacity(64);
        w.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA foreign_keys=ON; PRAGMA busy_timeout=2500; PRAGMA journal_size_limit=16777216; PRAGMA cache_size=-2048;")?;
        w.execute_batch(include_str!("schema_usage_index.sql"))?;
        let _ = sql_exec!(w, "INSERT OR IGNORE INTO usage_index_meta (key, value) VALUES ('schema_version', '1'), ('index_revision', '0')");
        let _ = sql_exec!(w, "INSERT OR REPLACE INTO usage_index_meta (key, value) VALUES ('rollup_tz', ?1)" => Local::now().format("%:z").to_string());
        let r = Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        r.set_prepared_statement_cache_capacity(64);
        let rp = "PRAGMA query_only=ON; PRAGMA busy_timeout=2500; PRAGMA cache_size=-2048;";
        r.execute_batch(rp)?;
        Ok((w, r))
    }

    /// Upgrade a Standby-opened read-only `SnailDockStorage` instance into the single active
    /// read-write storage owner AFTER acquiring `.instance.lock` and writing `Committed`.
    pub fn promote_to_active_writer(&self) -> Result<()> {
        set_storage_standby_readonly(false);
        if self.standby_opened_readonly.load(AtomicOrd::Acquire) {
            let (w, r) = Self::open_rw_connections(&self.data_dir)?;
            *self.usage_conn.lock() = w;
            *self.usage_reader.lock() = r;
            self.standby_opened_readonly.store(false, AtomicOrd::Release);
        }
        Ok(())
    }

    fn writer_handle(&self) -> &WriterHandle {
        self.async_writer.get_or_init(|| {
            let (tx, rx) = mpsc::channel();
            let worker = row_struct!(Self =>
                data_dir: self.data_dir.clone(), usage_conn: Arc::clone(&self.usage_conn),
                usage_reader: Arc::clone(&self.usage_reader),
                orchestration_file_sig: Arc::clone(&self.orchestration_file_sig),
                async_writer: Default::default(),
                standby_opened_readonly: Arc::clone(&self.standby_opened_readonly)
            );
            let tb = std::thread::Builder::new().name("snaildock-db-writer".into());
            let jh = tb.spawn(move || drain_writer(worker, rx)).expect("spawn");
            row_struct!(WriterHandle => tx: Some(tx), join: Some(jh))
        })
    }
    fn enqueue(&self, cmd: WriteCmd) {
        if is_storage_standby_readonly() {
            return;
        }
        if let Some(ref tx) = self.writer_handle().tx {
            let _ = tx.send(cmd);
        }
    }
    fn enqueue_task(&self, f: impl FnOnce(&Self) + Send + 'static) {
        self.enqueue(WriteCmd::Task(Box::new(f)));
    }
    pub fn flush_async_writes(&self) {
        let cur = std::thread::current().id();
        let ok = |h: &&WriterHandle| h.join.as_ref().is_some_and(|j| j.thread().id() != cur);
        let h = self.async_writer.get().filter(ok);
        if let Some(tx) = h.and_then(|h| h.tx.as_ref()) {
            let (a, b) = mpsc::channel();
            if tx.send(WriteCmd::Flush(a)).is_ok() {
                let _ = b.recv();
            }
        }
    }

    pub fn load_settings(&self) -> Settings {
        let mut s: Settings = self.load_json_or_default("settings.json");
        s.sanitize_loaded();
        s
    }
    pub fn save_settings(&self, v: &Settings) -> Result<()> {
        self.save_json_atomic("settings.json", v)
    }
    pub fn enqueue_save_settings(&self, v: Settings) {
        self.enqueue(WriteCmd::Coalesced(
            "settings.json",
            Box::new(move |w| {
                let _ = w.save_json_atomic("settings.json", &v);
            }),
        ));
    }

    json_store_accessors! {
        load_workspace_state / save_workspace_state / enqueue_save_workspace_state : WorkspacePersistState => "workspace_state.json";
        load_session_worktrees / save_session_worktrees / enqueue_save_session_worktrees : WorktreeStoreFile => "session_worktrees.json";
    }

    pub fn load_trusted_worktree_configs(&self) -> TrustedWorktreeConfigs {
        self.load_json_or_default("trusted_worktree_configs.json")
    }
    pub fn enqueue_save_trusted_worktree_configs(&self, v: TrustedWorktreeConfigs) {
        self.enqueue(WriteCmd::Coalesced(
            "trusted_worktree_configs.json",
            Box::new(move |w| {
                let _ = w.save_json_atomic("trusted_worktree_configs.json", &v);
            }),
        ));
    }

    pub fn enqueue_touch_frecency(&self, dir_path: String) {
        self.enqueue_task(move |w| drop(w.touch_frecency(&dir_path)));
    }
    pub fn enqueue_delete_terminal_history(&self, session_id: String) {
        if !session_id.trim().is_empty() {
            self.enqueue_task(move |w| w.delete_terminal_history(&session_id));
        }
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }
    pub fn frecency_db_path(&self) -> PathBuf {
        self.data_dir.join(SHELL_JUMP_DB_FILENAME)
    }
    fn load_json_or_default<T: for<'de> Deserialize<'de> + Default>(&self, file: &str) -> T {
        self.flush_async_writes();
        read_json(&self.data_dir.join(file))
    }
    fn save_json_atomic<T: Serialize>(&self, file: &str, value: &T) -> Result<()> {
        if is_storage_standby_readonly() {
            return Ok(());
        }
        let bytes = serde_json::to_vec_pretty(value)?;
        write_atomic(&self.data_dir.join(file), &bytes)
    }
    fn term_path(&self, sid: &str) -> Option<PathBuf> {
        let name = format!("{}.ansi", sanitize_component(sid));
        (!sid.trim().is_empty()).then(|| self.data_dir.join("terminal_history").join(name))
    }
    pub fn save_terminal_history(&self, session_id: &str, ansi_bytes: &[u8]) -> Result<()> {
        if is_storage_standby_readonly() {
            return Ok(());
        }
        let (Some(path), false) = (self.term_path(session_id), ansi_bytes.is_empty()) else {
            return Ok(());
        };
        let mut payload = ansi_bytes;
        if payload.len() > 2 * 1024 * 1024 {
            let cut = payload.len() - 2 * 1024 * 1024;
            let nl = payload[cut..].iter().position(|&b| b == b'\n');
            payload = nl.map_or(&payload[cut..], |i| &payload[cut + i + 1..]);
        }
        write_atomic(&path, payload)
    }
    pub fn load_terminal_history(&self, session_id: &str) -> Option<Vec<u8>> {
        let path = self.term_path(session_id)?;
        self.flush_async_writes();
        std::fs::read(path).ok().filter(|b| !b.is_empty())
    }
    pub fn delete_terminal_history(&self, session_id: &str) {
        if is_storage_standby_readonly() {
            return;
        }
        if let Some(p) = self.term_path(session_id) {
            let _ = std::fs::remove_file(p);
        }
    }

    pub fn write_orchestration_pr_diff(&self, r: &str, p: &str, v: u64, d: &str) -> Result<String> {
        if is_storage_standby_readonly() {
            anyhow::bail!("storage is fenced read-only during standby/handoff");
        }
        let (r, p) = (sanitize_component(r), sanitize_component(p));
        let rel = format!("orchestration_diffs/{r}/{p}-v{}.diff", v.max(1));
        write_atomic(&self.data_dir.join(&rel), d.as_bytes())?;
        Ok(rel)
    }
    pub fn read_orchestration_pr_diff_from_data_dir(
        dir: &Path,
        artifact_path: &str,
    ) -> std::io::Result<Option<String>> {
        let p = Path::new(artifact_path.trim());
        let root = dir.join("orchestration_diffs");
        if p.as_os_str().is_empty() || p.components().any(|c| c == Component::ParentDir) {
            return Ok(None);
        }
        let abs_ok = p.is_absolute() && p.starts_with(&root) && p != root;
        let rel = p.strip_prefix("orchestration_diffs").ok();
        let norm = |r: &Path| {
            !r.as_os_str().is_empty() && r.components().all(|c| matches!(c, Component::Normal(_)))
        };
        let full = match (abs_ok, !p.is_absolute() && rel.is_some_and(norm)) {
            (true, _) => p.to_path_buf(),
            (_, true) => dir.join(p),
            _ => return Ok(None),
        };
        let canon_root = std::fs::canonicalize(&root)?;
        let canon_full = std::fs::canonicalize(&full)?;
        if !canon_full.starts_with(&canon_root) || canon_full == canon_root || !canon_full.is_file()
        {
            return Ok(None);
        }
        std::fs::read_to_string(canon_full).map(Some)
    }
    #[cfg(test)]
    pub fn read_orchestration_pr_diff(&self, artifact_path: &str) -> Option<String> {
        let r = Self::read_orchestration_pr_diff_from_data_dir(&self.data_dir, artifact_path);
        r.ok().flatten()
    }

    fn check_orch(&self, path: &Path, bytes: &[u8]) -> OrchRes {
        let too_new = |ver: u64| {
            (true, format!("{ORCH_FILE} 版本过高（schema_version={ver}，当前仅支持至 v{ORCH_VER}），已拒绝加载并保护原文件不被覆盖"))
        };
        match serde_json::from_slice::<OrchestrationStoreFile>(bytes) {
            Ok(s) if s.schema_version > ORCH_VER => Err(too_new(s.schema_version as u64)),
            Ok(mut s) => {
                if s.schema_version == 0 {
                    s.schema_version = ORCH_VER;
                }
                Ok(s)
            }
            Err(err) => {
                let v = serde_json::from_slice::<serde_json::Value>(bytes).ok();
                let raw_ver = v.and_then(|x| x["schema_version"].as_u64());
                if let Some(ver) = raw_ver.filter(|&v| v > ORCH_VER as u64) {
                    return Err(too_new(ver));
                }
                if is_storage_standby_readonly() {
                    return Err((true, format!("{ORCH_FILE} 损坏（{err}），待命只读模式跳过备份与覆盖")));
                }
                let ts = chrono::Utc::now().timestamp();
                let bk = self.data_dir.join(format!("{ORCH_FILE}.corrupt-{ts}"));
                match std::fs::copy(path, &bk) {
                    Ok(_) => Err((false, format!("{ORCH_FILE} 损坏（{err}），已自动备份至 {}", bk.display()))),
                    Err(ce) => Err((true, format!("{ORCH_FILE} 损坏（{err}），且备份失败（{ce}），已保留原文件并禁止静默覆盖"))),
                }
            }
        }
    }
    pub fn load_orchestration_runs_checked(&self) -> (OrchestrationStoreFile, Option<String>) {
        let path = self.data_dir.join(ORCH_FILE);
        if !path.exists() {
            return (Default::default(), None);
        }
        let sig = file_sig(&path);
        let b = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) => {
                let m = format!("读取 {ORCH_FILE} 失败：{e}");
                return (Default::default(), Some(m));
            }
        };
        match self.check_orch(&path, &b) {
            Ok(s) => {
                *self.orchestration_file_sig.lock() = sig;
                (s, None)
            }
            Err((_, m)) => (Default::default(), Some(m)),
        }
    }
    pub fn save_orchestration_runs(&self, store: &OrchestrationStoreFile) -> Result<()> {
        if is_storage_standby_readonly() {
            return Ok(());
        }
        let v = store.schema_version;
        if v > ORCH_VER {
            anyhow::bail!(
                "拒绝写入未知高版本 orchestration_runs（schema_version={v} > v{ORCH_VER}）"
            );
        }
        let path = self.data_dir.join(ORCH_FILE);
        let mut guard = self.orchestration_file_sig.lock();
        let sig = file_sig(&path);
        if !(sig.is_some() && *guard == sig) && path.exists() {
            let raw = std::fs::read(&path)
                .map_err(|e| anyhow::anyhow!("读取现有 {ORCH_FILE} 失败，拒绝覆盖：{e}"))?;
            if let Err((true, msg)) = self.check_orch(&path, &raw) {
                anyhow::bail!("{msg}");
            }
        }
        let ver = if v == 0 { ORCH_VER } else { v };
        let body = serde_json::json!({ "schema_version": ver, "runs": &store.runs });
        write_atomic(&path, &serde_json::to_vec_pretty(&body)?)?;
        *guard = file_sig(&path);
        Ok(())
    }
    #[cfg(test)]
    pub fn load_frecency(&self) -> StoredFrecencyIndex {
        self.load_json_or_default(SHELL_JUMP_DB_FILENAME)
    }
    pub fn touch_frecency(&self, dir_path: &str) -> Result<()> {
        if is_storage_standby_readonly() {
            return Ok(());
        }
        let path = self.frecency_db_path();
        snaildock_sys::with_advisory_lock(&path, || {
            let mut idx: StoredFrecencyIndex = read_json(&path);
            let now = Local::now().timestamp();
            let norm = StoredFrecencyIndex::normalize_path(dir_path);
            for e in &idx.entries {
                if e.path == norm && now - e.last_accessed < 60 {
                    return Ok(());
                }
            }
            idx.touch(&norm, now);
            write_atomic(&path, &serde_json::to_vec_pretty(&idx)?)
        })
    }
    #[cfg(test)]
    pub fn usage_table_row_counts(&self) -> Result<(usize, usize, usize, usize)> {
        let c = self.usage_reader.lock();
        let n = |t| query_count(&c, &format!("SELECT COUNT(*) FROM usage_index_{t}"), &[]);
        Ok((n("meta"), n("files"), n("events"), n("session_days")))
    }

    pub fn known_indexed_file_states(&self) -> HashMap<String, KnownIndexedFileState> {
        let (conn, mut out) = (self.usage_reader.lock(), HashMap::new());
        let sql = "SELECT locator, file_id, byte_offset, file_dev, file_ino, file_size, file_mtime_ns, anchor_sha256, checkpoint_json FROM usage_index_files WHERE scan_state = 'ready' AND parser_version = ?1";
        for_rows!(&conn, sql, params![USAGE_PARSER_VERSION] => |r| {
            let st = row_struct!(KnownIndexedFileState =>
                file_id: r_str(r, 1)?, byte_offset: r_u64(r, 2)?,
                file_dev: r.get::<_, Option<i64>>(3)?.map(|v| v as u64),
                file_ino: r.get::<_, Option<i64>>(4)?.map(|v| v as u64),
                file_size: r_u64(r, 5)?, file_mtime_ns: r.get(6)?, anchor_sha256: r_opt(r, 7)?,
                checkpoint: serde_json::from_str(&r_str(r, 8)?).unwrap_or_default()
            );
            out.insert(r_str(r, 0)?, st);
        });
        out
    }

    pub fn ingest_indexed_files(&self, bundles: &[IndexedFileBundle]) -> Result<usize> {
        if bundles.is_empty() || is_storage_standby_readonly() {
            return Ok(0);
        }
        ingest_bundles(&mut self.usage_conn.lock(), bundles)
    }

    pub fn query_dashboard_filtered(
        &self,
        period: DashboardPeriod,
        day_override: Option<&str>,
        agent_filter: Option<&str>,
        account_filter: Option<&str>,
        project_filter: Option<&str>,
        search_query: &str,
    ) -> DashboardSnapshot {
        let today = Local::now().date_naive();
        let (start_opt, end_date) = period.date_bounds(today);
        let ov_s = day_override.map(str::to_string);
        let start_s = ov_s.clone().or_else(|| start_opt.map(|d| d.to_string()));
        let end_s = ov_s.unwrap_or_else(|| end_date.to_string());
        let filter = row_struct!(UsageFilter =>
            agent: agent_filter.filter(|s| !s.is_empty()), account: account_filter.filter(|s| !s.is_empty()),
            project: project_filter.filter(|s| !s.is_empty()), q_lower: search_query.trim().to_ascii_lowercase());
        let hm_start = heatmap_start_date(today);
        let (hm_s, today_s) = (hm_start.to_string(), today.to_string());
        let mut a = DashAcc::default();
        let pricing = PricingCatalog::global();
        let conn = self.usage_reader.lock();
        let (mut labels, mut tzs) = (HashMap::new(), Vec::new());
        for_rows!(&conn, "SELECT DISTINCT storage_root, account_label FROM usage_index_files", [] => |r| {
            labels.insert(r_str(r, 0)?, r_str(r, 1)?);
        });
        for_rows!(&conn, "WITH RECURSIVE tzs(tz) AS (SELECT MIN(timezone) FROM usage_index_session_days UNION ALL SELECT (SELECT MIN(timezone) FROM usage_index_session_days WHERE timezone > tzs.tz) FROM tzs WHERE tzs.tz IS NOT NULL) SELECT tz FROM tzs WHERE tz IS NOT NULL", [] => |r| {
            tzs.push(r_str(r, 0)?);
        });
        let (af, pf) = (filter.agent.unwrap_or(""), filter.project.unwrap_or(""));
        let hm_c = ["", "AND agent_kind = ?5"][usize::from(!af.is_empty())];
        let hm_sql = format!("SELECT day, storage_root, native_session_id, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, total_tokens, cost_microusd FROM usage_index_session_days WHERE timezone = ?1 AND day BETWEEN ?2 AND ?3 AND (?4 = '' OR project_path = ?4) {hm_c} ORDER BY day ASC, model ASC, project_path ASC");
        let sc = ["", " AND day >= ?3"][usize::from(start_s.is_some())];
        let ac_s = format!(" AND agent_kind = ?{}", 3 + usize::from(start_s.is_some()));
        let ac = ["", ac_s.as_str()][usize::from(filter.agent.is_some())];
        let dsql = format!("SELECT day, agent_kind, storage_root, native_session_id, origin, title, model, project_path, session_key, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, total_tokens, cost_microusd, request_count FROM usage_index_session_days WHERE timezone = ?1 AND day <= ?2{sc}{ac} ORDER BY day ASC, model ASC, project_path ASC");
        for tz_key in &tzs {
            let mut hm_p = vec![tz_key.as_str(), &hm_s, &today_s, pf];
            hm_p.extend(filter.agent);
            for_rows!(&conn, &hm_sql, rusqlite::params_from_iter(hm_p) => |r| {
                let (day, root, _nsid) = (r_str(r, 0)?, r_str(r, 1)?, r_str(r, 2)?);
                if filter.account.is_none_or(|f| f == label_for(&labels, &root)) {
                    let eff = Counts::from_row(r, 3)?;
                    let e = a.heat.entry(day).or_default();
                    (e.0, e.1) = (e.0 + eff.0[4], e.1 + eff.0[5]);
                }
            });
            let mut dp = vec![tz_key.as_str(), &end_s];
            dp.extend(start_s.as_deref());
            dp.extend(filter.agent);
            for_rows!(&conn, &dsql, rusqlite::params_from_iter(dp) => |r| {
                let (day, ag, root, nsid) = (r_str(r, 0)?, r_str(r, 1)?, r_str(r, 2)?, r_str(r, 3)?);
                let (orig, title, model, proj, skey) = (r_str(r, 4)?, r_opt(r, 5)?, r_str(r, 6)?, r_str(r, 7)?, r_str(r, 8)?);
                let acct = label_for(&labels, &root);
                if !filter.matches(&ag, acct, &proj, &model, title.as_deref().unwrap_or("")) { return Ok(()); }
                let (eff, reqs) = (Counts::from_row(r, 9)?, r_u64(r, 15)?);
                let d = eff.0;
                if d[4] > 0 && d[5] == 0 && pricing.lookup_with_match(&model).is_none() {
                    a.unpriced.insert(model.clone());
                    a.unpriced_tokens += d[4];
                }
                a.tot.add(eff);
                add_bk(&mut a.by_day, day.clone(), eff, &skey);
                add_bk(a.by_ag_day.entry(ag.clone()).or_default(), day.clone(), eff, &skey);
                add_bk(&mut a.by_agent, ag.clone(), eff, &skey);
                add_bk(&mut a.by_acct, (acct.into(), ag.clone()), eff, &skey);
                if !proj.is_empty() { add_bk(&mut a.by_proj, proj.clone(), eff, &skey); }
                add_m(&mut a.by_model, model.clone(), eff, reqs);
                let (sess, smap) = a.by_sess.entry(skey.clone()).or_insert_with(|| {
                    (row_struct!(SessionUsageSummary =>
                        session_key: skey, native_session_id: nsid, day: day.clone(), agent_kind: ag,
                        account_label: acct.to_string(), origin: orig, model: model.clone(),
                        project_path: proj, title: title.clone() ; ..
                    ), BTreeMap::new())
                });
                if day > sess.day { sess.day = day; }
                sess.title = sess.title.take().or(title);
                (sess.total_tokens, sess.cost_microusd, sess.request_count) =
                    (sess.total_tokens + d[4], sess.cost_microusd + d[5], sess.request_count + reqs);
                add_m(smap, model, eff, reqs);
            });
        }
        let sd = day_override.map(str::to_string).or_else(|| match period {
            DashboardPeriod::Today => Some(today_s),
            DashboardPeriod::Yesterday => Some((today - Duration::days(1)).to_string()),
            _ => None,
        });
        let hourly = sd
            .as_deref()
            .map_or_else(Default::default, |d| query_hourly(&conn, d, &filter));
        drop(conn);
        let days_of = |s: NaiveDate, e: NaiveDate| {
            (0..=(e - s).num_days()).map(move |i| (s + Duration::days(i)).to_string())
        };
        let (mut active_days, mut heatmap_days) = (0, Vec::new());
        for k in days_of(hm_start, today) {
            let (t, c) = a.heat.get(&k).copied().unwrap_or((0, 0));
            active_days += usize::from(t > 0);
            heatmap_days.push((k, t, c));
        }
        let d = a.tot.0;
        let chr = (d[2] as f64 / (d[0] + d[2] + d[3]).max(1) as f64) * 100.0;
        let daily_bars: Vec<_> = if let Some(ov) = day_override {
            vec![day_bar(&a.by_day, ov)]
        } else if let Some(sd) = start_opt.filter(|s| (end_date - *s).num_days() <= 35) {
            let it = days_of(sd, end_date);
            it.map(|k| day_bar(&a.by_day, &k)).collect()
        } else {
            a.by_day.keys().map(|k| day_bar(&a.by_day, k)).collect()
        };
        let daily_bars_by_agent = sorted_vec!(a.by_ag_day => |(ag, dm)| {
            let ser: Vec<_> = daily_bars.iter().map(|b| day_bar(&dm, &b.0)).collect();
            (ag, ser)
        }; by |x| x.1.iter().map(|b| b.1).sum::<u64>(), |x| &x.0);
        let by_session = sorted_vec!(a.by_sess.into_values() => |(mut s, mm)| {
            s.models = sorted_models(mm, true);
            if let Some(m) = s.models.first() { s.model = m.0.clone(); }
            s
        }; by |x| x.total_tokens, |x| &x.session_key);
        row_struct!(DashboardSnapshot =>
            input_tokens: d[0], output_tokens: d[1], cache_read_tokens: d[2], cache_write_tokens: d[3],
            total_tokens: d[4], cost_microusd: d[5], unpriced_model_count: a.unpriced.len(),
            unpriced_tokens: a.unpriced_tokens, session_count: by_session.len(),
            active_days: active_days, cache_hit_rate: chr, heatmap_days: heatmap_days,
            daily_bars: daily_bars, daily_bars_by_agent: daily_bars_by_agent,
            hourly_bars: hourly.0, hourly_bars_by_agent: hourly.1,
            by_model: sorted_models(a.by_model, false),
            by_agent: sorted_vec!(a.by_agent => |(k, v)| (k, v.0, v.1, v.2.len()); by |x| x.1, |x| &x.0),
            by_account: sorted_vec!(a.by_acct => |(k, v)| (k.0, k.1, v.0, v.1, v.2.len()); by |x| x.2, |x| &x.0),
            by_project: sorted_vec!(a.by_proj => |(k, v)| (k, v.0, v.1, v.2.len()); by |x| x.1, |x| &x.0),
            by_session: by_session
        )
    }

    pub fn query_recent_native_sessions(
        &self,
        project_path: Option<&str>,
        limit: usize,
    ) -> Vec<RecentNativeSessionRecord> {
        if limit == 0 {
            return Vec::new();
        }
        let (conn, lim, mut out) = (self.usage_reader.lock(), limit as i64, Vec::new());
        let proj = project_path.filter(|p| !p.trim().is_empty());
        let mut cond = "native_session_id != '' AND project_path != ''";
        let mut grp = "agent_kind, native_session_id, project_path";
        let mut p: Vec<&dyn ToSql> = vec![&lim];
        if let Some(ref pr) = proj {
            cond = "project_path = ?2 AND native_session_id != ''";
            grp = "agent_kind, native_session_id";
            p.push(pr);
        }
        let sql = format!("SELECT native_session_id, agent_kind, project_path, COALESCE(MAX(CASE WHEN title IS NOT NULL AND title != '' THEN title END), ''), COALESCE(MAX(CASE WHEN model IS NOT NULL AND model != '' THEN model END), ''), SUM(total_tokens), SUM(cost_microusd), MAX(last_usage_at_us), MAX(day) FROM usage_index_session_days WHERE {cond} GROUP BY {grp} ORDER BY MAX(last_usage_at_us) DESC, MAX(day) DESC, SUM(total_tokens) DESC LIMIT ?1");
        for_rows!(&conn, &sql, p.as_slice() => |r| {
            let (title_raw, last_us, last_day) = (r_str(r, 3)?, r.get::<_, i64>(7)?, r_str(r, 8)?);
            let fb = || NaiveDate::parse_from_str(&last_day, "%Y-%m-%d").ok().and_then(|d| local_us(d, 12, 0)).unwrap_or(0);
            let us = if last_us > 0 { last_us } else { fb() };
            out.push(row_struct!(RecentNativeSessionRecord =>
                native_session_id: r_str(r, 0)?, agent_kind: r_str(r, 1)?, project_path: r_str(r, 2)?,
                title: (!title_raw.trim().is_empty()).then_some(title_raw), model: r_str(r, 4)?,
                total_tokens: r_u64(r, 5)?, cost_microusd: r_u64(r, 6)?, updated_at_epoch: us / 1_000_000
            ));
        });
        out
    }

    pub fn query_indexed_prompts(
        &self,
        query: &str,
        scope_project: Option<&str>,
        limit: usize,
    ) -> IndexedPromptQueryOutput {
        const P_SEL: &str = "SELECT f.native_session_id, f.agent_kind, f.locator, COALESCE(NULLIF(p.project_path, ''), f.project_path, ''), f.title, p.prompt_seq, p.byte_offset, p.byte_len, p.line_number, p.created_at_us, p.snippet FROM usage_index_prompts p JOIN usage_index_files f ON f.file_id = p.file_id WHERE";
        const PL_SEL: &str = "SELECT f.native_session_id, f.agent_kind, f.locator, COALESCE(f.project_path, ''), f.title, 0, 0, 0, 0, COALESCE(f.native_created_at_us, f.scanned_at_us), '' FROM usage_index_files f WHERE";
        let conn = self.usage_reader.lock();
        let v3_q = "SELECT EXISTS(SELECT 1 FROM usage_index_files WHERE scan_state = 'ready' AND parser_version = ?1 LIMIT 1)";
        let has_v3 = query_count(&conn, v3_q, &[&USAGE_PARSER_VERSION]) != 0;
        let mut out = row_struct!(IndexedPromptQueryOutput => has_v3_indexed_files: has_v3 ; ..);
        if !has_v3 {
            return out;
        }
        let scope = scope_project.map(str::trim).filter(|s| !s.is_empty());
        let i = usize::from(scope.is_some());
        let p_c = ["", "WHERE project_path = ?1"][i];
        let f_c = ["WHERE", "WHERE project_path = ?1 AND"][i];
        let sp: Vec<&dyn ToSql> = scope.as_ref().map_or(Vec::new(), |p| vec![p as &dyn ToSql]);
        let q1 = format!("SELECT COUNT(*) FROM usage_index_prompts {p_c}");
        let q2 = format!("SELECT COUNT(DISTINCT native_session_id) FROM usage_index_files {f_c} native_session_id != ''");
        out.total_indexed_prompts = query_count(&conn, &q1, &sp);
        out.total_indexed_sessions = query_count(&conn, &q2, &sp);
        if limit == 0 {
            return out;
        }
        let run = |sql: &str, extra: &[&dyn ToSql], dst: &mut Vec<IndexedPromptSearchRow>| {
            let mut ps = extra.to_vec();
            if let Some(ref p) = scope {
                ps.push(p as &dyn ToSql);
            }
            for_rows!(&conn, sql, ps.as_slice() => |r| {
                dst.push(row_struct!(IndexedPromptSearchRow =>
                    native_session_id: r_str(r, 0)?, agent_kind: r_str(r, 1)?, locator: r_str(r, 2)?,
                    project_path: r_str(r, 3)?, session_title: r_ne(r, 4)?, prompt_seq: r_u64(r, 5)? as u32,
                    byte_offset: r_u64(r, 6)?, byte_len: r_u64(r, 7)? as u32, line_number: r_u64(r, 8)? as usize,
                    created_at_us: r.get(9)?, snippet: r_str(r, 10)?
                ));
            });
        };
        let (cap, q, ns) = (
            limit.max(1) as i64,
            query.trim(),
            "f.native_session_id != ''",
        );
        if q.is_empty() {
            let c = ["", "p.project_path = ?2 AND"][i];
            let s = format!("{P_SEL} {c} {ns} ORDER BY p.created_at_us DESC LIMIT ?1");
            run(&s, &[&cap], &mut out.rows);
            return out;
        }
        let esc = q.replace('\\', "\\\\").replace('%', "\\%");
        let pat = format!("%{}%", esc.replace('_', "\\_"));
        let pc = ["", "p.project_path = ?3 AND"][i];
        let fc = ["", "f.project_path = ?3 AND"][i];
        let tiers = [
            (format!("{P_SEL} {pc} {ns} AND p.snippet LIKE ?1 ESCAPE '\\' ORDER BY p.created_at_us DESC LIMIT ?2"), None),
            (format!("{P_SEL} {pc} {ns} AND NOT (p.snippet LIKE ?1 ESCAPE '\\') AND (COALESCE(f.title, '') LIKE ?1 ESCAPE '\\' OR COALESCE(NULLIF(p.project_path, ''), f.project_path, '') LIKE ?1 ESCAPE '\\') ORDER BY p.created_at_us DESC LIMIT ?2"), None),
            (format!("{PL_SEL} {fc} {ns} AND NOT EXISTS (SELECT 1 FROM usage_index_prompts p WHERE p.file_id = f.file_id) AND (COALESCE(f.title, '') LIKE ?1 ESCAPE '\\' OR COALESCE(f.project_path, '') LIKE ?1 ESCAPE '\\') ORDER BY COALESCE(f.native_created_at_us, f.scanned_at_us) DESC LIMIT ?2"), Some(32i64)),
        ];
        for (sql, fixed) in tiers {
            let rem = cap - out.rows.len() as i64;
            if rem > 0 {
                let lim = fixed.map_or(rem, |f| rem.min(f));
                run(&sql, &[&pat, &lim], &mut out.rows);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use DashboardPeriod as P;

    static TEST_FENCE_LOCK: Mutex<()> = Mutex::new(());

    records! { local Ctx { dir: PathBuf; s: SnailDockStorage; today: NaiveDate; day: String; ts: i64; _guard: parking_lot::MutexGuard<'static, ()>; } }
    impl Drop for Ctx {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
    impl Ctx {
        fn new(label: &str, h: u32, m: u32) -> Self {
            let guard = TEST_FENCE_LOCK.lock();
            set_storage_standby_readonly(false);
            let id = uuid::Uuid::new_v4().simple();
            let dir = std::env::temp_dir().join(format!("snaildock_storage_{label}_{id}"));
            let s = SnailDockStorage::open_at(&dir).unwrap();
            let today = Local::now().date_naive();
            let ts = local_us(today, h, m).unwrap();
            row_struct!(Self => dir: dir, s: s, today: today, day: today.to_string(), ts: ts, _guard: guard)
        }
        fn qp(&self, q: &str, p: Option<&str>, lim: usize) -> usize {
            self.s.query_indexed_prompts(q, p, lim).rows.len()
        }
    }

    macro_rules! mk_ev {
        ($c:expr; $(($k:expr, $dt:expr, $m:expr, $p:expr, $t:expr, $cost:expr));+) => {
            vec![$(mk_ev!(@at $k, $c.ts + ($dt) * 1_000_000, &$c.day, $m, $p, $t, $cost)),+]
        };
        (@at $k:expr, $ts:expr, $d:expr, $m:expr, $p:expr, $t:expr, $cost:expr) => {
            row_struct!(IndexedUsageEvent =>
                record_key: ($k).into(), usage_at_us: $ts, day: ($d).into(), model: ($m).into(),
                project_path: ($p).into(), input_tokens: $t, output_tokens: 0, cache_read_tokens: 0,
                cache_write_tokens: 0, total_tokens: $t, cost_microusd: $cost, price_fallback: false)
        };
    }
    macro_rules! mk_bundle {
        ($c:expr; $sid:expr, $ag:expr, $p:expr, $t:expr, $evs:expr) => {
            row_struct!(IndexedFileBundle =>
                file_id: sha256_hex($sid), agent_kind: ($ag).into(), storage_root: format!("/tmp/{}", $ag),
                account_label: "Personal".into(), native_session_id: ($sid).into(),
                locator: format!("/tmp/{}/{}.jsonl", $ag, $sid), format: "jsonl".into(), origin: "cli".into(),
                project_path: ($p).into(), title: ($t).map(str::to_string), native_created_at_us: Some($c.ts),
                file_size: 128, file_mtime_ns: 1000, events: $evs ; ..)
        };
    }

    #[test]
    fn heatmap_periods_and_dashboard_aggregations_cover_all_filters() {
        let base = NaiveDate::from_ymd_opt(2026, 12, 14).unwrap();
        for off in 0..7 {
            let d = base + Duration::days(off);
            let start = heatmap_start_date(d);
            assert_eq!(start.weekday().num_days_from_sunday(), 0);
            assert_eq!(((d - start).num_days() as usize + 1).div_ceil(7), 53);
        }
        for p in P::ALL {
            assert!(!p.i18n_key().is_empty());
            let _ = p.date_bounds(base);
        }
        assert!(event_dedup_key("raw", 1, "m", 2, 3, 4, 5).contains("raw|1|m"));
        let c = Ctx::new("dashboard", 11, 15);
        assert_eq!(c.s.data_dir(), c.dir.as_path());
        let (p, pb) = ("/tmp/proj", "/tmp/proj-b");
        let e1 = mk_ev!(c; ("msg:1", 0, "alpha", p, 100, 1000); ("msg:2", 1, "alpha", p, 200, 2000); ("msg:3", 2, "beta", p, 300, 3000));
        let b_main = mk_bundle!(c; "sess-1", "claude", p, Some("title-only"), e1);
        let evs35 = (1..=35i64)
            .map(|i| {
                let d = c.today - Duration::days(i);
                mk_ev!(@at format!("msg:d:{i}"), local_us(d, 10, 0).unwrap(), d.to_string(), "mystery-unpriced-x", pb, 10, 0)
            })
            .collect();
        let mut b_35 = mk_bundle!(c; "sess-35", "codex", pb, Some("Promptless Beta"), evs35);
        b_35.native_created_at_us = Some(c.ts - 3_600_000_000);
        let ef = mk_ev!(c; ("msg:f1", 5, "alpha", p, 200, 2000));
        let mut b_child = mk_bundle!(c; "sess-child", "claude", p, Some("Child Session"), ef);
        b_child.native_created_at_us = Some(c.ts + 5_000_000);
        c.s.ingest_indexed_files(&[b_main, b_35, b_child]).unwrap();

        let qd = |per, d, ag, ac, pr, q| c.s.query_dashboard_filtered(per, d, ag, ac, pr, q);
        let s1 = qd(P::Today, Some(&c.day), None, None, None, "title-only");
        assert_eq!((s1.total_tokens, s1.by_session[0].models.len()), (600, 2));
        assert_eq!(s1.hourly_bars[11], (11, 600, 6000, 1));
        let ov = qd(P::Overview, None, None, None, None, "");
        let g2 = (ov.daily_bars.len(), ov.total_tokens, ov.unpriced_tokens);
        assert_eq!(g2, (36, 1150, 350));
        let (ag, ac) = (Some("claude"), Some("Personal"));
        let t1 = qd(P::Overview, None, ag, ac, Some(p), "").total_tokens;
        let t2 = qd(P::Days7, None, Some("codex"), Some("other-acct"), None, "").total_tokens;
        assert_eq!((t1, t2), (800, 0));
        let r1 = c.s.query_recent_native_sessions(None, 10);
        assert_eq!(r1[0].native_session_id, "sess-child");
        assert_eq!(c.s.query_recent_native_sessions(Some(pb), 10).len(), 1);
        assert_eq!((c.qp("Beta", Some(pb), 10), c.qp("Beta", None, 10)), (1, 1));
    }

    #[test]
    fn incremental_append_reader_isolation_indexes_and_prompt_search() {
        let c = Ctx::new("incremental", 10, 30);
        let (st, loc) = (&c.s, "/tmp/claude/inc.jsonl");
        let (pi, m) = ("/tmp/proj-inc", "claude-opus-4-6");
        let pr = |seq, off, len, ln, dt, p: &str, s: &str| {
            row_struct!(IndexedPromptRecord =>
                prompt_seq: seq, byte_offset: off, byte_len: len, line_number: ln,
                created_at_us: c.ts + dt, project_path: p.into(), snippet: s.into())
        };
        let cp = |p: &str, n, snip: Option<&str>| {
            Some(row_struct!(IndexedFileCheckpoint =>
                model: Some(m.into()), project_path: p.into(), title: Some("Incremental Title".into()),
                origin: "cli".into(), native_session_id: "inc-sess".into(), native_created_at_us: Some(c.ts),
                line_count: 2, prompt_count: n, last_prompt_snippet: snip.map(str::to_string), confirmed: true ; ..))
        };
        let set_f = |b: &mut IndexedFileBundle, l: &str, off: u64, app: bool| {
            (b.file_id, b.locator) = (sha256_hex(l), l.into());
            (b.byte_offset, b.append_only, b.file_dev, b.file_ino) = (off, app, Some(11), Some(22));
        };
        let e1 = mk_ev!(c; ("msg:s1", 0, m, "", 1050, 5000));
        let mut b1 = mk_bundle!(c; "inc-sess", "claude", "", Some("Incremental Title"), e1);
        set_f(&mut b1, loc, 512, false);
        b1.checkpoint = cp("", 1, Some("first prompt alpha"));
        b1.prompts = vec![pr(0, 0, 120, 1, 0, "", "first prompt alpha")];
        let e2 = mk_ev!(c; ("msg:s1", 1, m, pi, 1400, 7000); ("msg:s2", 2, m, pi, 2000, 10_000));
        let mut b2 = mk_bundle!(c; "inc-sess", "claude", pi, None::<&str>, e2);
        set_f(&mut b2, loc, 1024, true);
        b2.checkpoint = cp(pi, 2, None);
        b2.prompts = vec![pr(1, 512, 140, 3, 1_500_000, pi, "second prompt beta")];
        let e3 = mk_ev!(c; ("msg:s1", 3, m, pi, 1600, 8000));
        let mut b3 = mk_bundle!(c; "inc-sess", "claude", pi, Some("Upgraded Title"), e3);
        set_f(&mut b3, "/tmp/claude/inc-subagent.jsonl", 0, false);
        for b in [b1, b2, b3] {
            st.ingest_indexed_files(&[b]).unwrap();
        }
        {
            let wc = st.usage_conn.lock();
            wc.execute_batch("BEGIN IMMEDIATE;").unwrap();
            let d = st.query_dashboard_filtered(P::Today, Some(&c.day), None, None, Some(pi), "");
            assert_eq!(d.total_tokens, 3600);
            assert_eq!(st.known_indexed_file_states()[loc].byte_offset, 1024);
            assert_eq!(c.qp("alpha", Some(pi), 20), 1);
            for q in ["Incremental", ""] {
                assert_eq!((c.qp(q, Some(pi), 20), c.qp(q, None, 20)), (2, 2));
            }
            wc.execute_batch("ROLLBACK;").unwrap();
        }
        let cnt = st.usage_table_row_counts().unwrap();
        assert!(cnt.1 >= 1 && cnt.2 >= 2 && cnt.3 >= 1);
        assert!(st.query_recent_native_sessions(None, 0).is_empty());
        assert_eq!(c.qp("100%_alpha", Some(pi), 20), 0);
        for per in P::ALL {
            let _ = st.query_dashboard_filtered(per, None, Some("claude"), None, Some(pi), "inc");
        }
        let r = st.usage_reader.lock();
        let _ = query_hourly(&r, "bad-date", &UsageFilter::default());
        for (sql, idx) in [
            ("SELECT native_session_id FROM usage_index_session_days WHERE project_path = '/tmp/proj-inc' ORDER BY last_usage_at_us DESC LIMIT 10", "idx_uisd_project_recent"),
            ("SELECT f.native_session_id, p.snippet FROM usage_index_prompts p JOIN usage_index_files f ON f.file_id = p.file_id WHERE p.project_path = '/tmp/proj-inc' AND f.native_session_id != '' ORDER BY p.created_at_us DESC LIMIT 20", "idx_uip_project_time"),
            ("SELECT f.native_session_id, p.snippet FROM usage_index_prompts p JOIN usage_index_files f ON f.file_id = p.file_id WHERE f.native_session_id != '' AND p.snippet LIKE '%alpha%' ESCAPE '\\' ORDER BY p.created_at_us DESC LIMIT 20", "idx_uip_time"),
        ] {
            let mut plan = Vec::new();
            for_rows!(&r, &format!("EXPLAIN QUERY PLAN {sql}"), [] => |row| { plan.push(r_str(row, 3)?); });
            let p = plan.join(" | ");
            assert!(p.contains(idx) && !p.contains("TEMP B-TREE"), "plan={p}");
        }
    }

    #[test]
    fn async_writer_and_orchestration_diff_schema_guards() {
        let c = Ctx::new("async-and-orch", 10, 0);
        let st = &c.s;
        let mut s = st.load_settings();
        s.theme = snaildock_domain::ThemeId::Nord;
        st.enqueue_save_settings(s);
        st.enqueue_touch_frecency("/tmp/proj-a".into());
        st.enqueue_save_session_worktrees(WorktreeStoreFile::default());
        let mut trusted = TrustedWorktreeConfigs::default();
        trusted.mark_trusted("/tmp/proj-a", "sha-1");
        st.enqueue_save_trusted_worktree_configs(trusted);
        st.save_terminal_history("h1", b"hi").unwrap();
        assert_eq!(st.load_terminal_history("h1").as_deref(), Some(&b"hi"[..]));
        st.enqueue_delete_terminal_history("h1".into());
        let sess = row_struct!(PersistedSessionRecord =>
            id: "as1".into(), project_path: "/tmp/p".into(), custom_title: Some("Custom Async".into()) ; ..);
        st.enqueue_save_workspace_state(row_struct!(WorkspacePersistState =>
            projects: vec!["/tmp/p".into()], sessions: vec![sess] ; ..));

        assert_eq!(st.load_settings().theme, snaildock_domain::ThemeId::Nord);
        assert_eq!(st.load_frecency().entries.len(), 1);
        let tr = st.load_trusted_worktree_configs();
        assert!(tr.is_trusted("/tmp/proj-a", "sha-1"));
        assert!(st.load_terminal_history("h1").is_none());
        let ws = st.load_workspace_state();
        let (id, ct) = (
            ws.sessions[0].id.as_str(),
            ws.sessions[0].custom_title.as_deref(),
        );
        assert_eq!((id, ct), ("as1", Some("Custom Async")));

        let diff = "diff --git a b\n";
        let rel = st.write_orchestration_pr_diff("run-1", "pr-1", 2, diff);
        let rel = rel.unwrap();
        assert_eq!(st.read_orchestration_pr_diff(&rel).as_deref(), Some(diff));
        let bads = "../secrets.txt settings.json orchestration_diffs ./orchestration_diffs/a.diff";
        for bad in bads.split(' ') {
            assert!(st.read_orchestration_pr_diff(bad).is_none());
        }
        let (op, file) = (c.dir.join(ORCH_FILE), OrchestrationStoreFile::default());
        let warn = || st.load_orchestration_runs_checked().1.unwrap();
        st.save_orchestration_runs(&file).unwrap();
        st.save_orchestration_runs(&file).unwrap();
        std::fs::write(&op, r#"{"schema_version": 0, "runs": []}"#).unwrap();
        let (mig, w0) = st.load_orchestration_runs_checked();
        assert!(w0.is_none() && mig.schema_version == ORCH_VER);
        let mut bad_mem = file.clone();
        bad_mem.schema_version = 999;
        assert!(st.save_orchestration_runs(&bad_mem).is_err());
        for runs in ["[]", "\"bad\""] {
            std::fs::write(&op, format!(r#"{{"schema_version": 999, "runs": {runs}}}"#)).unwrap();
            assert!(warn().contains("999") && st.save_orchestration_runs(&file).is_err());
        }
        std::fs::write(&op, "{ corrupt json").unwrap();
        assert!(warn().contains("损坏"));
        st.save_orchestration_runs(&file).unwrap();
        std::fs::remove_file(&op).unwrap();
        std::fs::create_dir(&op).unwrap();
        assert!(warn().contains("读取") && st.save_orchestration_runs(&file).is_err());
        std::fs::remove_dir(&op).unwrap();
    }

    #[test]
    fn standby_readonly_fence_blocks_all_writes_until_promoted() {
        let _guard = TEST_FENCE_LOCK.lock();
        let id = uuid::Uuid::new_v4().simple();
        let dir = std::env::temp_dir().join(format!("snaildock_storage_standby_{id}"));
        let _ = std::fs::remove_dir_all(&dir);

        // 1. Brand-new dir opened in standby readonly mode touches zero files on disk!
        set_storage_standby_readonly(true);
        let st_ro = SnailDockStorage::open_at(&dir).unwrap();
        assert!(!dir.join("usage-index.db").exists());
        let mut s = st_ro.load_settings();
        s.theme = snaildock_domain::ThemeId::Dracula;
        st_ro.save_settings(&s).unwrap();
        st_ro.enqueue_save_settings(s.clone());
        st_ro.save_terminal_history("s1", b"secret").unwrap();
        st_ro.touch_frecency("/tmp/standby").unwrap();
        st_ro.flush_async_writes();
        assert!(!dir.join("settings.json").exists());
        assert!(!dir.join("terminal_history/s1.ansi").exists());

        // 2. Promote to active writer -> DB and JSON writes succeed cleanly!
        st_ro.promote_to_active_writer().unwrap();
        assert!(!is_storage_standby_readonly());
        assert!(dir.join("usage-index.db").exists());
        st_ro.save_settings(&s).unwrap();
        assert_eq!(st_ro.load_settings().theme, snaildock_domain::ThemeId::Dracula);

        // 3. Post-quiesce freeze on Old App A prevents late quit-saves from clobbering disk!
        set_storage_standby_readonly(true);
        let mut stale = s.clone();
        stale.theme = snaildock_domain::ThemeId::Nord;
        st_ro.save_settings(&stale).unwrap();
        set_storage_standby_readonly(false);
        assert_eq!(st_ro.load_settings().theme, snaildock_domain::ThemeId::Dracula);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
