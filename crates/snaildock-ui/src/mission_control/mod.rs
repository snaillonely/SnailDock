pub mod layout;
pub mod overview;
pub mod pane;
pub mod state;

use gpui::{
    canvas, div, prelude::*, px, rgb, AnyElement, Context, Div, Hsla, IntoElement, MouseButton,
    MouseDownEvent, SharedString, Stateful,
};
use snaildock_domain::{AgentKind, Language, MatrixLayoutMode, MatrixSplitRatios};
use snaildock_runtime::ProjectEntry;

use crate::icons::render_agent_mark;
use crate::theme::ThemePalette;
use crate::ui_kit::{ghost_btn, on_click, pick, Ui, UiExt};
use crate::workspace::{SnailDockWorkspaceView, LiveMatrixScopeResolution, MainRoute};
use layout::{reset_matrix_splitter, MATRIX_SPLITTER_THICKNESS_BASE, THREE_COL_MIN_WIDTH_PT};
use pane::{render_live_matrix_pane, MatrixDragGhost};
use state::{
    DraggedMatrixSession, MatrixLiveScope, MatrixSplitterAxis, MatrixSplitterDrag, MatrixViewMode,
};

pub use overview::compute_matrix_grid_for_screen;

type Ws = SnailDockWorkspaceView;
type El = AnyElement;
type Cx<'a, 'b> = &'a mut Context<'b, Ws>;
type Ax = MatrixSplitterAxis;
type L = MatrixLayoutMode;

pub(crate) fn ss(s: String) -> SharedString {
    s.into()
}

pub(crate) trait McDiv:
    Styled + ParentElement + InteractiveElement + FluentBuilder + Sized
{
    fn vbox(self) -> Self {
        self.flex_1().h_full().col(0.0).overflow_hidden()
    }
    fn stage_box(self) -> Self {
        self.fill().w_full().h_full().flex()
    }
    fn wrap_row(self, gap: f32) -> Self {
        self.w_full().flex().flex_row().flex_wrap().gap(px(gap))
    }
    fn term_box(self, bg: u32) -> Self {
        self.flex_1().w_full().bg(rgb(bg)).overflow_hidden()
    }
    fn ch2(self, a: impl IntoElement, b: impl IntoElement) -> Self {
        self.child(a).child(b)
    }
    fn ch3(self, a: impl IntoElement, b: impl IntoElement, c: impl IntoElement) -> Self {
        self.child(a).child(b).child(c)
    }
    fn opt(self, o: Option<impl IntoElement>) -> Self {
        self.when_some(o, |e, x| e.child(x))
    }
    fn topbar(self, u: Ui<'_>, px_v: f32, py_v: f32, top: bool) -> Self {
        let d = self.w_full().pad(px_v * u.s, py_v * u.s);
        let d = d.bg(u.a(u.pal.topbar_bg, 0.92));
        let d = d.border_color(rgb(u.pal.border_subtle));
        if top {
            d.border_t_1()
        } else {
            d.border_b_1()
        }
    }
    fn card_bar(self, u: Ui<'_>, py_v: f32, top: bool) -> Self {
        let bd = u.a(u.pal.border_subtle, pick(top, 0.55, 0.6));
        let d = self.w_full().pad(12.5 * u.s, py_v * u.s);
        let d = d.bg(rgb(u.pal.card_bg)).gap(u.px(8.0)).border_color(bd);
        if top {
            d.border_t_1()
        } else {
            d.border_b_1()
        }
    }
    fn click_card(self, bg: Hsla, bd: Hsla, r: f32, h_bd: u32) -> Self {
        let d = self.surface_a(bg, bd, r).cursor_pointer();
        d.hover(move |st| st.border_color(rgb(h_bd)))
    }
    fn click_row(self, u: Ui<'_>, pad: (f32, f32), bg: Hsla, bd_a: f32, r: f32) -> Self {
        let hv = u.pal.row_hover_bg;
        let d = self.pad(pad.0 * u.s, pad.1 * u.s);
        let d = d.surface_a(bg, u.a(u.pal.border_subtle, bd_a), r * u.s);
        d.cursor_pointer().hover(move |st| st.bg(rgb(hv)))
    }
}
impl<T: Styled + ParentElement + InteractiveElement + FluentBuilder + Sized> McDiv for T {}

pub(crate) fn project_display_name(projects: &[ProjectEntry], path: &str) -> String {
    if let Some(p) = projects.iter().find(|p| p.path == path) {
        return p.name.clone();
    }
    let f = std::path::Path::new(path).file_name();
    f.map_or_else(|| path.into(), |n| n.to_string_lossy().into_owned())
}

pub(crate) fn accent_mono_pill(u: Ui<'_>, text: String, compact: bool) -> Div {
    let c = if compact {
        [5.5, 1.0, 9.5, 120.0, 0.12, 0.24, 4.0]
    } else {
        [7.5, 2.0, 10.0, 160.0, 0.13, 0.28, 5.5]
    };
    let d = u.mono(text, c[2], u.pal.accent).flex_shrink_0();
    let d = d.pad(c[0] * u.s, c[1] * u.s);
    let d = d.tint(u.pal.accent, c[4], c[5], c[6] * u.s);
    d.max_w(u.px(c[3])).truncate()
}

pub(crate) fn drag_sess(
    el: Stateful<Div>,
    session_id: String,
    title: String,
    p: &ThemePalette,
) -> Stateful<Div> {
    let (bg, border, fg) = (p.card_bg, p.accent, p.text_primary);
    let d = DraggedMatrixSession { session_id, title };
    el.on_drag(d, move |d, _, _, cx| {
        cx.new(|_| MatrixDragGhost {
            title: d.title.clone(),
            bg,
            border,
            fg,
        })
    })
}

pub fn render_mission_control(
    view: &SnailDockWorkspaceView,
    p: &ThemePalette,
    cx: &mut Context<SnailDockWorkspaceView>,
) -> impl IntoElement {
    let (c, ms) = (&view.coordinator, &view.matrix_state);
    let s = c.settings.ui_scale.max(0.75);
    let u = Ui::new(s, p);
    let is_en = c.settings.language == Language::En;
    let bi = |e, z| pick(is_en, e, z);

    if ms.view_mode == MatrixViewMode::AllOverview {
        let bar = render_mode_switcher_bar(view, None, u, cx);
        let ov = overview::render_mission_control(view, p, cx);
        return div().vbox().ch2(bar, ov).into_any_element();
    }

    let sc = view.resolve_live_matrix_scope();
    let all_vis = c.visible_sessions();
    let all_n = all_vis.len();
    let pp = &sc.project_path;
    let proj_n = all_vis.iter().filter(|x| &x.project_path == pp).count();
    let mut tmp = ms.clone();
    let aid = c.active_session_id.as_deref();
    let max_p = sc.resolved.max_visible_panes;
    let (v_ids, o_ids) = tmp.resolve_slots_for_project(&sc.scope_key, &sc.scoped_ids, aid, max_p);
    let p_pos = aid.and_then(|a| v_ids.iter().position(|x| x == a));
    let aslot = p_pos.unwrap_or(tmp.active_slot);
    let by_id = |id: &String| all_vis.iter().find(|x| &x.id == id).copied();
    let visible: Vec<_> = v_ids.iter().filter_map(by_id).collect();
    let overflow: Vec<_> = o_ids.iter().filter_map(by_id).collect();
    let n = visible.len();

    let raw_r = c.settings.project_matrix_splits.get(&sc.scope_key);
    let ratios = raw_r.copied().unwrap_or_default().sanitized();
    let show_b = ms.live_scope == MatrixLiveScope::AllSessions;
    let mut panes_v = Vec::with_capacity(n);
    for (i, se) in visible.iter().enumerate() {
        let b = show_b.then(|| project_display_name(&c.projects, &se.project_path));
        let el = render_live_matrix_pane(view, se, &sc.scope_key, b, i, i == aslot, s, p, cx);
        panes_v.push(el.into_any_element());
    }
    let mut panes = panes_v.into_iter();
    let mut pop = || panes.next().unwrap_or_else(|| div().into_any_element());

    let da = view.dragging_matrix_splitter.as_ref();
    let drag_axis = da.filter(|d| d.scope_key == sc.scope_key).map(|d| d.axis);
    let sp = MATRIX_SPLITTER_THICKNESS_BASE * s;
    let env = SplitEnv(u, &sc.scope_key, sp, n, ratios, drag_axis);

    let stage_content = if n == 0 {
        let proj = sc.project_path.clone();
        let msg = bi("No active sessions in this project", "当前项目暂无活跃会话");
        let new_l = bi("+ New Session", "+ 新建会话");
        let act = move |t: &mut Ws| {
            let _ = t.coordinator.spawn_session(&proj, AgentKind::Shell, None);
        };
        let id = "matrix-empty-new-sess";
        let cta = u.cta_on(id, new_l, p.accent, p.on_solid(p.accent), cx, act);
        let box_el = u.col(12.0).flex_1().w_full().centered();
        let hdr = u.sb(msg, 15.0, p.text_primary);
        box_el.ch2(hdr, cta).into_any_element()
    } else if n == 1 {
        div().stage_box().child(pop()).into_any_element()
    } else {
        match sc.resolved.effective_mode {
            L::SplitHorizontal => env.split(Ax::SplitHorizontal, pop(), pop(), cx),
            L::ThreeColumns if n <= 2 => env.split(Ax::ThreeColFirst, pop(), pop(), cx),
            L::ThreeColumns => env.split3(pop(), pop(), pop(), cx),
            L::SplitVertical => env.split(Ax::SplitVertical, pop(), pop(), cx),
            L::MainLeftTwoRight if n >= 3 => {
                let (l, r) = (pop(), env.split(Ax::MainLeftRightRow, pop(), pop(), cx));
                env.split(Ax::MainLeftCol, l, r, cx)
            }
            L::MainLeftTwoRight => env.split(Ax::MainLeftCol, pop(), pop(), cx),
            L::Grid2x2 | L::Auto if n <= 2 => env.split(Ax::GridTopCol, pop(), pop(), cx),
            L::Grid2x2 | L::Auto => {
                let t = env.split(Ax::GridTopCol, pop(), pop(), cx);
                let b = if n >= 4 {
                    env.split(Ax::GridBottomCol, pop(), pop(), cx)
                } else {
                    div().stage_box().child(pop()).into_any_element()
                };
                env.split(Ax::GridRow, t, b, cx)
            }
        }
    };

    let ent = cx.entity().clone();
    let trk = canvas(
        move |b, _, cx| {
            if f32::from(b.size.width) > 40.0 && f32::from(b.size.height) > 40.0 {
                ent.update(cx, |t, _| t.matrix_stage_bounds = b);
            }
        },
        |_, _, _, _| {},
    );
    let tracker = trk.absolute().inset_0().size_full();

    let cx_r: &Context<Ws> = cx;
    let degraded_bar = sc.resolved.degraded.then(|| {
        let mp = sc.resolved.max_visible_panes;
        let msg = if is_en {
            format!("Narrow window: temporarily showing {mp} panes for readability (recovers automatically when widened)")
        } else {
            format!("窗口较窄，已临时显示 {mp} 格以保证可读性（拉宽自动恢复）")
        };
        let d = div().w_full().pad(14.0 * s, 4.5 * s).border_b_1();
        let d = d.bg(u.a(p.warning, 0.14)).border_color(u.a(p.warning, 0.3));
        d.txt(11.0 * s, p.warning).child(msg)
    });
    let overflow_bar = (!overflow.is_empty()).then(|| {
        let proj_ov = sc.scope_key.clone();
        let more = format!("{} ({})", bi("More", "其余会话"), overflow.len());
        let chips = overflow.into_iter().enumerate().map(|(i, sess)| {
            let (sid, pc) = (sess.id.clone(), proj_ov.clone());
            let (title, dorm) = (sess.display_title(), sess.is_dormant());
            let lbl = pick(dorm, format!("○ {title}"), title.clone());
            let click = on_click(cx_r, move |t| {
                let slot = t.matrix_state.active_slot;
                t.matrix_state.assign_session_to_slot(&pc, slot, &sid);
                t.coordinator.select_session(&sid);
            });
            let r = u.row(5.0).id(ss(format!("matrix-overflow-{i}")));
            let r = r.click_row(u, (8.0, 3.0), rgb(p.card_bg).into(), 0.7, 6.0);
            let mark = render_agent_mark(sess.effective_agent_kind(), 11.5 * s, p);
            let txt = u.c(lbl, 11.0, pick(dorm, p.text_muted, p.text_primary));
            drag_sess(r.on_click(click).ch2(mark, txt), sess.id.clone(), title, p)
        });
        let bar = u.row(6.0).topbar(u, 12.0, 6.0, true).overflow_hidden();
        bar.child(u.m(more, 10.5).whitespace_nowrap())
            .children(chips)
    });

    let inner = div().relative().fill().w_full().col(0.0);
    let stage = div().fill().w_full().p(u.px(10.0)).col(0.0);
    let stage = stage.child(inner.ch2(tracker, stage_content));
    let top_bar = render_mode_switcher_bar(view, Some((&sc, all_n, proj_n)), u, cx_r);
    let root = div().id("project-live-matrix-root").vbox().child(top_bar);
    let root = root.opt(degraded_bar).child(stage);
    root.opt(overflow_bar).into_any_element()
}

struct SplitEnv<'a>(Ui<'a>, &'a str, f32, usize, MatrixSplitRatios, Option<Ax>);

impl<'a> SplitEnv<'a> {
    fn meta(&self, axis: Ax) -> (&'static str, bool, f32) {
        use MatrixSplitterAxis::*;
        let (r, mlr) = (self.4, self.4.main_left_right_row);
        match axis {
            SplitHorizontal => ("matrix-split-h", true, r.split_h),
            SplitVertical => ("matrix-split-v", false, r.split_v),
            MainLeftCol => ("matrix-split-mainleft-col", true, r.main_left_col),
            MainLeftRightRow => ("matrix-split-mainleft-rightrow", false, mlr),
            ThreeColFirst => ("matrix-split-3col-1", true, r.split_h),
            ThreeColSecond => ("matrix-split-3col-2", true, r.three_col_second),
            GridRow => ("matrix-split-grid-row", false, r.grid_row),
            GridTopCol => ("matrix-split-grid-topcol", true, r.grid_top_col),
            GridBottomCol => ("matrix-split-grid-botcol", true, r.grid_bottom_col),
        }
    }
    fn split(&self, axis: Ax, a: El, b: El, cx: Cx<'_, '_>) -> El {
        let (_, v, r) = self.meta(axis);
        let d = div().stage_box();
        let d = if v { d.flex_row() } else { d.flex_col() };
        let (s1, s2) = (slot(!v, r, a), slot(!v, 1.0 - r, b));
        d.ch3(s1, self.bar(axis, cx), s2).into_any_element()
    }
    fn split3(&self, a: El, b: El, c: El, cx: Cx<'_, '_>) -> El {
        let (w0, s2) = (self.4.three_col_first, self.4.three_col_second);
        let m = MatrixSplitRatios::MIN_RATIO;
        let b1 = self.bar(Ax::ThreeColFirst, cx);
        let b2 = self.bar(Ax::ThreeColSecond, cx);
        let c1 = slot(false, (s2 - w0).max(m), b);
        let c2 = slot(false, (1.0 - s2).max(m), c);
        let d = div().stage_box().flex_row().ch2(slot(false, w0, a), b1);
        d.ch3(c1, b2, c2).into_any_element()
    }
    fn bar(&self, axis: Ax, cx: Cx<'_, '_>) -> Stateful<Div> {
        let (id, v, _) = self.meta(axis);
        let (u, p, drag, n) = (self.0, self.0.pal, self.5 == Some(axis), self.3);
        let (sk, (gw, gh)) = (self.1.to_string(), pick(drag, (3.0, 56.0), (2.0, 32.0)));
        let (w, h) = pick(v, (gw, gh), (gh, gw));
        let g_bg = pick(drag, u.a(p.accent, 0.95), u.a(p.border_subtle, 0.55));
        let grip = div().wh(w * u.s, h * u.s).rounded(u.px(2.0)).bg(g_bg);
        let base = div().id(id).flex_shrink_0().centered().rounded(u.px(4.0));
        let base = if v {
            base.w(px(self.2)).h_full().cursor_col_resize()
        } else {
            base.h(px(self.2)).w_full().cursor_row_resize()
        };
        let on_down = cx.listener(move |t, ev: &MouseDownEvent, _, cx| {
            cx.stop_propagation();
            if ev.click_count >= 2 {
                let splits = &mut t.coordinator.settings.project_matrix_splits;
                reset_matrix_splitter(splits.entry(sk.clone()).or_default(), axis, n);
                t.dragging_matrix_splitter = None;
                t.coordinator.save_settings();
            } else {
                t.dragging_matrix_splitter = Some(MatrixSplitterDrag {
                    scope_key: sk.clone(),
                    axis,
                    three_col_count: n,
                });
            }
            cx.notify();
        });
        let base = base.when(drag, |e| e.bg(u.a(p.accent, 0.16)));
        let base = base.hover(|s| s.bg(u.a(p.accent, 0.22)));
        base.on_mouse_down(MouseButton::Left, on_down).child(grip)
    }
}

fn slot(col: bool, weight: f32, el: El) -> Div {
    let mut d = if col { div().w_full() } else { div().h_full() };
    d = d.min_w(px(0.0)).min_h(px(0.0)).flex();
    let s = d.style();
    (s.flex_grow, s.flex_shrink, s.flex_basis) =
        (Some(weight.max(0.05)), Some(1.0), Some(px(0.0).into()));
    d.child(el)
}

fn render_mode_switcher_bar(
    view: &Ws,
    live: Option<(&LiveMatrixScopeResolution, usize, usize)>,
    u: Ui<'_>,
    cx: &Context<Ws>,
) -> impl IntoElement {
    use MatrixLiveScope as S;
    use MatrixViewMode as V;
    let p = u.pal;
    let bi = |e, z| pick(view.coordinator.settings.language == Language::En, e, z);
    let cur = view.matrix_state.view_mode;
    let t0 = bi("Project Live Matrix", "项目实时矩阵");
    let t1 = bi("All Sessions Overview", "全部会话总览");
    let tabs = [
        ("matrix-tab-live", V::ProjectLive, t0),
        ("matrix-tab-overview", V::AllOverview, t1),
    ];
    let center = live.map(|(sc, an, pn)| {
        let s0 = format!("{} ({an})", bi("All", "全部会话"));
        let s1 = format!("{} ({pn})", bi("Project", "当前项目"));
        let scopes = [
            ("matrix-scope-all", S::AllSessions, s0),
            ("matrix-scope-proj", S::CurrentProject, s1),
        ];
        let layouts = [
            (L::Auto, bi("Auto", "自动")),
            (L::SplitHorizontal, bi("Left/Right", "左右")),
            (L::SplitVertical, bi("Top/Bottom", "上下")),
            (L::MainLeftTwoRight, bi("1 + 2", "左主右二")),
            (L::ThreeColumns, bi("3 Cols", "三列")),
            (L::Grid2x2, "2×2"),
        ];
        let scope = view.matrix_state.live_scope;
        let seg = |id: SharedString, lbl: SharedString, on| {
            let b = u.seg(id, lbl, on).pad(8.0 * u.s, 3.0 * u.s);
            b.text_size(u.px(10.5))
        };
        let sc_b = scopes.into_iter().map(|(id, ls, lbl)| {
            let b = seg(id.into(), lbl.into(), scope == ls);
            b.on_click(on_click(cx, move |t| t.matrix_state.live_scope = ls))
        });
        let ly_b = layouts.into_iter().enumerate().map(|(i, (lm, lbl))| {
            let (on, sk) = (sc.requested_layout == lm, sc.scope_key.clone());
            let wide = lm == L::ThreeColumns && sc.container_w_pt < THREE_COL_MIN_WIDTH_PT;
            let click = on_click(cx, move |t| {
                let m = &mut t.coordinator.settings.project_matrix_layouts;
                m.insert(sk.clone(), lm);
                t.coordinator.save_settings();
            });
            let b = seg(format!("matrix-layout-pill-{i}").into(), lbl.into(), on);
            let b = b.when(wide && !on, |d| d.text_color(rgb(p.text_muted)));
            b.on_click(click)
        });
        let (r1, r2) = (u.row(3.0).children(sc_b), u.row(4.0).children(ly_b));
        u.row(10.0).ch3(r1, u.div_v(14.0), r2)
    });
    let tab_b = tabs.into_iter().map(|(id, mode, lbl)| {
        let b = u.seg(id, lbl, cur == mode);
        b.on_click(on_click(cx, move |t| t.matrix_state.view_mode = mode))
    });
    let ex = ghost_btn("matrix-exit-btn", bi("Exit Matrix", "退出矩阵"), u.s, p);
    let ex = ex.pad(10.0 * u.s, 3.5 * u.s).text_size(u.px(11.0));
    let ex = ex.on_click(on_click(cx, |t| t.route = MainRoute::Workspace));
    let bar = u.between().topbar(u, 14.0, 7.0, false).gap(u.px(10.0));
    bar.child(u.row(6.0).children(tab_b)).opt(center).child(ex)
}
