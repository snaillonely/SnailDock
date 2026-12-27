use std::cell::RefCell;
use std::collections::hash_map::DefaultHasher;
use std::collections::HashSet;
use std::hash::{Hash, Hasher};
use std::mem::discriminant;
use std::path::Path;
use std::rc::Rc;

use chrono::Local;
use gpui::{
    canvas, div, point, prelude::*, px, rgb, AnyElement, Bounds, ClickEvent, ClipboardItem,
    Context, Div, ExternalPaths, FontWeight as FW, Hsla, InteractiveElement, IntoElement,
    MouseButton, MouseDownEvent, MouseMoveEvent, ParentElement, PathBuilder, Pixels, SharedString,
    Stateful, StatefulInteractiveElement, Styled, Svg, Window,
};
use snaildock_adapters::DiscoveredNativeSession;
use snaildock_domain::{
    format_model_display_name as fmod, format_relative_time as frel, format_tokens_compact as ftok,
    AgentKind as AK, I18n, Language, OrchestrationStepState as Oss, SessionState as SS,
};
use snaildock_platform::reveal_in_finder;
use snaildock_runtime::{ManagedSession, ProjectEntry};

use crate::icons::{
    agent_brand_hex, project_accent_color_for_theme, render_agent_mark as mark, render_app_icon,
    ThemeIconSet,
};
use crate::statusline::{render_status_matrix_spinner as spinner, STATUS_SPINNER_RING_ORDER};
use crate::text_input::InputSurfaceId;
use crate::theme::{hex_with_alpha as ha, ThemePalette};
use crate::ui_kit::{on_click, on_click_cx, on_click_win, pick, Ui, UiExt};
use crate::workspace::{
    ActiveModal, DeckMode, SnailDockWorkspaceView, MainRoute as MR, RecentSidebarTab as RTab,
    SettingsTab,
};

type Ws = SnailDockWorkspaceView;
type Disc = DiscoveredNativeSession;
type RecentGroup = (String, String, bool, Vec<Disc>);
type Row = SessionRowSnapshot;
type SCb = fn(&mut Ws, &str, &mut Context<Ws>);
type SessMenuData = (String, String, String, AK, Option<String>, Option<String>);

const BRAND_SLOGAN: &str = "Dock Every AI. Own Your Shell.";
const WT_MENU_LBL: [&str; 2] = ["🌿 转入隔离 Worktree", "🌿 在此 Worktree 打开共享 Shell"];

fn render_sidebar_brand_header(
    scale: f32,
    pal: &ThemePalette,
    cx: &mut Context<Ws>,
) -> impl IntoElement {
    let icon = render_app_icon((34.0 * scale).round());
    let title = div()
        .text_size(px(22.0 * scale))
        .line_height(px(26.0 * scale))
        .font_weight(FW::BOLD)
        .text_color(rgb(pal.text_primary))
        .child("SnailDock");
    let lockup = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .gap(px(9.5 * scale))
        .child(icon)
        .child(title);
    let line = || {
        div()
            .w(px(12.0 * scale))
            .h(px(1.0))
            .bg(ha(pal.text_muted, 0.28))
    };
    let slogan = div()
        .id("sidebar-brand-slogan")
        .mt(px(3.5 * scale))
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .gap(px(6.5 * scale))
        .child(line())
        .child(
            div()
                .text_size(px(9.5 * scale))
                .text_color(ha(pal.text_secondary, 0.74))
                .child(BRAND_SLOGAN),
        )
        .child(line());
    let on_right = cx.listener(|this, _: &MouseDownEvent, _, cx| {
        cx.stop_propagation();
        this.show_app_menu_popover = !this.show_app_menu_popover;
        (this.show_telemetry_popover, this.show_system_popover) = (false, false);
        cx.notify();
    });
    div()
        .id("sidebar-brand-header")
        .w_full()
        .flex()
        .flex_col()
        .items_center()
        .flex_shrink_0()
        .pt(px(6.0 * scale))
        .pb(px(10.0 * scale))
        .border_b_1()
        .border_color(ha(pal.border_subtle, 0.55))
        .on_mouse_down(MouseButton::Right, on_right)
        .child(lockup)
        .child(slogan)
}

macro_rules! ic {
    ($n:literal) => {
        concat!("icons/ui/", $n, ".svg")
    };
}
macro_rules! sb {
    ($l:expr, $k:literal) => {
        I18n::global().get($l, concat!("sidebar.", $k))
    };
}
macro_rules! hm {
    ($h:expr; $($e:expr),+ $(,)?) => {{
        $($e.hash(&mut $h);)+
    }};
}

trait SbExt: Styled + Sized {
    fn f1(self) -> Self {
        self.flex_1().min_w(px(0.0))
    }
    fn fs0(self) -> Self {
        self.flex_shrink_0()
    }
    fn wfs(self) -> Self {
        self.w_full().min_w(px(0.0)).fs0()
    }
    fn nw(self) -> Self {
        self.whitespace_nowrap()
    }
    fn med(self) -> Self {
        self.font_weight(FW::MEDIUM)
    }
    fn clip(self) -> Self {
        self.overflow_hidden()
    }
    fn ellip(self) -> Self {
        self.min_w(px(0.0)).clip().nw().text_ellipsis()
    }
    fn f1_row(self, g: f32) -> Self {
        self.f1().row(g).clip()
    }
    fn prad(self, x: f32, y: f32, r: f32) -> Self {
        self.pad(x, y).rounded(px(r))
    }
    fn pbox(self, x: f32, y: f32, bg: Hsla, bd: Hsla, r: f32) -> Self {
        self.pad(x, y).surface_a(bg, bd, r)
    }
    fn sq(self, sz: f32, r: f32) -> Self {
        self.wh(sz, sz).rounded(px(r)).centered()
    }
    fn sbox(self, sz: f32, r: f32, bg: Hsla, bd: Hsla) -> Self {
        self.fs0().wh(sz, sz).surface_a(bg, bd, r).centered()
    }
    fn sb_shell(self, w: f32, p: &ThemePalette, a: f32) -> Self {
        let el = self.w(px(w)).h_full().flex().flex_col().justify_between();
        let el = el.bg(ha(p.sidebar_bg, 0.96)).border_r_1();
        el.border_color(ha(p.border_subtle, a))
    }
}
impl<T: Styled + Sized> SbExt for T {}
trait SbHv: InteractiveElement + Styled + Sized {
    fn hov(self, p: &ThemePalette) -> Self {
        self.cursor_pointer().hover(|s| s.bg(rgb(p.row_hover_bg)))
    }
    fn hov_if(self, c: bool, bg: Hsla) -> Self {
        self.cursor_pointer()
            .hover(move |s| if c { s.bg(bg) } else { s })
    }
}
impl<T: InteractiveElement + Styled + Sized> SbHv for T {}

fn idiv(s: String) -> Stateful<Div> {
    div().id(SharedString::from(s))
}
fn btw(g: f32) -> Div {
    div().w_full().row_between().gap(px(g))
}
fn ctx_pos(ev: &MouseDownEvent, max_x: f32) -> (f32, f32) {
    let x = f32::from(ev.position.x).min(max_x).max(8.0);
    (x, (f32::from(ev.position.y) - 38.0).max(16.0))
}
fn jump_focus(
    v: &mut Ws,
    win: &mut Window,
    ok: bool,
    prev: Option<String>,
    cx: &mut Context<Ws>,
) {
    if ok {
        v.can_jump_back_attention |= v.coordinator.active_session_id != prev;
        if v.route == MR::SplitWorkspace {
            v.sync_split_deck_root_to_active_session(cx);
            v.focus_split_pane(crate::split_workspace::SplitPaneFocus::Agent, Some(win), cx);
        } else {
            v.route = MR::Workspace;
            win.focus(&v.focus_handle);
        }
    }
}
fn open_rename_modal(v: &mut Ws, sid: &str, title: &str) {
    v.modal_primary_buf.set_text(title.to_string());
    v.modal_primary_buf.select_all();
    v.modal_target_session_id = Some(sid.to_string());
    v.active_modal = Some(ActiveModal::RenameSession);
    v.focus_input_surface(InputSurfaceId::ModalPrimary);
}
fn menu_slot(v: &mut Ws, proj: bool) -> &mut Option<(String, f32, f32)> {
    if proj {
        &mut v.sidebar_project_menu
    } else {
        &mut v.sidebar_session_menu
    }
}
fn run_wt_act(v: &mut Ws, wt: Option<&str>, pr: &str, k: AK, tt: &str, cx: &mut Context<Ws>) {
    let Some(wid) = wt else {
        return v.enter_worktree_for_project(pr, k, tt, cx);
    };
    let c = &mut v.coordinator;
    match c.spawn_session_in_worktree(wid, AK::Shell, None, None, true) {
        Ok(_) => {
            v.route = MR::Workspace;
            c.show_toast("✓ 已在当前 Worktree 中打开共享 Shell");
        }
        Err(e) => c.show_toast(e),
    }
}
pub(crate) fn shorten_home_path(raw: &str) -> String {
    let Some(home) = dirs::home_dir() else {
        return raw.into();
    };
    let hs = home.to_string_lossy();
    if raw == hs.as_ref() {
        return "~".into();
    }
    let rest = raw.strip_prefix(hs.as_ref()).filter(|r| r.starts_with('/'));
    rest.map_or_else(|| raw.into(), |r| format!("~{r}"))
}
fn short_name(path: &str) -> String {
    let f = Path::new(path).file_name();
    f.map_or_else(|| path.into(), |s| s.to_string_lossy().into_owned())
}
fn orch_step_label(state: Oss) -> &'static str {
    match state {
        Oss::Pending => "待派发",
        Oss::Running => "运行中",
        Oss::StandingBy => "待命",
        Oss::PrOpen => "PR 待审",
        Oss::ChangesRequested => "需修改",
        Oss::Merged => "已合入",
        Oss::Completed => "已完成",
        Oss::Failed => "失败",
        Oss::Disabled => "已禁用",
    }
}

#[derive(Clone)]
struct DraggedTask(String, String, String);
struct DragGhost(String, u32, u32, u32);
impl gpui::Render for DragGhost {
    fn render(&mut self, _w: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let el = div().pad(10.0, 5.0).surface(self.1, self.2, 7.0);
        el.txt(12.0, self.3).child(self.0.clone())
    }
}

#[derive(Clone)]
pub(crate) struct SessionRowSnapshot {
    id: String,
    project_path: String,
    parent_id: Option<String>,
    lineage_depth: usize,
    title: String,
    shell_path_title: String,
    agent_kind: AK,
    account_label: Option<String>,
    other_window_slot: Option<u64>,
    model: String,
    state: SS,
    rel_time: String,
    lineage_badge: Option<String>,
    listening_ports: Vec<u16>,
    manual_unread: bool,
    is_selected: bool,
}

/// Cached sidebar derived projections (`project_cards` lineage + `recent_groups`/`recent_tasks`, `P2-08`).
#[derive(Default)]
pub(crate) struct SidebarDerivedCache {
    pub projects_key: Option<u64>,
    pub project_cards: Rc<Vec<(ProjectEntry, Vec<SessionRowSnapshot>)>>,
    pub recent_key: Option<u64>,
    pub recent_groups: Rc<Vec<RecentGroup>>,
    pub recent_tasks: Rc<Vec<Disc>>,
}

#[derive(Clone, Copy)]
struct Sb<'a>(&'a Ws, Ui<'a>, &'a Context<'a, Ws>, f32, Language, i64);

impl<'a> Sb<'a> {
    fn ico(&self, path: &'static str, sz: f32, col: u32) -> Svg {
        self.1.icon(path, sz, col).fs0()
    }
    fn chev(&self, down: bool, sz: f32) -> Svg {
        let p = pick(down, ic!("chevron-down"), ic!("chevron-right"));
        self.ico(p, sz, self.1.pal.text_muted)
    }
    fn cpill(&self, n: usize, sz: f32, col: u32, a: f32) -> Div {
        let (u, s) = (self.1, self.1.s);
        let el = u.c(n.to_string(), sz, col).pad(5.5 * s, 0.5 * s);
        el.rounded_full().bg(u.a(u.pal.border_subtle, a))
    }
    fn mtag(&self, txt: String, sz: f32, col: u32, px_v: f32, r: f32, a: f32) -> Div {
        let u = self.1;
        let el = u.c(txt, sz, col).fs0().px(u.px(px_v));
        el.rounded(u.px(r)).bg(u.a(col, a))
    }
    fn on_s(&self, el: Stateful<Div>, s: &str, f: SCb) -> Stateful<Div> {
        let s = s.to_string();
        el.on_click(on_click_cx(self.2, move |v, cx| f(v, &s, cx)))
    }
    fn on_rclear<E: InteractiveElement>(&self, el: E, p: &str) -> E {
        let p = p.to_string();
        let cb = self.2.listener(move |v, _, _, cx| {
            cx.stop_propagation();
            v.clear_history_confirm_project = Some(p.clone());
            cx.notify();
        });
        el.on_mouse_down(MouseButton::Right, cb)
    }
    fn on_res(&self, el: Stateful<Div>, r: &str, d: &Disc) -> Stateful<Div> {
        let (r, d) = (r.to_string(), d.clone());
        let clk = on_click(self.2, move |v| {
            let t = Some(d.title.clone());
            let c = &mut v.coordinator;
            let _ = c.resume_native_session(&r, &d.native_session_id, d.agent_kind, t);
            v.route = MR::Workspace;
        });
        el.on_click(clk)
    }
    fn on_rctx<E: InteractiveElement>(&self, el: E, proj: bool, key: String, lim: f32) -> E {
        let mx = self.3 - lim * self.1.s;
        let cb = self.2.listener(move |v, ev: &MouseDownEvent, _, cx| {
            cx.stop_propagation();
            let (x, y) = ctx_pos(ev, mx);
            (v.sidebar_project_menu, v.sidebar_session_menu) = (None, None);
            *menu_slot(v, proj) = Some((key.clone(), x, y));
            cx.notify();
        });
        el.on_mouse_down(MouseButton::Right, cb)
    }
    fn ctx_row(
        &self,
        id: &'static str,
        lbl: &str,
        f: impl Fn(&mut Ws, &mut Window, &mut Context<Ws>) + 'static,
    ) -> AnyElement {
        let (u, s) = (self.1, self.1.s);
        let el = u.c(lbl.to_string(), 12.0, u.pal.text_primary).id(id);
        let el = el.prad(9.0 * s, 5.5 * s, 6.0 * s).hov(u.pal);
        el.on_click(on_click_win(self.2, f)).into_any_element()
    }
    fn open_menu(&self, proj: bool, xy: (f32, f32), items: Vec<AnyElement>) -> AnyElement {
        let ps = ("sidebar-proj-ctx-scrim", "sidebar-proj-ctx-menu", 172.0);
        let ss = ("sidebar-sess-ctx-scrim", "sidebar-sess-ctx-menu", 192.0);
        let (sid, cid, w) = pick(proj, ps, ss);
        let f = move |v: &mut Ws| *menu_slot(v, proj) = None;
        let el = self.1.ctx_menu(sid, cid, xy.0, xy.1, w, items, self.2, f);
        el.into_any_element()
    }
    fn rmeta(&self, ds: &Disc) -> String {
        if ds.updated_at_epoch > 0 {
            frel(ds.updated_at_epoch, self.5, self.4)
        } else {
            ftok(ds.total_tokens)
        }
    }
    fn radial_btn(&self, id: String, path: &str) -> Stateful<Div> {
        let (u, p, s) = (self.1, self.1.pal, self.1.s);
        let icons = ThemeIconSet::for_palette(p);
        let open = self.0.radial_launcher_project.as_deref() == Some(path);
        let bg = pick(
            open,
            u.a(icons.action_btn_active_bg.0, icons.action_btn_active_bg.1),
            u.a(icons.action_btn_bg.0, icons.action_btn_bg.1),
        );
        let bd = pick(
            open,
            u.a(
                icons.action_btn_active_border.0,
                icons.action_btn_active_border.1,
            ),
            u.a(icons.action_btn_border.0, icons.action_btn_border.1),
        );
        let pp = path.to_string();
        let clk = self.2.listener(move |v, ev: &ClickEvent, _, cx| {
            snaildock_platform::perform_haptic_feedback();
            let pos = match ev {
                ClickEvent::Mouse(m) => Some((m.up.position.x.into(), m.up.position.y.into())),
                _ => None,
            };
            v.toggle_radial_launcher(pp.clone(), pos);
            cx.notify();
        });
        let g = radial_glyph(
            pick(open, icons.action_btn_active_fg, icons.action_btn_fg),
            13.0 * s,
        );
        let (hv_hex, hv_a) = icons.action_btn_hover_bg;
        let el = idiv(id).sbox(21.0 * s, 5.5 * s, bg, bd).cursor_pointer();
        let el = el.hover(move |st| st.bg(u.a(hv_hex, hv_a)));
        el.on_click(clk).child(g)
    }

    fn nav_pills(&self, total: usize) -> Div {
        let (u, p, s, sp) = (self.1, self.1.pal, self.1.s, self.1.s.min(1.05));
        let pill = |id: &'static str, r: MR, px_v: f32| {
            let act = self.0.route == r;
            let bg = pick(act, u.a(p.accent, 0.22), u.a(p.card_bg, 0.88));
            let bd = pick(act, u.a(p.border_active, 1.0), u.a(p.border_subtle, 0.72));
            let el = div().id(id).f1().clip().hov(p);
            el.pbox(px_v, 6.5 * s, bg, bd, 8.0 * s)
        };
        let wide_m = format!("{total}  ·  ⌘⇧M");
        let meta = pick(self.3 >= 328.0, wide_m, total.to_string());
        let d_clk = on_click(self.2, |v| {
            let on = v.route == MR::Dashboard;
            if on {
                v.dashboard_search_focused = false;
                if v.active_input_surface == Some(crate::text_input::InputSurfaceId::DashboardSearch) {
                    v.active_input_surface = None;
                }
            } else {
                v.refresh_dashboard_cache();
            }
            v.route = pick(on, MR::Workspace, MR::Dashboard);
        });
        let d_ic = self.ico(ic!("grid-2x2"), 11.5, p.text_secondary);
        let d_lbl = u.t("Dashboard", 11.0).med().nw().text_ellipsis();
        let dash = pill("sidebar-nav-dashboard", MR::Dashboard, 7.0 * sp);
        let dash = dash.row(5.0 * sp).justify_center().on_click(d_clk);
        let dash = dash.child(d_ic).child(d_lbl);
        let m_ic = self.ico(ic!("layers"), 11.5, p.text_secondary);
        let m_l = div().row(4.5 * sp).min_w(px(0.0)).clip();
        let m_l = m_l.child(m_ic).child(u.t("Matrix", 11.0).med().nw());
        let m_clk = on_click(self.2, |v| {
            let on = v.route == MR::MissionControl;
            v.route = pick(on, MR::Workspace, MR::MissionControl);
        });
        let mat = pill("sidebar-nav-matrix", MR::MissionControl, 8.0 * sp);
        let mat = mat.row_between().gap(px(4.0)).on_click(m_clk);
        let mat = mat.child(m_l).child(u.m(meta, 9.5).fs0().nw());
        div().wfs().row(6.0 * s.min(1.1)).children([dash, mat])
    }

    fn projects_hdr(&self, pcnt: usize, scnt: usize) -> Div {
        let (u, p, s, l, narrow) = (self.1, self.1.pal, self.1.s, self.4, self.3 < 300.0);
        let icons = ThemeIconSet::for_palette(p);
        let lbl = pick(narrow, "+".into(), format!("+ {}", sb!(l, "newProject")));
        let btn = u
            .sb(lbl, 10.5, icons.new_project_fg)
            .id("sidebar-new-project-btn");
        let btn = btn.when(narrow, |d| d.wh(21.0 * s, 19.0 * s).centered());
        let btn = btn.when(!narrow, |d| d.pad(8.0 * s, 2.5 * s));
        let clk = on_click_cx(self.2, |v, cx| v.open_new_project_modal(cx));
        let btn = btn
            .tint(p.accent, pick(p.is_light(), 0.12, 0.14), pick(p.is_light(), 0.42, 0.36), 6.0 * s)
            .cursor_pointer();
        let new_btn = btn
            .hover(|st| st.bg(u.a(p.accent, pick(p.is_light(), 0.20, 0.26))))
            .on_click(clk);
        let ttl = u.sec(sb!(l, "currentProjects"), 11.0).med();
        let cp = self.cpill(pcnt, 10.0, p.text_secondary, 0.85);
        let left = u.row(5.5).children([ttl, cp]);
        let cnt = (!narrow).then(|| {
            let a = u.b(scnt.to_string(), 11.0);
            let b = u.m(sb!(l, "sessionUnitPlural"), 10.5);
            let r = div().flex().flex_row().items_baseline();
            r.gap(u.px(3.0)).children([a, b])
        });
        let right = u.row(7.0).children(cnt).child(new_btn);
        let hdr = u.between().wfs().pt(u.px(2.0)).px(px(2.0));
        hdr.children([left, right])
    }

    fn project_card(&self, proj: &ProjectEntry, sess: &[Row], fl: (bool, bool)) -> Div {
        let (active, deck) = fl;
        let (u, p, s, sc) = (self.1, self.1.pal, self.1.s, self.1.s.min(1.1));
        let icons = ThemeIconSet::for_palette(p);
        let (acc, n, w) = (
            project_accent_color_for_theme(&proj.name, p),
            sess.len(),
            self.3,
        );
        let p_drag = proj.path.clone();
        let drag_mv = self.2.listener(move |v, ev: &MouseMoveEvent, _, cx| {
            if !ev.dragging() {
                return;
            }
            match v.dragging_sidebar_project.clone() {
                None => v.dragging_sidebar_project = Some(p_drag.clone()),
                Some(d) if d != p_drag => {
                    v.coordinator.reorder_project(&d, &p_drag);
                    cx.notify();
                }
                _ => {}
            }
        });
        let br_el = proj.git_branch.as_ref().filter(|_| w >= 300.0).map(|br| {
            let el = u.row(2.5).fs0().prad(5.0 * s, 1.0 * s, 4.5 * s);
            let ic = u.icon(ic!("git-branch"), 9.0, icons.git_branch_fg);
            let el = el
                .bg(u.a(icons.git_branch_bg.0, icons.git_branch_bg.1))
                .child(ic);
            el.child(u.c(br.clone(), 9.5, icons.git_branch_fg))
        });
        let hid = format!("proj-hdr-{}", proj.path);
        let hdr_l = idiv(hid).f1_row(5.5 * sc).cursor_pointer();
        let hdr_l = hdr_l.on_mouse_move(drag_mv);
        let hdr_l = self.on_s(hdr_l, &proj.path, |v, p, _| {
            v.coordinator.toggle_collapse_project(p)
        });
        let ch = self.chev(!proj.collapsed, 10.0);
        let fo = self.ico(ic!("folder"), 13.0, acc);
        let pn = u.b(proj.name.clone(), 13.0).ellip();
        let hdr_l = hdr_l.children([ch, fo]).child(pn).children(br_el);

        let pin = proj.pinned;
        let pin_bg = pick(
            pin,
            u.a(icons.pin_active_bg.0, icons.pin_active_bg.1),
            u.a(icons.pin_idle_bg.0, icons.pin_idle_bg.1),
        );
        let pin_bd = pick(
            pin,
            u.a(icons.pin_active_border.0, icons.pin_active_border.1),
            u.a(icons.pin_idle_border.0, icons.pin_idle_border.1),
        );
        let pic = pick(pin, ic!("pin-fill"), ic!("pin"));
        let p_ic = u.icon(pic, 10.5, pick(pin, icons.pin_active_fg, icons.pin_idle_fg));
        let pid = format!("proj-pin-{}", proj.path);
        let pb = idiv(pid).sbox(21.0 * s, 5.5 * s, pin_bg, pin_bd);
        let pb = pb.hov_if(!pin, rgb(p.row_hover_bg).into());
        let pin_btn = self.on_s(pb, &proj.path, |v, p, _| {
            v.coordinator.toggle_pin_project(p)
        });
        let pin_btn = pin_btn.child(p_ic);

        let ac = u.a(acc, pick(active, 0.95, 0.72));
        let b = div().absolute().left(px(3.5 * sc)).top(u.px(8.0));
        let bar_acc = b.bottom(u.px(8.0)).w(px(3.0)).rounded_full().bg(ac);
        let cnt = (proj.collapsed && n > 0).then(|| self.cpill(n, 9.5, p.text_secondary, 0.85));
        let plus = self.radial_btn(format!("proj-plus-{}", proj.path), &proj.path);
        let hdr_r = div().fs0().row(4.0 * sc).children(cnt);
        let hdr_r = hdr_r.children([plus, pin_btn]);
        let hbg = u.a(p.topbar_bg, pick(active, 0.28, 0.16));
        let hdr = btw(4.0).relative().pl(px(11.5 * sc)).pr(px(7.0 * sc));
        let hdr = hdr.py(u.px(7.5)).bg(hbg);
        let hdr = hdr.child(bar_acc).child(hdr_l).child(hdr_r);

        let files_row = (!proj.collapsed).then(|| {
            let bd = pick(deck, u.a(p.border_active, 0.72), u.a(p.border_subtle, 0.45));
            let bg = pick(deck, u.a(p.row_active_bg, 0.96), u.a(p.topbar_bg, 0.22));
            let ci = pick(deck, p.accent, p.text_secondary);
            let ct = pick(deck, p.text_primary, p.text_secondary);
            let f_ic = u.icon(ic!("review-deck"), 12.0, ci);
            let ft = u.c(sb!(self.4, "files"), 11.5, ct);
            let fl = div().row(6.0 * sc).child(f_ic).child(ft);
            let kbd = (w >= 312.0).then(|| {
                let (kb, kd) = (u.a(p.card_bg, 0.85), u.a(p.border_subtle, 0.85));
                u.m("⌘ O", 9.5).pbox(5.5 * s, 1.0 * s, kb, kd, 4.5 * s)
            });
            let fid = format!("proj-deck-pin-{}", proj.path);
            let el = idiv(fid).w_full().row_between();
            let el = el.pl(px(11.0 * sc)).pr(px(8.0 * sc)).py(u.px(5.5));
            let el = el.border_t_1().border_b_1().border_color(bd).bg(bg);
            let el = el.hov_if(!deck, rgb(p.row_hover_bg).into());
            let el = self.on_s(el, &proj.path, |v, pp, cx| {
                v.toggle_project_deck(Some(pp.into()), Some(DeckMode::Files), cx)
            });
            el.child(fl).children(kbd)
        });
        let sess_box = (!proj.collapsed && n > 0).then(|| {
            let it = sess.iter().enumerate();
            let rows = it.map(|(i, r)| self.piped_session_row(r.clone(), i + 1 == n));
            u.col(0.0).w_full().pad(4.5 * sc, 4.0 * s).children(rows)
        });
        let sh = sidebar_project_card_shell(s, active, p);
        let card = self.on_rctx(sh, true, proj.path.clone(), 150.0);
        card.child(hdr).children(files_row).children(sess_box)
    }

    fn recent_section(&self, groups: &[RecentGroup], tasks: &[Disc]) -> Div {
        let (u, p, s, l) = (self.1, self.1.pal, self.1.s, self.4);
        let tab = self.0.recent_sidebar_tab;
        let is_p = tab == RTab::Projects;
        let tbtn = |id: &'static str, lbl: &str, cnt: usize, target: RTab| {
            let act = tab == target;
            let fg = pick(act, p.text_primary, p.text_muted);
            let bg = pick(act, u.a(p.row_active_bg, 0.92), gpui::transparent_black());
            let bd = pick(act, u.a(p.border_subtle, 0.95), gpui::transparent_black());
            let clk = on_click(self.2, move |v| {
                v.recent_sidebar_tab = target;
                v.refresh_recent_sessions_cache();
            });
            let el = u.row(5.0).id(id).pbox(7.5 * s, 3.0 * s, bg, bd, 6.0 * s);
            let lb = u.c(lbl.to_string(), 11.0, fg).med();
            let cp = self.cpill(cnt, 9.5, fg, pick(act, 0.92, 0.62));
            let el = el.hov_if(!act, u.a(p.row_hover_bg, 0.65));
            el.on_click(clk).children([lb, cp])
        };
        let (lp, lt) = (sb!(l, "recentTabProjects"), sb!(l, "recentTabTasks"));
        let id0 = "sidebar-recent-tab-projects";
        let t0 = tbtn(id0, lp, groups.len(), RTab::Projects);
        let t1 = tbtn("sidebar-recent-tab-tasks", lt, tasks.len(), RTab::Tasks);
        let (bg, bd) = (u.a(p.card_bg, 0.80), u.a(p.border_subtle, 0.72));
        let bar = u.row(2.0).p(u.px(2.0)).surface_a(bg, bd, 8.0 * s);
        let bar = bar.children([t0, t1]);
        let (ep, et) = (sb!(l, "recentEmptyProjects"), sb!(l, "recentEmptyTasks"));
        let (ec, ek) = pick(is_p, (groups.is_empty(), ep), (tasks.is_empty(), et));
        let empty = ec.then(|| u.m(ek, 11.0).p(u.px(8.0)));
        let hdr = div().wfs().row(0.0).child(bar);
        let sh = sidebar_recent_section_shell(s).child(hdr).children(empty);
        if is_p {
            sh.children(groups.iter().map(|g| self.recent_proj_group(g)))
        } else {
            sh.children(tasks.iter().map(|ds| self.recent_task_card(ds)))
        }
    }

    fn recent_proj_group(&self, g: &RecentGroup) -> Div {
        let (rp, short, exp, disc) = g;
        let (u, p, s, sc) = (self.1, self.1.pal, self.1.s, self.1.s.min(1.1));
        let (r, has_h) = (rp.clone(), !disc.is_empty());
        let lclk = on_click(self.2, move |v| {
            if has_h {
                if !v.expanded_recent_projects.remove(&r) {
                    v.expanded_recent_projects.insert(r.clone());
                }
            } else {
                let k = v.default_preferred_ai_agent();
                let _ = v.coordinator.spawn_session(&r, k, None);
                v.route = MR::Workspace;
            }
        });
        let left = idiv(format!("recent-{rp}")).f1_row(6.0 * sc);
        let left = left.cursor_pointer().on_click(lclk);
        let ch = self.chev(*exp, 9.5);
        let fo = self.ico(ic!("folder"), 12.5, p.text_muted);
        let left = left
            .children([ch, fo])
            .child(u.sec(short.clone(), 11.5).ellip());
        let plus = self.radial_btn(format!("recent-plus-{rp}"), rp);
        let row = btw(6.0).prad(8.0 * sc, 5.0 * s, 7.0 * s);
        let row = self.on_rclear(row.hover(|st| st.bg(rgb(p.row_hover_bg))), rp);
        let row = row.children([left, plus]);
        let sub = (*exp && has_h).then(|| {
            let items = disc.iter().map(|ds| {
                let (ak, nid) = (ds.agent_kind.id(), &ds.native_session_id);
                let body = u.row(6.0).f1().clip().child(mark(ds.agent_kind, 12.5 * s, p));
                let body = body.child(u.sec(ds.title.clone(), 11.0).ellip());
                let hid = format!("recent-hist-{ak}-{nid}");
                let el = idiv(hid).w_full().row_between().gap(px(6.0));
                let el = el.prad(6.5 * s, 4.5 * s, 6.0 * s).hov(p);
                let el = self.on_res(el, rp, ds);
                el.children([body, u.m(self.rmeta(ds), 9.5).fs0()])
            });
            let bx = u.col(2.0).pl(px(20.0 * sc)).pr(px(4.0));
            bx.pb(u.px(4.0)).children(items)
        });
        u.col(0.0).wfs().child(row).children(sub)
    }

    fn recent_task_card(&self, ds: &Disc) -> Stateful<Div> {
        let (u, p, s, sc) = (self.1, self.1.pal, self.1.s, self.1.s.min(1.1));
        let (pshort, model) = (short_name(&ds.project_path), fmod(&ds.model, None));
        let ttl = u.t(ds.title.clone(), 11.5).med().f1().ellip();
        let top = btw(6.0).children([ttl, u.m(self.rmeta(ds), 9.5).fs0()]);
        let mod_els = (!model.is_empty())
            .then(|| [u.m("·", 9.5).fs0(), u.c(model, 10.0, p.accent).f1().ellip()]);
        let f_ic = self.ico(
            ic!("folder"),
            9.5,
            project_accent_color_for_theme(&pshort, p),
        );
        let sub = u.row(4.5).w_full().clip().child(f_ic);
        let sub = sub.child(u.m(pshort, 10.0).fs0().nw());
        let sub = sub.children(mod_els.into_iter().flatten());
        let (bg, bd) = (u.a(p.card_bg, 0.95), u.a(p.border_subtle, 0.72));
        let ibox = div().sbox(24.0 * s, 6.5 * s, bg, bd);
        let ibox = ibox.child(mark(ds.agent_kind, 13.5 * s, p));
        let (ak, nid) = (ds.agent_kind.id(), &ds.native_session_id);
        let el = idiv(format!("recent-task-{ak}-{nid}")).wfs();
        let el = el.prad(7.0 * sc, 5.5 * s, 7.5 * s).row(8.0 * sc).hov(p);
        let el = self.on_rclear(el, &ds.project_path);
        let col = u.col(2.0).f1().children([top, sub]);
        self.on_res(el, &ds.project_path, ds).children([ibox, col])
    }

    fn attention_island(&self, waiting: usize) -> Div {
        let (u, p, s) = (self.1, self.1.pal, self.1.s);
        let txt = I18n::global().format(self.4, "sidebar.dock.waiting", &[&waiting.to_string()]);
        let clk = on_click_win(self.2, |v, win, cx| {
            let prev = v.coordinator.active_session_id.clone();
            let next = v.coordinator.jump_next_attention();
            jump_focus(v, win, next, prev, cx);
        });
        let left = u.row(6.0);
        let left = left.children([u.dot(6.0, p.warning), u.c(txt, 11.0, p.warning)]);
        let card = u.between().id("sidebar-attention-island").w_full();
        let card = card.pad(10.0 * s, 6.0 * s);
        let card = card.tint(p.warning, 0.16, 0.48, 8.0 * s).cursor_pointer();
        let card = card.hover(|st| st.bg(u.a(p.warning, 0.24)));
        let card = card.on_click(clk).children([left, u.m("⌘.", 10.0)]);
        let wrap = div().wfs().px(px(10.0 * s.min(1.1))).pb(u.px(6.0));
        wrap.child(card)
    }

    fn footer_dock(&self, summary: Option<(String, u32, Option<bool>)>, show_back: bool) -> Div {
        let (u, p, s, sc) = (self.1, self.1.pal, self.1.s, self.1.s.min(1.1));
        let dock_fg = ThemeIconSet::for_palette(p).dock_icon_fg;
        let mk_b = |id: &'static str, path: &'static str, f: fn(&mut Ws, &mut Context<Ws>)| {
            let el = div().id(id).sq(22.0 * s, 5.0 * s).hov(p);
            let ic = u.icon(path, 12.0, dock_fg);
            el.on_click(on_click_cx(self.2, f)).child(ic)
        };
        let b0 = mk_b("sidebar-dock-palette-btn", ic!("command"), |v, c| {
            v.open_command_palette(c)
        });
        let b1 = mk_b("sidebar-dock-compact-btn", ic!("sidebar-left"), |v, _| {
            v.coordinator.settings.sidebar_compact = true;
            v.coordinator.save_settings();
            v.snap_sidebar_transition_to_model();
        });
        let b2 = mk_b("sidebar-dock-settings-btn", ic!("sliders"), |v, cx| {
            v.open_settings_modal(SettingsTab::Appearance, cx)
        });
        let sum_el = summary.map(|(lbl, col, act)| {
            let el = u.row(6.0).id("sidebar-dock-status-jump").clip();
            let mut el = el.prad(4.0 * s, 2.0 * s, 5.0 * s);
            if let Some(is_done) = act {
                let clk = on_click_win(self.2, move |v, win, cx| {
                    let prev = v.coordinator.active_session_id.clone();
                    let ok = if is_done {
                        v.coordinator.jump_next_done()
                    } else {
                        v.coordinator.jump_next_running()
                    };
                    jump_focus(v, win, ok, prev, cx);
                });
                el = el.hov(p).on_click(clk);
            }
            el.children([u.dot(5.5, col), u.sec(lbl, 10.5).nw().text_ellipsis()])
        });
        let back_el = show_back.then(|| {
            let clk = on_click_win(self.2, |v, win, cx| {
                cx.stop_propagation();
                v.coordinator.ping_pong_previous_session();
                v.can_jump_back_attention = false;
                if v.route == MR::SplitWorkspace {
                    v.sync_split_deck_root_to_active_session(cx);
                    v.focus_split_pane(crate::split_workspace::SplitPaneFocus::Agent, Some(win), cx);
                } else {
                    v.route = MR::Workspace;
                    win.focus(&v.focus_handle);
                }
            });
            let (bg, bd) = (u.a(p.card_bg, 0.85), u.a(p.border_subtle, 0.7));
            let el = u.m(format!("↩ {}", sb!(self.4, "dock.back")), 9.5);
            let el = el.id("sidebar-pingpong-return").ml(px(2.0));
            let el = el.pbox(5.5 * s, 1.5 * s, bg, bd, 4.5 * s).cursor_pointer();
            let el = el.hover(|st| st.text_color(rgb(p.text_primary)));
            el.on_click(clk)
        });
        let status = u.row(4.0).id("sidebar-dock-status").clip();
        let status = status.children(sum_el).children(back_el);
        let dock = u.between().wfs().h(px((32.0 * s).round()));
        let dock = dock.px(px(10.0 * sc)).bg(rgb(p.sidebar_dock_bg));
        let dock = dock.border_t_1().border_color(u.a(p.border_subtle, 0.65));
        let btns = div().fs0().row(3.5 * sc).children([b0, b1, b2]);
        dock.child(status).child(btns)
    }

    fn proj_ctx_menu(&self, proj: String, x: f32, y: f32) -> AnyElement {
        let (u, l, fg) = (self.1, self.4, self.1.pal.text_primary);
        let t = |k| I18n::global().get(l, k);
        let pin = self.0.coordinator.settings.pinned_projects.contains(&proj);
        let pl = t(pick(pin, "sidebar.unpinProject", "sidebar.pinProject"));
        let rows = [
            ("pctx-pin", pl, 0u8),
            ("pctx-copy", sb!(l, "copyProjectName"), 1),
            ("pctx-new-worktree", "🌿 新建隔离 Worktree 会话", 2),
            ("pctx-finder", t("deck.reveal.finder"), 3),
            ("pctx-clear", sb!(l, "clearProjectHistory"), 4),
        ];
        let mk = |(id, lbl, act): (&'static str, &str, u8)| {
            let p = proj.clone();
            if act == 1 || act == 2 {
                return self.ctx_row(id, lbl, move |v, _, cx| {
                    v.sidebar_project_menu = None;
                    match act {
                        1 => cx.write_to_clipboard(ClipboardItem::new_string(short_name(&p))),
                        _ => v.enter_worktree_for_project(&p, AK::Agy, "task", cx),
                    }
                });
            }
            u.menu_row(id, lbl.to_string(), fg, self.2, move |v| {
                v.sidebar_project_menu = None;
                match act {
                    0 => v.coordinator.toggle_pin_project(&p),
                    3 => reveal_in_finder(Path::new(&p)),
                    _ => v.clear_history_confirm_project = Some(p.clone()),
                }
            })
            .into_any_element()
        };
        self.open_menu(true, (x, y), rows.into_iter().map(mk).collect())
    }

    fn sess_ctx_menu(&self, sid: String, x: f32, y: f32) -> AnyElement {
        let (u, l, coord) = (self.1, self.4, &self.0.coordinator);
        let t = |k| I18n::global().get(l, k);
        let s = coord.sessions.iter().find(|s| s.id == sid);
        let wt = s.and_then(|x| x.worktree_id.clone());
        let rid = coord.orchestration_run_for_session(&sid);
        let rid = rid.map(|r| r.run_id.clone());
        let (has_wt, has_rid) = (wt.is_some(), rid.is_some());
        let data: Rc<SessMenuData> = Rc::new((
            sid.clone(),
            s.map_or_else(String::new, |x| x.display_title()),
            s.map_or_else(String::new, |x| x.project_path.clone()),
            s.map_or(AK::Agy, |x| x.effective_agent_kind()),
            wt,
            rid,
        ));
        let mk = |(id, lbl, act): (&'static str, &str, u8)| {
            let d = Rc::clone(&data);
            self.ctx_row(id, lbl, move |v, win, cx| {
                v.sidebar_session_menu = None;
                match act {
                    0 => open_rename_modal(v, &d.0, &d.1),
                    1 => {
                        v.coordinator.mark_session_manual_unread(&d.0);
                    }
                    2 => run_wt_act(v, d.4.as_deref(), &d.2, d.3, &d.1, cx),
                    3 => {
                        v.active_orchestration_board_run_id = d.5.clone();
                        v.active_modal = Some(ActiveModal::OrchestrationBoard);
                    }
                    4 => v.detach_session_to_new_window(&d.0, win, cx),
                    5 => v.open_handoff_modal(&d.0, cx),
                    _ => v.request_close_session(&d.0, cx),
                }
            })
        };
        let ul = pick(l == Language::En, "Mark as Unread (⌥⌘U)", "标为未读 (⌥⌘U)");
        let rows = [
            Some(("sctx-rename", t("session.rename"), 0)),
            Some(("sctx-mark-unread", ul, 1)),
            Some(("sctx-worktree-act", WT_MENU_LBL[has_wt as usize], 2)),
            has_rid.then_some(("sctx-orch-board", "📋 打开编排 PR 与协作看板", 3)),
            Some(("sctx-open-new-window", t("session.openInNewWindow"), 4)),
            Some(("sctx-handoff", t("handoff.banner.action"), 5)),
        ];
        let mut items: Vec<_> = rows.into_iter().flatten().map(&mk).collect();
        let rev_btns = AK::AI_AGENTS.map(|rk| {
            let (sr, inst) = (sid.clone(), self.0.is_agent_installed(rk));
            let clk = on_click_cx(self.2, move |v, cx| {
                if inst {
                    v.sidebar_session_menu = None;
                    if let Ok(cid) = v.coordinator.start_cross_review(&sr, rk, "") {
                        v.open_review_child_side_by_side(&sr, &cid, cx);
                    }
                }
            });
            let el = idiv(format!("sctx-rev-{}", rk.id())).wh(28.0 * u.s, 24.0 * u.s);
            let el = el.centered().rounded(u.px(5.0)).bg(rgb(u.pal.card_bg));
            let el = el.opacity(pick(inst, 1.0, 0.4)).cursor_pointer();
            let bhex = agent_brand_hex(rk, u.pal);
            let el = el.hover(move |st| st.border_1().border_color(rgb(bhex)));
            el.on_click(clk).child(mark(rk, 13.0 * u.s, u.pal))
        });
        let rrow = u.between().px(u.px(6.0)).pb(u.px(3.0)).children(rev_btns);
        let rhdr = u.m(t("review.submenu.title"), 10.0).px(u.px(8.0));
        items.push(rhdr.pt(u.px(4.0)).into_any_element());
        items.push(rrow.into_any_element());
        items.push(mk(("sctx-close", t("menu.shortcuts.closeSession"), 6)));
        self.open_menu(false, (x, y), items)
    }

    fn resize_splitter(&self) -> Stateful<Div> {
        let u = self.1;
        let ld = self.2.listener(|v, ev: &MouseDownEvent, _, cx| {
            cx.stop_propagation();
            if ev.click_count >= 2 {
                v.reset_sidebar_width_one_fifth();
                cx.notify();
            } else {
                v.dragging_sidebar_splitter = true;
                v.snap_sidebar_transition_to_model();
            }
        });
        let rd = self.2.listener(|v, ev: &MouseDownEvent, _, cx| {
            cx.stop_propagation();
            v.sidebar_splitter_menu = Some((ev.position.x.into(), ev.position.y.into()));
            cx.notify();
        });
        let el = div().id("sidebar-resize-splitter").absolute();
        let el = el.top_0().right_0().w(px(5.0)).h_full().cursor_col_resize();
        let el = el.hover(|s| s.bg(u.a(u.pal.accent, 0.45)));
        let el = el.on_mouse_down(MouseButton::Left, ld);
        el.on_mouse_down(MouseButton::Right, rd)
    }

    fn piped_session_row(&self, row: Row, is_last: bool) -> impl IntoElement {
        let (u, p, s, sc) = (self.1, self.1.pal, self.1.s, self.1.s.min(1.1));
        let (is_sel, kind, p_hex) = (row.is_selected, row.agent_kind, p.text_muted);
        let is_shell = kind == AK::Shell;
        let (s_run, s_wait) = (row.state.is_running(), row.state.is_waiting());
        let sid = row.id;
        let drag = DraggedTask(sid.clone(), row.project_path.clone(), row.title.clone());
        let right_slot = u.m(row.rel_time, 10.0).fs0();

        let tc = pick(is_sel, p.text_primary, p.text_secondary);
        let ttl = if is_shell {
            u.mono(row.shell_path_title, 11.0, p.text_secondary).ellip()
        } else {
            u.sb(row.title, 12.5, tc).ellip()
        };
        let un = row.manual_unread.then(|| u.dot(6.5, p.accent));
        let lb = row.lineage_badge.map(|b| {
            let el = u.c(b, 9.0, p.cyan).fs0().pad(4.5 * s, 0.5 * s);
            el.tint(p.cyan, 0.18, 0.32, 4.0 * s)
        });
        let (kc, al) = (agent_brand_hex(kind, p), row.account_label);
        let ac = al.map(|a| self.mtag(format!("@{a}"), 9.0, kc, 4.5, 3.5, 0.20));
        let ow = row.other_window_slot.map(|sl| {
            let lbl = I18n::format_template(sb!(self.4, "otherWindowBadge"), &[&sl.to_string()]);
            self.mtag(lbl, 9.0, p.purple, 4.0, 3.5, 0.20)
        });
        let ports = row.listening_ports.into_iter().take(2).map(|port| {
            let clk = on_click_cx(self.2, move |v, cx| {
                cx.stop_propagation();
                v.open_live_url_in_deck(format!("http://127.0.0.1:{port}"), cx);
            });
            let tag = self.mtag(format!(":{port}"), 9.5, p.ready, 4.5, 4.0, 0.18);
            let id = SharedString::from(format!("port-{sid}-{port}"));
            tag.id(id).cursor_pointer().on_click(clk)
        });
        let b_els = [un, lb, Some(ttl), ac, ow].into_iter().flatten();
        let badges = div().f1_row(4.0).children(b_els).children(ports);

        let bottom = if is_shell {
            u.mono("zsh", 10.0, p.text_muted).into_any_element()
        } else {
            let (dc, wc) = match &row.state {
                _ if s_wait => (p.warning, p.warning),
                _ if s_run => (p.running, p.running),
                SS::Error(_) | SS::Blocked(_) => (p.danger, p.danger),
                SS::Stopped(_) | SS::Canceled => (p.text_muted, p.text_muted),
                SS::Reviewing => (p.purple, p.purple),
                SS::Done => (p.ready, p.ready),
                _ => (p.ready, p.text_secondary),
            };
            let frame = (self.0.anim_tick as usize / 2) % STATUS_SPINNER_RING_ORDER.len();
            let ind = if s_run && !s_wait {
                spinner(frame, dc, 13.5 * s).into_any_element()
            } else {
                u.c("●", 9.5, dc).fs0().into_any_element()
            };
            let st = u.c(row.state.localized_compact(self.4), 10.5, wc).fs0();
            let md = u.mono(row.model, 10.5, p.accent).f1().ellip();
            let r = div().w_full().row(4.5 * sc).clip().nw().child(ind);
            let r = r.children([st, u.m("·", 10.5).fs0(), md]);
            r.into_any_element()
        };

        let ibd_s = pick(
            is_sel,
            u.a(p.border_active, 0.48),
            u.a(p.border_subtle, 0.72),
        );
        let ibd = pick(s_wait, u.a(p.warning, 0.55), ibd_s);
        let ibox = div().sbox(28.0 * s, 7.5 * s, u.a(p.capsule_bg, 1.0), ibd);
        let ibox = ibox.child(mark(kind, 15.5 * s, p));
        let pipe = canvas(
            |b, _, _| b,
            move |b, _, w, _| paint_tree_pipe(b, is_last, p_hex, w),
        );
        let gutter = div().w(px(19.0 * sc)).fs0().child(pipe.size_full());
        let rbg = pick(is_sel, u.a(p.row_active_bg, 0.92), u.a(0, 0.0));
        let rbd = pick(is_sel, u.a(p.border_active, 0.42), u.a(0, 0.0));
        let top_row = btw(4.0).child(badges).child(right_slot);

        let (sd, std) = (sid.clone(), sid.clone());
        let sp = row.project_path;
        let on_drop_t = self.2.listener(move |v, d: &DraggedTask, _, cx| {
            if d.1 == sp && d.0 != std && v.coordinator.reorder_project_task(&sp, &d.0, &std) {
                cx.notify();
            }
        });
        let on_ext = self.2.listener(move |v, e: &ExternalPaths, _, cx| {
            v.handle_external_drop(e.paths(), Some(&sd), cx)
        });
        let col = u.col(2.5).f1().child(top_row).child(bottom);
        let body = div().f1().py(u.px(7.5)).row(8.5 * sc).children([ibox, col]);
        let pl = (row.lineage_depth as f32) * 12.0 * sc;
        let el = idiv(format!("sess-row-{sid}")).w_full().pl(px(pl));
        let el = el.pr(px(7.5 * sc)).surface_a(rbg, rbd, 8.5 * s);
        let hbg = u.a(p.row_hover_bg, 0.65);
        let el = el.flex().flex_row().hov_if(!is_sel, hbg);
        let el = self.on_s(el, &sid, |v, i, cx| {
            v.switch_to_agent_workspace(Some(i), cx)
        });
        let (g_bg, g_bd, g_fg) = (p.modal_bg, p.accent, p.text_primary);
        let el = el.on_drag(drag, move |d, _, _, cx| {
            let t = d.2.clone();
            cx.new(|_| DragGhost(t, g_bg, g_bd, g_fg))
        });
        let el =
            el.drag_over::<DraggedTask>(move |s, _, _, _| s.border_t_2().border_color(rgb(g_bd)));
        let el = self.on_rctx(el.on_drop(on_drop_t), false, sid, 160.0);
        el.on_drop(on_ext).children([gutter, body])
    }
}

fn arrange_tasks(raw: Vec<Row>, order: Option<&[String]>) -> Vec<Row> {
    if raw.len() <= 1 {
        return raw;
    }
    let pairs: Vec<(String, Option<String>)> = raw
        .iter()
        .map(|r| (r.id.clone(), r.parent_id.clone()))
        .collect();
    snaildock_runtime::arrange_project_session_indices(&pairs, order)
        .into_iter()
        .map(|(idx, depth)| {
            let mut row = raw[idx].clone();
            row.lineage_depth = depth;
            row
        })
        .collect()
}

fn cached_project_cards(
    sb: Sb<'_>,
    vp: &[&ProjectEntry],
    vs: &[&ManagedSession],
    ow: &[(u64, String)],
    stg: bool,
) -> Rc<Vec<(ProjectEntry, Vec<Row>)>> {
    let c = &sb.0.coordinator;
    let act_id = c.active_session_id.as_deref();
    let (ws, ac) = (&c.window_scopes, &c.settings.agent_accounts);
    let to = &c.settings.task_order_by_project;
    let key = {
        let mut h = DefaultHasher::new();
        hm!(h; c.is_isolated_window(), sb.4 as u8, sb.5 / 60, stg, act_id, ow);
        hm!(h; ws.len(), ac.len(), vp.len(), vs.len());
        ws.iter()
            .for_each(|(sl, sc)| hm!(h; sl, sc.session_ids.len()));
        ac.iter().for_each(|a| hm!(h; &a.id, &a.label));
        for p in vp {
            hm!(h; &p.path, &p.name, p.pinned, p.collapsed, &p.git_branch);
            hm!(h; p.git_dirty_count, p.git_added_lines, p.git_deleted_lines, to.get(&p.path));
        }
        for s in vs {
            hm!(h; &s.id, &s.project_path, &s.parent_session_id, &s.review_parent_id);
            hm!(h; s.review_sent_back_at, &s.title, &s.custom_title, s.effective_cwd());
            hm!(h; s.effective_agent_kind().id(), &s.account_id, &s.model, &s.model_display_name);
            hm!(h; s.updated_at, discriminant(&s.state), &s.lineage_badge, &s.listening_ports, s.manual_unread);
            match &s.state {
                SS::ToolUse(t) | SS::WaitingApproval(t) | SS::Error(t) | SS::Blocked(t) => {
                    hm!(h; t)
                }
                SS::SubagentRunning(n) | SS::BackgroundRunning(n) => hm!(h; n),
                SS::Stopped(code) => hm!(h; code),
                _ => {}
            }
        }
        let runs = &c.orchestration_store.runs;
        runs.len().hash(&mut h);
        for r in runs {
            hm!(h; &r.run_id, r.updated_at);
            for st in &r.steps {
                hm!(h; &st.step_id, &st.worker_session_id, discriminant(&st.state));
            }
        }
        h.finish()
    };

    let mut sc = sb.0.sidebar_cache.borrow_mut();
    if sc.projects_key != Some(key) {
        let snap = |s: &ManagedSession| {
            let sid = s.id.as_str();
            let acc = ac
                .iter()
                .find(|a| s.account_id.as_deref() == Some(a.id.as_str()));
            let sb_t = c.orchestration_run_for_session(sid).and_then(|r| {
                let mut it = r.steps.iter();
                let x = it.find(|x| x.worker_session_id.as_deref() == Some(sid))?;
                Some(format!("{} · {}", x.step_id, orch_step_label(x.state)))
            });
            let sent = s.review_parent_id.is_some() && s.review_sent_back_at.is_some();
            let lb = sb_t.or_else(|| pick(sent, Some("已发回".into()), s.lineage_badge.clone()));
            let ow_s = ow.iter().find(|(_, id)| id.as_str() == sid).map(|x| x.0);
            let pid = s.parent_session_id.as_ref().or(s.review_parent_id.as_ref());
            Row {
                id: s.id.clone(),
                project_path: s.project_path.clone(),
                parent_id: pid.cloned(),
                lineage_depth: 0,
                title: s.display_title(),
                shell_path_title: shorten_home_path(&s.effective_cwd()),
                agent_kind: s.effective_agent_kind(),
                account_label: acc.map(|a| a.label.clone()),
                other_window_slot: ow_s,
                model: s.display_model_name(),
                state: s.state.clone(),
                rel_time: frel(s.updated_at, sb.5, sb.4),
                lineage_badge: lb,
                listening_ports: s.listening_ports.clone(),
                manual_unread: s.manual_unread,
                is_selected: stg && act_id == Some(sid),
            }
        };
        let built = vp.iter().map(|p| {
            let it = vs.iter().filter(|s| s.project_path == p.path);
            let r: Vec<_> = it.map(|s| snap(s)).collect();
            let ord = to.get(&p.path).map(Vec::as_slice);
            ((*p).clone(), arrange_tasks(r, ord))
        });
        (sc.projects_key, sc.project_cards) = (Some(key), Rc::new(built.collect()));
    }
    Rc::clone(&sc.project_cards)
}

fn cached_recent_data(view: &Ws, vp: &[&ProjectEntry]) -> (Rc<Vec<RecentGroup>>, Rc<Vec<Disc>>) {
    let (c, iso_w) = (&view.coordinator, view.coordinator.is_isolated_window());
    let dis = &view.dismissed_recent_projects;
    let exp = &view.expanded_recent_projects;
    let cs = &c.sessions;
    let key = {
        let mut h = DefaultHasher::new();
        hm!(h; iso_w, vp.len(), &c.recent_projects, view.recent_sessions_rev);
        hm!(h; dis.len(), exp.len(), cs.len(), view.cached_recent_native_sessions.len());
        vp.iter().for_each(|p| p.path.hash(&mut h));
        dis.iter().for_each(|d| d.hash(&mut h));
        exp.iter().for_each(|e| e.hash(&mut h));
        cs.iter().for_each(|s| s.native_session_id.hash(&mut h));
        h.finish()
    };

    let mut sc = view.sidebar_cache.borrow_mut();
    if sc.recent_key != Some(key) {
        let iso: HashSet<&str> = vp.iter().map(|p| p.path.as_str()).collect();
        let nids: HashSet<&str> = cs
            .iter()
            .filter_map(|s| s.native_session_id.as_deref())
            .collect();
        let (mut seen, mut flt) = (HashSet::new(), Vec::new());
        for d in &view.cached_recent_native_sessions {
            let ok = (!iso_w || iso.contains(d.project_path.as_str()))
                && !dis.contains(&d.project_path)
                && !nids.contains(d.native_session_id.as_str());
            if ok && seen.insert((d.agent_kind.id(), d.native_session_id.as_str())) {
                flt.push(d.clone());
            }
        }
        let mut cands = Vec::new();
        let mut push = |p: &String| {
            if !p.is_empty() && !dis.contains(p) && !cands.contains(p) {
                cands.push(p.clone());
            }
        };
        vp.iter().for_each(|p| push(&p.path));
        if !iso_w {
            c.recent_projects.iter().for_each(&mut push);
            flt.iter().for_each(|ds| push(&ds.project_path));
        }
        let groups = cands.into_iter().filter_map(|rp| {
            let it = flt.iter().filter(|x| x.project_path == rp);
            let d: Vec<_> = it.take(5).cloned().collect();
            let keep = c.recent_projects.contains(&rp) || !d.is_empty();
            keep.then(|| (rp.clone(), short_name(&rp), exp.contains(&rp), d))
        });
        (sc.recent_key, sc.recent_groups) = (Some(key), Rc::new(groups.take(8).collect()));
        sc.recent_tasks = Rc::new(flt.into_iter().take(20).collect());
    }
    (Rc::clone(&sc.recent_groups), Rc::clone(&sc.recent_tasks))
}

pub fn render_sidebar(
    view: &SnailDockWorkspaceView,
    palette: &ThemePalette,
    cx: &mut Context<SnailDockWorkspaceView>,
) -> impl IntoElement {
    if !view.should_render_sidebar() {
        return div().w(px(0.0)).into_any_element();
    }
    let coord = &view.coordinator;
    let scale = coord.settings.ui_scale.max(0.75);
    if coord.settings.sidebar_compact {
        return compact_rail(view, scale, palette, cx).into_any_element();
    }

    let (u, lang) = (Ui::new(scale, palette), coord.settings.language);
    let w = view.expanded_sidebar_width();
    let (vsess, vprojs) = (coord.visible_sessions(), coord.visible_projects());
    let total = vsess.len();
    let ai = |f: fn(&SS) -> bool| {
        let it = vsess
            .iter()
            .filter(|s| s.effective_agent_kind() != AK::Shell);
        it.filter(|s| f(&s.state)).count()
    };
    let (run, wait) = (ai(SS::is_running), ai(SS::is_waiting));
    let done = vsess.iter().filter(|s| s.needs_done_review()).count();

    let active_proj = coord.active_project_path();
    let term_stage = matches!(view.route, MR::Workspace | MR::SplitWorkspace);
    let droot = matches!(view.route, MR::ProjectDeck | MR::SplitWorkspace)
        .then(|| view.current_deck_root(cx));
    let active_deck = droot.flatten().map(|p| p.to_string_lossy().into_owned());
    let show_back = view.can_jump_back_attention
        && coord.previous_session_id.as_ref().is_some_and(|pid| {
            Some(pid) != coord.active_session_id.as_ref()
                && coord.is_session_visible(pid)
                && coord.sessions.iter().any(|s| &s.id == pid)
        });
    let brand = render_sidebar_brand_header(scale, palette, cx);
    let sb = Sb(view, u, cx, w, lang, Local::now().timestamp());
    let ow = coord.other_windows_active_sessions_snapshot();
    let cards = cached_project_cards(sb, &vprojs, &vsess, &ow, term_stage);
    let (r_groups, r_tasks) = cached_recent_data(view, &vprojs);

    let dock_summary = if done > 0 {
        let lbl = I18n::global().format(lang, "sidebar.dock.toReview", &[&done.to_string()]);
        Some((lbl, palette.ready, Some(true)))
    } else if run > 0 {
        let lbl = I18n::global().format(lang, "sidebar.dock.running", &[&run.to_string()]);
        Some((lbl, palette.running, Some(false)))
    } else if wait == 0 {
        Some((sb!(lang, "dock.allReady").into(), palette.ready, None))
    } else {
        None
    };

    let proj_els = cards.iter().map(|(proj, sess)| {
        let same_deck = active_deck.as_deref() == Some(proj.path.as_str());
        let deck = view.route == MR::ProjectDeck && same_deck;
        let split_on = view.route == MR::SplitWorkspace && same_deck;
        let act = deck || split_on || (term_stage && active_proj.as_deref() == Some(proj.path.as_str()));
        sb.project_card(proj, sess, (act, deck))
    });
    let has_rec = !r_groups.is_empty() || !r_tasks.is_empty();
    let rec_el = has_rec.then(|| sb.recent_section(&r_groups, &r_tasks));
    let list = sidebar_scroll_content_column(scale);
    let list = list.children(proj_els).children(rec_el);
    let top = u.col(8.0).w_full().fill().px(px(10.0 * scale.min(1.1)));
    let top = top.pt(u.px(5.0)).pb(u.px(6.0)).child(brand);
    let top = top.children([sb.nav_pills(total), sb.projects_hdr(cards.len(), total)]);
    let top = top.child(sidebar_scroll_viewport().child(list));

    let clr = cx.listener(|v, _, _, cx| {
        let any = v.sidebar_project_menu.take().is_some()
            | v.sidebar_session_menu.take().is_some()
            | v.sidebar_splitter_menu.take().is_some();
        if any {
            cx.notify();
        }
    });
    let att = (wait > 0).then(|| sb.attention_island(wait));
    let pm = view.sidebar_project_menu.as_ref();
    let pm = pm.map(|(p, x, y)| sb.proj_ctx_menu(p.clone(), *x, *y));
    let sm = view.sidebar_session_menu.as_ref();
    let sm = sm.map(|(i, x, y)| sb.sess_ctx_menu(i.clone(), *x, *y));
    let root = div().id("workspace-sidebar").sb_shell(w, palette, 0.72);
    let root = root.fs0().relative().on_mouse_down(MouseButton::Left, clr);
    let root = root.child(top).children(att);
    let root = root.child(sb.footer_dock(dock_summary, show_back));
    let root = root.children(pm).children(sm);
    root.child(sb.resize_splitter()).into_any_element()
}

type TreePipeCacheEntry = (
    [u32; 4],
    bool,
    Option<gpui::Path<Pixels>>,
    Option<gpui::Path<Pixels>>,
);

thread_local! {
    static SESSION_TREE_PIPE_CACHE: RefCell<Vec<TreePipeCacheEntry>> =
        const { RefCell::new(Vec::new()) };
}

fn paint_tree_pipe(bounds: Bounds<Pixels>, is_last: bool, pipe_hex: u32, window: &mut Window) {
    let (ox, oy): (f32, f32) = (bounds.origin.x.into(), bounds.origin.y.into());
    let (bw, bh): (f32, f32) = (bounds.size.width.into(), bounds.size.height.into());
    let (w, h) = (bw.max(14.0), bh.max(24.0));
    let gk = [ox, oy, w, h].map(f32::to_bits);
    let (sp_opt, br_opt) = SESSION_TREE_PIPE_CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        if let Some((_, _, sp, br)) = cache.iter().find(|(k, l, _, _)| *k == gk && *l == is_last) {
            return (sp.clone(), br.clone());
        }
        let (sx, mid_y, r, pt) = (ox + 7.5, oy + h * 0.5, 7.0f32, |x, y| point(px(x), px(y)));
        let (mut spine, mut branch) =
            (PathBuilder::stroke(px(1.15)), PathBuilder::stroke(px(1.15)));
        spine.move_to(pt(sx, oy));
        spine.line_to(pt(sx, pick(is_last, mid_y - r, oy + h)));
        branch.move_to(pt(sx, mid_y - r));
        branch.curve_to(pt(sx + r, mid_y), pt(sx, mid_y));
        branch.line_to(pt(ox + w - 1.0, mid_y));
        let (sp, br) = (spine.build().ok(), branch.build().ok());
        if cache.len() >= 48 {
            cache.remove(0);
        }
        cache.push((gk, is_last, sp.clone(), br.clone()));
        (sp, br)
    });
    let col = ha(pipe_hex, 0.34);
    window.paint_layer(bounds, |win| {
        for p in [sp_opt, br_opt].into_iter().flatten() {
            win.paint_path(p, col);
        }
    });
}

/// Crisp `◎` Radial Target glyph drawn via pure GPU SDF rounded quads (zero `lyon` CPU tessellation).
fn radial_glyph(hex: u32, sz: f32) -> impl IntoElement {
    let od = (sz * 0.74).max(9.0) + 1.15;
    let id = ((sz * 0.37).max(4.5) * 0.64).max(2.8);
    let dot = div().wh(id, id).rounded(px(id * 0.5)).bg(ha(hex, 0.92));
    let ring = div().wh(od, od).rounded(px(od * 0.5)).border(px(1.15));
    let ring = ring.border_color(ha(hex, 0.90)).centered().child(dot);
    div().wh(sz, sz).centered().child(ring)
}

/// 56pt Mini Command Rail (`切换 56 pt 迷你指挥轨`).
fn compact_rail(view: &Ws, scale: f32, p: &ThemePalette, cx: &Context<Ws>) -> impl IntoElement {
    let u = Ui::new(1.0, p);
    let act_id = view.coordinator.active_session_id.as_deref();
    let exp_clk = on_click(cx, |v| {
        v.coordinator.settings.sidebar_compact = false;
        v.coordinator.save_settings();
        v.snap_sidebar_transition_to_model();
    });
    let expand = div().id("rail-expand-btn").sq(36.0, 9.0).bg(rgb(p.card_bg));
    let expand = expand.hov(p).on_click(exp_clk).child(render_app_icon(28.0));
    let s_btns = view.coordinator.visible_sessions().into_iter().map(|s| {
        let (k, sel) = (s.effective_agent_kind(), act_id == Some(s.id.as_str()));
        let bg = pick(sel, u.a(p.row_active_bg, 0.95), u.a(p.card_bg, 0.65));
        let (kc, bc) = (u.a(agent_brand_hex(k, p), 0.7), u.a(p.border_subtle, 0.5));
        let bdr = pick(sel || s.state.is_running(), kc, bc);
        let bd = pick(s.state.is_waiting(), u.a(p.warning, 1.0), bdr);
        let sid = s.id.clone();
        let clk = on_click_cx(cx, move |v, cx| v.switch_to_agent_workspace(Some(&sid), cx));
        let el = idiv(format!("rail-sess-{}", s.id)).sbox(36.0, 9.0, bg, bd);
        el.cursor_pointer().on_click(clk).child(mark(k, 16.0, p))
    });
    let sc = p.text_secondary;
    let dock_fg = ThemeIconSet::for_palette(p).dock_icon_fg;
    let [d_btn, m_btn, s_btn] = [
        ("rail-dashboard", 34.0, ic!("grid-2x2"), 15.0, sc, 0u8),
        ("rail-matrix", 34.0, ic!("layers"), 15.0, sc, 1),
        ("rail-settings", 32.0, ic!("sliders"), 14.5, dock_fg, 2),
    ]
    .map(|(id, sz, ic, isz, col, act)| {
        let clk = on_click_cx(cx, move |v, cx| match act {
            0 => {
                v.refresh_dashboard_cache();
                v.route = MR::Dashboard;
            }
            1 => v.route = MR::MissionControl,
            _ => v.open_settings_modal(SettingsTab::Appearance, cx),
        });
        let el = div().id(id).sq(sz, 8.0).hov(p);
        el.on_click(clk).child(u.icon(ic, isz, col))
    });
    let sep = div().wh(28.0, 1.0).bg(u.a(p.border_subtle, 0.8));
    let top = div().col(8.0).items_center();
    let top = top.children([expand, d_btn, m_btn]);
    let top = top.child(sep).children(s_btns);
    let bot = div().col(6.0).items_center().child(s_btn);
    let rail = div().id("workspace-compact-rail").sb_shell(56.0, p, 0.75);
    let rail = rail.py(px(10.0 * scale.min(1.1))).items_center();
    rail.children([top, bot])
}

fn sidebar_scroll_viewport() -> Stateful<Div> {
    let el = div().id("sidebar-projects-scroll").w_full().fill();
    el.overflow_y_scroll().overflow_x_hidden().col(0.0)
}
fn sidebar_scroll_content_column(scale: f32) -> Div {
    div().wfs().col(8.0 * scale)
}
fn sidebar_project_card_shell(scale: f32, active: bool, pal: &ThemePalette) -> Div {
    let bd = ha(pal.border_subtle, pick(active, 0.90, 0.68));
    let bg = rgb(pal.card_bg).into();
    div().wfs().clip().surface_a(bg, bd, 10.0 * scale).col(0.0)
}
fn sidebar_recent_section_shell(scale: f32) -> Div {
    div().mt(px(4.0 * scale)).wfs().col(5.0 * scale)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::Overflow;
    use snaildock_domain::ThemeId;

    #[test]
    fn sidebar_scroll_cards_do_not_shrink_when_recent_tasks_overflow() {
        let palette = ThemePalette::for_theme(ThemeId::TokyoNight);

        let mut viewport = sidebar_scroll_viewport();
        let vp_style = viewport.style();
        assert_eq!(vp_style.overflow.y, Some(Overflow::Scroll));
        assert_eq!(vp_style.overflow.x, Some(Overflow::Hidden));

        let mut content = sidebar_scroll_content_column(1.0);
        assert_eq!(content.style().flex_shrink, Some(0.0));

        let mut card = sidebar_project_card_shell(1.0, false, &palette);
        let card_style = card.style();
        assert_eq!(card_style.overflow.y, Some(Overflow::Hidden));
        assert_eq!(
            card_style.flex_shrink,
            Some(0.0),
            "overflow_hidden project cards inside a flex scroll column must set flex_shrink_0 to prevent collapsing to 0px when recent tasks overflow"
        );

        let mut recent = sidebar_recent_section_shell(1.0);
        assert_eq!(recent.style().flex_shrink, Some(0.0));
    }
}
