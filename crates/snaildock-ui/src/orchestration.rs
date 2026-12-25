use std::collections::{hash_map::DefaultHasher, HashMap};
use std::hash::{Hash, Hasher};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    div, prelude::*, px, rgb, AnyElement, Context, Div, FontWeight, Hsla, IntoElement,
    SharedString, Stateful, Styled,
};
use snaildock_adapters::QuotaWindowSample as Qws;
use snaildock_domain::{
    detect_owned_paths_conflicts as dup_paths, AgentAccount, AgentKind, LocalPr, LocalPrState,
    OrchestrationRun, OrchestrationStep, OrchestrationStepState as StepSt,
    OrchestrationWorkspaceMode, WorktreeMergeMode,
};

use crate::diff_render::{render_structured_diff as r_diff, DiffCacheSlot};
use crate::files_window::list_draft_locks_under as draft_locks;
use crate::text_input::{render_single_line_input as r_inp, InputSurfaceId, TextInputBuffer};
use crate::theme::ThemePalette;
use crate::ui_kit::{btn_tint as btint, modal_box as mbox, on_click, on_click_cx, pick, Ui, UiExt};
use crate::workspace::{ActiveModal, SnailDockWorkspaceView};

type Ws = SnailDockWorkspaceView;
type Cx<'a, 'b> = &'a mut Context<'b, Ws>;
type CxR<'a, 'b> = &'a Context<'b, Ws>;
type StDiv = Stateful<Div>;
type Run = OrchestrationRun;
type Step = OrchestrationStep;
type QE = (AgentKind, String, Vec<Qws>);

trait OExt: Styled + Sized {
    fn bdr_b(self, c: Hsla) -> Self {
        self.border_b_1().border_color(c)
    }
    fn box_bg(self, u: Ui<'_>, x: f32, y: f32, r: f32, bg: Hsla) -> Self {
        self.pad(x * u.s, y * u.s).rounded(u.px(r)).bg(bg)
    }
}
impl<T: Styled + Sized> OExt for T {}

#[derive(Debug)]
pub struct PerPrReviewDrafts {
    buffers: HashMap<String, TextInputBuffer>,
    empty_fallback: TextInputBuffer,
}
impl Default for PerPrReviewDrafts {
    fn default() -> Self {
        Self {
            buffers: HashMap::new(),
            empty_fallback: TextInputBuffer::new_single_line(""),
        }
    }
}
impl PerPrReviewDrafts {
    pub fn buffer_for(&self, pr_id: &str) -> &TextInputBuffer {
        self.buffers.get(pr_id).unwrap_or(&self.empty_fallback)
    }
    pub fn buffer_mut_for(&mut self, pr_id: &str) -> &mut TextInputBuffer {
        let e = self.buffers.entry(pr_id.into());
        e.or_insert_with(|| TextInputBuffer::new_single_line(""))
    }
    pub fn clear_for(&mut self, pr_id: &str) {
        self.buffers.remove(pr_id);
    }
}

pub fn resolve_displayed_orchestration_pr_id(
    runs: &[OrchestrationRun],
    active_run_id: Option<&str>,
    selected_pr_id: Option<&str>,
) -> Option<String> {
    let r = active_run_id
        .and_then(|id| runs.iter().find(|r| r.run_id == id))
        .or_else(|| runs.last())?;
    Some(
        selected_pr_id
            .and_then(|id| r.prs.iter().find(|p| p.pr_id == id))
            .or_else(|| r.prs.first())?
            .pr_id
            .clone(),
    )
}

fn format_account_quota_badge(qs: &[QE], ag: AgentKind, lbl: &str) -> Option<String> {
    let (_, _, bs) = qs.iter().find(|(k, l, _)| *k == ag && l == lbl)?;
    let ps: Vec<_> = bs
        .iter()
        .take(2)
        .map(|b| format!("{} 剩{}%", b.label, 100u8.saturating_sub(b.used_percent)))
        .collect();
    (!ps.is_empty()).then(|| ps.join(" · "))
}

fn qlabel(qs: &[QE], ag: AgentKind, k: &str, base: &str) -> String {
    format_account_quota_badge(qs, ag, k).map_or_else(|| base.into(), |q| format!("{base} ({q})"))
}

fn pr_draft(v: &Ws, pid: &str) -> String {
    v.orchestration_review_comments
        .buffer_for(pid)
        .as_str()
        .trim()
        .into()
}

fn cmsg(u: Ui<'_>, el: Div) -> AnyElement {
    u.center().flex_1().child(el).into_any_element()
}

fn btw(a: impl IntoElement, b: impl IntoElement) -> Div {
    div().row_between().child(a).child(b)
}

fn wrow(u: Ui<'_>, l: &'static str, cs: impl IntoIterator<Item = StDiv>) -> Div {
    u.row(5.0).flex_wrap().child(u.m(l, 10.5)).children(cs)
}

fn scr(u: Ui<'_>, id: &'static str, g: f32) -> StDiv {
    u.col(g).id(id).overflow_y_scroll()
}

fn finish_plan(v: &mut Ws, res: Result<String, String>, ok: Option<&'static str>) {
    if v.coordinator.pending_plan_approval_count() == 0 {
        v.active_modal = None;
    }
    let msg = match res {
        Ok(id) => {
            let def = || format!("✓ 已批准编排计划 {id}，主控可开始受控派单");
            ok.map(String::from).unwrap_or_else(def)
        }
        Err(e) => e,
    };
    v.coordinator.show_toast(msg);
}
fn pill_on(u: Ui<'_>, id: String, t: impl Into<SharedString>, on: bool, col: u32) -> StDiv {
    let bg = pick(on, u.a(col, 0.25), u.a(u.pal.window_bg, 0.55));
    let bd = pick(on, rgb(col).into(), u.a(u.pal.border_subtle, 0.65));
    let d = div().id(SharedString::from(id)).pad(7.0 * u.s, 2.5 * u.s);
    let d = d.surface_a(bg, bd, 5.0 * u.s).cursor_pointer();
    d.txt(10.5 * u.s, u.pal.text_primary).child(t.into())
}
struct PlanCtx<'a, 'b, 'c, 'd> {
    ui: Ui<'a>,
    cx: CxR<'b, 'c>,
    run_id: &'d str,
    rev: u64,
    quotas: &'d [QE],
    accounts: &'d [AgentAccount],
}
impl PlanCtx<'_, '_, '_, '_> {
    fn on_run(&self, el: StDiv, f: impl Fn(&mut Run) + 'static) -> StDiv {
        let (rid, rev) = (self.run_id.to_string(), self.rev);
        el.on_click(on_click(self.cx, move |v| {
            let c = &mut v.coordinator;
            if let Err(e) = c.mutate_pending_plan_checked(&rid, rev, |r| f(r)) {
                c.show_toast(e);
            }
        }))
    }

    fn on_step(&self, el: StDiv, si: usize, f: impl Fn(&mut Step) + 'static) -> StDiv {
        self.on_run(el, move |r| {
            if let Some(sp) = r.steps.get_mut(si) {
                f(sp);
            }
        })
    }

    fn card(&self, si: usize, st: &Step) -> Div {
        let (u, en, ag) = (self.ui, st.enabled, st.final_agent);
        let (s, p, acct) = (u.s, u.pal, st.final_account_id.as_deref());
        let m_tag = match st.workspace_mode {
            OrchestrationWorkspaceMode::SharedWorktree => "🌿 隔离 Worktree",
            OrchestrationWorkspaceMode::InheritReadOnly => "👁 只读继承",
        };
        let tbg = u.a(pick(en, p.ready, p.border_subtle), pick(en, 0.24, 0.5));
        let tid = SharedString::from(format!("orch-step-toggle-{si}"));
        let tog = div().id(tid).box_bg(u, 7.0, 2.0, 5.0, tbg);
        let tog = tog.txt(10.5 * s, pick(en, p.ready, p.text_muted));
        let tog = tog.cursor_pointer().child(pick(en, "✓ 启用", "已禁用"));
        let tog = self.on_step(tog, si, |sp| {
            sp.enabled = !sp.enabled;
            sp.state = pick(sp.enabled, StepSt::Pending, StepSt::Disabled);
        });
        let ag_ps = AgentKind::AI_AGENTS.into_iter().map(|ak| {
            let id = format!("orch-step-{si}-ag-{}", ak.id());
            let d = pill_on(u, id, ak.short_name(), ag == ak, p.accent);
            self.on_step(d, si, move |sp| {
                if sp.final_agent != ak {
                    (sp.final_agent, sp.final_account_id) = (ak, None);
                }
            })
        });
        let agents = wrow(u, "执行 Agent：", ag_ps);
        let d_id = format!("orch-step-{si}-acct-default");
        let d_lbl = qlabel(self.quotas, ag, "", "默认账号");
        let d_p = pill_on(u, d_id, d_lbl, acct.is_none(), p.ready);
        let d_p = self.on_step(d_p, si, |sp| sp.final_account_id = None);
        let accs = self.accounts.iter().filter(|a| a.agent_kind == ag);
        let acc_ps = accs.enumerate().map(|(ai, acc)| {
            let aid = acc.id.clone();
            let lbl = qlabel(self.quotas, ag, &acc.label, &acc.label);
            let id = format!("orch-step-{si}-acct-{ai}");
            let d = pill_on(u, id, lbl, acct == Some(acc.id.as_str()), p.ready);
            self.on_step(d, si, move |sp| sp.final_account_id = Some(aid.clone()))
        });
        let a_row = wrow(u, "账号与配额：", std::iter::once(d_p).chain(acc_ps));
        let t = format!("[{}] {}", st.step_id, st.title);
        let lhs = u.row(8.0).child(tog).child(u.sb(t, 12.5, p.text_primary));
        let top = btw(lhs, u.tag(m_tag, p.cyan, 0.16));
        let bg = u.a(p.card_bg, pick(en, 0.9, 0.4));
        let bd = u.a(p.border_subtle, 0.8);
        let card = u.col(6.0).p(u.px(11.0)).surface_a(bg, bd, 9.0 * s);
        card.children([top, u.sec(st.objective.clone(), 11.5), agents, a_row])
    }
}
pub fn render_orchestration_plan_approval_modal(
    view: &SnailDockWorkspaceView,
    s: f32,
    pal: &ThemePalette,
    cx: &mut Context<SnailDockWorkspaceView>,
) -> impl IntoElement {
    let Some((run, rev)) = view.coordinator.front_pending_plan_snapshot_with_version() else {
        return div().into_any_element();
    };
    let (u, rid) = (Ui::new(s, pal), run.run_id.clone());
    let qn = view.coordinator.pending_plan_approval_count();
    let qs = view.coordinator.all_cached_account_quotas();
    let accts = view.coordinator.settings.agent_accounts.clone();
    let conflicts = dup_paths(&run.steps);
    let en_n = run.steps.iter().filter(|st| st.enabled).count();
    let mc = run.max_concurrent_workers;
    let pc = PlanCtx {
        ui: u,
        cx: &*cx,
        run_id: &rid,
        rev,
        quotas: &qs,
        accounts: &accts,
    };
    let q_s = pick(qn > 1, format!(" · 队列 1/{qn}"), String::new());
    let bt = format!("{} v{rev}{q_s} · 严格本地 PR", run.run_id);
    let ht = u.b("主控编排派单审批（人工门控）", 15.5);
    let hdr = btw(ht, u.tag(bt, pal.accent, 0.2));
    let (rs, bb) = (&run.summary, &run.base_branch);
    let sum = u.t(format!("目标摘要：{rs}  （基准分支：{bb}）"), 12.0);
    let sum = sum.box_bg(u, 11.0, 8.0, 8.0, u.a(pal.card_bg, 0.85));
    let cps = (1usize..=5).map(|n| {
        let (id, lb) = (format!("orch-conc-{n}"), format!("{n}"));
        let d = pill_on(u, id, lb, mc == n, pal.accent);
        pc.on_run(d, move |x| x.max_concurrent_workers = n)
    });
    let cl = u.sec("最大并发 Worker 数量（默认 3，硬上限 5）：", 12.0);
    let conc = btw(cl, u.row(5.0).children(cps));
    let conc = conc.box_bg(u, 10.0, 7.0, 8.0, u.a(pal.card_bg, 0.65));
    let st_it = run.steps.iter().enumerate();
    let cards: Vec<_> = st_it.map(|(i, st)| pc.card(i, st)).collect();
    let (rc, ra, cbg) = (rid.clone(), rid, rgb(pal.card_bg).into());
    let c_on = move |v: &mut Ws| {
        let r = v.coordinator.cancel_pending_plan_checked(&rc, rev);
        finish_plan(v, r.map(|_| String::new()), Some("已取消本次编排派单"));
    };
    let a_on = move |v: &mut Ws| {
        let r = v.coordinator.approve_pending_plan_checked(&ra, rev);
        finish_plan(v, r, None);
    };
    let fg = pal.text_secondary;
    let c_btn = u.btn_on("orch-plan-cancel", "取消派单", fg, cbg, cx, c_on);
    let a_btn = u.cta("orch-plan-approve", "确认并开始编排", pal.ready, pal.on_solid(pal.ready));
    let a_btn = a_btn.on_click(on_click(cx, a_on));
    let sn = run.steps.len();
    let ft = format!("已启用 {en_n}/{sn} 步 · 仅在现有 5 AI Agent 内本地执行");
    let fb = u.row(8.0).child(c_btn).when(en_n > 0, |e| e.child(a_btn));
    let foot = btw(u.m(ft, 11.5), fb).pt(u.px(6.0)).border_t_1();
    let foot = foot.border_color(rgb(pal.border_subtle));
    let sl = scr(u, "orch-plan-steps-scroll", 8.0).flex_1();
    let sl = sl.min_h(u.px(140.0)).max_h(u.px(320.0)).children(cards);
    let warn = (!conflicts.is_empty()).then(|| {
        let wt = "⚠ 检测到并行步骤的 owned_paths 存在重叠（建议降低并发或取消其中一步）：";
        let ci = conflicts.iter();
        let rs = ci.map(|(a, b, p)| u.t(format!("• {a} 与 {b} 重叠路径：{p}"), 11.0));
        let d = u.col(4.0).p(u.px(10.0));
        let d = d.tint(pal.warning, 0.14, 0.48, 8.0 * s);
        d.child(u.sb(wt, 11.5, pal.warning)).children(rs)
    });
    let mb = mbox("orch-plan-approval-card", 720.0, pal.accent, s, pal);
    let mb = mb.max_h(u.px(640.0)).children([hdr, sum, conc]);
    mb.children(warn).child(sl).child(foot).into_any_element()
}
pub fn render_orchestration_status_strip(
    run: &OrchestrationRun,
    s: f32,
    pal: &ThemePalette,
    cx: &mut Context<SnailDockWorkspaceView>,
) -> impl IntoElement {
    let u = Ui::new(s, pal);
    let is_o = |p: &&LocalPr| p.state == LocalPrState::Open;
    let open = run.prs.iter().filter(is_o).count();
    let cnt = |f: fn(StepSt) -> bool| run.steps.iter().filter(|st| f(st.state)).count();
    let rn = cnt(|x| matches!(x, StepSt::Running | StepSt::StandingBy));
    let mn = cnt(|x| matches!(x, StepSt::Merged | StepSt::Completed));
    let (rt, rb) = (run.run_id.clone(), run.run_id.clone());
    let bl = format!("PR 与协作看板 ({})", run.prs.len());
    let bon = move |v: &mut Ws| {
        v.active_orchestration_board_run_id = Some(rb.clone());
        v.active_modal = Some(ActiveModal::OrchestrationBoard);
    };
    let (bbg, fg) = (u.a(pal.card_bg, 0.85), pal.text_primary);
    let bb = u.btn_on("orch-strip-board", bl, fg, bbg, cx, bon);
    let bb = bb.border_1().border_color(u.a(pal.border_subtle, 0.8));
    let f = move |v: &mut Ws, cx: &mut Context<Ws>| v.tile_orchestration_in_live_matrix(&rt, cx);
    let ton = on_click_cx(cx, f);
    let (ac, tid) = (pal.accent, "orch-strip-tile-matrix");
    let tb = btint(tid, "铺开本次编排", 11.0, ac, ac, 0.22, 0.5, s).on_click(ton);
    let tag = u.tag("PR 流水线", pal.purple, 0.24);
    let tag = tag.font_weight(FontWeight::SEMIBOLD);
    let txt = format!("{} · {open} 待审 / {rn} 运行中 / {mn} 已合入", run.summary);
    let lhs = u.row(8.0).min_w(px(0.0));
    let lhs = lhs.children([tag, u.t(txt, 11.5).truncate()]);
    let st = btw(lhs, u.row(6.0).child(bb).child(tb)).w_full();
    let st = st.pad(14.0 * s, 6.0 * s).bg(u.a(pal.purple, 0.12));
    st.bdr_b(u.a(pal.purple, 0.38)).gap(u.px(10.0))
}
fn render_pr_diff_panel(view: &Ws, pr: &LocalPr, u: Ui<'_>, cx: Cx<'_, '_>) -> AnyElement {
    let show = |rev, txt: &str, cx: Cx<'_, '_>| {
        let (m, sl) = (view.orch_diff_view_mode, DiffCacheSlot::Orchestration);
        r_diff(view, sl, rev, txt, m, u.pal, cx).into_any_element()
    };
    if !pr.diff_text.is_empty() {
        let mut h = DefaultHasher::new();
        (&pr.pr_id, pr.revision, pr.diff_text.len()).hash(&mut h);
        return show(h.finish(), &pr.diff_text, cx);
    }
    let Some(ref art) = pr.diff_artifact_path else {
        return show(0, "", cx);
    };
    let key = format!("{}:v{}:{art}", pr.pr_id, pr.revision);
    if let Some((rev, cached)) = view.orch_pr_diff_cache.get(&key) {
        return show(*rev, cached.as_ref(), cx);
    }
    let err_ok = |t: &Instant| t.elapsed() < Duration::from_secs(3);
    if view.orch_pr_diff_errors.get(&key).is_some_and(err_ok) {
        let msg = "⚠ 暂时无法读取外置 Diff 文件，稍后将自动重试";
        return cmsg(u, u.c(msg, 12.0, u.pal.warning));
    }
    if view.orch_pr_diff_loading.borrow_mut().insert(key.clone()) {
        let (dir, rel, kbg) = (view.coordinator.storage_data_dir(), art.clone(), key);
        let bg = cx.background_executor().spawn(async move {
            snaildock_runtime::load_local_pr_diff_from_data_dir_checked(&dir, "", Some(&rel))
        });
        cx.spawn(async move |weak, cx| {
            let loaded = bg.await;
            let _ = weak.update(cx, |this, cx| {
                this.orch_pr_diff_loading.borrow_mut().remove(&kbg);
                match loaded {
                    Ok(text) => {
                        this.orch_pr_diff_errors.remove(&kbg);
                        if this.orch_pr_diff_cache.len() >= 16 {
                            this.orch_pr_diff_cache.clear();
                        }
                        this.orch_pr_diff_rev = this.orch_pr_diff_rev.wrapping_add(1).max(1);
                        let rev = this.orch_pr_diff_rev;
                        this.orch_pr_diff_cache.insert(kbg, (rev, Arc::from(text)));
                    }
                    Err(_) => _ = this.orch_pr_diff_errors.insert(kbg, Instant::now()),
                }
                cx.notify();
            });
        })
        .detach();
    }
    cmsg(u, u.m("⏳ 正在异步加载 Diff 证据…", 12.0))
}
fn do_request_changes(v: &mut Ws, pid: &str, head: &str, rev: u64) {
    let txt = pr_draft(v, pid);
    if txt.is_empty() {
        v.coordinator
            .show_toast("请先在输入框填写具体修改意见后再打回");
        return v.focus_input_surface(InputSurfaceId::OrchestrationReviewComment);
    }
    let c = &mut v.coordinator;
    match c.review_local_pr(pid, "request_changes", &txt, None, Some(head), Some(rev)) {
        Ok(val) => {
            v.orchestration_review_comments.clear_for(pid);
            let msg = match val["rework_delivery"].as_str().unwrap_or("delivered") {
                "delivered" => "已将修改意见发回 Worker 返工",
                "deferred" => "已记录修改意见（Worker 忙碌/输入中，已排队等待空闲后自动投递）",
                _ => "已记录修改意见（目标 Worker 当前离线）",
            };
            v.coordinator.show_toast(msg);
        }
        Err(e) => v.coordinator.show_toast(e),
    }
}
fn render_pr_pane(view: &Ws, run: &Run, pr: &LocalPr, u: Ui<'_>, cx: Cx<'_, '_>) -> AnyElement {
    let (s, p, rev) = (u.s, u.pal, pr.revision);
    let (pa, pid) = (pr.pr_id.clone(), pr.pr_id.clone());
    let (ha, hr) = (pr.head_commit.clone(), pr.head_commit.clone());
    let step = run.steps.iter().find(|st| st.step_id == pr.step_id);
    let wid = step.and_then(|st| st.worktree_id.as_deref());
    let wt = wid.and_then(|w| view.coordinator.worktree_by_id(w));
    let wt_path = wt.map(|w| w.worktree_path.clone());
    let sf = InputSurfaceId::OrchestrationReviewComment;
    let foc = view.effective_input_surface() == sf;
    let strat = view.orchestration_merge_strategy;
    let diff_el = render_pr_diff_panel(view, pr, u, cx);
    let ss = [
        (None, "自动"),
        (Some(WorktreeMergeMode::FastForward), "FF"),
        (Some(WorktreeMergeMode::Squash), "Squash"),
    ];
    let sp = ss.into_iter().enumerate().map(|(i, (mo, txt))| {
        let on = on_click(cx, move |v| v.orchestration_merge_strategy = mo);
        let id = format!("orch-pr-strat-{i}");
        pill_on(u, id, txt, strat == mo, p.accent).on_click(on)
    });
    let srow = u.row(4.0).child(u.m("合入策略：", 10.0)).children(sp);
    let buf = view.orchestration_review_comments.buffer_for(&pr.pr_id);
    let ph = "输入具体评审/返工意见（批准留空默认 LGTM）...";
    let (blk, ime) = (view.cursor_blink_on, &view.ime_marked_text);
    let (iid, sz) = ("orch-pr-review-comment-input", 11.5 * s);
    let inp = r_inp(iid, sf, buf, ph, foc, blk, ime, sz, p, cx);
    let ron = move |v: &mut Ws| do_request_changes(v, &pid, &hr, rev);
    let (rbg, rid) = (u.a(p.warning, 0.2), "orch-pr-request-changes");
    let req = u.btn_on(rid, "要求修改", p.warning, rbg, cx, ron);
    let busy = view.orch_pr_approving.contains(&pr.pr_id);
    let albl = pick(busy, "合入中…", "批准并本地合入");
    let a_on = on_click_cx(cx, move |v, cx| {
        let raw = pr_draft(v, &pa);
        let cmt = pick(raw.is_empty(), "LGTM，批准本地合入".into(), raw);
        let f = |x: &str| {
            let p = Path::new(x);
            let mut out = draft_locks(p);
            for dp in crate::document_host::DocumentSessionStore::global().list_dirty_paths_under(p)
            {
                if !out.contains(&dp) {
                    out.push(dp);
                }
            }
            out
        };
        let dr = wt_path.as_deref().map(f).unwrap_or_default();
        let st = v.orchestration_merge_strategy;
        v.approve_orchestration_pr_async(pa.clone(), cmt, st, ha.clone(), rev, dr, cx);
    });
    let app = u.cta("orch-pr-approve-merge", albl, p.ready, p.on_solid(p.ready));
    let app = app.on_click(a_on);
    let sha = &pr.head_commit[..pr.head_commit.len().min(7)];
    let mt = format!("分支 {} · v{} · 提交 {sha}", pr.branch_name, pr.revision);
    let tt = format!("{} · {}", pr.pr_id, pr.summary);
    let open = pr.state == LocalPrState::Open;
    let (i1, i2) = (u.sb(tt, 12.5, p.text_primary), u.m(mt, 10.5));
    let info = u.col(0.0).children([i1, i2]);
    let top = u.between().child(info).when(open, |e| e.child(srow));
    let acts = u.row(6.0).child(div().flex_1().min_w(px(0.0)).child(inp));
    let acts = acts.child(req).child(app);
    let bd = rgb(p.border_subtle).into();
    let hdr = u.col(7.0).pad(12.0 * s, 8.0 * s).bg(u.a(p.card_bg, 0.8));
    let hdr = hdr.bdr_b(bd).child(top).when(open, |e| e.child(acts));
    let hist = (!pr.comments.is_empty()).then(|| {
        let rs = pr.comments.iter().map(|c| {
            let col = pick(c.decision == "approve", p.ready, p.warning);
            let who = u.sb(format!("[{} · {}]", c.author, c.decision), 11.0, col);
            u.row(6.0).children([who, u.t(c.comment.clone(), 11.0)])
        });
        let d = scr(u, "orch-pr-review-history", 4.0).max_h(u.px(112.0));
        let d = d.pad(12.0 * s, 6.0 * s).bg(u.a(p.window_bg, 0.72));
        let ht = format!("评审历史记录 ({})", pr.comments.len());
        d.bdr_b(bd).child(u.sb(ht, 10.5, p.text_muted)).children(rs)
    });
    let pane = u.col(0.0).flex_1().min_h(px(0.0)).child(hdr);
    pane.children(hist).child(diff_el).into_any_element()
}
pub fn render_orchestration_board_modal(
    view: &SnailDockWorkspaceView,
    s: f32,
    pal: &ThemePalette,
    cx: &mut Context<SnailDockWorkspaceView>,
) -> impl IntoElement {
    let runs = &view.coordinator.orchestration_store.runs;
    let fr = |rid: &str| runs.iter().find(|r| r.run_id == rid);
    let ar = view.active_orchestration_board_run_id.as_deref();
    let Some(run) = ar.and_then(fr).or_else(|| runs.last()) else {
        return div().into_any_element();
    };
    let u = Ui::new(s, pal);
    let fp = |pid: &str| run.prs.iter().find(|p| p.pr_id == pid);
    let sp = view.selected_orchestration_pr_id.as_deref();
    let sel_pr = sp.and_then(fp).or_else(|| run.prs.first());
    let pane = match sel_pr {
        Some(pr) => render_pr_pane(view, run, pr, u, cx),
        None => cmsg(u, u.m("尚无 Worker 提交本地 PR", 12.5)),
    };
    let mk_pr = |pr: &LocalPr| {
        let on = sel_pr.is_some_and(|sp| sp.pr_id == pr.pr_id);
        let pid = pr.pr_id.clone();
        let (sl, sc) = match pr.state {
            LocalPrState::Open => ("待审", pal.warning),
            LocalPrState::ChangesRequested => ("需修改", pal.danger),
            LocalPrState::ApprovedMerged => ("已合入", pal.ready),
            LocalPrState::ApprovedCompleted => ("已完成", pal.ready),
        };
        let bg = pick(on, u.a(pal.accent, 0.2), u.a(pal.card_bg, 0.8));
        let bd = pick(on, rgb(pal.accent).into(), u.a(pal.border_subtle, 0.7));
        let click = on_click(cx, move |v| {
            v.selected_orchestration_pr_id = Some(pid.clone());
            v.active_orchestration_pr_for_comment = Some(pid.clone());
            v.ime_marked_text.clear();
            v.ime_marked_selection_utf16 = None;
        });
        let tl = u.sb(pr.title.clone(), 11.5, pal.text_primary).truncate();
        let top = btw(tl, u.c(sl, 10.0, sc));
        let v_s = pick(pr.verification_passed, "✓ 自检通过", "未验证");
        let sub = u.m(format!("{} 文件 · {v_s}", pr.changed_files.len()), 10.5);
        let id = SharedString::from(format!("orch-pr-item-{}", pr.pr_id));
        let d = div().id(id).p(u.px(8.5)).surface_a(bg, bd, 8.0 * s);
        d.cursor_pointer().on_click(click).children([top, sub])
    };
    let pr_items: Vec<_> = run.prs.iter().map(mk_pr).collect();
    let plist = scr(u, "orch-board-pr-list", 6.0).flex_1();
    let plist = plist.children(pr_items);
    let evs = run.board_entries.iter().rev().take(30);
    let evs = evs.map(|e| u.sec(format!("[{}] {}", e.author, e.message), 11.0));
    let (wb, bs, ts) = (pal.window_bg, pal.border_subtle, pal.text_secondary);
    let tl = scr(u, "orch-board-timeline", 5.0).h(u.px(210.0));
    let tl = tl.p(u.px(8.0)).surface(wb, bs, 8.0 * s);
    let t1 = format!("本地 PR ({})", run.prs.len());
    let t2 = format!("协作看板事件流 ({})", run.board_entries.len());
    let (h1, h2) = (u.sb(t1, 12.0, ts), u.sb(t2, 12.0, ts));
    let left = u.col(10.0).w(u.px(280.0)).h_full().child(h1).child(plist);
    let left = left.child(h2).child(tl.children(evs));
    let right = u.col(0.0).fill().h_full();
    let right = right.surface(pal.drawer_bg, bs, 10.0 * s);
    let right = right.overflow_hidden().child(pane);
    let (cbg, c_on) = (rgb(pal.card_bg).into(), |v: &mut Ws| v.active_modal = None);
    let close = u.btn_on("orch-board-close", "✕ 关闭", ts, cbg, cx, c_on);
    let tt = format!("本地 PR 与协作看板 · {}", run.summary);
    let top = btw(u.b(tt, 15.0), close);
    let body = div().flex_1().min_h(px(0.0)).flex().flex_row();
    let body = body.gap(u.px(12.0)).children([left, right]);
    let mb = mbox("orch-board-modal-card", 940.0, pal.border_active, s, pal);
    let mb = mb.h(u.px(660.0)).p(u.px(18.0));
    mb.children([top, body]).into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use snaildock_domain::{LocalPr, OrchestrationRunState};
    #[test]
    fn test_per_pr_review_drafts_pr_resolution_and_quota_badges() {
        let mut d = PerPrReviewDrafts::default();
        fn ab(d: &PerPrReviewDrafts) -> (&str, &str) {
            (d.buffer_for("pr_a").as_str(), d.buffer_for("pr_b").as_str())
        }
        assert_eq!(ab(&d), ("", ""));
        d.buffer_mut_for("pr_a").insert_str("请补全错误处理");
        assert_eq!(ab(&d), ("请补全错误处理", ""));
        d.buffer_mut_for("pr_b").insert_str("命名建议统一");
        d.clear_for("pr_a");
        assert_eq!(ab(&d), ("", "命名建议统一"));
        let mk_p = |r: &str, p: &str| LocalPr {
            pr_id: p.into(),
            run_id: r.into(),
            state: LocalPrState::Open,
            ..Default::default()
        };
        let mk = |r: &str, ps: &[&str]| OrchestrationRun {
            run_id: r.into(),
            state: OrchestrationRunState::Running,
            prs: ps.iter().map(|p| mk_p(r, p)).collect(),
            ..Default::default()
        };
        let runs = vec![mk("run_1", &["pr_a", "pr_b"]), mk("run_2", &["pr_c"])];
        let cases = [
            (Some("run_1"), Some("pr_b"), Some("pr_b")),
            (Some("run_2"), Some("pr_b"), Some("pr_c")),
            (None, None, Some("pr_c")),
        ];
        for (sr, sp, exp) in cases {
            let got = resolve_displayed_orchestration_pr_id(&runs, sr, sp);
            assert_eq!(got.as_deref(), exp);
        }
        let q = |id: &str, used: u8| Qws {
            bucket_id: id.into(),
            label: id.into(),
            display_title: id.into(),
            is_third_party: false,
            used_percent: used,
            resets_at_epoch: None,
        };
        let w = vec![q("5h", 35), q("7d", 10), q("extra", 50)];
        let a1 = (AgentKind::Codex, "work".into(), w);
        let a2 = (AgentKind::Claude, "empty".into(), vec![]);
        let qs = vec![a1, a2];
        let g = |a, k| format_account_quota_badge(&qs, a, k);
        let got = g(AgentKind::Codex, "work");
        assert_eq!(got.as_deref(), Some("5h 剩65% · 7d 剩90%"));
        assert!(g(AgentKind::Claude, "empty").is_none() && g(AgentKind::Agy, "work").is_none());
    }
}
