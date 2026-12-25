use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use chrono::Local;
use snaildock_adapters::{
    extract_distilled_assistant_reply, extract_session_touched_files,
    snapshot_assistant_reply_state, HandoffFallbackContext,
};
use snaildock_domain::{
    AgentKind, HandoffScope, I18n, Language, SessionLifecyclePhase, SessionState,
};
use uuid::Uuid;

use crate::git_files::{
    attribute_review_git_changes, build_review_send_back_prompt, collect_handoff_bg_context,
    evaluate_review_send_back_guard, inspect_git_head_oid, inspect_git_summary,
    is_review_report_finalized, is_review_state_terminal, list_git_changes, GitChangeItem,
    ReviewParentDeliveryGuard as Guard, ReviewSendBackOutcome as Out, ReviewSendBackOutcome,
};
use crate::session::{
    pending_baseline_registry, remove_session_input_guard_fast, ManagedSession, RestoreSpawnOptions,
};
use crate::{wake_all_hub_windows, SnailDockCoordinator};

pub(crate) const DISTILL_PROMPT_ZH: &str = "请不要修改任何文件或执行命令，直接将当前会话压缩提炼为极简 Markdown 阶段交接摘要（总计控制在 300 字内，供下一新会话直接承接）：1. 当前目标与未完成项；2. 已验证决策与已排除方案；3. 关键文件路径、符号名与下一步具体动作。";
pub(crate) const DISTILL_PROMPT_EN: &str = "Do NOT edit any files or run commands. Compress and distill this session into a concise 3-section Markdown phase handoff summary (under 220 words, ready for a clean continuation session): 1. Current Goal & Remaining Work; 2. Verified Decisions & Rejected Approaches; 3. Exact File Paths, Key Symbols & Immediate Next Step.";
pub(crate) const COMPACT_DISTILL_PROMPT_ZH: &str = "请不要修改任何文件或执行命令，直接将当前会话上下文压缩提炼为极简 Markdown 摘要（总计控制在 500 字内，供当前会话重置上下文后直接继续）：1. 当前目标、约束与未完成项；2. 已验证决策、关键数据与已排除方案；3. 关键文件路径、符号名与下一步动作。";
pub(crate) const COMPACT_DISTILL_PROMPT_EN: &str = "Do NOT edit any files or run commands. Compress and distill this session's context into a concise 3-section Markdown summary (under 350 words, ready to continue cleanly in this session): 1. Current Goal, Constraints & Remaining Work; 2. Verified Decisions, Key Facts & Rejected Approaches; 3. Exact File Paths, Key Symbols & Next Step.";
pub(crate) const DISTILL_SETTLE_DELAY: Duration = Duration::from_millis(1200);
pub(crate) const DISTILL_NO_BUSY_PROBE_DELAY: Duration = Duration::from_secs(6);
pub(crate) const DISTILL_POST_IDLE_GRACE: Duration = Duration::from_secs(8);
pub(crate) const DISTILL_HARD_TIMEOUT: Duration = Duration::from_secs(90);

#[derive(Debug, Clone)]
pub struct PendingHandoffDistill {
    pub source_session_id: String,
    pub source_title: String,
    pub target_agent: AgentKind,
    pub next_goal: String,
    pub scope: HandoffScope,
    pub started_at: Instant,
    pub saw_busy: bool,
    pub idle_since: Option<Instant>,
    pub last_probe_at: Option<Instant>,
    pub last_reported_secs: u64,
    pub baseline_assistant_count: usize,
    pub baseline_last_reply: Option<String>,
    pub pending_enter_at: Option<Instant>,
    pub op_id: u64,
    pub baseline_ready: bool,
    pub probe_in_flight: bool,
    pub finalizing: bool,
    pub in_place: bool,
}

impl PendingHandoffDistill {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        source_session_id: String,
        source_title: String,
        target_agent: AgentKind,
        next_goal: String,
        scope: HandoffScope,
        baseline_last_reply: Option<String>,
        pending_enter_at: Option<Instant>,
        op_id: u64,
        baseline_ready: bool,
        finalizing: bool,
        in_place: bool,
    ) -> Self {
        Self {
            source_session_id,
            source_title,
            target_agent,
            next_goal,
            scope,
            started_at: Instant::now(),
            saw_busy: false,
            idle_since: None,
            last_probe_at: None,
            last_reported_secs: 0,
            baseline_assistant_count: 0,
            baseline_last_reply,
            pending_enter_at,
            op_id,
            baseline_ready,
            probe_in_flight: false,
            finalizing,
            in_place,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct HandoffFinalizeRequest {
    pub from_session_id: String,
    pub target_agent: AgentKind,
    pub next_goal: String,
    pub scope: HandoffScope,
    pub distilled_summary: Option<String>,
    pub fallback_reason: Option<String>,
    pub in_place: bool,
}

pub(crate) struct HandoffBgContext {
    pub transcript_path: Option<PathBuf>,
    pub fallback_ctx: HandoffFallbackContext,
    pub changes: Vec<GitChangeItem>,
    pub branch_disp: String,
    pub stage_commits: Vec<String>,
}

pub(crate) enum HandoffBgEvent {
    BaselineReady {
        op_id: u64,
        baseline_count: usize,
        baseline_last_reply: Option<String>,
    },
    DistillProbeResult {
        op_id: u64,
        distilled: Option<String>,
    },
    FinalizeContextReady {
        op_id: u64,
        req: Box<HandoffFinalizeRequest>,
        bg_ctx: Box<HandoffBgContext>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandoffStageNode {
    pub leg: usize,
    pub session_id: Option<String>,
    pub title: String,
    pub is_current: bool,
    pub is_live: bool,
}

pub(crate) fn strip_ansi_for_handoff_excerpt(raw: &[u8], max_chars: usize) -> String {
    let text = String::from_utf8_lossy(raw);
    let mut clean = String::with_capacity(text.len().min(max_chars + 128));
    let mut it = text.chars().peekable();
    while let Some(ch) = it.next() {
        if ch == '\x1b' {
            match it.peek().copied() {
                Some('[') => {
                    it.next();
                    let _ = it.by_ref().find(|c| ('@'..='~').contains(c));
                }
                Some(']') => {
                    it.next();
                    while let Some(c) = it.next() {
                        if c == '\x07' || (c == '\x1b' && it.next_if_eq(&'\\').is_some()) {
                            break;
                        }
                    }
                }
                _ => {}
            }
        } else if ch != '\r' {
            clean.push(ch);
        }
    }
    let lines: Vec<_> = clean
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty())
        .collect();
    let joined = lines.join("\n");
    let total = joined.chars().count();
    if total > max_chars {
        let tail: String = joined.chars().skip(total - max_chars).collect();
        format!("…\n{tail}")
    } else {
        joined
    }
}

pub(crate) fn truncate_inline_budget(s: &str, max_chars: usize) -> String {
    let mut it = s.chars();
    let head: String = it.by_ref().take(max_chars).collect();
    if it.next().is_some() {
        format!("{}…", head.trim_end())
    } else {
        head
    }
}

pub fn default_handoff_child_title(from_title: &str, next_leg: usize, next_goal: &str) -> String {
    let goal = next_goal.trim();
    if !goal.is_empty() {
        return goal.chars().take(28).collect();
    }
    let digits = |t: &str| t.chars().all(|c| c.is_ascii_digit());
    let mut base = from_title.trim();
    loop {
        let stripped = base
            .rsplit_once(" · 接棒 #")
            .and_then(|(h, t)| digits(t).then_some(h))
            .or_else(|| {
                base.rsplit_once(" · Handoff #")
                    .and_then(|(h, t)| digits(t).then_some(h))
            })
            .or_else(|| {
                let (h, t) = base.rsplit_once(" · 第 ")?;
                t.strip_suffix(" 棒")
                    .filter(|n| !n.is_empty() && digits(n))
                    .map(|_| h)
            });
        match stripped.map(str::trim).filter(|h| !h.is_empty()) {
            Some(h) => base = h,
            None => break,
        }
    }
    format!("{base} · 第 {next_leg} 棒")
}

fn bi<'a>(zh: bool, z: &'a str, e: &'a str) -> &'a str {
    if zh {
        z
    } else {
        e
    }
}

fn distill_prompt_for(lang: Language, ip: bool) -> &'static str {
    match (ip, lang == Language::ZhHans) {
        (true, true) => COMPACT_DISTILL_PROMPT_ZH,
        (true, false) => COMPACT_DISTILL_PROMPT_EN,
        (false, true) => DISTILL_PROMPT_ZH,
        (false, false) => DISTILL_PROMPT_EN,
    }
}

fn timeout_key(to: bool) -> &'static str {
    if to {
        "handoff.fallback.distillTimedOut"
    } else {
        "handoff.fallback.distillUnavailable"
    }
}

fn post_idle_due(p: &PendingHandoffDistill) -> bool {
    p.saw_busy
        && p.idle_since
            .is_some_and(|t| t.elapsed() >= DISTILL_POST_IDLE_GRACE)
}

fn uid(n: usize) -> String {
    Uuid::new_v4().simple().to_string()[..n].into()
}

fn latest_reply<'a>(fb: &'a HandoffFallbackContext, s: &'a ManagedSession) -> Option<&'a str> {
    fb.latest_assistant_reply
        .as_deref()
        .or(s.latest_review_findings.as_deref())
        .map(str::trim)
        .filter(|r| !r.is_empty())
}

fn render_handoff_doc(
    s: &ManagedSession,
    req: &HandoffFinalizeRequest,
    ctx: &HandoffBgContext,
    zh: bool,
    mode: &str,
    excerpt: &str,
) -> String {
    let (ip, goal) = (req.in_place, req.next_goal.trim());
    let (title, ag, proj, br) = (
        s.display_title(),
        s.effective_agent_kind().short_name(),
        &s.project_path,
        &ctx.branch_disp,
    );
    let (pleg, nleg) = (s.handoff_leg.max(1), s.handoff_leg.max(1) + 1);
    let max_p = match req.scope {
        HandoffScope::RecentRecommended => 6,
        HandoffScope::FullSession => 16,
    };
    let distilled = req
        .distilled_summary
        .as_deref()
        .map(str::trim)
        .filter(|x| !x.is_empty());
    let mut md = match (ip, zh) {
        (true, true) => format!(
            "# 会话上下文压缩摘要 · {title}\n\n- 会话：{ag} | 分支：`{br}` | 模式：{mode}\n- 项目目录：`{proj}`\n\n> 以下为当前会话压缩后的上下文摘要，供你在本会话以干净上下文无缝继续。请基于下方已验证决策与精确文件路径回应用户后续指令，避免重复走已排除的旧路；如需追查压缩前历史细节，仅按文末路径局部抽查压缩前 Transcript。\n"
        ),
        (true, false) => format!(
            "# In-Session Context Compaction · {title}\n\n- Session: {ag} | Branch: `{br}` | Mode: {mode}\n- Project: `{proj}`\n\n> Below is the compacted context summary for continuing cleanly in this same session. Build on these verified decisions and exact file paths when responding to the user's instructions without repeating rejected approaches; inspect the pre-compaction transcript only by targeted lookup if needed.\n"
        ),
        (false, true) => format!(
            "# 阶段交接单 · {title} (第 {nleg} 棒)\n\n- 来源：{ag}（第 {pleg} 棒） | 分支：`{br}` | 模式：{mode}\n- 项目目录：`{proj}`\n\n> 以下为上一阶段的上下文交接摘要，供你在全新干净会话中无缝承接。请基于下方已验证决策与精确文件路径回应用户后续指令，避免重复走已排除的旧路；如需追查历史细节，仅按文末路径局部抽查原 Transcript。\n"
        ),
        (false, false) => format!(
            "# Phase Handoff · {title} (Leg #{nleg})\n\n- Source: {ag} (Leg #{pleg}) | Branch: `{br}` | Mode: {mode}\n- Project: `{proj}`\n\n> Below is the phase handoff summary from the previous session for continuity in this clean context window. Build on these verified decisions and exact file paths when responding to the user's instructions without repeating rejected approaches; inspect the source transcript only by targeted lookup if needed.\n"
        ),
    };
    if !goal.is_empty() {
        let h1 = bi(zh, "下一阶段目标", "Next Phase Goal");
        let _ = write!(md, "\n## 01 {h1}\n\n{goal}\n");
    }
    if let Some(sum) = distilled {
        let h2 = match (ip, zh) {
            (true, true) => "压缩前目标、已验证决策与下一步（精炼摘要）",
            (true, false) => "Pre-Compaction Goal, Verified Decisions & Next Step (Distilled)",
            (false, true) => "阶段目标、已验证决策与下一步（原会话精炼）",
            (false, false) => "Goal, Verified Decisions & Next Step (Distilled)",
        };
        let _ = write!(md, "\n## 02 {h2}\n\n{sum}\n");
    } else {
        let h2 = match (ip, zh) {
            (true, true) => "压缩前上下文摘要",
            (true, false) => "Pre-Compaction Context Summary",
            (false, true) => "原会话上下文摘要",
            (false, false) => "Parent Context Summary",
        };
        let _ = write!(md, "\n## 02 {h2}\n\n");
        let fb = &ctx.fallback_ctx;
        if let Some(ref a) = fb.initial_goal_anchor {
            let p = bi(zh, "**初始需求锚点**：", "**Initial Goal Anchor**: ");
            let _ = write!(md, "> {p}{a}\n\n");
        }
        let (lbl, col) = (bi(zh, "提示词", "Prompt"), bi(zh, "：", ": "));
        if !fb.recent_user_prompts.is_empty() {
            let om = fb
                .total_user_prompts
                .saturating_sub(fb.recent_user_prompts.len());
            if om > 0 {
                let _ = if zh {
                    write!(
                        md,
                        "> … [已省略较早的 {om} 条历史指令，核心目标与最新需求已保留] …\n\n"
                    )
                } else {
                    write!(
                        md,
                        "> … [Omitted {om} earlier prompt(s); core goal & latest requirements preserved] …\n\n"
                    )
                };
            }
            for (i, p) in &fb.recent_user_prompts {
                let _ = writeln!(md, "- {lbl} #{i}{col}{p}");
            }
        } else {
            for (i, (_, p)) in s.prompts.iter().rev().take(max_p).rev().enumerate() {
                let n = i + 1;
                let _ = writeln!(md, "- {lbl} #{n}{col}{p}");
            }
        }
        if let Some(r) = latest_reply(fb, s) {
            let h = bi(zh, "原会话末轮结论", "Latest Parent Reply");
            let _ = write!(md, "\n### {h}\n\n{r}\n");
        } else if !excerpt.trim().is_empty() {
            let _ = write!(
                md,
                "\n### 原会话近期终端输出摘录\n\n```text\n{excerpt}\n```\n"
            );
        }
    }
    let h3 = bi(
        zh,
        "精确文件路径与当前变更",
        "Exact File Paths & Current Changes",
    );
    let _ = write!(md, "\n## 03 {h3}\n\n");
    if ctx.changes.is_empty() && ctx.stage_commits.is_empty() {
        md.push_str(bi(
            zh,
            "当前会话未检测到代码变更（可结合上方决策直接开展下一阶段工作）。\n",
            "No code changes detected for this session.\n",
        ));
    } else {
        for c in &ctx.changes {
            let _ = writeln!(md, "- `[{}]` `{}`", c.status, c.rel_path);
        }
        if !ctx.stage_commits.is_empty() {
            md.push_str(bi(
                zh,
                "\n本阶段新增提交：\n",
                "\nCommits created in this stage:\n",
            ));
            for cm in &ctx.stage_commits {
                let _ = writeln!(md, "- {cm}");
            }
        }
    }
    let tp = ctx
        .transcript_path
        .as_ref()
        .or(ctx.fallback_ctx.transcript_path.as_ref());
    if s.native_session_id.is_some() || tp.is_some() {
        let (sec, idl, logl) = match (ip, zh) {
            (true, true) => (
                "压缩前 Transcript 只读溯源（仅按需局部查阅）",
                "压缩前 Session ID：",
                "压缩前日志（按需局部查阅）：",
            ),
            (true, false) => (
                "Pre-Compaction Transcript Pointer (Targeted Lookup Only)",
                "Pre-compaction Session ID: ",
                "Pre-compaction transcript (targeted lookup only): ",
            ),
            (false, true) => (
                "原会话 Transcript 只读溯源（仅按需局部查阅）",
                "原会话 Session ID：",
                "原会话日志（按需局部查阅）：",
            ),
            (false, false) => (
                "Source Transcript Pointer (Targeted Lookup Only)",
                "Source Session ID: ",
                "Source transcript (targeted lookup only): ",
            ),
        };
        let _ = write!(md, "\n## 04 {sec}\n\n");
        if let Some(ref nid) = s.native_session_id {
            let _ = writeln!(md, "- {idl}`{nid}`");
        }
        if let Some(p) = tp {
            let _ = writeln!(md, "- {logl}`{}`", p.display());
        }
    }
    md
}

fn render_inline_prompt(
    s: &ManagedSession,
    req: &HandoffFinalizeRequest,
    ctx: &HandoffBgContext,
    zh: bool,
    mode: &str,
    doc_path: &Path,
    excerpt: &str,
) -> String {
    let (ip, goal) = (req.in_place, req.next_goal.trim());
    let (title, ag, br, dp) = (
        s.display_title(),
        s.effective_agent_kind().short_name(),
        &ctx.branch_disp,
        doc_path.display(),
    );
    let nleg = s.handoff_leg.max(1) + 1;
    let budget = match req.scope {
        HandoffScope::RecentRecommended => 1800,
        HandoffScope::FullSession => 2800,
    };
    let distilled = req
        .distilled_summary
        .as_deref()
        .map(str::trim)
        .filter(|x| !x.is_empty());
    let mut out = match (ip, zh) {
        (true, true) => format!(
            "[会话上下文压缩] 当前会话「{title}」（{ag} · {mode} · 分支 `{br}`）\n完整压缩摘要：{dp}\n"
        ),
        (true, false) => format!(
            "[In-Session Context Compaction] Session \"{title}\" ({ag} · {mode} · branch `{br}`)\nFull summary: {dp}\n"
        ),
        (false, true) => format!(
            "[阶段接棒 · 第 {nleg} 棒] 来自「{title}」（{ag} · {mode} · 分支 `{br}`）\n完整交接单：{dp}\n"
        ),
        (false, false) => format!(
            "[Phase Handoff · Leg #{nleg}] From \"{title}\" ({ag} · {mode} · branch `{br}`)\nFull handoff packet: {dp}\n"
        ),
    };
    if !goal.is_empty() {
        let h = bi(zh, "【下一阶段目标】", "[Next Phase Goal]");
        let _ = write!(out, "\n{h}\n{goal}\n");
    }
    if let Some(sum) = distilled {
        let h = bi(zh, "【原会话精炼摘要】", "[Distilled Phase Summary]");
        let body = truncate_inline_budget(sum, budget);
        let _ = write!(out, "\n{h}\n{body}\n");
    } else {
        let h = bi(
            zh,
            "【原会话上下文摘要（兜底）】",
            "[Parent Context Summary (Fallback)]",
        );
        let _ = write!(out, "\n{h}\n");
        let (fb, mut conv) = (&ctx.fallback_ctx, String::new());
        if let Some(ref a) = fb.initial_goal_anchor {
            let _ = writeln!(conv, "初始目标: {a}");
        }
        if !fb.recent_user_prompts.is_empty() {
            let skip = fb.recent_user_prompts.len().saturating_sub(4);
            for (i, p) in fb.recent_user_prompts.iter().skip(skip) {
                let _ = writeln!(conv, "指令 #{i}: {p}");
            }
        } else {
            for (i, (_, p)) in s.prompts.iter().rev().take(4).rev().enumerate() {
                let n = i + 1;
                let _ = writeln!(conv, "指令 #{n}: {p}");
            }
        }
        if let Some(r) = latest_reply(fb, s) {
            let body = truncate_inline_budget(r, 600);
            let _ = write!(conv, "\n末轮结论:\n{body}\n");
        } else if !excerpt.trim().is_empty() {
            let _ = writeln!(conv, "{}", truncate_inline_budget(excerpt, 800));
        }
        if conv.trim().is_empty() {
            conv.push_str("（暂无历史对话记录）\n");
        }
        out.push_str(&truncate_inline_budget(&conv, budget));
        if !ctx.changes.is_empty() {
            let h = bi(zh, "【未提交变更】", "[Uncommitted Changes]");
            let _ = write!(out, "\n{h}\n");
            for c in ctx.changes.iter().take(8) {
                let _ = writeln!(out, "- {} {}", c.status, c.rel_path);
            }
        }
        if !ctx.stage_commits.is_empty() {
            let h = bi(zh, "【本阶段提交】", "[Stage Commits]");
            let _ = write!(out, "\n{h}\n");
            for cm in ctx.stage_commits.iter().take(4) {
                let _ = writeln!(out, "- {cm}");
            }
        }
    }
    if goal.is_empty() {
        out.push_str(match (ip, zh, distilled.is_some()) {
            (true, true, _) => "\n以上为本会话压缩后的上下文摘要，无需复述或再次总结；只需简短回复「上下文已压缩，等待指令」即可（先不要修改任何文件）。",
            (true, false, _) => "\nThe above is the compacted context summary for this session. Reply briefly with \"Context compacted, ready to continue\" without re-summarizing or editing files.",
            (false, true, true) => "\n以上为原会话已压缩提炼的上下文，无需复述或再次总结；只需简短回复「已接棒，等待指令」即可（先不要修改任何文件）。",
            (false, true, false) => "\n只需简短回复「已接棒，等待指令」（1-2 句即可，无需展开复述，先不要修改任何文件）。",
            (false, false, true) => "\nThe above summary was already distilled by the parent session. Reply briefly with \"Ready for next instruction\" without re-summarizing or editing files.",
            (false, false, false) => "\nReply briefly with \"Ready for next instruction\" (1-2 sentences, no full recap, do not edit files yet).",
        });
    } else {
        let p = bi(
            zh,
            "请基于上述精炼摘要直接推进：",
            "Build on the above distilled summary and proceed with: ",
        );
        let _ = write!(out, "\n{p}{goal}");
    }
    out
}

impl SnailDockCoordinator {
    fn h_sess(&self, id: &str) -> Option<&ManagedSession> {
        self.sessions.iter().find(|s| s.id == id)
    }

    fn h_sess_mut(&mut self, id: &str) -> Option<&mut ManagedSession> {
        self.sessions.iter_mut().find(|s| s.id == id)
    }

    fn h_sess_req(&self, id: &str) -> Result<ManagedSession> {
        self.h_sess(id)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("source session not found"))
    }

    fn t(&self, key: &'static str) -> &'static str {
        I18n::global().get(self.settings.language, key)
    }

    fn tf(&self, key: &'static str, args: &[&str]) -> String {
        I18n::global().format(self.settings.language, key, args)
    }

    fn next_handoff_op_id(&mut self) -> u64 {
        self.handoff_op_seq = self.handoff_op_seq.wrapping_add(1).max(1);
        self.handoff_op_seq
    }

    fn reviews_doc(&self, name: String) -> PathBuf {
        let dir = self.storage.data_dir().join("reviews");
        let _ = fs::create_dir_all(&dir);
        dir.join(name)
    }

    fn spawn_h_bg(
        &self,
        name: &str,
        f: impl FnOnce() -> HandoffBgEvent + Send + 'static,
    ) -> std::io::Result<()> {
        let (bg, wake) = (
            Arc::clone(&self.handoff_bg_results),
            self.ui_wake_tx.clone(),
        );
        std::thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                bg.lock().push(f());
                wake_all_hub_windows(&wake);
            })?;
        Ok(())
    }

    fn account_config_dir(&self, aid: Option<&str>) -> Option<String> {
        let aid = aid?;
        self.settings
            .agent_accounts
            .iter()
            .find(|a| a.id == aid)
            .map(|a| a.config_dir.clone())
    }

    fn show_handoff_error(&mut self, ip: bool, err: &anyhow::Error) {
        let k = if ip {
            "handoff.toast.compactFailed"
        } else {
            "handoff.toast.launchFailed"
        };
        self.show_toast(self.tf(k, &[&err.to_string()]));
    }

    fn finalize_pending_or_toast(
        &mut self,
        p: PendingHandoffDistill,
        sum: Option<String>,
        fb: Option<String>,
    ) {
        let ip = p.in_place;
        let req = HandoffFinalizeRequest {
            from_session_id: p.source_session_id,
            target_agent: p.target_agent,
            next_goal: p.next_goal,
            scope: p.scope,
            distilled_summary: sum,
            fallback_reason: fb,
            in_place: ip,
        };
        if let Err(err) = self.start_handoff_finalize_async(req, p.source_title, Some(p.op_id)) {
            self.pending_handoff_distill = None;
            self.show_handoff_error(ip, &err);
        }
    }

    fn finish_poll(
        &mut self,
        p: PendingHandoffDistill,
        sum: Option<String>,
        fb: Option<String>,
    ) -> bool {
        self.pending_handoff_distill = Some(p.clone());
        self.finalize_pending_or_toast(p, sum, fb);
        true
    }

    fn set_child_lineage(
        &mut self,
        child_id: &str,
        parent: &ManagedSession,
    ) -> Option<&mut ManagedSession> {
        let c = self.h_sess_mut(child_id)?;
        c.parent_session_id = Some(parent.id.clone());
        c.parent_native_session_id = parent.native_session_id.clone();
        c.parent_agent_kind = Some(parent.effective_agent_kind());
        c.parent_account_id = parent.account_id.clone();
        c.parent_title = Some(parent.display_title());
        Some(c)
    }

    pub fn request_handoff_with_scope(
        &mut self,
        from_session_id: &str,
        target_agent: AgentKind,
        next_goal: &str,
        scope: HandoffScope,
    ) -> Result<Option<String>> {
        self.request_context_handoff_or_compact(
            from_session_id,
            target_agent,
            next_goal,
            scope,
            false,
        )
    }

    pub fn request_in_place_context_compact(
        &mut self,
        from_session_id: &str,
        scope: HandoffScope,
    ) -> Result<Option<String>> {
        let target = self.h_sess_req(from_session_id)?.effective_agent_kind();
        if target == AgentKind::Shell {
            return Ok(None);
        }
        self.request_context_handoff_or_compact(from_session_id, target, "", scope, true)
    }

    fn request_context_handoff_or_compact(
        &mut self,
        from_sid: &str,
        target: AgentKind,
        goal: &str,
        scope: HandoffScope,
        ip: bool,
    ) -> Result<Option<String>> {
        if self.pending_handoff_distill.is_some() {
            self.show_toast(self.t("handoff.toast.alreadyInProgress"));
            return Ok(None);
        }
        let s = self.h_sess_req(from_sid)?;
        let (title, agent) = (s.display_title(), s.effective_agent_kind());
        if ip && (s.state.is_running() || s.state.is_waiting()) {
            self.show_toast(self.t("handoff.toast.compactBusy"));
            return Ok(None);
        }
        let mk_req = |fb: Option<String>, in_p: bool| HandoffFinalizeRequest {
            from_session_id: from_sid.into(),
            target_agent: target,
            next_goal: goal.into(),
            scope,
            distilled_summary: None,
            fallback_reason: fb,
            in_place: in_p,
        };
        if agent == AgentKind::Shell {
            if !ip {
                self.start_handoff_finalize_async(mk_req(None, false), title, None)?;
            }
            return Ok(None);
        }
        let exited = s.live_pty().is_none_or(|p| p.is_exited());
        let fb_key = if s.is_context_near_limit() {
            Some("handoff.fallback.contextNearLimit")
        } else if exited || matches!(s.state, SessionState::Stopped(_)) {
            Some("handoff.fallback.parentNotRunning")
        } else if s.state.is_running() {
            Some("handoff.fallback.parentBusy")
        } else {
            None
        };
        if let Some(k) = fb_key {
            let r = self.t(k).to_string();
            self.start_handoff_finalize_async(mk_req(Some(r), ip), title, None)?;
            return Ok(None);
        }

        let op_id = self.next_handoff_op_id();
        let prompt = distill_prompt_for(self.settings.language, ip);
        let mk_p = |ent, rdy| {
            PendingHandoffDistill::new(
                from_sid.into(),
                title.clone(),
                target,
                goal.into(),
                scope,
                s.latest_review_findings.clone(),
                ent,
                op_id,
                rdy,
                false,
                ip,
            )
        };
        let enter = || Some(Instant::now() + Duration::from_millis(180));
        if let Some(nid) = s.native_session_id.clone() {
            self.pending_handoff_distill = Some(mk_p(None, false));
            let proj = self.session_probe_work_root(&s);
            let adir = self.account_config_dir(s.account_id.as_deref());
            let spawned = self
                .spawn_h_bg("snaildock-handoff-baseline", move || {
                    let (c, r) =
                        snapshot_assistant_reply_state(agent, &proj, adir.as_deref(), &nid);
                    HandoffBgEvent::BaselineReady {
                        op_id,
                        baseline_count: c,
                        baseline_last_reply: r,
                    }
                })
                .is_ok();
            if !spawned {
                if let Some(ref mut p) = self.pending_handoff_distill {
                    p.baseline_ready = true;
                    p.pending_enter_at = enter();
                }
                if let Some(pty) = s.live_pty() {
                    pty.paste_text(prompt);
                }
            }
        } else {
            if let Some(pty) = s.live_pty() {
                pty.paste_text(prompt);
            }
            self.pending_handoff_distill = Some(mk_p(enter(), true));
        }
        let _ = self.ui_wake_tx.try_send(());
        Ok(None)
    }

    fn start_handoff_finalize_async(
        &mut self,
        req: HandoffFinalizeRequest,
        title: String,
        existing_op: Option<u64>,
    ) -> Result<()> {
        let s = self.h_sess_req(&req.from_session_id)?;
        let (root, agent) = (self.session_probe_work_root(&s), s.effective_agent_kind());
        let adir = self.account_config_dir(s.account_id.as_deref());
        let (nid, base_oid) = (s.native_session_id, s.base_head_oid);
        let op_id = existing_op.unwrap_or_else(|| self.next_handoff_op_id());
        if let Some(ref mut p) = self.pending_handoff_distill {
            p.op_id = op_id;
            p.finalizing = true;
            p.probe_in_flight = false;
            p.pending_enter_at = None;
            p.in_place = req.in_place;
        } else {
            self.pending_handoff_distill = Some(PendingHandoffDistill::new(
                req.from_session_id.clone(),
                title,
                req.target_agent,
                req.next_goal.clone(),
                req.scope,
                None,
                None,
                op_id,
                true,
                true,
                req.in_place,
            ));
        }
        let (scope, need_fb) = (req.scope, req.distilled_summary.is_none());
        if let Err(err) = self.spawn_h_bg("snaildock-handoff-finalize", move || {
            let bg_ctx = collect_handoff_bg_context(
                agent,
                &root,
                adir.as_deref(),
                nid.as_deref(),
                base_oid.as_deref(),
                scope,
                need_fb,
            );
            HandoffBgEvent::FinalizeContextReady {
                op_id,
                req: Box::new(req),
                bg_ctx: Box::new(bg_ctx),
            }
        }) {
            self.pending_handoff_distill = None;
            return Err(anyhow::anyhow!(
                "spawn handoff finalize thread failed: {err}"
            ));
        }
        let _ = self.ui_wake_tx.try_send(());
        Ok(())
    }

    pub fn skip_pending_handoff_distill(&mut self) {
        if let Some(p) = self
            .pending_handoff_distill
            .clone()
            .filter(|p| !p.finalizing)
        {
            let r = self.t("handoff.fallback.skippedDistillWait").to_string();
            self.finalize_pending_or_toast(p, None, Some(r));
            let _ = self.ui_wake_tx.try_send(());
        }
    }

    pub fn cancel_pending_handoff_distill(&mut self) {
        if let Some(p) = self.pending_handoff_distill.take() {
            let k = if p.in_place {
                "handoff.toast.compactCancelled"
            } else {
                "handoff.toast.distillCancelled"
            };
            self.show_toast(self.t(k));
            let _ = self.ui_wake_tx.try_send(());
        }
    }

    pub(crate) fn poll_pending_handoff_distill(&mut self) -> bool {
        use HandoffBgEvent as BgEv;
        let events = std::mem::take(&mut *self.handoff_bg_results.lock());
        let lang = self.settings.language;
        let mut mutated = false;
        for ev in events {
            match ev {
                BgEv::BaselineReady {
                    op_id,
                    baseline_count,
                    baseline_last_reply,
                } => {
                    let paste = self
                        .pending_handoff_distill
                        .as_mut()
                        .filter(|p| p.op_id == op_id && !p.baseline_ready && !p.finalizing)
                        .map(|p| {
                            p.baseline_assistant_count = baseline_count;
                            if baseline_last_reply.is_some() {
                                p.baseline_last_reply = baseline_last_reply;
                            }
                            p.baseline_ready = true;
                            p.started_at = Instant::now();
                            p.pending_enter_at = Some(Instant::now() + Duration::from_millis(180));
                            (p.source_session_id.clone(), p.in_place)
                        });
                    if let Some((sid, ip)) = paste {
                        if let Some(pty) = self.h_sess(&sid).and_then(|s| s.live_pty()) {
                            pty.paste_text(distill_prompt_for(lang, ip));
                        }
                        mutated = true;
                    }
                }
                BgEv::DistillProbeResult { op_id, distilled } => {
                    let act = self
                        .pending_handoff_distill
                        .as_mut()
                        .filter(|p| p.op_id == op_id && !p.finalizing)
                        .and_then(|p| {
                            p.probe_in_flight = false;
                            if let Some(s) = distilled {
                                return Some((p.clone(), Some(s), None));
                            }
                            let to = p.started_at.elapsed() >= DISTILL_HARD_TIMEOUT;
                            let r = I18n::global().get(lang, timeout_key(to)).to_string();
                            (post_idle_due(p) || to).then(|| (p.clone(), None, Some(r)))
                        });
                    if let Some((p, s, r)) = act {
                        self.finalize_pending_or_toast(p, s, r);
                        mutated = true;
                    }
                }
                BgEv::FinalizeContextReady { op_id, req, bg_ctx } => {
                    if self
                        .pending_handoff_distill
                        .as_ref()
                        .is_some_and(|p| p.op_id == op_id)
                    {
                        let ip = req.in_place;
                        self.pending_handoff_distill = None;
                        if let Err(err) = self.complete_handoff_session_with_context(*req, *bg_ctx)
                        {
                            self.show_handoff_error(ip, &err);
                        }
                        mutated = true;
                    }
                }
            }
        }
        let Some(mut p) = self.pending_handoff_distill.take() else {
            return mutated;
        };
        let tick = |p: &mut PendingHandoffDistill, m: &mut bool| {
            let secs = p.started_at.elapsed().as_secs();
            if secs != p.last_reported_secs {
                p.last_reported_secs = secs;
                *m = true;
            }
        };
        if p.finalizing || !p.baseline_ready {
            tick(&mut p, &mut mutated);
            self.pending_handoff_distill = Some(p);
            return mutated;
        }
        let Some(s) = self.h_sess(&p.source_session_id).cloned() else {
            return true;
        };
        if p.pending_enter_at.is_some_and(|t| Instant::now() >= t) {
            p.pending_enter_at = None;
            if let Some(pty) = s.live_pty() {
                pty.write_input(b"\r");
                crate::session::update_session_input_guard_fast(
                    &s.id,
                    "",
                    false,
                    Some(Local::now().timestamp()),
                );
            }
            mutated = true;
        }
        if s.live_pty().is_none_or(|x| x.is_exited()) || matches!(s.state, SessionState::Stopped(_))
        {
            let r = self.t("handoff.fallback.parentNotRunning").to_string();
            return self.finish_poll(p, None, Some(r));
        }
        if s.state.is_running() {
            p.saw_busy = true;
            p.idle_since = None;
        } else if p.saw_busy && p.idle_since.is_none() {
            p.idle_since = Some(Instant::now());
        }
        let el = p.started_at.elapsed();
        let settled = p.saw_busy
            && p.idle_since
                .is_some_and(|t| t.elapsed() >= DISTILL_SETTLE_DELAY);
        let to = el >= DISTILL_HARD_TIMEOUT;
        let ready = settled || (!p.saw_busy && el >= DISTILL_NO_BUSY_PROBE_DELAY);
        let cool = p
            .last_probe_at
            .is_none_or(|t| t.elapsed() >= Duration::from_millis(400));
        if !p.probe_in_flight && (to || (ready && cool)) {
            p.last_probe_at = Some(Instant::now());
            let fresh = s
                .latest_review_findings
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty() && p.baseline_last_reply.as_deref() != Some(*t));
            if let Some(t) = fresh {
                return self.finish_poll(p, Some(t.into()), None);
            }
            if let Some(nid) = s.native_session_id.clone() {
                let proj = self.session_probe_work_root(&s);
                let ag = s.effective_agent_kind();
                let adir = self.account_config_dir(s.account_id.as_deref());
                let (op_id, bc, bl) = (
                    p.op_id,
                    p.baseline_assistant_count,
                    p.baseline_last_reply.clone(),
                );
                p.probe_in_flight = self
                    .spawn_h_bg("snaildock-handoff-probe", move || {
                        let d = extract_distilled_assistant_reply(
                            ag,
                            &proj,
                            adir.as_deref(),
                            &nid,
                            bc,
                            bl.as_deref(),
                        );
                        HandoffBgEvent::DistillProbeResult {
                            op_id,
                            distilled: d,
                        }
                    })
                    .is_ok();
            } else if post_idle_due(&p) || to {
                let r = self.t(timeout_key(to)).to_string();
                return self.finish_poll(p, None, Some(r));
            }
        }
        tick(&mut p, &mut mutated);
        self.pending_handoff_distill = Some(p);
        mutated
    }

    pub(crate) fn complete_handoff_session_with_context(
        &mut self,
        req: HandoffFinalizeRequest,
        bg_ctx: HandoffBgContext,
    ) -> Result<String> {
        let zh = self.settings.language == Language::ZhHans;
        let s = self.h_sess_req(&req.from_session_id)?;
        let (ip, goal, target) = (req.in_place, req.next_goal.trim(), req.target_agent);
        let work_root = self.session_probe_work_root(&s);
        let distilled = req
            .distilled_summary
            .as_deref()
            .map(str::trim)
            .filter(|x| !x.is_empty());
        let no_ctx = distilled.is_none()
            && bg_ctx.fallback_ctx.recent_user_prompts.is_empty()
            && bg_ctx.fallback_ctx.latest_assistant_reply.is_none()
            && s.prompts.is_empty()
            && s.latest_review_findings.is_none();
        let excerpt = no_ctx
            .then(|| {
                s.live_pty()
                    .map(|p| strip_ansi_for_handoff_excerpt(&p.export_history_ansi(80), 2000))
            })
            .flatten()
            .unwrap_or_default();

        let prefix = if ip { "compact" } else { "ho" };
        let doc_path = self.reviews_doc(format!("{prefix}-{}.md", uid(10)));
        let base_mode = match (ip, distilled.is_some(), zh) {
            (true, true, true) => "精炼压缩",
            (true, true, false) => "Distilled Compaction",
            (true, false, true) => "直接上下文压缩",
            (true, false, false) => "Direct Context Compaction",
            (false, true, true) => "精炼决策接棒",
            (false, true, false) => "Distilled Continuation",
            (false, false, true) => "直接上下文接棒",
            (false, false, false) => "Direct Context Continuation",
        };
        let mode_label = match (distilled.is_none(), req.fallback_reason.as_deref()) {
            (true, Some(r)) => format!("{base_mode}{}{r}{}", bi(zh, "（", " ("), bi(zh, "）", ")")),
            _ => base_mode.into(),
        };
        let md = render_handoff_doc(&s, &req, &bg_ctx, zh, &mode_label, &excerpt);
        fs::write(&doc_path, &md)?;

        let silent = target == AgentKind::Claude
            && self
                .agent_statuses
                .iter()
                .any(|x| x.kind == AgentKind::Claude && x.hook_connected);
        let initial_prompt = if silent {
            (!goal.is_empty()).then(|| goal.to_string())
        } else {
            Some(render_inline_prompt(
                &s,
                &req,
                &bg_ctx,
                zh,
                &mode_label,
                &doc_path,
                &excerpt,
            ))
        };
        let doc_str = doc_path.to_string_lossy().into_owned();

        if ip {
            let idx = self
                .sessions
                .iter()
                .position(|x| x.id == s.id)
                .ok_or_else(|| anyhow::anyhow!("source session not found"))?;
            let prev = self.sessions[idx].clone();
            let was_active = self.active_session_id.as_deref() == Some(s.id.as_str());
            let live_cwd = prev
                .live_pty()
                .and_then(|p| p.osc_cwd())
                .filter(|c| !c.is_empty() && Path::new(c).is_dir());
            let hist = prev
                .live_pty()
                .map(|p| p.export_history_ansi(2500))
                .filter(|b| !b.is_empty())
                .or_else(|| self.storage.load_terminal_history(&prev.id));
            if let Some(ref h) = hist {
                let _ = self.storage.save_terminal_history(&prev.id, h);
            }
            let div = bi(
                zh,
                "─── 上下文已压缩 · 已在本会话以干净上下文继续 ───",
                "─── Context compacted · continuing cleanly in this session ───",
            );
            let ro_root = self
                .readonly_worker_isolation_for_session(&prev.id)
                .map(|(r, _)| r)
                .or_else(|| prev.readonly_repo_root.clone());
            let cwd = live_cwd
                .or_else(|| (work_root != prev.project_path).then_some(work_root))
                .or_else(|| prev.dormant_cwd.clone());
            let mut extra_envs = Vec::new();
            if ro_root.is_some() {
                extra_envs.push(("SNAILDOCK_ORCH_READ_ONLY".into(), "1".into()));
                if let Some(ref snap) = cwd {
                    extra_envs.push(("SNAILDOCK_READONLY_SNAPSHOT".into(), snap.clone()));
                }
            }
            if let Some(pty) = prev.live_pty() {
                pty.terminate_and_wait_mux();
            }
            remove_session_input_guard_fast(&prev.id);
            pending_baseline_registry().lock().remove(&prev.id);
            self.sessions.remove(idx);

            let history_divider = hist.as_ref().map(|_| div.to_string());
            let opts = RestoreSpawnOptions {
                existing_session_id: Some(prev.id.clone()),
                preserved_created_at: Some(prev.created_at),
                initial_cwd: cwd,
                initial_history_ansi: hist,
                history_divider,
                seed_history_to_scrollback_only: true,
                suppress_persist: true,
                initial_prompt,
                worktree_id: prev.worktree_id.clone(),
                work_root_override: prev.work_root_override.clone(),
                readonly_repo_root: ro_root,
                ctl_role_worker: self.worker_binding_for_session(&prev.id),
                extra_envs,
            };
            let res = self.spawn_session_internal(
                &prev.project_path,
                target,
                prev.account_id.clone(),
                Some(prev.title.clone()),
                prev.lineage_badge.clone(),
                Some(doc_str),
                prev.review_parent_id.clone(),
                None,
                false,
                Some(opts),
            );
            return match res {
                Ok(sid) => {
                    if let Some(ni) = self.sessions.iter().position(|x| x.id == sid) {
                        let mut c = self.sessions.remove(ni);
                        c.carry_lineage_from(&prev);
                        c.process_generation = prev.process_generation.saturating_add(1);
                        c.runtime_phase = SessionLifecyclePhase::Running;
                        c.manual_unread = false;
                        c.manual_unread_sticky = false;
                        c.done_reviewed = false;
                        c.snoozed_handoff_banner = false;
                        c.last_turn_context_tokens = 0;
                        c.context_window_capacity = prev.context_window_capacity;
                        c.context_capacity_authoritative = prev.context_capacity_authoritative;
                        if let Some(old) = prev.native_session_id {
                            Arc::make_mut(&mut c.excluded_native_ids).insert(old);
                        }
                        self.sessions.insert(idx.min(self.sessions.len()), c);
                    }
                    if was_active {
                        self.active_session_id = Some(sid.clone());
                    }
                    self.persist_workspace();
                    let toast = match req.fallback_reason {
                        Some(ref r) => format!(
                            "{}（{r}）",
                            self.t("handoff.toast.compactCompletedFallback")
                        ),
                        None => self.t("handoff.toast.compactCompleted").into(),
                    };
                    self.show_toast(toast);
                    Ok(sid)
                }
                Err(err) => {
                    self.sessions.insert(idx.min(self.sessions.len()), prev);
                    Err(err)
                }
            };
        }

        let next_leg = s.handoff_leg.max(1) + 1;
        let new_title = default_handoff_child_title(&s.display_title(), next_leg, &req.next_goal);
        let on_src = self.active_session_id.as_deref() == Some(s.id.as_str())
            || self.active_session_id.is_none();
        let opts = RestoreSpawnOptions {
            initial_prompt,
            initial_cwd: (work_root != s.project_path).then_some(work_root),
            worktree_id: s.worktree_id.clone(),
            work_root_override: s.work_root_override.clone(),
            ..Default::default()
        };
        let new_id = self.spawn_session_internal(
            &s.project_path,
            target,
            None,
            Some(new_title),
            Some(format!("接棒 #{next_leg}")),
            Some(doc_str),
            None,
            None,
            on_src,
            Some(opts),
        )?;
        let badge = self.t("handoff.lineage.handedOffBadge").to_string();
        if let Some(p) = self.h_sess_mut(&req.from_session_id) {
            p.lineage_badge = Some(badge);
        }
        if let Some(c) = self.set_child_lineage(&new_id, &s) {
            c.handoff_leg = next_leg;
        }
        self.persist_workspace();
        let ag = target.short_name();
        let toast = if !on_src {
            self.tf("handoff.toast.launchedBackground", &[ag])
        } else if let Some(ref r) = req.fallback_reason {
            format!(
                "{}（{r}）",
                self.tf("handoff.toast.launchedFallback", &[ag])
            )
        } else {
            self.tf("handoff.toast.launched", &[ag])
        };
        self.show_toast(toast);
        Ok(new_id)
    }

    pub fn start_cross_review(
        &mut self,
        from_session_id: &str,
        reviewer_agent: AgentKind,
        focus_note: &str,
    ) -> Result<String> {
        self.start_cross_review_with_scope(
            from_session_id,
            reviewer_agent,
            focus_note,
            HandoffScope::RecentRecommended,
        )
    }

    pub fn start_cross_review_with_scope(
        &mut self,
        from_session_id: &str,
        reviewer_agent: AgentKind,
        focus_note: &str,
        scope: HandoffScope,
    ) -> Result<String> {
        let s = self.h_sess_req(from_session_id)?;
        let (root, title, agent) = (
            self.session_probe_work_root(&s),
            s.display_title(),
            s.effective_agent_kind(),
        );
        let adir = self.account_config_dir(s.account_id.as_deref());
        let rp = Path::new(&root);
        let all = list_git_changes(rp);
        let touched = s
            .native_session_id
            .as_deref()
            .map(|id| extract_session_touched_files(agent, &root, adir.as_deref(), id))
            .unwrap_or_default();
        let attr = attribute_review_git_changes(&all, &touched);
        let fb_reason = attr.fallback_reason();
        let br = inspect_git_summary(rp).0.unwrap_or_else(|| "HEAD".into());
        let base_head = inspect_git_head_oid(rp);
        let bh_s = base_head.as_deref().unwrap_or("unborn");
        let doc = self.reviews_doc(format!("审查方案-{}.md", uid(8)));
        let focus = focus_note.trim();
        let mut md = format!(
            "# 独立质量审查上下文 (Plan-First Cross Review)\n\n\
             > [!IMPORTANT]\n\
             > You are an independent quality reviewer. **Deliver a structured review plan first and do NOT edit project files or mutate Git state until the user explicitly approves**; after reading your plan, the user will decide whether to send findings back to the parent session for verification before fixing.\n\n\
             - 来源会话：`{title}` | 分支：`{br}` | 基准提交：`{bh_s}`\n"
        );
        if !focus.is_empty() {
            let _ = writeln!(md, "- 重点关注：{focus}");
        }
        md.push_str("\n## 用户任务指令脉络（需求真源）\n");
        let lim = match scope {
            HandoffScope::RecentRecommended => 6,
            HandoffScope::FullSession => 48,
        };
        for (_, p) in s.prompts.iter().rev().take(lim).rev() {
            let _ = writeln!(md, "- {p}");
        }
        let _ = writeln!(md, "\n## {}", attr.heading());
        if let Some(note) = attr.disclosure_note() {
            let _ = write!(md, "{note}\n\n");
        }
        for c in attr.changes.iter().take(80) {
            let _ = writeln!(md, "- `{}` `{}`", c.status, c.rel_path);
        }
        if attr.changes.len() > 80 {
            let n = attr.changes.len() - 80;
            let _ = writeln!(
                md,
                "- … ({n} more files omitted from index; run `git status -s`)"
            );
        }
        fs::write(&doc, &md)?;

        let fline = if focus.is_empty() {
            String::new()
        } else {
            format!("重点关注：{focus}")
        };
        let instr = format!(
            "请先查看独立审查交接文档 {} ，对照用户原始指令与真实代码 Diff 完成质量审查。\n来源会话：{title}\n{fline}\n本轮先仅输出包含总体裁决与 P0/P1/P2 分级发现及最小修复方案的审查意见 — 严禁直接修改任何项目文件或执行 Git 变更，等待我确认后再决定下一步。",
            doc.display()
        );
        let opts = RestoreSpawnOptions {
            initial_prompt: Some(instr),
            initial_cwd: (root != s.project_path).then_some(root),
            worktree_id: s.worktree_id.clone(),
            work_root_override: s.work_root_override.clone(),
            ..Default::default()
        };
        let doc_s = doc.to_string_lossy().into_owned();
        let new_id = self.spawn_session_internal(
            &s.project_path,
            reviewer_agent,
            None,
            Some(format!("审查 · {title}")),
            Some("审查".into()),
            Some(doc_s),
            Some(from_session_id.into()),
            None,
            true,
            Some(opts),
        )?;
        if let Some(c) = self.set_child_lineage(&new_id, &s) {
            c.base_head_oid = base_head;
            c.review_fallback_reason = fb_reason;
        }
        self.persist_workspace();
        self.show_toast(format!(
            "已准备审查上下文并打开 {} 独立审查子会话",
            reviewer_agent.short_name()
        ));
        Ok(new_id)
    }

    pub fn persist_final_review_report_if_ready(&mut self, session_id: &str) -> Option<String> {
        let s = self.h_sess(session_id)?;
        if s.review_parent_id.is_none()
            || !is_review_report_finalized(&s.state, s.latest_review_findings.as_deref())
        {
            return None;
        }
        let findings = s.latest_review_findings.clone()?;
        if s.review_report_doc_path.is_some()
            && s.last_persisted_review_findings.as_deref() == Some(findings.as_str())
        {
            return s.review_report_doc_path.clone();
        }
        let rname = s.effective_agent_kind().short_name();
        let base = s.base_head_oid.as_deref().unwrap_or("HEAD");
        let full =
            format!("# {rname} 独立审查报告 ✓\n\n- 基准提交：`{base}`\n\n---\n\n{findings}\n");
        let path = s.review_report_doc_path.clone().unwrap_or_else(|| {
            let tail = &session_id[session_id.len().saturating_sub(8)..];
            self.reviews_doc(format!("review-findings-{tail}.md"))
                .to_string_lossy()
                .into_owned()
        });
        fs::write(&path, full).ok()?;
        if let Some(rs) = self.h_sess_mut(session_id) {
            rs.review_report_doc_path = Some(path.clone());
            rs.last_persisted_review_findings = Some(findings);
        }
        Some(path)
    }

    pub fn reconcile_finalized_review_reports(&mut self) -> bool {
        let ids: Vec<String> = self
            .sessions
            .iter()
            .filter(|s| {
                s.review_parent_id.is_some()
                    && is_review_report_finalized(&s.state, s.latest_review_findings.as_deref())
                    && !(s.review_report_doc_path.is_some()
                        && s.last_persisted_review_findings == s.latest_review_findings)
            })
            .map(|s| s.id.clone())
            .collect();
        ids.into_iter().fold(false, |any, id| {
            any | self.persist_final_review_report_if_ready(&id).is_some()
        })
    }

    pub fn send_review_back_to_parent_checked(
        &mut self,
        review_session_id: &str,
    ) -> ReviewSendBackOutcome {
        let Some(s) = self.h_sess(review_session_id).cloned() else {
            self.show_toast("未找到关联的审查会话");
            return Out::ParentNotFound;
        };
        let Some(parent_id) = s.review_parent_id.clone() else {
            self.show_toast("未找到关联的父会话");
            return Out::ParentNotFound;
        };
        if !is_review_state_terminal(&s.state) {
            self.show_toast("审查仍在进行中，请等待审查完成后再发回原会话");
            return Out::ReviewInProgress;
        }
        let report = self
            .persist_final_review_report_if_ready(review_session_id)
            .or_else(|| {
                self.h_sess(review_session_id)
                    .and_then(|x| x.review_report_doc_path.clone())
            })
            .or_else(|| s.handoff_doc_path.clone());
        let prompt = build_review_send_back_prompt(
            s.effective_agent_kind().short_name(),
            report.as_deref(),
            s.latest_review_findings.as_deref(),
            self.settings.language,
        );
        let Some(p) = self.h_sess(&parent_id).cloned() else {
            self.show_toast("关联的父会话已被关闭，已将审查核查指引复制到剪贴板");
            return Out::ParentDeletedCopied { prompt };
        };
        let guard = if p.live_pty().is_some() {
            evaluate_review_send_back_guard(&p.state)
        } else {
            Guard::NotReady
        };
        let vis = self.is_session_visible(&parent_id);
        if guard != Guard::Busy && vis {
            self.select_session(&parent_id);
        }
        if guard == Guard::ReadyToInject {
            if let Some(pty) = self.h_sess(&parent_id).and_then(|x| x.live_pty()) {
                pty.paste_text(&prompt);
            }
        }
        if let Some(rs) = self.h_sess_mut(review_session_id) {
            rs.review_sent_back_at = Some(Local::now().timestamp());
        }
        self.persist_workspace();
        let (toast, out) = match guard {
            Guard::Busy => (
                "父会话正在运行，已将审查核查指引复制到剪贴板（空闲后 ⌘V 粘贴）",
                Out::ParentBusyCopied { parent_id, prompt },
            ),
            Guard::NotReady => (
                "已切回／恢复父会话，并将审查核查指引复制到剪贴板（就绪后 ⌘V 粘贴）",
                Out::ParentNotReadyCopied {
                    parent_id,
                    in_other_window: !vis,
                    prompt,
                },
            ),
            Guard::ReadyToInject => (
                "已切回父会话并填入审查核查指引，按回车即可开始核查",
                Out::InjectedToParent {
                    parent_id,
                    in_other_window: !vis,
                },
            ),
        };
        self.show_toast(toast);
        out
    }
}
