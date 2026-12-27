use gpui::{
    div, prelude::*, rgb, Context as Cx, Div, FontWeight, Hsla, IntoElement as Ie, ParentElement,
    Stateful, Styled,
};
use snaildock_domain::{
    AgentKind, SessionWorktreeRecord as Wt, WorktreeConfigManifest, WorktreeLifecycleState,
    WorktreeMergeBlocker as Blk, WorktreeMergeMode as Mode, WorktreeMergePlan,
};

use crate::theme::ThemePalette as Pal;
use crate::ui_kit::{
    btn_flat, btn_tint, modal_box, on_click, on_click_cx, opt_card, pick, Ui, UiExt,
};
use crate::workspace::{ActiveModal, SnailDockWorkspaceView as Ws, MainRoute};

type StDiv = Stateful<Div>;
type Trust = PendingWorktreeTrust;
type Merge = PendingWorktreeMerge;
type Close = PendingWorktreeClose;

const BANNER_BTNS: [(&str, &str); 4] = [
    ("wt-banner-open-shell", "+ 共享 Shell"),
    ("wt-banner-sync", "同步变基"),
    ("wt-banner-merge", "本地合入"),
    ("wt-banner-close", "处理副本"),
];
const MERGE_MODES: [(Mode, &str); 2] = [
    (Mode::FastForward, "Fast-Forward（保留线性提交）"),
    (Mode::Squash, "Squash（压缩为单个提交）"),
];
const CLOSE_OPTS: [(&str, &str, &str); 3] = [
    (
        "wt-close-opt-merge",
        "1. 本地合入并清理",
        "进入受守卫本地合入向导（Fast-Forward / Squash），完成后清理隔离目录",
    ),
    (
        "wt-close-opt-retain",
        "2. 暂留目录（Retained）",
        "仅关闭当前终端会话，完整保留隔离目录和分支供后续随时恢复",
    ),
    (
        "wt-close-opt-abandon",
        "3. 放弃并清理",
        "移除受管 Worktree 目录与临时分支；若目录被占用将进入后台待清理队列自动重试",
    ),
];

#[derive(Debug, Clone)]
pub struct PendingWorktreeTrust {
    pub worktree_id: String,
    pub manifest: WorktreeConfigManifest,
}
#[derive(Debug, Clone)]
pub struct PendingWorktreeMerge {
    pub worktree_id: String,
    pub plan: WorktreeMergePlan,
    pub selected_mode: Mode,
    pub commit_message: String,
    pub auto_stash_main: bool,
}
#[derive(Debug, Clone)]
pub struct PendingWorktreeClose {
    pub session_id: String,
    pub worktree_id: String,
    pub branch_name: String,
    pub confirm_abandon: bool,
}

struct ModalCtx<'a, 'b, 'c> {
    ui: Ui<'a>,
    cx: &'b Cx<'c, Ws>,
}
impl<'a, 'b, 'c> ModalCtx<'a, 'b, 'c> {
    fn btn(&self, id: &'static str, l: &'static str, f: impl Fn(&mut Ws) + 'static) -> StDiv {
        btn_flat(
            id,
            l,
            12.0,
            self.ui.pal.text_secondary,
            self.ui.pal.card_bg,
            self.ui.s,
        )
        .on_click(on_click(self.cx, f))
    }

    fn note(&self, t: String, sz: f32) -> Div {
        self.ui
            .sec(t, sz)
            .pad(10.0 * self.ui.s, 6.5 * self.ui.s)
            .rounded(self.ui.px(7.5))
            .bg(self.ui.a(self.ui.pal.card_bg, 0.85))
    }

    fn card(&self, id: &'static str, w: f32, bd: u32) -> StDiv {
        modal_box(id, w, bd, self.ui.s, self.ui.pal)
    }
}

fn blocker_text(b: &Blk, stash: bool) -> String {
    let mt = pick(
        stash,
        "已启用自动暂存保护，合入完成后将自动恢复",
        "需先清理/提交，或勾选下方自动暂存后合入",
    );
    match b {
        Blk::MainRepoDirty { dirty_count: n } => {
            format!("• 主仓库存在 {n} 个未提交改动（{mt}）")
        }
        Blk::WorktreeDirty { dirty_count: n } => {
            format!("• 当前 Worktree 存在 {n} 个未提交改动（请先在副本中提交）")
        }
        Blk::RunningCompanionSession { title, .. } => {
            format!("• 共享副本中的同伴会话仍在运行：{title}")
        }
        Blk::ActiveListeningPorts { ports, .. } => {
            format!("• 副本内仍有活跃监听端口：{ports:?}")
        }
        Blk::UnsavedMarkdownDraft { path } => {
            format!("• 存在未保存的 Markdown 草稿：{path}")
        }
        Blk::TargetBranchDiverged {
            behind_count: n, ..
        } => {
            format!("• 目标分支已前进 {n} 个提交，建议先点「同步变基」或使用 Squash 合入")
        }
    }
}

fn merge_disable_reason(p: &Merge, has_main: bool) -> Option<&'static str> {
    let has = |f: fn(&Blk) -> bool| p.plan.blockers.iter().any(f);
    let ff = p.selected_mode == Mode::FastForward && p.plan.behind_commits > 0;
    let checks = [
        (
            has(|b| matches!(b, Blk::WorktreeDirty { .. })),
            "当前 Worktree 内存在未提交改动，请先在副本中提交后点击「重新检查」",
        ),
        (
            has(|b| matches!(b, Blk::UnsavedMarkdownDraft { .. })),
            "存在未保存的 Markdown 草稿，请先保存后点击「重新检查」",
        ),
        (
            has_main && !p.auto_stash_main,
            "主仓库存在未提交改动：请勾选上方「自动暂存主仓改动并恢复」，或先在主仓提交后点「重新检查」",
        ),
        (
            p.plan.ahead_commits == 0,
            "当前 Worktree 相对目标分支没有可合入的新提交（领先 0 个提交）",
        ),
        (
            ff,
            "目标分支已前进：Fast-Forward 模式请先点击左下角「先同步变基」，或切换为 Squash 模式",
        ),
    ];
    checks.into_iter().find_map(|(c, m)| c.then_some(m))
}

fn run_banner(i: u8, id: &str, br: &str, v: &mut Ws, cx: &mut Cx<Ws>) {
    match i {
        0 => {
            let co = &mut v.coordinator;
            match co.spawn_session_in_worktree(id, AgentKind::Shell, None, None, true) {
                Ok(_) => {
                    v.route = MainRoute::Workspace;
                    co.show_toast("✓ 已在当前 Worktree 中打开共享 Shell");
                }
                Err(err) => co.show_toast(err),
            }
        }
        1 => v.sync_session_worktree_async(id.into(), false, cx),
        2 => v.open_worktree_merge_modal(id, cx),
        _ => {
            if let Some(session_id) = v.coordinator.active_session_id.clone() {
                let c = Close {
                    session_id,
                    worktree_id: id.into(),
                    branch_name: br.into(),
                    confirm_abandon: false,
                };
                (v.pending_worktree_close, v.active_modal) =
                    (Some(c), Some(ActiveModal::WorktreeClose));
            }
        }
    }
}

fn run_close_opt(i: usize, id: &str, sid: &str, confirm: bool, v: &mut Ws, cx: &mut Cx<Ws>) {
    match i {
        0 => {
            v.pending_worktree_close = None;
            if v.active_modal == Some(ActiveModal::WorktreeClose) {
                v.active_modal = None;
            }
            v.open_worktree_merge_modal(id, cx);
        }
        1 => {
            let co = &mut v.coordinator;
            co.retain_session_worktree(id);
            co.close_session(sid);
            co.show_toast("已关闭会话并暂留 Worktree 目录与分支");
            (v.pending_worktree_close, v.active_modal) = (None, None);
        }
        _ if !confirm => {
            if let Some(c) = &mut v.pending_worktree_close {
                c.confirm_abandon = true;
            }
        }
        _ => {
            v.abandon_session_worktree_async(sid.into(), id.into(), cx);
            (v.pending_worktree_close, v.active_modal) = (None, None);
        }
    }
}

pub fn render_worktree_trust_modal(w: &Trust, s: f32, p: &Pal, cx: &mut Cx<Ws>) -> impl Ie {
    let m = ModalCtx {
        ui: Ui::new(s, p),
        cx,
    };
    let mf = &w.manifest;
    let u = m.ui;
    let hash = &mf.sha256_hex[..mf.sha256_hex.len().min(16)];
    let info = format!(
        "文件：{} · SHA-256: {hash}…",
        mf.config_path.to_string_lossy()
    );
    let rows = mf
        .setup_commands
        .iter()
        .enumerate()
        .map(|(i, c)| u.t(format!("{}. {c}", i + 1), 11.5));
    let cmds = u
        .col(4.0)
        .p(u.px(10.0))
        .surface(p.window_bg, p.border_subtle, 8.0 * s)
        .children(rows);
    let skip = m.btn("wt-trust-skip", "跳过", |v| {
        (v.pending_worktree_trust, v.active_modal) = (None, None);
        v.coordinator.show_toast("已跳过初始化脚本，保留空副本");
    });
    let run = u
        .cta("wt-trust-run", "信任并执行", p.accent, p.on_solid(p.accent))
        .on_click(on_click_cx(m.cx, |v, cx| {
            if let Some(t) = v.pending_worktree_trust.take() {
                v.trust_and_run_worktree_config_async(t.worktree_id, t.manifest, cx);
            }
            v.active_modal = None;
        }));
    let warn = u.c(
        "这些命令将在受管 Worktree 目录中以当前用户权限运行；如不确定仓库来源，请选择跳过。文件任何单字节变动都会要求重新确认。",
        12.0,
        p.warning,
    );
    let act = u.row(8.0).justify_end().children([skip, run]);
    m.card("wt-trust-modal-card", 540.0, p.warning).children([
        u.b("检测到 Worktree 初始化脚本（需 SHA-256 信任确认）", 15.0),
        warn,
        m.note(info, 11.0),
        cmds,
        act,
    ])
}

pub fn render_worktree_status_banner(wt: &Wt, s: f32, p: &Pal, cx: &mut Cx<Ws>) -> impl Ie {
    use WorktreeLifecycleState as St;
    let (u, cx) = (Ui::new(s, p), &*cx);
    let (st_lbl, st_col) = match &wt.state {
        St::Active => ("隔离开发中", p.cyan),
        St::Syncing => ("同步变基中...", p.warning),
        St::SyncVerified { .. } => ("已同步验证", p.ready),
        St::Merged { .. } => ("已本地合入", p.ready),
        St::Retained => ("已暂留目录", p.text_muted),
        St::PendingCleanup { attempts: a, .. } => (pick(*a > 0, "待清理重试", "待清理"), p.warning),
    };
    let bdg = u
        .tag(format!("🌿 Worktree · {st_lbl}"), st_col, 0.22)
        .font_weight(FontWeight::SEMIBOLD);
    let br = u
        .t(format!("{} ← {}", wt.branch_name, wt.base_branch), 11.5)
        .truncate();
    let cnt = u.m(
        format!("{} 个会话共享", wt.member_session_ids.len().max(1)),
        10.5,
    );
    let left = u.row(8.0).min_w(u.px(0.0)).children([bdg, br, cnt]);
    let fgs = [p.text_secondary, p.text_primary, p.text_primary, p.danger];
    let right = u
        .row(6.0)
        .children(BANNER_BTNS.iter().enumerate().map(|(i, &(bid, txt))| {
            let (id, br, fg) = (wt.worktree_id.clone(), wt.branch_name.clone(), fgs[i]);
            let el = if i == 2 {
                btn_tint(bid, txt, 11.0, fg, p.ready, 0.22, 0.5, s)
            } else {
                let d = u
                    .c(txt, 11.0, fg)
                    .id(bid)
                    .pad(8.0 * s, 3.0 * s)
                    .cursor_pointer();
                if i == 3 {
                    d.rounded(u.px(6.0)).bg(u.a(p.danger, 0.18))
                } else {
                    d.surface_a(u.a(p.card_bg, 0.85), u.a(p.border_subtle, 0.8), 6.0 * s)
                        .hover(|s| s.bg(rgb(p.row_hover_bg)))
                }
            };
            el.on_click(on_click_cx(cx, move |v, cx| {
                run_banner(i as u8, &id, &br, v, cx)
            }))
        }));
    u.between()
        .w_full()
        .pad(14.0 * s, 6.0 * s)
        .bg(u.a(p.cyan, 0.11))
        .border_b_1()
        .border_color(u.a(p.cyan, 0.35))
        .gap(u.px(10.0))
        .children([left, right])
}

pub fn render_worktree_close_modal(w: &Close, s: f32, p: &Pal, cx: &mut Cx<Ws>) -> impl Ie {
    let m = ModalCtx {
        ui: Ui::new(s, p),
        cx,
    };
    let cfm = w.confirm_abandon;
    let bsub: Hsla = rgb(p.border_subtle).into();
    let u = m.ui;
    let it = CLOSE_OPTS.iter().enumerate().map(|(i, &(oid, ti, d))| {
        let ti = pick(
            i == 2 && cfm,
            "3. 再次点击确认：彻底丢弃未合并改动并删除副本！",
            ti,
        );
        let (fg, bg, bd): (u32, Hsla, Hsla) = match i {
            0 => (p.ready, u.a(p.ready, 0.16), u.a(p.ready, 0.45)),
            1 => (p.text_primary, u.a(p.card_bg, 0.85), bsub),
            _ => (p.danger, u.a(p.danger, 0.14), u.a(p.danger, 0.5)),
        };
        let (id, sid) = (w.worktree_id.clone(), w.session_id.clone());
        opt_card(oid, ti, d, fg, bg, bd, s, p).on_click(on_click_cx(m.cx, move |v, cx| {
            run_close_opt(i, &id, &sid, cfm, v, cx)
        }))
    });
    let cancel = m.btn("wt-close-cancel", "取消", |v| {
        (v.pending_worktree_close, v.active_modal) = (None, None)
    });
    let sub = format!(
        "分支 {} 的隔离目录仍存在。请选择如何处置该受管副本：",
        w.branch_name
    );
    m.card("wt-close-modal-card", 500.0, p.border_active)
        .children([
            u.b("关闭受管 Worktree 的最后一个会话", 15.0),
            u.sec(sub, 12.0),
            u.col(8.0).children(it),
            u.row(0.0).justify_end().child(cancel),
        ])
}

pub fn render_worktree_merge_modal(w: &Merge, s: f32, p: &Pal, cx: &mut Cx<Ws>) -> impl Ie {
    let m = ModalCtx {
        ui: Ui::new(s, p),
        cx,
    };
    let (u, plan) = (m.ui, &w.plan);
    let bl = &plan.blockers;
    let has_main = bl.iter().any(|b| matches!(b, Blk::MainRepoDirty { .. }));
    let (no_ahead, stash) = (plan.ahead_commits == 0, w.auto_stash_main);
    let reason = merge_disable_reason(w, has_main);
    let can = reason.is_none();

    let stash_row = has_main.then(|| {
        let bg = pick(stash, u.a(p.ready, 0.18), u.a(p.card_bg, 0.9));
        let bd = pick(stash, u.a(p.ready, 0.65), u.a(p.border_subtle, 0.85));
        let cb = on_click(m.cx, |v| {
            if let Some(c) = &mut v.pending_worktree_merge {
                c.auto_stash_main = !c.auto_stash_main;
            }
        });
        let fg = pick(stash, p.ready, p.accent);
        let chk = u.sb(pick(stash, "☑", "☐"), 11.5, fg);
        let txt = "自动暂存主仓未提交改动，并在合入完成后自动恢复（git stash -u / pop）";
        let d = u.row(7.0).id("wt-merge-toggle-autostash").mt(u.px(2.0));
        let d = d.pad(9.0 * s, 6.0 * s).surface_a(bg, bd, 6.5 * s);
        let d = d.cursor_pointer().on_click(cb);
        d.children([chk, u.t(txt, 11.5)])
    });
    let blockers = (!bl.is_empty() || no_ahead).then(|| {
        let b = u.col(6.0).p(u.px(10.0));
        let b = b.tint(p.warning, 0.12, 0.45, 8.0 * s);
        let b = b.child(u.sb("合入前安全检查提示：", 11.5, p.warning));
        let it = bl.iter().map(|x| u.t(blocker_text(x, stash), 11.5));
        let em = "• 当前 Worktree 相对目标分支领先 0 个提交，暂无可合入的新提交";
        let b = b.children(it).when(no_ahead, |c| c.child(u.t(em, 11.5)));
        b.children(stash_row)
    });
    let md_it = MERGE_MODES.iter().map(|&(md, txt)| {
        let id = format!("wt-merge-mode-{md:?}");
        u.pill_on(id, txt, w.selected_mode == md, m.cx, move |v| {
            if let Some(c) = &mut v.pending_worktree_merge {
                c.selected_mode = md;
            }
        })
    });
    let modes = u.row(8.0).children(md_it);
    let fl_spec = [
        ("wt-merge-rebase-first", "↻ 先同步变基", p.accent, true),
        ("wt-merge-recheck", "↻ 重新检查", p.text_secondary, false),
    ];
    let fl_it = fl_spec.into_iter().map(|(bid, txt, fg, reb)| {
        let id = w.worktree_id.clone();
        let cb = on_click_cx(m.cx, move |v, cx| {
            if reb {
                v.sync_session_worktree_async(id.clone(), true, cx);
            } else {
                v.refresh_worktree_merge_modal(&id, cx);
            }
        });
        btn_flat(bid, txt, 11.5, fg, p.card_bg, s).on_click(cb)
    });
    let fl = u.row(6.0).children(fl_it);
    let cancel = m.btn("wt-merge-cancel", "取消", |v| {
        (v.pending_worktree_merge, v.active_modal) = (None, None)
    });
    let mbtns = [
        ("wt-merge-keep", "合入并暂留确认", false),
        ("wt-merge-cleanup", "合入并清理副本", true),
    ];
    let off = (
        u.a(p.card_bg, 0.55),
        u.a(p.border_subtle, 0.45),
        p.text_muted,
    );
    let m_it = mbtns.into_iter().map(|(bid, txt, clean)| {
        let (bg, bd, fg): (Hsla, Hsla, u32) = match (can, clean) {
            (false, _) => off,
            (true, true) => (rgb(p.ready).into(), rgb(p.ready).into(), p.on_solid(p.ready)),
            (true, false) => (u.a(p.accent, 0.2), u.a(p.accent, 0.55), p.accent),
        };
        let d = div().id(bid).pad(11.5 * s, 5.5 * s).txt(12.0 * s, fg);
        let d = d.surface_a(bg, bd, 7.0 * s);
        let d = d.when(clean, |d| d.font_weight(FontWeight::SEMIBOLD));
        let d = d.when(can, |d| d.cursor_pointer());
        let d = d.when(!can, |d| d.opacity(0.55));
        let cb = on_click_cx(m.cx, move |v, cx| match reason {
            Some(r) => v.coordinator.show_toast(r),
            None => v.execute_pending_worktree_merge(clean, cx),
        });
        d.on_click(cb).child(txt)
    });
    let right = u.row(8.0).child(cancel).children(m_it);
    let tag = u.tag("严格本地合入 · 绝不自动 push", p.ready, 0.16);
    let ttl = u.b("本地合入 Worktree 分支", 15.0);
    let hdr = u.between().children([ttl, tag]);
    let (bn, tn) = (&plan.branch_name, &plan.target_branch);
    let (ah, bh) = (plan.ahead_commits, plan.behind_commits);
    let sum = format!("{bn} → {tn}  （领先 {ah} 个提交，落后 {bh} 个提交）");
    let ftr = u.between().pt(u.px(4.0)).children([fl, right]);
    let card = m.card("wt-merge-modal-card", 580.0, p.border_active);
    let card = card.children([hdr, m.note(sum, 12.0)]).children(blockers);
    card.children([modes, ftr])
}
