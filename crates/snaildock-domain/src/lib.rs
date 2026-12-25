macro_rules! def_struct {
    () => {};
    (plain $(#[$m:meta])* pub struct $n:ident { $($b:tt)* } $($rest:tt)*) => { def_struct!(@p [$(#[$m])*] $n [no] [] [] $($b)*); def_struct!($($rest)*); };
    ($(#[$m:meta])* pub struct $n:ident { $($b:tt)* } $($rest:tt)*) => { def_struct!(@p [$(#[$m])*] $n [yes] [] [] $($b)*); def_struct!($($rest)*); };
    (@p $m:tt $n:ident $d:tt $fs:tt $is:tt $(#[$fm:meta])* $ty:ty = [$g:expr] : $($f:ident $(= $v:expr)?),+ ; $($r:tt)*) => { def_struct!(@g $m $n $d $fs $is [$(#[$fm])*] $ty [$g] [$($r)*] $($f $(= $v)?),+); };
    (@p $m:tt $n:ident $d:tt $fs:tt $is:tt $(#[$fm:meta])* $ty:ty : $($f:ident $(= $v:expr)?),+ ; $($r:tt)*) => { def_struct!(@g $m $n $d $fs $is [$(#[$fm])*] $ty [] [$($r)*] $($f $(= $v)?),+); };
    (@g $m:tt $n:ident $d:tt [$($fs:tt)*] [$($is:tt)*] [$(#[$fm:meta])*] $ty:ty [$($g:expr)?] [$($r:tt)*] $f:ident $(= $v:expr)? , $($more:tt)+) => { def_struct!(@g $m $n $d [$($fs)* $(#[$fm])* pub $f: $ty,] [$($is)* $f: def_struct!(@v $($v)? ; $($g)?),] [$(#[$fm])*] $ty [$($g)?] [$($r)*] $($more)+); };
    (@g $m:tt $n:ident $d:tt [$($fs:tt)*] [$($is:tt)*] [$(#[$fm:meta])*] $ty:ty [$($g:expr)?] [$($r:tt)*] $f:ident $(= $v:expr)?) => { def_struct!(@p $m $n $d [$($fs)* $(#[$fm])* pub $f: $ty,] [$($is)* $f: def_struct!(@v $($v)? ; $($g)?),] $($r)*); };
    (@p [$(#[$m:meta])*] $n:ident [yes] [$($fs:tt)*] [$($is:tt)*]) => { $(#[$m])* pub struct $n { $($fs)* } impl Default for $n { fn default() -> Self { Self { $($is)* } } } };
    (@p [$(#[$m:meta])*] $n:ident [no] [$($fs:tt)*] [$($is:tt)*]) => { $(#[$m])* pub struct $n { $($fs)* } };
    (@v $v:expr ; $($g:expr)?) => { $v };
    (@v ; $g:expr) => { $g };
    (@v ;) => { ::core::default::Default::default() };
}

macro_rules! def_data_enum {
    ($(#[$m:meta])* pub enum $n:ident { $($body:tt)* }) => { def_data_enum!(@v [$(#[$m])*] $n [] $($body)*); };
    (@v $m:tt $n:ident [$($acc:tt)*] $(#[$vm:meta])* $v:ident { $($fb:tt)* } $(, $($rest:tt)*)?) => { def_data_enum!(@f $m $n [$($acc)*] [$(#[$vm])*] $v [] [$($($rest)*)?] $($fb)*); };
    (@v $m:tt $n:ident [$($acc:tt)*] $(#[$vm:meta])* $v:ident $(, $($rest:tt)*)?) => { def_data_enum!(@v $m $n [$($acc)* $(#[$vm])* $v,] $($($rest)*)?); };
    (@v [$(#[$m:meta])*] $n:ident [$($acc:tt)*]) => { $(#[$m])* pub enum $n { $($acc)* } };
    (@f $m:tt $n:ident $acc:tt $vm:tt $v:ident [$($fs:tt)*] $rest:tt $(#[$fm:meta])* $ty:ty : $f:ident , $($more:ident),+ ; $($fr:tt)*) => { def_data_enum!(@f $m $n $acc $vm $v [$($fs)* $(#[$fm])* $f: $ty,] $rest $(#[$fm])* $ty : $($more),+ ; $($fr)*); };
    (@f $m:tt $n:ident $acc:tt $vm:tt $v:ident [$($fs:tt)*] $rest:tt $(#[$fm:meta])* $ty:ty : $f:ident ; $($fr:tt)*) => { def_data_enum!(@f $m $n $acc $vm $v [$($fs)* $(#[$fm])* $f: $ty,] $rest $($fr)*); };
    (@f $m:tt $n:ident [$($acc:tt)*] [$(#[$vm:meta])*] $v:ident [$($fs:tt)*] [$($rest:tt)*]) => { def_data_enum!(@v $m $n [$($acc)* $(#[$vm])* $v { $($fs)* },] $($rest)*); };
}

macro_rules! serde_enum {
    ($($(#[derive($($d:ident),*)])? $(#[serde($($s:meta),*)])? pub enum $n:ident { $($(#[$vm:meta])* $v:ident),+ $(,)? })*) => {
        $(#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize $(, $($d),*)?)] $(#[serde($($s),*)])? pub enum $n { $($(#[$vm])* $v),+ })*
    };
}

macro_rules! meta_enum {
    (@all $all:ident ; $($v:ident),+) => { pub const $all: [Self; [$(Self::$v),+].len()] = [$(Self::$v),+]; };
    (@all ; $($v:ident),+) => {};
    ($(#[$m:meta])* pub enum $n:ident $([$all:ident])? ($f0:ident, $f1:ident) { $($(#[$vm:meta])* $v:ident => ($a:expr, $b:expr)),+ $(,)? }) => {
        $(#[$m])* pub enum $n { $($(#[$vm])* $v),+ }
        impl $n {
            meta_enum!(@all $($all)? ; $($v),+);
            const META: [(&'static str, &'static str); [$(Self::$v),+].len()] = [$(($a, $b)),+];
            pub fn $f0(self) -> &'static str { Self::META[self as usize].0 }
            pub fn $f1(self) -> &'static str { Self::META[self as usize].1 }
        }
    };
}

macro_rules! checks { ($($cond:expr => $fmt:literal $(, $arg:expr)*);+ $(;)?) => { $(if !($cond) { return Err(format!($fmt $(, $arg)*)); })+ }; }
#[cfg(test)]
macro_rules! assert_cases { ($f:expr; $($($a:expr),+ => $e:expr;)+) => { $(assert_eq!($f($($a),+), $e);)+ }; }

pub mod cored;
pub mod i18n;
pub mod model;
pub mod orchestration;
pub mod pricing;
pub mod settings;
pub mod surface_protocol;
pub mod worktree;

pub use cored::*;
pub use i18n::*;
pub use model::*;
pub use orchestration::*;
pub use pricing::*;
pub use settings::*;
pub use surface_protocol::*;
pub use worktree::*;

use serde::{Deserialize, Serialize};

pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const APP_BUILD_NUMBER: &str = env!("CARGO_PKG_VERSION_PATCH");

pub fn app_version_with_build() -> String {
    format!("v{APP_VERSION} · Build {APP_BUILD_NUMBER}")
}

pub fn format_cost_microusd(microusd: u64) -> String {
    let u = microusd as f64 / 1e6;
    if u >= 100.0 {
        format!("${u:.1}")
    } else {
        format!("${u:.2}")
    }
}

pub fn format_tokens_compact(tokens: u64) -> String {
    match tokens {
        1_000_000_000.. => format!("{:.2}B", tokens as f64 / 1e9),
        1_000_000.. => format!("{:.1}M", tokens as f64 / 1e6),
        1_000.. => format!("{:.1}K", tokens as f64 / 1e3),
        _ => tokens.to_string(),
    }
}

pub fn format_relative_time(epoch_secs: i64, now_secs: i64, lang: Language) -> String {
    let g = |k| I18n::global().get(lang, k).to_string();
    match (now_secs - epoch_secs).max(0) {
        ..60 => g("sidebar.time.now"),
        d @ 60..3_600 => format!("{}m", d / 60),
        d @ 3_600..86_400 => format!("{}h", d / 3_600),
        86_400..172_800 => g("sidebar.time.yesterdayCompact"),
        d => format!("{}d", d / 86_400),
    }
}

serde_enum! {
    #[derive(Hash)] #[serde(rename_all = "lowercase")]
    pub enum AgentKind {
        Claude, Codex,
        #[serde(rename = "codebuddy", alias = "codebuddy-code")] CodeBuddy,
        Grok, Agy, Shell,
    }
}

macro_rules! agent_table {
    (meta: [$($id:literal, $d:literal, $s:literal, $c:literal, $e:literal, $i:literal, $h:literal, $ev:expr;)+]
     getters: [$($fn:ident -> $ty:ty : $idx:tt;)+]) => {
        type AgentMeta = (&'static str, &'static str, &'static str, &'static str, &'static str, &'static str, u32, &'static str, Option<&'static str>);
        const AGENT_META: [AgentMeta; 6] = [$(($id, $d, $s, $c, $e, $i, $h, concat!("onboarding.agentTagline.", $id), $ev)),+];
        impl AgentKind {
            pub const ALL: [AgentKind; 6] = [Self::Agy, Self::Codex, Self::Claude, Self::CodeBuddy, Self::Grok, Self::Shell];
            pub const AI_AGENTS: [AgentKind; 5] = [Self::Agy, Self::Codex, Self::Claude, Self::CodeBuddy, Self::Grok];
            $(pub fn $fn(self) -> $ty { AGENT_META[self as usize].$idx })*
        }
    };
}

agent_table! {
    meta: [
        "claude", "Claude Code", "Claude", "Claude", "claude", "icons/claude.svg", 0xE07A5F, Some("CLAUDE_CONFIG_DIR");
        "codex", "Codex", "Codex", "Codex", "codex", "icons/codex.svg", 0xE8ECF4, Some("CODEX_HOME");
        "codebuddy", "CodeBuddy", "CodeBuddy", "CodeBuddy", "codebuddy", "icons/codebuddy.svg", 0x00A870, Some("CODEBUDDY_CONFIG_DIR");
        "grok", "Grok", "Grok", "Grok", "grok", "icons/grok.svg", 0xE5E7EF, Some("GROK_HOME");
        "agy", "Antigravity", "Antigravity", "Agy", "agy", "icons/agy.svg", 0x58A6FF, Some("CLI_AGENTS_AGY_HOME");
        "shell", "Shell", "Shell", "Shell", "zsh", "icons/shell-chevron.svg", 0x9ECE6A, None;
    ]
    getters: [
        id -> &'static str : 0; display_name -> &'static str : 1; short_name -> &'static str : 2;
        compact_name -> &'static str : 3; executable -> &'static str : 4; icon_path -> &'static str : 5;
        brand_hex -> u32 : 6; tagline_key -> &'static str : 7; config_env_var -> Option<&'static str> : 8;
    ]
}

impl AgentKind {
    pub fn from_id(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "claude" | "claude-code" => Self::Claude,
            "codex" => Self::Codex,
            "codebuddy" | "codebuddy-code" | "codebuddy-cli" => Self::CodeBuddy,
            "grok" | "grok-cli" => Self::Grok,
            "agy" | "antigravity" | "antigravity-cli" => Self::Agy,
            _ => Self::Shell,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum SessionLifecyclePhase {
    #[default]
    Dormant,
    Running,
    Exited(i32),
    Failed(String),
}

def_struct! {
    plain #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct ClosedSessionRecord {
        String: session_id, project_path, title;
        Option<String>: custom_title;
        AgentKind: agent_kind;
        Option<String>: account_id, native_session_id, last_cwd;
        #[serde(default)] Option<String>: worktree_id, work_root_override, readonly_repo_root;
        i64: closed_at;
    }
    plain #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct HookEnvelope {
        String: agent_kind, event_name;
        Option<String>: native_session_id, managed_session_id, surface_id, account_id, tty_name, cwd, model;
        #[serde(default)] Option<String>: model_display_name;
        serde_json::Value: payload;
        i64: sent_at_ms;
    }
    plain #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct FrecencyEntry { String: path; f64: rank; i64: last_accessed; }
    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct StoredFrecencyIndex { u32: version = 1; Vec<FrecencyEntry>: entries; }
}

macro_rules! session_states {
    (@p $v:ident $t:ty) => { Self::$v(_) };
    (@p $v:ident) => { Self::$v };
    ($($v:ident $(($t:ty))? => ($r:expr, $w:expr, $sk:literal, $dk:literal);)+) => {
        #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
        pub enum SessionState { $($v $(($t))?),+ }
        impl SessionState {
            pub fn is_running(&self) -> bool { match self { $(session_states!(@p $v $($t)?) => $r),+ } }
            pub fn is_waiting(&self) -> bool { match self { $(session_states!(@p $v $($t)?) => $w),+ } }
            fn i18n_keys(&self) -> (&'static str, &'static str) { match self { $(session_states!(@p $v $($t)?) => ($sk, $dk)),+ } }
        }
    };
}

session_states! {
    Initializing => (true, false, "status.detail.initializing", "session.initializingHelp");
    Ready => (false, false, "status.ready", "sidebar.dock.allReady");
    Thinking => (true, false, "status.detail.thinking", "session.thinkingDetail");
    ToolUse(String) => (true, false, "status.detail.tool", "session.toolUseDetail");
    WaitingApproval(String) => (false, true, "status.detail.confirm", "session.approvalDetail");
    WaitingInput => (false, true, "status.detail.input", "session.inputDetail");
    AuthRequired => (false, true, "status.detail.auth", "session.authHelp");
    RateLimited => (false, true, "status.detail.limit", "session.limitDetail");
    SubagentRunning(usize) => (true, false, "status.detail.subagent", "session.subagentDetail");
    BackgroundRunning(usize) => (true, false, "status.detail.background", "session.backgroundHelp");
    Reviewing => (false, true, "status.detail.review", "session.reviewingHelp");
    Blocked(String) => (false, true, "status.detail.blocked", "session.blockedHelp");
    Canceled => (false, false, "status.detail.canceled", "session.canceledDetail");
    Done => (false, false, "status.detail.done", "session.doneDetail");
    Stopped(i32) => (false, false, "status.stopped", "session.stoppedHelp");
    Error(String) => (false, false, "status.error", "session.errorHelp");
}

impl SessionState {
    pub fn localized_short(&self, lang: Language) -> String {
        let t = |k| I18n::global().get(lang, k);
        let rep = |k, n: usize| I18n::global().format(lang, k, &[&n.to_string()]);
        match self {
            Self::ToolUse(s) if !s.is_empty() => format!("{} · {s}", t("status.detail.tool")),
            Self::SubagentRunning(n) if *n > 0 => rep("status.detail.subagentCount", *n),
            Self::BackgroundRunning(n) if *n > 0 => rep("status.detail.backgroundCount", *n),
            _ => t(self.i18n_keys().0).into(),
        }
    }

    pub fn localized_compact(&self, lang: Language) -> String {
        match self {
            Self::Thinking | Self::ToolUse(_) => I18n::global().get(lang, "status.running").into(),
            _ => self.localized_short(lang),
        }
    }

    pub fn localized_detail(&self, lang: Language) -> String {
        let t = |k| I18n::global().get(lang, k);
        let rep = |k, n: usize| I18n::global().format(lang, k, &[&n.to_string()]);
        match self {
            Self::ToolUse(s) if !s.is_empty() => format!("{} ({s})", t("session.toolUseDetail")),
            Self::WaitingApproval(s) if !s.is_empty() => {
                format!("{} ({s})", t("session.approvalDetail"))
            }
            Self::SubagentRunning(n) => rep("session.subagentDetail", (*n).max(1)),
            Self::BackgroundRunning(n) if *n > 0 => rep("session.backgroundCountHelp", *n),
            Self::Error(e) if !e.is_empty() => format!("{}: {e}", t("session.errorHelp")),
            _ => t(self.i18n_keys().1).into(),
        }
    }
}

impl StoredFrecencyIndex {
    pub fn normalize_path(raw: &str) -> String {
        let t = raw.trim();
        (if t == "/" { t } else { t.trim_end_matches('/') }).into()
    }

    pub fn entry_score(e: &FrecencyEntry, now: i64) -> f64 {
        e.rank
            * match (now - e.last_accessed).max(0) {
                ..3_600 => 4.0,
                3_600..86_400 => 2.0,
                86_400..604_800 => 0.5,
                _ => 0.25,
            }
    }

    pub fn touch(&mut self, path: &str, now_epoch: i64) {
        let norm = Self::normalize_path(path);
        if norm.is_empty() {
            return;
        }
        if let Some(e) = self.entries.iter_mut().find(|e| e.path == norm) {
            (e.rank, e.last_accessed) =
                ((e.rank + 1.0).min(10_000.0), now_epoch.max(e.last_accessed));
        } else {
            self.entries.push(FrecencyEntry {
                path: norm,
                rank: 1.0,
                last_accessed: now_epoch,
            });
        }
        if self.entries.iter().map(|e| e.rank).sum::<f64>() > 9_000.0 {
            self.entries.iter_mut().for_each(|e| e.rank *= 0.9);
            self.entries.retain(|e| e.rank >= 1.0);
        }
        self.entries.sort_by(|a, b| {
            Self::entry_score(b, now_epoch).total_cmp(&Self::entry_score(a, now_epoch))
        });
    }

    pub fn query<F: FnMut(&str) -> bool>(
        &self,
        raw: &str,
        now: i64,
        mut exists: F,
    ) -> Option<String> {
        let toks: Vec<String> = raw
            .split_whitespace()
            .map(str::to_ascii_lowercase)
            .collect();
        let last = toks.last()?.as_str();
        let mut best: Option<(f64, &str)> = None;
        for e in &self.entries {
            let (low, mut cur) = (e.path.to_ascii_lowercase(), 0usize);
            if !toks.iter().all(|t| {
                low[cur..].find(t.as_str()).is_some_and(|p| {
                    cur += p + t.len();
                    true
                })
            }) {
                continue;
            }
            let base = low.rsplit('/').find(|s| !s.is_empty()).unwrap_or("");
            let bonus = match () {
                _ if base == last => 4.0,
                _ if base.starts_with(last) => 2.5,
                _ if base.contains(last) => 1.6,
                _ => 1.0,
            };
            let score = Self::entry_score(e, now) * bonus;
            if best.is_none_or(|(bs, _)| score > bs) && exists(&e.path) {
                best = Some((score, &e.path));
            }
        }
        best.map(|(_, p)| p.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_kinds_session_states_and_formatters_cover_all_variants() {
        use AgentKind::*;
        use SessionState::*;
        assert!(
            app_version_with_build().starts_with('v')
                && SessionLifecyclePhase::default() == SessionLifecyclePhase::Dormant
        );
        for (k, a) in [
            (Claude, "claude-code"),
            (Codex, "codex"),
            (CodeBuddy, "codebuddy-cli"),
            (Grok, "grok-cli"),
            (Agy, "antigravity-cli"),
            (Shell, "unknown"),
        ] {
            assert_eq!(
                (
                    AgentKind::from_id(k.id()),
                    AgentKind::from_id(a),
                    k.config_env_var().is_none()
                ),
                (k, k, k == Shell)
            );
            assert!(
                [
                    k.display_name(),
                    k.short_name(),
                    k.compact_name(),
                    k.executable(),
                    k.icon_path(),
                    k.tagline_key()
                ]
                .into_iter()
                .all(|s| !s.is_empty())
                    && k.brand_hex() > 0
            );
        }
        assert_eq!(AgentKind::from_id("unknown-agent"), Shell);
        assert!(serde_json::from_str::<AgentKind>("\"unknown-agent\"").is_err());
        let s = String::new;
        let chk_st = |st: SessionState, run, wait| {
            assert_eq!((st.is_running(), st.is_waiting()), (run, wait));
            assert!(Language::ALL
                .into_iter()
                .all(|l| !st.localized_short(l).is_empty()
                    && !st.localized_compact(l).is_empty()
                    && !st.localized_detail(l).is_empty()));
        };
        macro_rules! st_cases { ($($st:expr => ($r:expr, $w:expr);)+) => { $(chk_st($st, $r, $w);)+ }; }
        st_cases! {
            Initializing => (true, false); Ready => (false, false); Thinking => (true, false);
            ToolUse("Bash".into()) => (true, false); ToolUse(s()) => (true, false);
            WaitingApproval("rm".into()) => (false, true); WaitingApproval(s()) => (false, true);
            WaitingInput => (false, true); AuthRequired => (false, true); RateLimited => (false, true);
            SubagentRunning(2) => (true, false); SubagentRunning(0) => (true, false);
            BackgroundRunning(3) => (true, false); BackgroundRunning(0) => (true, false);
            Reviewing => (false, true); Blocked("lock".into()) => (false, true);
            Canceled => (false, false); Done => (false, false); Stopped(0) => (false, false);
            Error("boom".into()) => (false, false); Error(s()) => (false, false);
        }
        assert_eq!(
            (
                Ready.localized_compact(Language::ZhHans),
                Thinking.localized_compact(Language::En)
            ),
            ("就绪".into(), "Running".into())
        );
        assert_cases! { format_tokens_compact; 820 => "820"; 12_400 => "12.4K"; 6_600_000 => "6.6M"; 2_500_000_000 => "2.50B"; }
        assert_cases! { format_cost_microusd; 40_000 => "$0.04"; 128_500_000 => "$128.5"; }
        assert!([10, 300, 7_200, 100_000, 300_000]
            .into_iter()
            .all(|d| !format_relative_time(1_000_000 - d, 1_000_000, Language::ZhHans).is_empty()));
    }

    #[test]
    fn frecency_time_decay_aging_and_multi_token_matching() {
        let (now, mut idx) = (1_750_000_000i64, StoredFrecencyIndex::default());
        assert_eq!(StoredFrecencyIndex::normalize_path("/"), "/");
        idx.touch("   ", now);
        assert!(idx.entries.is_empty() && idx.query("   ", now, |_| true).is_none());
        (0..10).for_each(|_| idx.touch("/Users/dev/archive/snaildock/", now - 14 * 86_400));
        for (p, dt) in [
            ("/Users/dev/day_old/snaildock_sub", 40_000),
            ("/Users/dev/week_old/sub_snaildock", 3 * 86_400),
            ("/Users/dev/projects/SnailDock", 600),
            ("/Users/dev/projects/SnailDock/", 300),
            ("/Users/dev/projects/SnailDock/crates/src", 100),
        ] {
            idx.touch(p, now - dt);
        }
        let q = |s, f: fn(&str) -> bool| idx.query(s, now, f);
        assert_cases! { q;
            "snaildock", |_| true => Some("/Users/dev/projects/SnailDock".into());
            "proj snail src", |_| true => Some("/Users/dev/projects/SnailDock/crates/src".into());
            "snaildock", |p| p.contains("archive") => Some("/Users/dev/archive/snaildock".into());
            "nonexistent_token", |_| true => None;
        }
        idx.entries[0].rank = 9_500.0;
        idx.touch("/Users/dev/cold_one_shot", now);
        assert!(idx
            .entries
            .iter()
            .all(|e| e.path != "/Users/dev/cold_one_shot"));
    }
}
