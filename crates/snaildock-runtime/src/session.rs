use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use snaildock_adapters::{
    build_highlighted_excerpt, estimate_context_window_capacity, sanitize_prompt_as_title,
    snapshot_existing_native_id_mtimes_with_birthtime, LiveTranscriptTelemetry, PromptSearchEntry,
    QuotaWindowSample,
};
use snaildock_domain::{
    format_model_display_name, looks_like_model_display_name, resolve_model_id_and_display,
    same_canonical_model_id, AgentKind, Language, SessionLifecyclePhase, SessionState,
};
use snaildock_platform::PtyProcessTreeSample;
use snaildock_storage::{PersistedSessionRecord, WorkspacePersistState};
use parking_lot::Mutex;
use snaildock_terminal::{MuxClient, MuxSessionSummary, PtyTerminal};

use crate::git_files::parse_parent_info_from_handoff_doc;

#[derive(Debug, Clone, Default)]
pub struct ProjectEntry {
    pub path: String,
    pub name: String,
    pub git_branch: Option<String>,
    pub git_dirty_count: usize,
    pub git_added_lines: usize,
    pub git_deleted_lines: usize,
    pub pinned: bool,
    pub collapsed: bool,
}

#[derive(Clone)]
pub struct ManagedSession {
    pub id: String,
    pub surface_id: String,
    pub native_session_id: Option<String>,
    pub excluded_native_ids: Arc<HashSet<String>>,
    pub shell_baseline_mtimes: Option<Arc<HashMap<String, i64>>>,
    pub project_path: String,
    pub title: String,
    pub custom_title: Option<String>,
    pub agent_kind: AgentKind,
    pub dynamic_agent_override: Option<AgentKind>,
    pub downgrade_shield_ticks: u8,
    pub listening_ports: Vec<u16>,
    pub account_id: Option<String>,
    pub model: String,
    pub model_display_name: Option<String>,
    pub effort_badge: String,
    pub state: SessionState,
    pub pty_driven_running: bool,
    pub explicit_resume: bool,
    pub process_started_at: i64,
    pub runtime_phase: SessionLifecyclePhase,
    pub process_generation: u64,
    pub dormant_cwd: Option<String>,
    pub worktree_id: Option<String>,
    pub work_root_override: Option<String>,
    pub readonly_repo_root: Option<String>,
    pub pty: Option<Arc<PtyTerminal>>,
    pub prompts: Vec<(i64, String)>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub last_turn_context_tokens: u64,
    pub last_turn_cache_read: u64,
    pub last_turn_output_tokens: u64,
    pub context_window_capacity: u64,
    pub context_capacity_authoritative: bool,
    pub has_l3_context_telemetry: bool,
    pub cost_microusd: u64,
    pub quota_5h: Option<QuotaWindowSample>,
    pub quota_7d: Option<QuotaWindowSample>,
    pub last_measured_tps: f32,
    pub prev_output_tokens_sample: (u64, Instant),
    pub pending_initial_paste: Option<(String, Instant)>,
    pub pending_initial_submit: Option<Instant>,
    pub snoozed_handoff_banner: bool,
    pub lineage_badge: Option<String>,
    pub handoff_doc_path: Option<String>,
    pub review_report_doc_path: Option<String>,
    pub review_parent_id: Option<String>,
    pub review_sent_back_at: Option<i64>,
    pub review_fallback_reason: Option<String>,
    pub parent_session_id: Option<String>,
    pub parent_native_session_id: Option<String>,
    pub parent_agent_kind: Option<AgentKind>,
    pub parent_account_id: Option<String>,
    pub parent_title: Option<String>,
    pub handoff_leg: usize,
    pub base_head_oid: Option<String>,
    pub latest_review_findings: Option<String>,
    pub last_persisted_review_findings: Option<String>,
    pub manual_unread: bool,
    pub manual_unread_sticky: bool,
    pub done_reviewed: bool,
    pub created_at: i64,
    pub updated_at: i64,
    pub input_line_buf: String,
    pub ime_composing: bool,
    pub last_user_input_at: Option<Instant>,
    pub pending_orchestration_messages: VecDeque<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerDeliveryOutcome {
    Delivered,
    Deferred { reason: String },
    Unavailable { reason: String },
}

pub(crate) fn canon_str(path: &str) -> String {
    fs::canonicalize(path)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| path.into())
}

pub(crate) fn is_dir_str(path: &str) -> bool {
    !path.is_empty() && Path::new(path).is_dir()
}

pub(crate) fn live_osc_dir(pty: &PtyTerminal) -> Option<String> {
    pty.osc_cwd().filter(|d| is_dir_str(d))
}

pub(crate) struct BoolGuard<T: std::ops::Deref<Target = AtomicBool>>(pub T, pub Ordering);
impl<T: std::ops::Deref<Target = AtomicBool>> Drop for BoolGuard<T> {
    fn drop(&mut self) {
        self.0.store(false, self.1);
    }
}

pub(crate) fn short_dir_name(path: &str, tilde: bool) -> String {
    let Some(n) = Path::new(path).file_name() else {
        return path.into();
    };
    let s = n.to_string_lossy();
    if tilde {
        format!("~/{s}")
    } else {
        s.into_owned()
    }
}

pub(crate) fn default_model_for_agent(kind: AgentKind) -> String {
    match kind {
        AgentKind::Claude => "claude-opus-4-6",
        AgentKind::Codex => "gpt-5.3-codex",
        AgentKind::CodeBuddy => "codebuddy-code",
        AgentKind::Grok => "grok-4",
        AgentKind::Agy => "gemini-4-carbon-high",
        AgentKind::Shell => "zsh",
    }
    .into()
}

impl ManagedSession {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new_skeleton(
        id: String,
        surface_id: String,
        project_path: String,
        agent_kind: AgentKind,
        title: String,
        model: String,
        created_at: i64,
        updated_at: i64,
    ) -> Self {
        let cap = if model.is_empty() {
            0
        } else {
            estimate_context_window_capacity(&model, agent_kind)
        };
        Self {
            id,
            surface_id,
            native_session_id: None,
            excluded_native_ids: Default::default(),
            shell_baseline_mtimes: None,
            project_path,
            title,
            custom_title: None,
            agent_kind,
            dynamic_agent_override: None,
            downgrade_shield_ticks: 0,
            listening_ports: Vec::new(),
            account_id: None,
            model,
            model_display_name: None,
            effort_badge: "HIGH".into(),
            state: SessionState::Ready,
            pty_driven_running: false,
            explicit_resume: false,
            process_started_at: 0,
            runtime_phase: SessionLifecyclePhase::Running,
            process_generation: 1,
            dormant_cwd: None,
            worktree_id: None,
            work_root_override: None,
            readonly_repo_root: None,
            pty: None,
            prompts: Vec::new(),
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            last_turn_context_tokens: 0,
            last_turn_cache_read: 0,
            last_turn_output_tokens: 0,
            context_window_capacity: cap,
            context_capacity_authoritative: false,
            has_l3_context_telemetry: false,
            cost_microusd: 0,
            quota_5h: None,
            quota_7d: None,
            last_measured_tps: 0.0,
            prev_output_tokens_sample: (0, Instant::now()),
            pending_initial_paste: None,
            pending_initial_submit: None,
            snoozed_handoff_banner: false,
            lineage_badge: None,
            handoff_doc_path: None,
            review_report_doc_path: None,
            review_parent_id: None,
            review_sent_back_at: None,
            review_fallback_reason: None,
            parent_session_id: None,
            parent_native_session_id: None,
            parent_agent_kind: None,
            parent_account_id: None,
            parent_title: None,
            handoff_leg: 1,
            base_head_oid: None,
            latest_review_findings: None,
            last_persisted_review_findings: None,
            manual_unread: false,
            manual_unread_sticky: false,
            done_reviewed: false,
            created_at,
            updated_at,
            input_line_buf: String::new(),
            ime_composing: false,
            last_user_input_at: None,
            pending_orchestration_messages: VecDeque::new(),
        }
    }

    pub(crate) fn from_persisted(
        rec: PersistedSessionRecord,
        canonical: String,
        native_session_id: Option<String>,
        clean_title: Option<String>,
        dormant_cwd: Option<String>,
        pty: Option<Arc<PtyTerminal>>,
    ) -> Self {
        let def_t = if rec.agent_kind == AgentKind::Shell {
            short_dir_name(&canonical, true)
        } else {
            rec.agent_kind.short_name().into()
        };
        let (nm, nd) =
            resolve_model_id_and_display(Some(&rec.model), rec.model_display_name.as_deref());
        let surf = format!("term_{}", &rec.id[..rec.id.len().min(8)]);
        let live = pty.is_some();
        let mut s = Self::new_skeleton(
            rec.id.clone(),
            surf,
            canonical,
            rec.agent_kind,
            clean_title.unwrap_or(def_t),
            nm.unwrap_or_default(),
            rec.created_at,
            rec.updated_at,
        );
        s.native_session_id = native_session_id;
        s.dynamic_agent_override = rec.dynamic_agent_override;
        s.account_id = rec.account_id.clone();
        s.model_display_name = nd;
        s.runtime_phase = if live {
            SessionLifecyclePhase::Running
        } else {
            SessionLifecyclePhase::Dormant
        };
        s.process_generation = u64::from(live);
        s.dormant_cwd = dormant_cwd.or_else(|| rec.last_cwd.clone());
        s.worktree_id = rec.worktree_id.clone();
        s.work_root_override = rec.work_root_override.clone();
        s.readonly_repo_root = rec.readonly_repo_root.clone();
        s.pty = pty;
        s.lineage_badge = rec.lineage_note.clone();
        s.handoff_doc_path = rec.handoff_doc_path.clone();
        s.review_parent_id = rec.review_parent_id.clone();
        s.apply_persisted_metadata(rec);
        s.context_window_capacity = estimate_context_window_capacity(&s.model, s.agent_kind);
        s
    }

    pub(crate) fn apply_persisted_metadata(&mut self, rec: PersistedSessionRecord) {
        self.custom_title = rec.custom_title;
        (self.manual_unread, self.manual_unread_sticky) = (rec.manual_unread, false);
        self.review_sent_back_at = rec.review_sent_back_at;
        self.review_fallback_reason = rec.review_fallback_reason;
        self.parent_session_id = rec.parent_session_id.or(rec.review_parent_id);
        self.parent_native_session_id = rec
            .parent_native_session_id
            .filter(|s| !s.trim().is_empty());
        self.parent_agent_kind = rec.parent_agent_kind;
        self.parent_account_id = rec.parent_account_id;
        self.parent_title = rec.parent_title.filter(|s| !s.trim().is_empty());
        self.fill_parent_info_from_doc();
        self.handoff_leg = rec.handoff_leg.max(1);
        self.base_head_oid = rec.base_head_oid;
        self.prompts = rec
            .prompts
            .into_iter()
            .filter_map(|(t, p)| sanitize_prompt_as_title(&p).map(|c| (t, c)))
            .collect();
        if !rec.model.is_empty() {
            let (id, d) =
                resolve_model_id_and_display(Some(&rec.model), rec.model_display_name.as_deref());
            if let Some(id) = id {
                self.model = id;
            }
            self.model_display_name = d;
        }
    }

    pub(crate) fn fill_parent_info_from_doc(&mut self) {
        if self.parent_native_session_id.is_some() && self.parent_title.is_some() {
            return;
        }
        let Some(ref p) = self.handoff_doc_path else {
            return;
        };
        let (nid, kind, title) = parse_parent_info_from_handoff_doc(p);
        self.parent_native_session_id = self.parent_native_session_id.take().or(nid);
        self.parent_agent_kind = self.parent_agent_kind.or(kind);
        self.parent_title = self.parent_title.take().or(title);
    }

    pub(crate) fn carry_lineage_from(&mut self, p: &ManagedSession) {
        self.custom_title = p.custom_title.clone();
        self.parent_session_id = p.parent_session_id.clone();
        self.parent_native_session_id = p.parent_native_session_id.clone();
        self.parent_agent_kind = p.parent_agent_kind;
        self.parent_account_id = p.parent_account_id.clone();
        self.parent_title = p.parent_title.clone();
        self.handoff_leg = p.handoff_leg;
        self.base_head_oid = p.base_head_oid.clone();
        self.worktree_id = p.worktree_id.clone();
        self.work_root_override = p.work_root_override.clone();
        self.readonly_repo_root = p
            .readonly_repo_root
            .clone()
            .or_else(|| self.readonly_repo_root.clone());
        if !p.model.is_empty() {
            self.model = p.model.clone();
            self.model_display_name = p.model_display_name.clone();
        }
    }

    pub(crate) fn reset_conversation_counters(&mut self) {
        (self.input_tokens, self.output_tokens) = (0, 0);
        (self.cache_read_tokens, self.cache_write_tokens) = (0, 0);
        (self.last_turn_context_tokens, self.last_turn_cache_read) = (0, 0);
        (self.last_turn_output_tokens, self.cost_microusd) = (0, 0);
        self.prompts.clear();
    }

    pub(crate) fn to_persisted(&self) -> PersistedSessionRecord {
        let osc = self
            .live_pty()
            .and_then(|p| p.osc_cwd())
            .filter(|d| !d.is_empty());
        PersistedSessionRecord {
            id: self.id.clone(),
            project_path: self.project_path.clone(),
            title: self.display_title(),
            custom_title: self.custom_title.clone(),
            agent_kind: self.agent_kind,
            model: self.model.clone(),
            model_display_name: self.model_display_name.clone(),
            account_id: self.account_id.clone(),
            native_session_id: self.native_session_id.clone(),
            created_at: self.created_at,
            updated_at: self.updated_at,
            lineage_note: self.lineage_badge.clone(),
            handoff_doc_path: self.handoff_doc_path.clone(),
            review_parent_id: self.review_parent_id.clone(),
            review_sent_back_at: self.review_sent_back_at,
            review_fallback_reason: self.review_fallback_reason.clone(),
            parent_session_id: self.parent_session_id.clone(),
            parent_native_session_id: self.parent_native_session_id.clone(),
            parent_agent_kind: self.parent_agent_kind,
            parent_account_id: self.parent_account_id.clone(),
            parent_title: self.parent_title.clone(),
            handoff_leg: self.handoff_leg,
            base_head_oid: self.base_head_oid.clone(),
            last_cwd: osc.or_else(|| self.dormant_cwd.clone()),
            worktree_id: self.worktree_id.clone(),
            work_root_override: self.work_root_override.clone(),
            readonly_repo_root: self.readonly_repo_root.clone(),
            dynamic_agent_override: self.dynamic_agent_override,
            manual_unread: self.manual_unread,
            prompts: self.prompts.clone(),
        }
    }

    pub fn live_pty(&self) -> Option<&Arc<PtyTerminal>> {
        self.pty.as_ref()
    }
    pub fn is_dormant(&self) -> bool {
        self.pty.is_none() && matches!(self.runtime_phase, SessionLifecyclePhase::Dormant)
    }
    #[cfg(test)]
    pub fn is_generation_current(&self, gen_id: u64) -> bool {
        self.process_generation == gen_id
    }
    pub fn is_user_input_active(&self) -> bool {
        self.ime_composing || !self.input_line_buf.trim().is_empty()
    }
    pub fn is_blocking_hot_update_input(&self, automatic: bool) -> bool {
        let recent = self
            .last_user_input_at
            .is_some_and(|t| t.elapsed() < Duration::from_secs(4));
        self.ime_composing || (automatic && !self.input_line_buf.trim().is_empty() && recent)
    }

    fn clear_if_alt(&mut self) -> bool {
        if !self.pty.as_ref().is_some_and(|p| p.is_in_alt_screen()) {
            return false;
        }
        self.input_line_buf.clear();
        self.last_user_input_at = None;
        true
    }
    fn pop_word(&mut self) {
        while self
            .input_line_buf
            .ends_with(|c: char| c.is_whitespace() && c != '\n')
        {
            self.input_line_buf.pop();
        }
        while self.input_line_buf.ends_with(|c: char| !c.is_whitespace()) {
            self.input_line_buf.pop();
        }
    }
    fn push_ch(&mut self, c: char) {
        if self.input_line_buf.len() + c.len_utf8() <= 16 * 1024 {
            self.input_line_buf.push(c);
        }
    }
    fn touch_ts(&mut self) {
        self.last_user_input_at = (!self.input_line_buf.trim().is_empty()).then(Instant::now);
    }

    fn push_next_utf8(&mut self, rem: &[u8]) -> usize {
        let s = match std::str::from_utf8(rem) {
            Ok(s) => Some(s),
            Err(e) if e.valid_up_to() > 0 => std::str::from_utf8(&rem[..e.valid_up_to()]).ok(),
            Err(e) => return e.error_len().unwrap_or(1),
        };
        match s.and_then(|s| s.chars().next()) {
            Some(c) => {
                self.push_ch(c);
                c.len_utf8()
            }
            None => 1,
        }
    }

    pub fn track_user_input_bytes(&mut self, bytes: &[u8]) {
        if self.clear_if_alt() {
            return;
        }
        let (mut i, mut pasted) = (0usize, false);
        while i < bytes.len() {
            let b = bytes[i];
            if b == 0x1b {
                let rem = &bytes[i..];
                if rem.starts_with(b"\x1b[200~") || rem.starts_with(b"\x1b[201~") {
                    pasted = rem[4] == b'0';
                    i += 6;
                } else if !pasted {
                    match bytes.get(i + 1).copied() {
                        Some(b'\r' | b'\n') => {
                            self.push_ch('\n');
                            i += 2;
                        }
                        Some(0x7f | 0x08) => {
                            self.pop_word();
                            i += 2;
                        }
                        Some(b'[') => {
                            let s = i;
                            i += 2;
                            while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                                i += 1;
                            }
                            i = (i + 1).min(bytes.len());
                            if &bytes[s..i] == b"\x1b[13;2u" {
                                self.push_ch('\n');
                            }
                        }
                        Some(b'O') => i = (i + 3).min(bytes.len()),
                        _ => i += 1,
                    }
                } else {
                    i += 1;
                }
                continue;
            }
            if pasted {
                i += self.push_next_utf8(&bytes[i..]);
                continue;
            }
            match b {
                b'\r' | b'\n' | 0x03 | 0x04 | 0x15 => {
                    self.input_line_buf.clear();
                    i += 1;
                }
                0x7f | 0x08 => {
                    self.input_line_buf.pop();
                    i += 1;
                }
                0x17 => {
                    self.pop_word();
                    i += 1;
                }
                0x00..=0x1f => i += 1,
                _ => i += self.push_next_utf8(&bytes[i..]),
            }
        }
        self.touch_ts();
    }

    pub fn track_user_paste_text(&mut self, text: &str, bracketed: bool) {
        if self.clear_if_alt() {
            return;
        }
        if bracketed {
            text.chars().for_each(|c| self.push_ch(c));
            self.touch_ts();
        } else {
            self.track_user_input_bytes(text.as_bytes());
        }
    }

    pub fn effective_work_root(&self) -> String {
        let ov = self.work_root_override.as_deref().filter(|d| !d.is_empty());
        ov.unwrap_or(&self.project_path).into()
    }
    pub fn effective_cwd(&self) -> String {
        let osc = self
            .pty
            .as_ref()
            .and_then(|p| p.osc_cwd())
            .filter(|d| !d.is_empty());
        let dorm = self
            .dormant_cwd
            .as_deref()
            .filter(|d| !d.is_empty())
            .map(str::to_string);
        osc.or(dorm).unwrap_or_else(|| self.effective_work_root())
    }
    pub fn effective_agent_kind(&self) -> AgentKind {
        self.dynamic_agent_override.unwrap_or(self.agent_kind)
    }
    pub fn display_title(&self) -> String {
        let c = self
            .custom_title
            .as_deref()
            .filter(|s| !s.trim().is_empty());
        c.unwrap_or(&self.title).into()
    }
    pub fn display_model_name(&self) -> String {
        if self.effective_agent_kind() == AgentKind::Shell {
            self.model.clone()
        } else {
            format_model_display_name(&self.model, self.model_display_name.as_deref())
        }
    }

    pub fn apply_model_update(
        &mut self,
        raw_id: Option<&str>,
        raw_display: Option<&str>,
        eff_kind: AgentKind,
        supply_ctx_cap_externally: bool,
    ) -> bool {
        let (rid, rdisp) = resolve_model_id_and_display(raw_id, raw_display);
        let Some(next) = rid.filter(|s| !s.is_empty()) else {
            return false;
        };
        let (mut ch, empty) = (false, self.model.trim().is_empty());
        let mch = !empty && !same_canonical_model_id(&self.model, &next);
        let slug = !mch
            && looks_like_model_display_name(&self.model)
            && !looks_like_model_display_name(&next);
        if empty || mch || slug {
            if !supply_ctx_cap_externally && (!self.context_capacity_authoritative || mch || empty)
            {
                self.context_window_capacity = estimate_context_window_capacity(&next, eff_kind);
                if mch {
                    self.context_capacity_authoritative = false;
                }
            }
            if slug && self.model_display_name.is_none() {
                self.model_display_name = Some(self.model.clone());
            }
            if self.model != next {
                self.model = next;
                ch = true;
            }
            if mch {
                if self.model_display_name != rdisp {
                    self.model_display_name = rdisp;
                    ch = true;
                }
                return ch;
            }
        }
        if let Some(d) = rdisp.filter(|d| self.model_display_name.as_deref() != Some(d.as_str())) {
            self.model_display_name = Some(d);
            ch = true;
        }
        ch
    }

    pub fn total_tokens(&self) -> u64 {
        self.input_tokens + self.output_tokens + self.cache_read_tokens + self.cache_write_tokens
    }
    pub fn context_fill_pct(&self) -> f32 {
        if self.effective_agent_kind() == AgentKind::Shell || self.context_window_capacity == 0 {
            return 0.0;
        }
        let r = self.last_turn_context_tokens as f32 / self.context_window_capacity as f32;
        (r * 100.0).clamp(0.0, 100.0)
    }
    pub fn context_banner_thresholds(&self) -> (f32, f32) {
        if self.context_window_capacity > 800_000 {
            (50.0, 75.0)
        } else {
            (65.0, 80.0)
        }
    }
    pub fn is_context_near_limit(&self) -> bool {
        self.context_fill_pct() >= 85.0
    }
    pub fn needs_done_review(&self) -> bool {
        self.effective_agent_kind() != AgentKind::Shell
            && matches!(self.state, SessionState::Done)
            && !self.done_reviewed
    }

    pub fn apply_l3_context_window(&mut self, capacity: Option<u64>, used_pct: Option<f64>) {
        if let Some(c) = capacity.filter(|&c| c > 0) {
            self.context_window_capacity = c;
            self.context_capacity_authoritative = true;
        }
        if let Some(p) = used_pct.filter(|p| p.is_finite() && *p >= 0.0) {
            if self.context_window_capacity > 0 {
                let f = p.clamp(0.0, 100.0) / 100.0;
                self.last_turn_context_tokens =
                    (f * self.context_window_capacity as f64).round() as u64;
            }
            self.has_l3_context_telemetry = true;
        }
    }

    pub fn apply_l2_context_telemetry(
        &mut self,
        last_turn_context_tokens: u64,
        last_turn_cache_read: u64,
        last_turn_output_tokens: u64,
        capacity: u64,
        capacity_explicit: bool,
    ) {
        let upd = capacity_explicit
            || !self.context_capacity_authoritative
            || self.context_window_capacity == 0;
        if capacity > 0 && upd {
            self.context_window_capacity = capacity;
            if capacity_explicit {
                self.context_capacity_authoritative = true;
            }
        }
        let no_l3 = !self.has_l3_context_telemetry;
        if no_l3 {
            self.last_turn_context_tokens = last_turn_context_tokens;
        }
        if last_turn_cache_read > 0 || no_l3 {
            self.last_turn_cache_read = last_turn_cache_read;
        }
        if last_turn_output_tokens > 0 || no_l3 {
            self.last_turn_output_tokens = last_turn_output_tokens;
        }
    }

    pub fn cache_hit_pct(&self) -> f32 {
        let d = self.input_tokens + self.cache_read_tokens + self.cache_write_tokens;
        if d == 0 {
            0.0
        } else {
            (self.cache_read_tokens as f32 / d as f32) * 100.0
        }
    }

    pub fn record_output_tokens_tps_sample(&mut self, new_out: u64, min_dt: f32, now: Instant) {
        let cur = self.last_measured_tps;
        self.last_measured_tps = update_measured_tps(
            cur,
            &mut self.prev_output_tokens_sample,
            new_out,
            min_dt,
            now,
        );
    }
}

pub fn update_measured_tps(
    current_tps: f32,
    prev_sample: &mut (u64, Instant),
    new_output_tokens: u64,
    min_dt_secs: f32,
    now: Instant,
) -> f32 {
    let (po, pa) = *prev_sample;
    if new_output_tokens <= po {
        return current_tps;
    }
    let dt = now.saturating_duration_since(pa).as_secs_f32();
    let raw = if po > 0 && dt >= min_dt_secs {
        (new_output_tokens - po) as f32 / dt
    } else {
        0.0
    };
    *prev_sample = (new_output_tokens, now);
    if raw >= 0.1 {
        raw.min(999.0)
    } else {
        current_tps
    }
}

pub(crate) type QuotaCacheMap = HashMap<(AgentKind, String), (Vec<QuotaWindowSample>, Instant)>;

pub(crate) fn load_persisted_quota_cache(data_dir: &Path) -> QuotaCacheMap {
    let Ok(raw) = fs::read_to_string(data_dir.join("cache/account_quotas.json")) else {
        return HashMap::new();
    };
    let Ok(es) = serde_json::from_str::<Vec<(String, String, Vec<QuotaWindowSample>)>>(&raw) else {
        return HashMap::new();
    };
    let stale = Instant::now()
        .checked_sub(Duration::from_secs(3600))
        .unwrap_or_else(Instant::now);
    es.into_iter()
        .filter_map(|(a, d, b)| {
            let k = AgentKind::from_id(&a);
            (k != AgentKind::Shell && !b.is_empty()).then_some(((k, d), (b, stale)))
        })
        .collect()
}

pub(crate) fn save_persisted_quota_cache(data_dir: &Path, map: &QuotaCacheMap) {
    if snaildock_storage::is_storage_standby_readonly() {
        return;
    }
    let es: Vec<_> = map
        .iter()
        .filter(|(_, (b, _))| !b.is_empty())
        .map(|((k, a), (b, _))| (k.id().to_string(), a.clone(), b.clone()))
        .collect();
    if let Ok(j) = serde_json::to_string(&es) {
        let _ = snaildock_platform::write_atomic(
            &data_dir.join("cache/account_quotas.json"),
            j.as_bytes(),
        );
    }
}

#[derive(Default)]
struct SessionInputGuardSlot {
    active: AtomicBool,
    last_submit_epoch: AtomicI64,
    state: Mutex<(String, bool)>,
}
type GuardShard = parking_lot::RwLock<HashMap<String, Arc<SessionInputGuardSlot>>>;

fn guard_shards() -> &'static [GuardShard; 16] {
    static SHARDS: OnceLock<[GuardShard; 16]> = OnceLock::new();
    SHARDS.get_or_init(|| std::array::from_fn(|_| parking_lot::RwLock::new(HashMap::new())))
}
fn guard_shard(id: &str) -> &'static GuardShard {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    id.hash(&mut h);
    &guard_shards()[(h.finish() as usize) & 15]
}
fn with_guard<T>(id: &str, f: impl FnOnce(&SessionInputGuardSlot) -> T) -> Option<T> {
    guard_shard(id).read().get(id).map(|s| f(s))
}

pub(crate) fn update_session_input_guard_fast(
    session_id: &str,
    input_line_buf: &str,
    ime_composing: bool,
    submit_epoch: Option<i64>,
) {
    let act = ime_composing || !input_line_buf.trim().is_empty();
    if !act && input_line_buf.is_empty() && submit_epoch.is_none() {
        with_guard(session_id, |slot| {
            slot.active.store(false, Ordering::Release);
            let mut st = slot.state.lock();
            st.0.clear();
            st.1 = false;
        });
        return;
    }
    let sh = guard_shard(session_id);
    let existing = sh.read().get(session_id).cloned();
    let slot =
        existing.unwrap_or_else(|| Arc::clone(sh.write().entry(session_id.into()).or_default()));
    if let Some(ts) = submit_epoch {
        slot.last_submit_epoch.store(ts, Ordering::Release);
    }
    {
        let mut st = slot.state.lock();
        st.0.clear();
        st.0.push_str(input_line_buf);
        st.1 = ime_composing;
    }
    slot.active.store(act, Ordering::Release);
}

pub(crate) fn read_session_input_guard_fast(id: &str) -> Option<(String, bool)> {
    with_guard(id, |s| {
        let st = s.state.lock();
        (!st.0.is_empty() || st.1).then(|| (st.0.clone(), st.1))
    })
    .flatten()
}
pub(crate) fn is_session_input_active_fast(id: &str) -> bool {
    with_guard(id, |s| s.active.load(Ordering::Acquire)).unwrap_or(false)
}
pub(crate) fn last_session_user_submit_epoch(id: &str) -> i64 {
    with_guard(id, |s| s.last_submit_epoch.load(Ordering::Acquire)).unwrap_or(0)
}
pub(crate) fn remove_session_input_guard_fast(id: &str) {
    guard_shard(id).write().remove(id);
}
#[cfg(test)]
pub(crate) fn clear_all_session_input_guards_fast() {
    guard_shards().iter().for_each(|s| s.write().clear());
}

pub(crate) type ResolvedBaselineCapture = (Arc<HashSet<String>>, Option<Arc<HashMap<String, i64>>>);

#[derive(Clone)]
pub(crate) struct PendingBaselineCapture {
    pub kind: AgentKind,
    pub primary_cwd: String,
    pub secondary_cwd: Option<String>,
    pub account_config_dir: Option<String>,
    pub max_mtime_exclusive: Option<i64>,
    pub max_birthtime_exclusive: Option<SystemTime>,
    pub exclude_specific_id: Option<String>,
    pub record_mtimes: bool,
    pub resolved: Arc<OnceLock<ResolvedBaselineCapture>>,
}

impl PendingBaselineCapture {
    pub(crate) fn resolve(&self) -> ResolvedBaselineCapture {
        self.resolved
            .get_or_init(|| {
                let snap = |cwd: &str| {
                    snapshot_existing_native_id_mtimes_with_birthtime(
                        self.kind,
                        cwd,
                        self.account_config_dir.as_deref(),
                        self.max_mtime_exclusive,
                        self.max_birthtime_exclusive,
                    )
                };
                let mut mt = snap(&self.primary_cwd);
                let dual = matches!(self.kind, AgentKind::Claude | AgentKind::CodeBuddy);
                if let Some(sec) = dual.then_some(self.secondary_cwd.as_deref()).flatten() {
                    for (k, v) in snap(sec) {
                        mt.entry(k).and_modify(|p| *p = (*p).max(v)).or_insert(v);
                    }
                }
                if let Some(ref rid) = self.exclude_specific_id {
                    mt.remove(rid);
                }
                let excl = Arc::new(mt.keys().cloned().collect());
                (excl, self.record_mtimes.then(|| Arc::new(mt)))
            })
            .clone()
    }
}

pub(crate) fn enqueue_async_baseline_capture(job: PendingBaselineCapture) {
    static TX: OnceLock<std::sync::mpsc::Sender<PendingBaselineCapture>> = OnceLock::new();
    let tx = TX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<PendingBaselineCapture>();
        let _ = std::thread::Builder::new()
            .name("snaildock-baseline-snap".into())
            .spawn(move || {
                while let Ok(j) = rx.recv() {
                    let _ = j.resolve();
                }
            });
        tx
    });
    let _ = tx.send(job);
}

pub(crate) fn pending_baseline_registry() -> &'static Mutex<HashMap<String, PendingBaselineCapture>>
{
    static REG: OnceLock<Mutex<HashMap<String, PendingBaselineCapture>>> = OnceLock::new();
    REG.get_or_init(Default::default)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn start_baseline(
    sid: &str,
    kind: AgentKind,
    primary_cwd: String,
    secondary_cwd: Option<String>,
    account_config_dir: Option<String>,
    max_mtime_exclusive: Option<i64>,
    max_birthtime_exclusive: Option<SystemTime>,
    record_mtimes: bool,
) {
    let job = PendingBaselineCapture {
        kind,
        primary_cwd,
        secondary_cwd,
        account_config_dir,
        max_mtime_exclusive,
        max_birthtime_exclusive,
        exclude_specific_id: None,
        record_mtimes,
        resolved: Arc::new(OnceLock::new()),
    };
    pending_baseline_registry()
        .lock()
        .insert(sid.into(), job.clone());
    enqueue_async_baseline_capture(job);
}

#[derive(Clone, Default)]
pub(crate) struct BgSessionProbeSpec {
    pub session_id: String,
    pub pty_pid: i32,
    pub pty_exited: bool,
    pub pty_active_hint: bool,
    pub can_auto_bind_transcript: bool,
    pub has_prior_prompts: bool,
    pub explicit_resume: bool,
    pub eff_kind: Option<AgentKind>,
    pub is_shell_origin: bool,
    pub project_path: String,
    pub account_config_dir: Option<String>,
    pub bound_native_id: Option<String>,
    pub excluded_native_ids: Arc<HashSet<String>>,
    pub shell_baseline_mtimes: Option<Arc<HashMap<String, i64>>>,
    pub pending_baseline: Option<PendingBaselineCapture>,
    pub last_user_submit_epoch: i64,
    pub created_at: i64,
}

#[derive(Clone, Default)]
pub(crate) struct BgProbeInput {
    pub project_paths: Vec<String>,
    pub sessions: Arc<Vec<BgSessionProbeSpec>>,
}

#[derive(Clone, Default)]
pub(crate) struct BgProbeOutput {
    pub git_by_project: HashMap<String, (Option<String>, usize, usize, usize)>,
    pub proc_trees: HashMap<i32, PtyProcessTreeSample>,
    pub telemetry_by_session: HashMap<String, LiveTranscriptTelemetry>,
    pub invalidated_session_ids: HashSet<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WindowScope {
    pub session_ids: HashSet<String>,
    pub project_paths: HashSet<String>,
}

pub fn is_session_visible_in_window(
    window_slot_id: u64,
    session_id: &str,
    window_scopes: &HashMap<u64, WindowScope>,
) -> bool {
    match window_scopes.get(&window_slot_id) {
        Some(s) => s.session_ids.contains(session_id),
        None => !window_scopes
            .values()
            .any(|s| s.session_ids.contains(session_id)),
    }
}

pub(crate) fn detach_session_in_scopes(
    scopes: &mut HashMap<u64, WindowScope>,
    target: u64,
    sid: &str,
    proj: &str,
    all: &[ManagedSession],
) {
    for (&slot, sc) in scopes.iter_mut() {
        if slot != target && sc.session_ids.remove(sid) {
            let has = sc
                .session_ids
                .iter()
                .any(|x| all.iter().any(|s| s.id == *x && s.project_path == proj));
            if !has && sc.project_paths.len() > 1 {
                sc.project_paths.remove(proj);
            }
        }
    }
    let sc = scopes.entry(target).or_default();
    sc.session_ids.insert(sid.into());
    sc.project_paths.insert(proj.into());
}

pub(crate) fn build_workspace_persist_state(
    projects: &[ProjectEntry],
    recent_projects: &[String],
    sessions: &[ManagedSession],
    active_session_id: Option<String>,
) -> WorkspacePersistState {
    WorkspacePersistState {
        projects: projects.iter().map(|p| p.path.clone()).collect(),
        recent_projects: recent_projects.to_vec(),
        sessions: sessions.iter().map(ManagedSession::to_persisted).collect(),
        active_session_id,
    }
}

#[derive(Default)]
pub(crate) struct RestoreSpawnOptions {
    pub existing_session_id: Option<String>,
    pub preserved_created_at: Option<i64>,
    pub initial_cwd: Option<String>,
    pub initial_history_ansi: Option<Vec<u8>>,
    pub history_divider: Option<String>,
    pub seed_history_to_scrollback_only: bool,
    pub suppress_persist: bool,
    pub initial_prompt: Option<String>,
    pub worktree_id: Option<String>,
    pub work_root_override: Option<String>,
    pub readonly_repo_root: Option<String>,
    pub ctl_role_worker: Option<(String, String)>,
    pub extra_envs: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BusyReason {
    Running,
    WaitingApproval,
    BackgroundTask,
    ListeningPorts(Vec<u16>),
    UnsavedMarkdown,
    MarkdownConflict,
}

impl BusyReason {
    pub fn label(&self, lang: Language) -> String {
        let en = lang == Language::En;
        let p = |a: &str, b: &str| if en { a } else { b }.into();
        match self {
            Self::Running => p("Running", "运行中"),
            Self::WaitingApproval => p("Waiting Approval", "等待审批"),
            Self::BackgroundTask => p("Background Task", "后台任务"),
            Self::UnsavedMarkdown => p("Unsaved Markdown", "未保存 Markdown"),
            Self::MarkdownConflict => p("Markdown Conflict", "Markdown 冲突"),
            Self::ListeningPorts(ps) => {
                let l: Vec<_> = ps.iter().take(3).map(|n| format!(":{n}")).collect();
                format!("{} {}", if en { "Listening" } else { "监听" }, l.join(", "))
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BusySessionItem {
    pub session_id: Option<String>,
    pub title: String,
    pub agent_kind: Option<AgentKind>,
    pub reason: BusyReason,
    pub file_path: Option<PathBuf>,
}

pub fn collect_session_busy_reasons(
    state: &SessionState,
    listening_ports: &[u16],
    is_distilling: bool,
    has_live_pty: bool,
) -> Vec<BusyReason> {
    let mut out = Vec::new();
    if is_distilling {
        out.push(BusyReason::BackgroundTask);
    }
    if has_live_pty {
        match state {
            SessionState::WaitingApproval(_) => out.push(BusyReason::WaitingApproval),
            SessionState::BackgroundRunning(_) => out.push(BusyReason::BackgroundTask),
            s if s.is_running() => out.push(BusyReason::Running),
            _ => {}
        }
        if !listening_ports.is_empty() {
            out.push(BusyReason::ListeningPorts(listening_ports.to_vec()));
        }
    }
    out
}

#[derive(Debug, Clone)]
pub struct GlobalPromptSearchHit {
    pub entry: PromptSearchEntry,
    pub excerpt: String,
    pub matched_meta_only: bool,
    pub score: i32,
}

#[derive(Debug, Clone, Default)]
pub struct GlobalPromptSearchResult {
    pub total_sessions_scanned: usize,
    pub total_prompts_indexed: usize,
    pub hits: Vec<GlobalPromptSearchHit>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptLocateResult {
    JumpedToLine(usize),
    AltScreenActive,
    ScrollbackEvicted,
    SessionNotLive,
}

pub fn filter_global_prompt_entries(
    entries: &[PromptSearchEntry],
    query: &str,
    scope_project: Option<&str>,
    limit: usize,
) -> GlobalPromptSearchResult {
    let ql = query.trim().to_ascii_lowercase();
    let (mut seen, mut total, mut hits) = (HashSet::new(), 0usize, Vec::new());
    for e in entries {
        if scope_project.is_some_and(|sp| !sp.is_empty() && e.project_path != sp) {
            continue;
        }
        seen.insert(e.session_key.clone());
        total += 1;
        let (score, meta_only) = if ql.is_empty() {
            (if e.is_live { 20 } else { 10 }, false)
        } else {
            let ph = e.prompt_text.to_ascii_lowercase().contains(&ql);
            let th = e.session_title.to_ascii_lowercase().contains(&ql);
            let prh = e.project_path.to_ascii_lowercase().contains(&ql);
            if !ph && !th && !prh {
                continue;
            }
            let sc = i32::from(e.is_live) * 30
                + i32::from(ph) * 100
                + i32::from(th) * 40
                + i32::from(prh) * 15;
            (sc, !ph)
        };
        let excerpt = build_highlighted_excerpt(&e.prompt_text, &ql, 120);
        hits.push(GlobalPromptSearchHit {
            entry: e.clone(),
            excerpt,
            matched_meta_only: meta_only,
            score,
        });
    }
    hits.sort_by_key(|h| std::cmp::Reverse((h.score, h.entry.timestamp, h.entry.turn_index)));
    hits.truncate(limit);
    GlobalPromptSearchResult {
        total_sessions_scanned: seen.len(),
        total_prompts_indexed: total,
        hits,
    }
}

pub fn arrange_project_session_indices(
    sessions: &[(String, Option<String>)],
    order: Option<&[String]>,
) -> Vec<(usize, usize)> {
    if sessions.len() <= 1 {
        return (0..sessions.len()).map(|i| (i, 0)).collect();
    }
    let mut idxs: Vec<usize> = (0..sessions.len()).collect();
    if let Some(ord) = order {
        let rk: HashMap<&str, usize> = ord
            .iter()
            .enumerate()
            .map(|(i, s)| (s.as_str(), i))
            .collect();
        idxs.sort_by_key(|&i| rk.get(sessions[i].0.as_str()).copied().unwrap_or(ord.len() + 1));
    }
    let known: HashSet<&str> = sessions.iter().map(|(id, _)| id.as_str()).collect();
    let mut vis = vec![false; idxs.len()];
    let mut out = Vec::with_capacity(idxs.len());
    fn go(
        pos: usize,
        depth: usize,
        idxs: &[usize],
        sessions: &[(String, Option<String>)],
        vis: &mut [bool],
        out: &mut Vec<(usize, usize)>,
    ) {
        if std::mem::replace(&mut vis[pos], true) {
            return;
        }
        let orig = idxs[pos];
        out.push((orig, depth.min(3)));
        let parent_id = sessions[orig].0.as_str();
        for (j, &cand) in idxs.iter().enumerate() {
            if sessions[cand].1.as_deref() == Some(parent_id) {
                go(j, depth + 1, idxs, sessions, vis, out);
            }
        }
    }
    for (pos, &orig) in idxs.iter().enumerate() {
        if sessions[orig]
            .1
            .as_deref()
            .is_none_or(|p| !known.contains(p))
        {
            go(pos, 0, &idxs, sessions, &mut vis, &mut out);
        }
    }
    for pos in 0..idxs.len() {
        go(pos, 0, &idxs, sessions, &mut vis, &mut out);
    }
    out
}

pub fn reorder_project_task_order(
    project_sessions: &[(String, Option<String>)],
    current_order: &[String],
    dragged_id: &str,
    target_id: &str,
) -> Option<Vec<String>> {
    let ids: HashSet<&str> = project_sessions.iter().map(|(id, _)| id.as_str()).collect();
    if dragged_id == target_id || !ids.contains(dragged_id) || !ids.contains(target_id) {
        return None;
    }
    let (mut ord, mut seen) = (Vec::with_capacity(project_sessions.len()), HashSet::new());
    let cur = current_order.iter().filter(|id| ids.contains(id.as_str()));
    for id in cur.chain(project_sessions.iter().map(|(id, _)| id)) {
        if seen.insert(id.clone()) {
            ord.push(id.clone());
        }
    }
    let subtree = |root: &str, list: &[String]| -> Vec<String> {
        let mut sub: HashSet<String> = [root.into()].into_iter().collect();
        while project_sessions.iter().fold(false, |a, (s, p)| {
            a | (p.as_ref().is_some_and(|x| sub.contains(x)) && sub.insert(s.clone()))
        }) {}
        list.iter()
            .filter(|id| sub.contains(id.as_str()))
            .cloned()
            .collect()
    };
    let dsub = subtree(dragged_id, &ord);
    let dset: HashSet<&str> = dsub.iter().map(String::as_str).collect();
    if dset.contains(target_id) {
        return None;
    }
    let down =
        ord.iter().position(|x| x == dragged_id)? < ord.iter().position(|x| x == target_id)?;
    let mut rem: Vec<String> = ord
        .into_iter()
        .filter(|x| !dset.contains(x.as_str()))
        .collect();
    let at = if down {
        let ts = subtree(target_id, &rem);
        let tail = ts
            .last()
            .and_then(|t| rem.iter().position(|x| x == t))
            .unwrap_or(rem.len().saturating_sub(1));
        (tail + 1).min(rem.len())
    } else {
        rem.iter().position(|x| x == target_id).unwrap_or(0)
    };
    for (o, item) in dsub.into_iter().enumerate() {
        rem.insert(at + o, item);
    }
    Some(rem)
}

#[derive(Debug, Clone, Default)]
pub struct FocusHistory {
    entries: Vec<String>,
    cursor: Option<usize>,
}

impl FocusHistory {
    const MAX_LEN: usize = 64;

    pub fn record(&mut self, session_id: &str) {
        if let Some(c) = self.cursor {
            if self.entries.get(c).map(String::as_str) == Some(session_id) {
                return;
            }
            self.entries.truncate(c + 1);
        }
        if self.entries.last().map(String::as_str) != Some(session_id) {
            self.entries.push(session_id.into());
        }
        if self.entries.len() > Self::MAX_LEN {
            let n = self.entries.len() - Self::MAX_LEN;
            self.entries.drain(0..n);
        }
        self.cursor = self.entries.len().checked_sub(1);
    }

    fn step(&mut self, fwd: bool, ok: impl Fn(&str) -> bool) -> Option<String> {
        let mut i = self.cursor?;
        loop {
            i = if fwd {
                (i + 1 < self.entries.len()).then_some(i + 1)?
            } else {
                i.checked_sub(1)?
            };
            if ok(&self.entries[i]) {
                self.cursor = Some(i);
                return Some(self.entries[i].clone());
            }
        }
    }
    pub fn go_back<F: Fn(&str) -> bool>(&mut self, is_valid: F) -> Option<String> {
        self.step(false, is_valid)
    }
    pub fn go_forward<F: Fn(&str) -> bool>(&mut self, is_valid: F) -> Option<String> {
        self.step(true, is_valid)
    }
    pub fn latest_matching(&self, ok: impl Fn(&str) -> bool) -> Option<String> {
        self.entries
            .iter()
            .rev()
            .find(|id| ok(id.as_str()))
            .cloned()
    }

    pub fn remove(&mut self, session_id: &str) {
        let (mut out, mut nc) = (Vec::with_capacity(self.entries.len()), None);
        for (i, item) in self.entries.iter().enumerate() {
            if item == session_id {
                continue;
            }
            if out.last() != Some(item) {
                out.push(item.clone());
            }
            if self.cursor == Some(i) {
                nc = out.len().checked_sub(1);
            }
        }
        if nc.is_none() && !out.is_empty() {
            nc = Some(self.cursor.unwrap_or(0).min(out.len() - 1));
        }
        (self.entries, self.cursor) = (out, nc);
    }

    #[cfg(test)]
    pub fn can_go_back(&self) -> bool {
        self.cursor.is_some_and(|c| c > 0)
    }
    #[cfg(test)]
    pub fn can_go_forward(&self) -> bool {
        self.cursor.is_some_and(|c| c + 1 < self.entries.len())
    }
}

#[derive(Debug, Clone)]
pub struct PendingMuxReattach {
    pub rec: PersistedSessionRecord,
    pub mux_summary: MuxSessionSummary,
    pub verified_nid: Option<String>,
    pub clean_title: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotUpdateBlockerKind {
    MuxUnavailable,
    LocalNonMuxPty,
    ActiveUserInput,
    PendingPlanApproval,
    PendingOrchestrationMessages,
}

#[derive(Debug, Clone)]
pub struct HotUpdateBlocker {
    pub kind: HotUpdateBlockerKind,
    pub message: String,
    pub session_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct HotUpdatePreflightReport {
    pub ok: bool,
    pub blockers: Vec<HotUpdateBlocker>,
    pub mux_daemon_pid: u32,
    pub mux_daemon_version: String,
    pub mux_protocol_version: u32,
    pub mux_live_session_count: usize,
}

#[derive(Debug, Clone, Default)]
pub struct MuxPreflightProbe {
    pub has_client: bool,
    pub daemon_pid: u32,
    pub daemon_version: String,
    pub protocol_version: u32,
    pub live_session_count: usize,
    pub error: Option<String>,
}

pub fn probe_mux_for_preflight(client: Option<Arc<MuxClient>>) -> MuxPreflightProbe {
    let Some(c) = client else {
        return MuxPreflightProbe {
            protocol_version: snaildock_terminal::MUX_PROTOCOL_VERSION,
            ..Default::default()
        };
    };
    let st = c.status();
    let (live, err) = match c.list_sessions() {
        Ok(ls) => (ls.iter().filter(|s| !s.exited).count(), None),
        Err(e) => (0, Some(format!("无法查询 snaildock-muxd 会话列表：{e}"))),
    };
    MuxPreflightProbe {
        has_client: true,
        daemon_pid: st.daemon_pid,
        daemon_version: st.daemon_version,
        protocol_version: st.protocol_version,
        live_session_count: live,
        error: err,
    }
}

#[derive(Debug, Clone, Default)]
pub struct SettingsProbeSnapshot {
    pub permissions: Option<snaildock_platform::MacOsPermissionsReport>,
    pub crash_log_exists: bool,
    pub discovered_account_dirs: Vec<snaildock_adapters::DiscoveredAccountDir>,
    pub codex_project_trusted: bool,
    pub hook_socket_alive: bool,
    pub account_auth_states: HashMap<String, snaildock_domain::AccountAuthState>,
    pub loaded: bool,
}
