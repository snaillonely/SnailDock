use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use chrono::Local;
use snaildock_adapters::{
    estimate_context_window_capacity, probe_agent_quotas_active, sanitize_prompt_as_title,
    LiveTranscriptTelemetry,
};
use snaildock_domain::{AgentKind, PricingCatalog, SessionLifecyclePhase, SessionState};
use snaildock_platform::PtyProcessTreeSample;
use parking_lot::Mutex;
use serde_json::Value;
use snaildock_terminal::PtyTerminal;

use crate::pty_signals::{inspect_pty_screen_signals_cached, PtyScreenSignals};
use crate::session::{
    default_model_for_agent, last_session_user_submit_epoch, live_osc_dir,
    pending_baseline_registry, save_persisted_quota_cache, short_dir_name, start_baseline,
    update_session_input_guard_fast, BgProbeOutput, BoolGuard, ManagedSession, QuotaCacheMap,
};
use crate::{broadcast_hub_wake, runtime_hub, SnailDockCoordinator};

type Transition = (String, String, AgentKind, SessionState);

fn is_idle_or_wait(s: &SessionState) -> bool {
    matches!(
        s,
        SessionState::Ready | SessionState::Done | SessionState::WaitingApproval(_)
    )
}

fn tool_state(tool: &str, sub: usize) -> SessionState {
    let s = tool.rsplit('.').next().unwrap_or(tool);
    if sub > 0 && matches!(s, "spawn_agent" | "Task" | "Agent" | "invoke_subagent") {
        SessionState::SubagentRunning(sub)
    } else {
        SessionState::ToolUse(tool.into())
    }
}

fn is_3p_model(m: &str) -> bool {
    let lc = m.to_ascii_lowercase();
    ["claude", "sonnet", "opus", "haiku", "gpt"]
        .iter()
        .any(|p| lc.contains(p))
        || ["o1", "o3", "o4"].iter().any(|p| lc.starts_with(p))
}

fn pty_sig_state(sig: &PtyScreenSignals) -> Option<SessionState> {
    if let Some(ref tool) = sig.waiting_approval {
        Some(SessionState::WaitingApproval(tool.clone()))
    } else if sig.subagent_count > 0 {
        Some(SessionState::SubagentRunning(sig.subagent_count))
    } else if sig.background_task_count > 0 {
        Some(SessionState::BackgroundRunning(sig.background_task_count))
    } else {
        sig.actively_working.then_some(SessionState::Thinking)
    }
}

fn jstr<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|k| v.get(*k).and_then(|x| x.as_str()))
}
fn ju64(v: &Value, k: &str) -> Option<u64> {
    v.get(k).and_then(|x| x.as_u64())
}
fn jf64(v: &Value, k: &str) -> Option<f64> {
    v.get(k).and_then(|x| x.as_f64())
}

fn apply_shell_proc_tree(
    s: &mut ManagedSession,
    pty: &PtyTerminal,
    pt: &PtyProcessTreeSample,
    now: i64,
) -> (bool, bool) {
    let (mut ch, mut pers) = (false, false);
    if s.listening_ports != pt.listening_ports {
        s.listening_ports = pt.listening_ports.clone();
        ch = true;
    }
    if s.agent_kind != AgentKind::Shell {
        return (ch, pers);
    }
    match (pt.detected_agent, s.dynamic_agent_override) {
        (Some(ai), prev) => {
            s.downgrade_shield_ticks = 3;
            if prev != Some(ai) {
                s.dynamic_agent_override = Some(ai);
                let started = pt.agent_started_epoch.unwrap_or(now);
                let (osc, fb) = (live_osc_dir(pty), s.effective_work_root());
                let cwd = pt.agent_cwd.as_deref().or(osc.as_deref()).unwrap_or(&fb);
                (s.excluded_native_ids, s.shell_baseline_mtimes) = (Default::default(), None);
                if let Some(ref rid) = pt.agent_resume_id {
                    pending_baseline_registry().lock().remove(&s.id);
                    s.native_session_id = Some(rid.clone());
                } else {
                    s.native_session_id = None;
                    start_baseline(
                        &s.id,
                        ai,
                        cwd.into(),
                        None,
                        None,
                        Some(started - 5),
                        None,
                        true,
                    );
                }
                s.model = default_model_for_agent(ai);
                s.model_display_name = None;
                s.context_window_capacity = estimate_context_window_capacity(&s.model, ai);
                (s.context_capacity_authoritative, s.has_l3_context_telemetry) = (false, false);
                s.created_at = started;
                s.reset_conversation_counters();
                (ch, pers) = (true, true);
            } else if let Some(rid) = s
                .native_session_id
                .is_none()
                .then_some(pt.agent_resume_id.as_ref())
                .flatten()
            {
                pending_baseline_registry().lock().remove(&s.id);
                Arc::make_mut(&mut s.excluded_native_ids).remove(rid);
                if let Some(ref mut bm) = s.shell_baseline_mtimes {
                    Arc::make_mut(bm).remove(rid);
                }
                s.native_session_id = Some(rid.clone());
                (ch, pers) = (true, true);
            }
        }
        (None, Some(_)) if s.downgrade_shield_ticks > 0 => s.downgrade_shield_ticks -= 1,
        (None, Some(_)) => {
            pending_baseline_registry().lock().remove(&s.id);
            (s.dynamic_agent_override, s.native_session_id) = (None, None);
            (s.excluded_native_ids, s.shell_baseline_mtimes) = (Default::default(), None);
            (s.model, s.model_display_name) = ("zsh".into(), None);
            (s.state, s.pty_driven_running, s.last_measured_tps) = (SessionState::Ready, false, 0.0);
            (ch, pers) = (true, true);
        }
        (None, None) => {}
    }
    (ch, pers)
}

#[allow(clippy::too_many_arguments)]
fn apply_session_telem(
    s: &mut ManagedSession,
    pty: &PtyTerminal,
    t: LiveTranscriptTelemetry,
    eff: AgentKind,
    acct_key: &str,
    now: i64,
    qcache: &Mutex<QuotaCacheMap>,
    trans: &mut Vec<Transition>,
) -> (bool, bool, bool) {
    let nums = |x: &ManagedSession| {
        (
            x.input_tokens,
            x.output_tokens,
            x.cache_read_tokens,
            x.cache_write_tokens,
            x.cost_microusd,
        )
    };
    let (before, mut hub, mut pers) = (nums(s), false, false);
    if !t.native_session_id.is_empty()
        && s.native_session_id.as_deref() != Some(&t.native_session_id)
    {
        let pending_job = pending_baseline_registry().lock().remove(&s.id);
        if let Some(job) = pending_job {
            let (excl, base) = job.resolve();
            if s.excluded_native_ids.is_empty() {
                s.excluded_native_ids = excl;
            } else {
                Arc::make_mut(&mut s.excluded_native_ids).extend(excl.iter().cloned());
            }
            if s.shell_baseline_mtimes.is_none() {
                s.shell_baseline_mtimes = base;
            }
        }
        if let Some(prev) = s
            .native_session_id
            .replace(t.native_session_id.clone())
            .filter(|p| !p.is_empty())
        {
            Arc::make_mut(&mut s.excluded_native_ids).insert(prev);
            s.reset_conversation_counters();
        }
        (hub, pers) = (true, true);
    }
    if t.model
        .as_deref()
        .is_some_and(|m| s.apply_model_update(Some(m), None, eff, true))
    {
        (hub, pers) = (true, true);
    }
    if let Some(tt) = s
        .custom_title
        .is_none()
        .then_some(t.title)
        .flatten()
        .filter(|x| !x.is_empty() && s.title != *x)
    {
        s.title = tt;
        (hub, pers) = (true, true);
    }
    if !t.user_prompts.is_empty()
        && t.user_prompts.len() >= s.prompts.len()
        && s.prompts != t.user_prompts
    {
        s.prompts = t.user_prompts;
        (hub, pers) = (true, true);
    }
    if let Some(rep) = t
        .latest_assistant_reply
        .filter(|r| s.latest_review_findings.as_deref() != Some(r.as_str()))
    {
        s.latest_review_findings = Some(rep);
        hub = true;
    }
    let new_out = s.output_tokens.max(t.output_tokens);
    s.record_output_tokens_tps_sample(new_out, 0.25, Instant::now());
    if t.measured_turn_tps >= 0.1 {
        s.last_measured_tps = t.measured_turn_tps.min(999.0);
    }
    s.input_tokens = s.input_tokens.max(t.input_tokens);
    s.output_tokens = new_out;
    s.cache_read_tokens = s.cache_read_tokens.max(t.cache_read_tokens);
    s.cache_write_tokens = s.cache_write_tokens.max(t.cache_write_tokens);
    s.apply_l2_context_telemetry(
        t.last_turn_context_tokens,
        t.last_turn_cache_read,
        t.last_turn_output_tokens,
        t.context_window_capacity,
        t.context_window_capacity_explicit,
    );
    if t.cost_microusd > 0 {
        s.cost_microusd = s.cost_microusd.max(t.cost_microusd);
    } else if s.total_tokens() > 0 {
        let cat = PricingCatalog::global();
        s.cost_microusd = cat
            .estimate_microusd(
                &s.model,
                s.input_tokens,
                s.output_tokens,
                s.cache_read_tokens,
                s.cache_write_tokens,
            )
            .0;
    }
    let fresh_q = t.quota_5h.is_some() || t.quota_7d.is_some();
    s.quota_5h = t.quota_5h.or(s.quota_5h.take());
    s.quota_7d = t.quota_7d.or(s.quota_7d.take());
    if eff == AgentKind::Codex && fresh_q {
        let mut live = Vec::with_capacity(2);
        for mut q in [s.quota_5h.clone(), s.quota_7d.clone()]
            .into_iter()
            .flatten()
        {
            if q.resets_at_epoch.is_some_and(|r| r <= now) {
                (q.used_percent, q.resets_at_epoch) = (0, None);
            }
            live.push(q);
        }
        if !live.is_empty() {
            qcache
                .lock()
                .insert((AgentKind::Codex, acct_key.into()), (live, Instant::now()));
        }
    }
    let prev = s.state.clone();
    let sub_ep = last_session_user_submit_epoch(&s.id);
    let pre_spawn_stale = s.process_started_at > 0
        && t.updated_at_epoch < s.process_started_at
        && sub_ep < s.process_started_at;
    if !pre_spawn_stale {
        s.updated_at = s.updated_at.max(t.updated_at_epoch);
    }
    let sig = if !pty.is_exited() {
        inspect_pty_screen_signals_cached(&s.id, eff, pty)
    } else {
        PtyScreenSignals::default()
    };
    let eff_tool = (!pre_spawn_stale)
        .then_some(t.last_tool_name.as_deref())
        .flatten();
    let (age, has_tool) = (now.saturating_sub(t.updated_at_epoch), eff_tool.is_some());
    let ac = |p, tn: usize, pn: usize| {
        if !pre_spawn_stale && p && (pn > 0 || age <= 1800) {
            tn.max(pn).max(1)
        } else if pn > 0 && !has_tool {
            pn
        } else {
            0
        }
    };
    let a_sub = ac(
        t.async_subagents_pending,
        t.subagent_running_count,
        sig.subagent_count,
    );
    let a_bg = ac(
        t.async_tasks_pending,
        t.background_task_running_count,
        sig.background_task_count,
    );
    let fresh_done =
        t.updated_at_epoch + 2 >= s.updated_at || now.saturating_sub(s.updated_at) >= 6;
    let was_act = prev.is_running() || matches!(prev, SessionState::WaitingApproval(_));
    let idle = is_idle_or_wait(&s.state);
    let appr = sig.waiting_approval.clone().or_else(|| {
        (!pre_spawn_stale && !t.last_event_is_done)
            .then_some(t.waiting_approval_tool)
            .flatten()
    });
    let sub_n = t.subagent_running_count;
    if let Some(tool) = appr {
        s.pty_driven_running = false;
        s.state = SessionState::WaitingApproval(tool);
    } else if a_sub > 0 && !has_tool {
        s.pty_driven_running = pre_spawn_stale || !t.async_subagents_pending;
        s.state = SessionState::SubagentRunning(a_sub);
    } else if a_bg > 0 && !has_tool {
        s.pty_driven_running = pre_spawn_stale || !t.async_tasks_pending;
        s.state = SessionState::BackgroundRunning(a_bg);
    } else if t.last_event_is_done && was_act && fresh_done && !sig.actively_working {
        s.pty_driven_running = false;
        s.state = SessionState::Done;
    } else if sig.actively_working && idle {
        let by_tool = eff_tool.map(|n| tool_state(n, sub_n));
        s.pty_driven_running = by_tool.is_none() && (pre_spawn_stale || t.last_event_is_done);
        s.state = by_tool
            .or_else(|| pty_sig_state(&sig))
            .unwrap_or(SessionState::Thinking);
    } else if !pre_spawn_stale
        && !t.last_event_is_done
        && t.prompt_count > 0
        && (now - t.updated_at_epoch) <= 120
        && idle
    {
        s.pty_driven_running = false;
        s.state = eff_tool.map_or(SessionState::Thinking, |n| tool_state(n, sub_n));
    } else if let Some(tool) = eff_tool {
        if was_act {
            s.pty_driven_running = false;
            s.state = tool_state(tool, sub_n);
        }
    } else if !pre_spawn_stale
        && !t.last_event_is_done
        && matches!(
            prev,
            SessionState::ToolUse(_)
                | SessionState::SubagentRunning(_)
                | SessionState::BackgroundRunning(_)
                | SessionState::WaitingApproval(_)
        )
    {
        s.pty_driven_running = false;
        s.state = SessionState::Thinking;
    }
    if s.state != prev {
        trans.push((s.id.clone(), s.display_title(), eff, s.state.clone()));
        hub = true;
    }
    (before != nums(s) || hub, hub, pers)
}

impl SnailDockCoordinator {
    fn flush_transitions(&mut self, ts: Vec<Transition>, active: Option<&str>) {
        for (sid, title, kind, st) in ts {
            self.handle_session_state_transition(&sid, &title, kind, &st, active);
        }
    }

    pub fn tick(&mut self, sample_system: bool) -> bool {
        let (mut ch, mut hub, mut pers) = (self.pull_from_hub_if_newer(), false, false);
        if self.drain_pending_background_reattaches(2) > 0 {
            (ch, hub) = (true, true);
        }
        for s in &self.sessions {
            if let Some(p) = s.live_pty().filter(|p| p.needs_resync()) {
                let _ = p.trigger_resync_from_mux_async();
            }
        }
        for s in &mut self.sessions {
            let Some(pty) = s.live_pty().filter(|p| !p.is_exited()).cloned() else {
                s.pending_initial_paste = None;
                s.pending_initial_submit = None;
                continue;
            };
            if s.pending_initial_submit
                .is_some_and(|t| Instant::now() >= t)
            {
                s.pending_initial_submit = None;
                pty.write_input(b"\r");
                update_session_input_guard_fast(&s.id, "", false, Some(Local::now().timestamp()));
                ch = true;
            }
            let due = s.pending_initial_paste.as_ref().is_some_and(|(_, t)| {
                (pty.is_bracketed_paste() && t.elapsed() >= Duration::from_millis(1200))
                    || t.elapsed() >= Duration::from_millis(2600)
            });
            if due {
                if let Some((g, _)) = s.pending_initial_paste.take() {
                    let cr = g.ends_with('\r') || g.ends_with('\n');
                    pty.paste_text(&g);
                    if !cr {
                        s.pending_initial_submit =
                            Some(Instant::now() + Duration::from_millis(180));
                    } else {
                        update_session_input_guard_fast(
                            &s.id,
                            "",
                            false,
                            Some(Local::now().timestamp()),
                        );
                    }
                    ch = true;
                }
            }
        }
        if sample_system {
            ch |= self.metrics.sample();
        }
        let active = self.active_session_id.clone();
        let bg = self.bg_output.lock().take();
        if let Some(bg) = bg {
            let (c, h, p) = self.apply_bg_probe_output(bg, active.as_deref());
            (ch, hub, pers) = (ch | c, hub | h, pers | p);
        }
        ch |= self.poll_ctl_requests();
        let (hc, hh, hp) = self.drain_incoming_hooks(active.as_deref());
        (ch, hub, pers) = (ch | hc, hub | hh, pers | hp);
        let (pc, ph) = self.reconcile_live_ptys(sample_system, active.as_deref());
        (ch, hub) = (ch | pc, hub | ph);
        if self.reconcile_finalized_review_reports()
            || self.reconcile_orchestration_worker_lifecycle()
        {
            (ch, hub) = (true, true);
        }
        ch |= self.flush_pending_orchestration_messages();
        if self.poll_pending_handoff_distill() {
            (ch, hub) = (true, true);
        }
        if self.expire_toast_if_needed() {
            ch = true;
        }
        if pers {
            self.persist_workspace();
        } else if hub {
            self.sync_workspace_to_hub();
        } else if sample_system {
            self.push_bg_probe_input();
        }
        self.autosave_dirty_terminal_histories_async();
        self.maybe_rotate_stale_idle_mux_daemon_async();
        ch
    }

    fn apply_bg_probe_output(
        &mut self,
        bg: BgProbeOutput,
        active_sid: Option<&str>,
    ) -> (bool, bool, bool) {
        let (mut ch, mut hub, mut pers) = (false, false, false);
        for p in &mut self.projects {
            if let Some((b, d, a, del)) = bg.git_by_project.get(&p.path) {
                let cur = (
                    p.git_branch.as_deref(),
                    p.git_dirty_count,
                    p.git_added_lines,
                    p.git_deleted_lines,
                );
                if cur != (b.as_deref(), *d, *a, *del) {
                    (
                        p.git_branch,
                        p.git_dirty_count,
                        p.git_added_lines,
                        p.git_deleted_lines,
                    ) = (b.clone(), *d, *a, *del);
                    (ch, hub) = (true, true);
                }
            }
        }
        let (mut trans, mut q_targets, now) = (Vec::new(), Vec::new(), Local::now().timestamp());
        let accts = &self.settings.agent_accounts;
        for s in &mut self.sessions {
            let Some(pty) = s.live_pty().cloned() else {
                continue;
            };
            if let Some(pt) = bg.proc_trees.get(&pty.child_pid()) {
                let (c, p) = apply_shell_proc_tree(s, &pty, pt, now);
                (ch, hub, pers) = (ch | c, hub | c, pers | p);
            }
            let eff = s.effective_agent_kind();
            if eff == AgentKind::Shell || pty.is_exited() {
                continue;
            }
            let acct = s
                .account_id
                .as_deref()
                .and_then(|id| accts.iter().find(|a| a.id == id))
                .map(|a| a.config_dir.clone())
                .unwrap_or_default();
            if !q_targets.iter().any(|(k, a, _)| *k == eff && *a == acct) {
                q_targets.push((eff, acct.clone(), s.model.clone()));
            }
            if bg.invalidated_session_ids.contains(&s.id) {
                if let Some(prev_nid) = s.native_session_id.take() {
                    Arc::make_mut(&mut s.excluded_native_ids).insert(prev_nid);
                    if s.prompts.is_empty() {
                        s.reset_conversation_counters();
                    }
                    pers = true;
                }
                let sig = inspect_pty_screen_signals_cached(&s.id, eff, &pty);
                let prev = s.state.clone();
                if let Some(next) = pty_sig_state(&sig) {
                    s.pty_driven_running = next.is_running();
                    s.state = next;
                } else if s.state.is_running()
                    || (matches!(s.state, SessionState::Done) && s.prompts.is_empty())
                {
                    s.pty_driven_running = false;
                    s.state = SessionState::Ready;
                }
                if s.state != prev {
                    trans.push((s.id.clone(), s.display_title(), eff, s.state.clone()));
                }
                (ch, hub) = (true, true);
            } else if let Some(t) = bg.telemetry_by_session.get(&s.id).cloned() {
                let (c, h, p) = apply_session_telem(
                    s,
                    &pty,
                    t,
                    eff,
                    &acct,
                    now,
                    &self.quota_cache,
                    &mut trans,
                );
                (ch, hub, pers) = (ch | c, hub | h, pers | p);
            }
            if let Some((bs, _)) = self.quota_cache.lock().get(&(eff, acct)) {
                let w3 = eff == AgentKind::Agy && is_3p_model(&s.model);
                let pick = |l: &str| {
                    bs.iter()
                        .find(|b| b.label == l && b.is_third_party == w3)
                        .or_else(|| bs.iter().find(|b| b.label == l))
                        .cloned()
                };
                s.quota_5h = pick("5h").or(s.quota_5h.take());
                s.quota_7d = pick("7d").or(s.quota_7d.take());
            }
        }
        self.flush_transitions(trans, active_sid);
        self.maybe_spawn_quota_poller(q_targets);
        (ch, hub, pers)
    }

    fn maybe_spawn_quota_poller(&self, mut targets: Vec<(AgentKind, String, String)>) {
        let mut add = |k: AgentKind, d: String| {
            if !targets.iter().any(|(tk, ta, _)| *tk == k && *ta == d) {
                targets.push((k, d, String::new()));
            }
        };
        for st in self
            .agent_statuses
            .iter()
            .filter(|s| s.installed && matches!(s.kind, AgentKind::Agy | AgentKind::Codex))
        {
            add(st.kind, String::new());
            for acc in self
                .settings
                .agent_accounts
                .iter()
                .filter(|a| a.agent_kind == st.kind && !a.config_dir.is_empty())
            {
                add(st.kind, acc.config_dir.clone());
            }
        }
        let stale: Vec<_> = {
            let c = self.quota_cache.lock();
            targets
                .into_iter()
                .filter(|(k, a, _)| {
                    c.get(&(*k, a.clone()))
                        .is_none_or(|(_, t)| t.elapsed() >= Duration::from_secs(90))
                })
                .collect()
        };
        if stale.is_empty() || self.quota_polling.swap(true, Ordering::SeqCst) {
            return;
        }
        let (ca, fa) = (
            Arc::clone(&self.quota_cache),
            Arc::clone(&self.quota_polling),
        );
        let (proxy, dir) = (
            self.effective_proxy_url(),
            self.storage.data_dir().to_path_buf(),
        );
        let g = BoolGuard(fa, Ordering::SeqCst);
        let _ = std::thread::Builder::new()
            .name("snaildock-quota-poller".into())
            .spawn(move || {
                let _g = g;
                for (k, d, m) in stale {
                    let bs = probe_agent_quotas_active(
                        k,
                        &m,
                        (!d.is_empty()).then_some(d.as_str()),
                        proxy.as_deref(),
                    );
                    let snap = {
                        let mut lk = ca.lock();
                        if !bs.is_empty() {
                            lk.insert((k, d), (bs, Instant::now()));
                            Some(lk.clone())
                        } else {
                            if let Some(e) = lk.get_mut(&(k, d)) {
                                e.1 = Instant::now();
                            }
                            None
                        }
                    };
                    if let Some(snap) = snap {
                        save_persisted_quota_cache(&dir, &snap);
                    }
                }
                drop(_g);
                let wakers = runtime_hub().lock().window_wakers.clone();
                broadcast_hub_wake(&wakers, None);
            });
    }

    fn drain_incoming_hooks(&mut self, active_sid: Option<&str>) -> (bool, bool, bool) {
        if crate::is_standby_relay_mode() {
            return (false, false, false);
        }
        let mut hooks = std::mem::take(&mut *self.incoming_hooks.lock());
        let cored_hooks = crate::cored_client::drain_cored_hooks_since_last();
        if !cored_hooks.is_empty() {
            hooks.extend(cored_hooks);
        }
        if hooks.is_empty() {
            return (false, false, false);
        }
        hooks.retain(|env| crate::accept_deduped_hook_event_id(&env.event_id, self.storage.data_dir()));
        let (mut ch, mut hub, mut pers, mut trans) = (false, false, false, Vec::new());
        for env in hooks {
            let Some(s) = self.sessions.iter_mut().find(|s| {
                env.managed_session_id.as_deref() == Some(s.id.as_str())
                    || env.surface_id.as_deref() == Some(s.surface_id.as_str())
            }) else {
                continue;
            };
            let (eff, prev_st, prev_nid) = (
                s.effective_agent_kind(),
                s.state.clone(),
                s.native_session_id.clone(),
            );
            if let Some(nid) = env
                .native_session_id
                .clone()
                .filter(|n| !n.is_empty() && s.native_session_id.as_deref() != Some(n.as_str()))
            {
                s.native_session_id = Some(nid);
                pers = true;
            }
            let cw = env.payload.get("context_window");
            let hcap = cw
                .and_then(|c| ju64(c, "context_window_size"))
                .is_some_and(|c| c > 0);
            let hdisp = env.model_display_name.as_deref().or_else(|| {
                env.payload
                    .get("model")
                    .and_then(|m| jstr(m, &["display_name", "displayName", "name"]))
                    .filter(|x| !x.trim().is_empty())
            });
            pers |= s.apply_model_update(env.model.as_deref(), hdisp, eff, hcap);
            let cp =
                jstr(&env.payload, &["prompt", "userPrompt"]).and_then(sanitize_prompt_as_title);
            if let Some(cp) = cp.filter(|cp| s.prompts.last().map(|(_, l)| l) != Some(cp)) {
                s.prompts.push((Local::now().timestamp(), cp.clone()));
                if s.custom_title.is_none() && s.prompts.len() == 1 {
                    s.title = cp;
                }
                pers = true;
            }
            if let Some(cw) = cw {
                if let Some(i) = ju64(cw, "total_input_tokens") {
                    s.input_tokens = s.input_tokens.max(i);
                }
                if let Some(o) = ju64(cw, "total_output_tokens") {
                    let no = s.output_tokens.max(o);
                    s.record_output_tokens_tps_sample(no, 0.2, Instant::now());
                    s.output_tokens = no;
                }
                s.apply_l3_context_window(
                    ju64(cw, "context_window_size"),
                    jf64(cw, "used_percentage"),
                );
            }
            if let Some(usd) = env
                .payload
                .get("cost")
                .and_then(|c| jf64(c, "total_cost_usd"))
            {
                s.cost_microusd = s.cost_microusd.max((usd * 1_000_000.0) as u64);
            }
            s.pty_driven_running = false;
            s.state = match env.event_name.as_str() {
                "UserPromptSubmit" | "TurnStarted" | "BeforeAgent" | "PreInvocation"
                | "PostToolUse" | "SubagentStop" => SessionState::Thinking,
                "PreToolUse" => tool_state(
                    jstr(&env.payload, &["tool_name", "toolName"])
                        .or_else(|| {
                            env.payload
                                .get("toolCall")
                                .and_then(|tc| jstr(tc, &["name", "toolName"]))
                        })
                        .unwrap_or("tool"),
                    1,
                ),
                "PermissionRequest"
                | "approval-requested"
                | "exec-approval-request"
                | "apply-patch-approval-request" => SessionState::WaitingApproval(
                    jstr(&env.payload, &["tool_name", "command"])
                        .unwrap_or("approval")
                        .into(),
                ),
                "AuthRequired" => SessionState::AuthRequired,
                "RateLimited" => SessionState::RateLimited,
                "Blocked" => SessionState::Blocked("blocked".into()),
                "Interrupt" => SessionState::Canceled,
                "Notification" => match jstr(
                    &env.payload,
                    &["notification_type", "notificationType", "type"],
                )
                .unwrap_or("")
                {
                    nt if nt.contains("permission") || nt.contains("approval") => {
                        SessionState::WaitingApproval(nt.into())
                    }
                    nt if nt.contains("auth") || nt.contains("login") => SessionState::AuthRequired,
                    nt if nt.contains("rate") || nt.contains("limit") => SessionState::RateLimited,
                    _ => SessionState::WaitingInput,
                },
                "Stop"
                | "AfterAgent"
                | "TurnCompleted"
                | "TurnComplete"
                | "SessionIdle"
                | "agent-turn-complete" => {
                    let p = s.live_pty().filter(|p| !p.is_exited());
                    let sig = p
                        .map(|p| inspect_pty_screen_signals_cached(&s.id, eff, p))
                        .unwrap_or_default();
                    let next = pty_sig_state(&sig);
                    s.pty_driven_running = next.as_ref().is_some_and(SessionState::is_running);
                    next.unwrap_or(SessionState::Done)
                }
                "StopFailure" | "PostToolUseFailure" => SessionState::Error("failed".into()),
                _ => s.state.clone(),
            };
            s.updated_at = Local::now().timestamp();
            if s.state != prev_st {
                trans.push((s.id.clone(), s.display_title(), eff, s.state.clone()));
            }
            pers |= s.native_session_id != prev_nid;
            (ch, hub) = (true, true);
        }
        self.flush_transitions(trans, active_sid);
        (ch, hub, pers)
    }

    fn reconcile_live_ptys(&mut self, sample: bool, active_sid: Option<&str>) -> (bool, bool) {
        let (mut ch, mut hub) = (false, false);
        let (mut osc_dirs, mut exited, mut trans) = (HashSet::new(), Vec::new(), Vec::new());
        for s in &mut self.sessions {
            let Some(pty) = s.live_pty().cloned() else {
                continue;
            };
            if let Some(cwd) = sample.then(|| live_osc_dir(&pty)).flatten() {
                if s.effective_agent_kind() == AgentKind::Shell && s.custom_title.is_none() {
                    let sh = short_dir_name(&cwd, true);
                    if s.title != sh {
                        s.title = sh;
                        (ch, hub) = (true, true);
                    }
                }
                osc_dirs.insert(cwd);
            }
            if pty.is_exited() && !matches!(s.state, SessionState::Stopped(_)) {
                let code = pty.exit_code();
                s.state = SessionState::Stopped(code);
                s.runtime_phase = SessionLifecyclePhase::Exited(code);
                self.ctl_identities.revoke_session(&s.id);
                exited.push(s.id.clone());
                (ch, hub) = (true, true);
            } else if sample && !pty.is_exited() {
                let eff = s.effective_agent_kind();
                if eff == AgentKind::Shell {
                    continue;
                }
                let (sig, prev) = (
                    inspect_pty_screen_signals_cached(&s.id, eff, &pty),
                    s.state.clone(),
                );
                if let Some(tool) = sig.waiting_approval {
                    s.pty_driven_running = false;
                    if !matches!(s.state, SessionState::WaitingApproval(_)) {
                        s.state = SessionState::WaitingApproval(tool);
                    }
                } else if is_idle_or_wait(&s.state) {
                    if let Some(next) = pty_sig_state(&sig) {
                        s.pty_driven_running = next.is_running();
                        s.state = next;
                    } else if matches!(s.state, SessionState::WaitingApproval(_))
                        && s.native_session_id.is_none()
                    {
                        s.pty_driven_running = false;
                        s.state = SessionState::Ready;
                    }
                } else if s.pty_driven_running {
                    if let Some(next) = pty_sig_state(&sig) {
                        s.state = next;
                    } else {
                        s.pty_driven_running = false;
                        s.state = if s.prompts.is_empty() && s.native_session_id.is_none() {
                            SessionState::Ready
                        } else {
                            SessionState::Done
                        };
                    }
                } else if let SessionState::BackgroundRunning(pn) = s.state {
                    if sig.background_task_count > 0 && sig.background_task_count != pn {
                        s.state = SessionState::BackgroundRunning(sig.background_task_count);
                    } else if sig.background_task_count == 0
                        && !sig.actively_working
                        && s.native_session_id.is_none()
                    {
                        s.state = SessionState::Done;
                    }
                }
                if s.state != prev {
                    s.updated_at = Local::now().timestamp();
                    trans.push((s.id.clone(), s.display_title(), eff, s.state.clone()));
                    (ch, hub) = (true, true);
                }
            }
        }
        self.flush_transitions(trans, active_sid);
        if !osc_dirs.is_empty() {
            static RECENT: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
            let mut r = RECENT.get_or_init(Default::default).lock();
            r.retain(|_, seen| seen.elapsed() < Duration::from_secs(60));
            osc_dirs.retain(|d| !r.contains_key(d));
            osc_dirs.iter().for_each(|d| {
                r.insert(d.clone(), Instant::now());
            });
            drop(r);
            osc_dirs
                .into_iter()
                .for_each(|d| self.storage.enqueue_touch_frecency(d));
        }
        for sid in exited {
            self.cancel_pending_plans_for_lead_session(
                &sid,
                "主控进程已退出，待审批编排计划已自动取消",
            );
        }
        (ch, hub)
    }

    pub(crate) fn handle_session_state_transition(
        &mut self,
        session_id: &str,
        title: &str,
        kind: AgentKind,
        new_state: &SessionState,
        active_sid: Option<&str>,
    ) {
        let already = active_sid == Some(session_id)
            || self.other_window_owning_session(session_id).is_some();
        if let Some(s) = self.sessions.iter_mut().find(|s| s.id == session_id) {
            s.done_reviewed = matches!(new_state, SessionState::Done) && already;
        }
        let notify = matches!(
            new_state,
            SessionState::WaitingApproval(_)
                | SessionState::WaitingInput
                | SessionState::AuthRequired
                | SessionState::Done
                | SessionState::Error(_)
        );
        if notify && self.settings.notifications_enabled && active_sid != Some(session_id) {
            let hdr = format!("{} · {title}", kind.short_name());
            self.pending_notifications.push((
                session_id.into(),
                hdr,
                new_state.localized_detail(self.settings.language),
            ));
        }
    }
}
