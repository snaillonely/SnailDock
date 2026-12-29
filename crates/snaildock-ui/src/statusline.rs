use std::cell::RefCell;
use std::collections::{hash_map::DefaultHasher, VecDeque};
use std::f32::consts::{PI, TAU};
use std::hash::{Hash, Hasher};
use std::path::Path;

use chrono::{Local, TimeZone};
use gpui::{
    canvas, div, fill, point, px, rgb, size, AnyElement, App, AppContext, Bounds, Canvas,
    ClickEvent, Context, Div, FontWeight as FW, Hsla, InteractiveElement, IntoElement, MouseButton,
    ParentElement, Path as GPath, PathBuilder, Pixels, Point, SharedString, Stateful,
    StatefulInteractiveElement, Styled, Window,
};
use snaildock_adapters::QuotaWindowSample;
use snaildock_domain::{
    format_cost_microusd as fcost, format_tokens_compact as ftok, split_model_display_and_effort,
    AgentKind as AK, I18n, Language, PricingCatalog, SessionState as SS,
};
use snaildock_runtime::ManagedSession;

use crate::icons::{agent_brand_hex, render_agent_mark as mark};
use crate::split_workspace::{
    split_layout_icon_path, split_orientation_toggle_icon_path, split_swap_icon_path,
};
use crate::theme::{hex_with_alpha as ha, ThemePalette};
use crate::ui_kit::{on_click, on_click_cx, on_down, pick, popover_scrim, Ui, UiExt};
use crate::workspace::{ActiveDrawer, SnailDockWorkspaceView, MainRoute as MR};

type Ws = SnailDockWorkspaceView;
const MONO: &str = "MesloLGS NF";
pub(crate) const STATUS_SPINNER_RING_ORDER: [(usize, usize); 6] =
    [(0, 0), (1, 0), (1, 1), (1, 2), (0, 2), (0, 1)];

macro_rules! ic {
    ($n:literal) => {
        concat!("icons/ui/", $n, ".svg")
    };
}
macro_rules! tk {
    ($l:expr, $k:literal) => {
        I18n::global().get($l, concat!("statusline.telemetry.", $k))
    };
}
macro_rules! sk {
    ($l:expr, $k:literal) => {
        I18n::global().get($l, concat!("statusline.system.", $k))
    };
}

trait SlExt: Styled + Sized {
    fn f1(self) -> Self {
        self.flex_1().min_w(px(0.0))
    }
    fn fs0(self) -> Self {
        self.flex_shrink_0()
    }
    fn nw(self) -> Self {
        self.whitespace_nowrap()
    }
    fn ellip(self) -> Self {
        self.min_w(px(0.0)).overflow_hidden().nw().text_ellipsis()
    }
    fn rbox(self, u: Ui<'_>, x: f32, y: f32, r: f32) -> Self {
        self.pad(x * u.s, y * u.s).rounded(u.px(r))
    }
    fn rbg(self, u: Ui<'_>, x: f32, y: f32, r: f32, bg: Hsla) -> Self {
        self.rbox(u, x, y, r).bg(bg)
    }
    fn pill(self, u: Ui<'_>, x: f32, y: f32, c: u32, ba: f32, bda: f32) -> Self {
        self.pad(x * u.s, y * u.s)
            .tint(c, ba, bda, 999.0)
            .cursor_pointer()
    }
    fn cap(self, u: Ui<'_>, x: f32, bd: Hsla) -> Self {
        self.pad(x * u.s, 3.0 * u.s)
            .rounded_full()
            .bg(rgb(u.pal.capsule_bg))
            .border_1()
            .border_color(bd)
    }
}
impl<T: Styled + Sized> SlExt for T {}
trait SlHv: InteractiveElement + Styled + Sized {
    fn hov(self, p: &ThemePalette) -> Self {
        self.cursor_pointer().hover(|s| s.bg(rgb(p.row_hover_bg)))
    }
}
impl<T: InteractiveElement + Styled + Sized> SlHv for T {}

fn btw(a: impl IntoElement, b: impl IntoElement) -> Div {
    div().w_full().row_between().child(a).child(b)
}
fn tb(u: Ui<'_>, t: impl Into<SharedString>, sz: f32, c: u32) -> Div {
    div().txt_b(sz * u.s, c).child(t.into())
}
fn hrow(u: Ui<'_>, g: f32) -> Div {
    div().flex().flex_row().items_baseline().gap(u.px(g))
}
fn frow() -> Div {
    div().w_full().flex().flex_row()
}
fn br(b: Bounds<Pixels>) -> [f32; 4] {
    let (o, s) = (b.origin, b.size);
    [o.x.into(), o.y.into(), s.width.into(), s.height.into()]
}
fn rq(w: &mut Window, r: [f32; 5], c: Hsla) {
    let b = Bounds::new(point(px(r[0]), px(r[1])), size(px(r[2]), px(r[3])));
    w.paint_quad(fill(b, c).corner_radii(px(r[4])));
}
fn cv(f: impl Fn(Bounds<Pixels>, &mut Window) + 'static) -> Canvas<Bounds<Pixels>> {
    canvas(|b, _, _| b, move |b, _, w, _| f(b, w))
}
fn stroke_pts(sw: f32, pts: impl IntoIterator<Item = Point<Pixels>>) -> Option<GPath<Pixels>> {
    let mut pb = PathBuilder::stroke(px(sw));
    let mut it = pts.into_iter();
    pb.move_to(it.next()?);
    for pt in it {
        pb.line_to(pt);
    }
    pb.build().ok()
}
fn paint2(
    w: &mut Window,
    b: Bounds<Pixels>,
    a: (Option<GPath<Pixels>>, Hsla),
    c: (Option<GPath<Pixels>>, Hsla),
) {
    w.paint_layer(b, |w| {
        if let Some(p) = a.0 {
            w.paint_path(p, a.1);
        }
        if let Some(p) = c.0 {
            w.paint_path(p, c.1);
        }
    });
}
fn on_stop(
    cx: &Context<Ws>,
    f: impl Fn(&mut Ws, &mut Context<Ws>) + 'static,
) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
    on_click_cx(cx, move |v, cx| {
        cx.stop_propagation();
        f(v, cx);
    })
}
fn sdiv(u: Ui<'_>) -> Div {
    div()
        .wh(1.0, (11.0 * u.s).round())
        .bg(u.a(u.pal.border_subtle, 0.85))
}
fn qcol(p: u8, pal: &ThemePalette) -> u32 {
    pick(
        p >= 85,
        pal.danger,
        pick(p >= 65, pal.warning, pal.telemetry.quota_ok),
    )
}
fn state_col(st: &SS, p: &ThemePalette) -> u32 {
    match st {
        s if s.is_waiting() => p.warning,
        s if s.is_running() => p.running,
        SS::Error(_) | SS::Blocked(_) => p.danger,
        SS::Stopped(_) | SS::Canceled => p.text_muted,
        SS::Reviewing => p.purple,
        _ => p.ready,
    }
}
fn fmt_cd(at: Option<i64>, now: i64) -> Option<String> {
    let r = (at? - now).max(0);
    (r > 0).then(
        || match (r / 86_400, (r % 86_400) / 3600, (r % 3600) / 60) {
            (d, h, _) if d > 0 => format!("{d}d{h}h"),
            (_, h, m) if h > 0 => format!("{h}h{m:02}m"),
            (_, _, m) => format!("{}m", m.max(1)),
        },
    )
}
pub(crate) fn format_reset_clock_and_countdown(at: Option<i64>, now: i64) -> Option<String> {
    let (t, cd) = (at?, fmt_cd(at, now)?);
    let Some(dt) = Local.timestamp_opt(t, 0).single() else {
        return Some(cd);
    };
    let nd = Local
        .timestamp_opt(now, 0)
        .single()
        .unwrap_or_else(Local::now);
    let f = pick(dt.date_naive() == nd.date_naive(), "%H:%M", "%m/%d %H:%M");
    Some(format!("{cd} · {}", dt.format(f)))
}
pub(crate) fn quota_elapsed_ratio(win_s: i64, at: Option<i64>, now: i64) -> Option<f32> {
    Some(((win_s - (at? - now).clamp(0, win_s)) as f32 / win_s.max(1) as f32).clamp(0.0, 1.0))
}
fn is_pace_fast(pct: u8, win_s: i64, at: Option<i64>, now: i64) -> bool {
    quota_elapsed_ratio(win_s, at, now).map_or(pct >= 80, |el| {
        pct >= 25 && pct as f32 / 100.0 > el.max(0.05) + 0.15
    })
}
fn fmt_elapsed(created: i64, now: i64) -> String {
    match (now - created).max(0) {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m", s / 60),
        s if s < 86_400 => format!("{}h{:02}m", s / 3600, (s % 3600) / 60),
        s => format!("{}d{}h", s / 86_400, (s % 86_400) / 3600),
    }
}
fn fmt_net(bps: f64) -> String {
    match bps.max(0.0) {
        b if b >= 1_048_576.0 => format!("{:.1}M/s", b / 1_048_576.0),
        b if b >= 1024.0 => format!("{:.1}K/s", b / 1024.0),
        b => format!("{b:.0}B/s"),
    }
}
pub(crate) fn format_net_rate_compact(bps: f64) -> String {
    match bps.max(0.0) {
        b if b >= 1_073_741_824.0 => format!("{:.1}G", b / 1_073_741_824.0),
        b if b >= 1_048_576.0 => format!("{:.1}M", b / 1_048_576.0),
        b if b >= 10_240.0 => format!("{:.0}K", b / 1024.0),
        b if b >= 1024.0 => format!("{:.1}K", b / 1024.0),
        b if b >= 1.0 => format!("{b:.0}B"),
        _ => "0B".into(),
    }
}
fn fmt_rss(bytes: u64) -> String {
    let gb = bytes as f64 / 1_073_741_824.0;
    let mb = (bytes as f64 / 1_048_576.0).round().max(1.0);
    pick(gb >= 1.0, format!("{gb:.1} GB"), format!("{mb:.0} MB"))
}
pub(crate) fn split_tokens_num_and_unit(toks: u64) -> (String, &'static str) {
    match toks as f64 {
        v if v >= 1e9 => (format!("{:.2}", v / 1e9), "B"),
        v if v >= 1e6 => (format!("{:.1}", v / 1e6), "M"),
        v if v >= 1e3 => (format!("{:.1}", v / 1e3), "K"),
        _ => (toks.to_string(), ""),
    }
}
/// Split model display label or slug into `(base_model, Option<EFFORT_BADGE>)`.
pub fn split_model_and_effort(raw_model: &str) -> (String, Option<String>) {
    split_model_display_and_effort(raw_model)
}
pub(crate) fn handle_titlebar_double_click(
    ev: &ClickEvent,
    min_x: f32,
    max_y: Option<f32>,
    win: &mut Window,
) {
    if !ev.standard_click() || win.is_fullscreen() {
        return;
    }
    let ClickEvent::Mouse(m) = ev else {
        return;
    };
    if m.up.click_count == 2
        && (m.up.position - m.down.position).magnitude() <= 6.0
        && f32::from(m.up.position.x) >= min_x
        && max_y.is_none_or(|y| f32::from(m.up.position.y) <= y)
    {
        win.zoom_window();
    }
}
pub(crate) fn format_statusline_active_session_title(raw_title: &str) -> Option<String> {
    let mut out = String::with_capacity(raw_title.len());
    for part in raw_title.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(part);
    }
    (!out.is_empty()).then_some(out)
}
pub(crate) fn truncate_statusline_tooltip(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}
fn statusline_active_session_title(sess: &ManagedSession) -> Option<(String, bool)> {
    let has_custom = sess
        .custom_title
        .as_deref()
        .is_some_and(|t| !t.trim().is_empty());
    let is_shell_path = sess.effective_agent_kind() == AK::Shell && !has_custom;
    let raw = if is_shell_path {
        crate::sidebar::shorten_home_path(&sess.effective_cwd())
    } else {
        sess.display_title()
    };
    format_statusline_active_session_title(&raw).map(|title| (title, is_shell_path))
}
fn model_info(s: Option<&ManagedSession>, cwd: bool) -> (AK, String, Option<String>) {
    let kind = s.map_or(AK::Shell, |x| x.effective_agent_kind());
    let raw = s.map_or_else(|| "zsh".into(), |x| x.display_model_name());
    if kind == AK::Shell {
        let lbl = if !cwd {
            raw
        } else {
            let p = s.and_then(|x| {
                x.live_pty()
                    .and_then(|p| p.osc_cwd())
                    .or_else(|| x.dormant_cwd.clone())
            });
            let f = p.and_then(|p| {
                Path::new(&p)
                    .file_name()
                    .map(|n| format!("zsh · {}", n.to_string_lossy()))
            });
            f.unwrap_or_else(|| "zsh".into())
        };
        return (kind, lbl, None);
    }
    let (base, parsed) = split_model_and_effort(&raw);
    let exp = s
        .map(|x| x.effort_badge.trim().to_ascii_uppercase())
        .filter(|e| !e.is_empty());
    (kind, base, parsed.or(exp))
}
struct StatuslineTooltip {
    text: SharedString,
    bg: u32,
    bd: u32,
    fg: u32,
    scale: f32,
}
impl gpui::Render for StatuslineTooltip {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .whitespace_nowrap()
            .pad(7.5 * self.scale, 3.5 * self.scale)
            .surface_a(rgb(self.bg).into(), ha(self.bd, 0.85), 5.5 * self.scale)
            .shadow_md()
            .txt(11.0 * self.scale, self.fg)
            .child(self.text.clone())
    }
}
fn sl_tip(el: Stateful<Div>, text: &str, u: Ui<'_>) -> Stateful<Div> {
    let tip = SharedString::from(text.to_string());
    let (bg, bd, fg, scale) = (u.pal.modal_bg, u.pal.border_subtle, u.pal.text_primary, u.s);
    el.tooltip(move |_, cx| {
        let text = tip.clone();
        cx.new(|_| StatuslineTooltip {
            text,
            bg,
            bd,
            fg,
            scale,
        })
        .into()
    })
}
fn tbtn(u: Ui<'_>, id: &'static str, ic: &'static str, sz: f32, act: bool) -> Stateful<Div> {
    let bg = pick(act, u.a(u.pal.accent, 0.20), u.a(0, 0.0));
    let col = pick(act, u.pal.accent, u.pal.text_secondary);
    let el = u.center().id(id).wh(22.0 * u.s, 22.0 * u.s).fs0();
    el.rounded(u.px(5.5))
        .bg(bg)
        .hov(u.pal)
        .child(u.icon(ic, sz, col))
}
fn net_pair(u: Ui<'_>, dn: f64, up: f64, cmp: bool, sz: f32, g: f32) -> Div {
    let it = |v: f64, hex: u32, pfx: &str| {
        let s = pick(cmp, format_net_rate_compact(v), fmt_net(v));
        div()
            .text_color(rgb(pick(v >= 1.0, hex, u.pal.text_muted)))
            .child(format!("{pfx}{s}"))
    };
    let pair = [
        it(dn, u.pal.telemetry.net_down, "↓"),
        it(up, u.pal.telemetry.net_up, "↑"),
    ];
    u.row(g)
        .font_family(MONO)
        .text_size(u.px(sz))
        .children(pair)
}
fn pop_box(
    u: Ui<'_>,
    id: &'static str,
    w: f32,
    r: f32,
    body: Stateful<Div>,
    foot: Div,
) -> Stateful<Div> {
    let (bg, bd) = (
        u.a(u.pal.modal_bg, 1.0),
        u.a(u.pal.telemetry.popover_border, 0.38),
    );
    let sh = u.col(0.0).id(id).w(u.px(w));
    let sh = sh.surface_a(bg, bd, r * u.s).overflow_hidden();
    let sh = sh.on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());
    sh.child(body).child(u.div_h(0.65)).child(foot)
}

pub fn render_statusline(view: &Ws, pal: &ThemePalette, cx: &mut Context<Ws>) -> impl IntoElement {
    let u = Ui::new(view.coordinator.settings.ui_scale.max(0.75), pal);
    let (lpad, min_x) = pick(view.is_window_fullscreen, (16.0, 0.0), (78.0, 74.0));
    let rpad = pick(view.route == MR::Dashboard, 14.0, 12.0);
    let h = px((36.0 * u.s).round());
    let sh = u.row(0.0).id("workspace-titlebar").w_full().h(h);
    let sh = sh.relative().bg(rgb(pal.topbar_bg)).border_b_1();
    let sh = sh.border_color(u.a(pal.border_subtle, 0.72));
    let sh = sh.on_click(move |ev, w, _| handle_titlebar_double_click(ev, min_x, None, w));
    let (tid, tic) = ("toolbar-toggle-sidebar", ic!("sidebar-left"));
    let clk = on_stop(cx, |v, cx| v.toggle_sidebar(cx));
    let tog = tbtn(u, tid, tic, 13.5, false).on_click(clk);
    if view.route == MR::Dashboard {
        let lbl = u.sb("Dashboard", 12.0, pal.text_secondary);
        let lw = u.row(8.0).id("statusline-left-wing").child(tog).child(lbl);
        return sh.pl(px(lpad)).pr(px(rpad)).child(lw).into_any_element();
    }
    let now = Local::now().timestamp();
    let eff_w = view.last_window_width.max(1100.0) / u.s;
    let l = left_wing(view, u, tog, eff_w >= 1320.0, cx);
    let m = center_cap(view, u, now, eff_w >= 1460.0, cx);
    let r = right_wing(view, u, cx);
    let lw = div()
        .flex()
        .flex_row()
        .f1()
        .h_full()
        .items_center()
        .justify_start()
        .overflow_hidden()
        .child(l.f1().overflow_hidden().pl(px(lpad)));
    let cw = div()
        .flex()
        .flex_row()
        .fs0()
        .h_full()
        .items_center()
        .justify_center()
        .child(m);
    let rw = div()
        .flex()
        .flex_row()
        .f1()
        .h_full()
        .items_center()
        .justify_end()
        .overflow_hidden()
        .child(r.fs0().pr(px(rpad)));
    sh.gap(u.px(8.0))
        .child(lw)
        .child(cw)
        .child(rw)
        .into_any_element()
}

fn left_wing(v: &Ws, u: Ui<'_>, tog: Stateful<Div>, wide: bool, cx: &Context<Ws>) -> Stateful<Div> {
    let (coord, p) = (&v.coordinator, u.pal);
    let deck = (v.route == MR::ProjectDeck)
        .then(|| v.current_deck_root(cx))
        .flatten();
    let act_p = if let Some(ref r) = deck {
        let rs = r.to_string_lossy();
        coord.projects.iter().find(|pr| pr.path == rs.as_ref())
    } else {
        let ap = coord
            .active_session()
            .and_then(|s| coord.projects.iter().find(|pr| pr.path == s.project_path));
        ap.or_else(|| coord.visible_projects().first().copied())
            .or_else(|| coord.projects.first())
    };
    let dname = deck
        .as_ref()
        .and_then(|r| r.file_name().map(|n| n.to_string_lossy().into_owned()));
    let pname = dname
        .or_else(|| act_p.map(|pr| pr.name.clone()))
        .unwrap_or_else(|| "workspace".into());
    let dirty = act_p.is_some_and(|pr| pr.git_dirty_count > 0);
    let act_sid = coord.active_session_id.as_deref();
    let is_bg_w = |s: &&ManagedSession| {
        Some(s.id.as_str()) != act_sid
            && s.effective_agent_kind() != AK::Shell
            && s.state.is_waiting()
    };
    let bg_wait = coord.visible_sessions().into_iter().filter(is_bg_w).count();
    let br_el = wide
        .then(|| act_p.and_then(|pr| pr.git_branch.clone()))
        .flatten()
        .map(|br| {
            let (lbl, col) = (
                pick(dirty, format!("{br}*"), br),
                pick(dirty, p.warning, p.text_muted),
            );
            let ic = u.icon(ic!("git-branch"), 10.0, p.text_muted);
            u.row(3.0).child(ic).child(u.mono(lbl, 10.5, col).nw())
        });
    let proj_el = coord.settings.statusline.show_git.then(|| {
        let bg = pick(
            deck.is_some(),
            u.a(p.telemetry.project_badge, 0.14),
            u.a(0, 0.0),
        );
        let el = u
            .row(5.0)
            .id("statusline-left-project")
            .rbg(u, 5.5, 2.0, 4.5, bg);
        let clk = on_stop(cx, |v, cx| v.toggle_project_deck(None, None, cx));
        let pn = u.mono(format!("[{pname}]"), 11.5, p.telemetry.project_badge).nw();
        el.fs0().hov(p).on_click(clk).child(pn).children(br_el)
    });
    let show_active_agent = v.route != MR::MissionControl
        && deck.as_ref().is_none_or(|r| {
            coord
                .active_session()
                .is_some_and(|s| s.project_path == r.to_string_lossy().as_ref())
        });
    let sess_el = show_active_agent
        .then(|| {
            coord
                .active_session()
                .and_then(statusline_active_session_title)
        })
        .flatten()
        .map(|(title, is_shell_path)| {
            let tip = truncate_statusline_tooltip(&title, 64);
            let lbl = if is_shell_path {
                u.mono(title, 11.0, p.text_secondary)
            } else {
                u.c(title, 11.5, p.text_primary).font_weight(FW::MEDIUM)
            };
            let el = lbl.id("statusline-left-active-agent").pl(u.px(1.0)).ellip();
            sl_tip(el, &tip, u)
        });
    let sess_div = (proj_el.is_some() && sess_el.is_some()).then(|| sdiv(u).fs0());
    let wait_el = (wide && bg_wait > 0).then(|| {
        let lang = coord.settings.language;
        let msg = I18n::global().format(lang, "sidebar.dock.waiting", &[&bg_wait.to_string()]);
        let el = u
            .c(format!("● {msg}"), 10.0, p.warning)
            .id("statusline-fleet-waiting");
        el.fs0()
            .nw()
            .pill(u, 6.5, 1.5, p.warning, 0.18, 0.45)
            .on_click(on_stop(cx, |v, cx| {
                if v.coordinator.jump_next_attention() {
                    v.can_jump_back_attention = true;
                    if v.route == MR::SplitWorkspace {
                        v.sync_split_deck_root_to_active_session(cx);
                        v.focus_split_pane(
                            crate::split_workspace::SplitPaneFocus::Agent,
                            None,
                            cx,
                        );
                    } else {
                        v.route = MR::Workspace;
                    }
                }
            }))
    });
    let lw = u.row(6.0).id("statusline-left-wing").child(tog);
    lw.children(proj_el)
        .children(sess_div)
        .children(sess_el)
        .children(wait_el)
}

fn cap_quota(u: Ui<'_>, q: QuotaWindowSample, now: i64) -> Div {
    let qc = qcol(q.used_percent, u.pal);
    let cd = fmt_cd(q.resets_at_epoch, now).map(|r| u.m(r, 11.0));
    let ring = render_quota_ring(q.used_percent, qc, u.pal.telemetry.ring_track, 12.0 * u.s);
    let lbl = u.sb(q.label, 11.0, u.pal.text_primary);
    let pct = tb(u, format!("{}%", q.used_percent), 11.0, qc);
    u.row(4.0)
        .nw()
        .child(ring)
        .children([lbl, pct])
        .children(cd)
}

fn center_cap(v: &Ws, u: Ui<'_>, now: i64, ext: bool, cx: &Context<Ws>) -> AnyElement {
    let (coord, p) = (&v.coordinator, u.pal);
    let (cfg, lang) = (&coord.settings.statusline, coord.settings.language);
    if v.route == MR::MissionControl {
        let vs = coord.visible_sessions();
        let cnt = |f: fn(&SS) -> bool| {
            vs.iter()
                .filter(|s| s.effective_agent_kind() != AK::Shell && f(&s.state))
                .count()
        };
        let (w, r) = (cnt(SS::is_waiting), cnt(SS::is_running));
        let fb = pick(
            r > 0,
            (p.running, format!("{r} Running")),
            (p.ready, "All Ready".into()),
        );
        let (dc, txt) = pick(w > 0, (p.warning, format!("{w} Waiting")), fb);
        let bd = u.a(p.border_subtle, 0.55);
        let sh = u.row(6.0).id("statusline-matrix-capsule").cap(u, 11.0, bd);
        let kids = [u.dot(6.0, dc), u.sec(txt, 11.0).font_weight(FW::MEDIUM)];
        return sh.children(kids).into_any_element();
    }
    let sess = coord.active_session();
    let (kind, base, eff) = model_info(sess, true);
    let cap_btn = |id: &'static str, g: f32, bd: Hsla, ha_h: f32| {
        let clk = on_stop(cx, |v, _| {
            v.show_telemetry_popover = !v.show_telemetry_popover;
            (v.show_system_popover, v.show_app_menu_popover) = (false, false);
        });
        let hov = u.a(p.accent, ha_h);
        let el = u.row(g).id(id).cap(u, 12.0, bd).cursor_pointer();
        el.hover(move |s| s.border_color(hov)).on_click(clk)
    };
    if kind == AK::Shell {
        let bd = u.a(p.border_subtle, 0.55);
        let sh = cap_btn("statusline-shell-identity", 6.0, bd, 0.50);
        let ic = mark(AK::Shell, 13.0 * u.s, p);
        let lbl = u.mono(base, 11.0, p.text_secondary);
        return sh.child(ic).child(lbl).into_any_element();
    }

    let is_run = sess.is_some_and(|s| s.state.is_running());
    let is_wait = sess.is_some_and(|s| s.state.is_waiting());
    let frame = (v.anim_tick as usize / 2) % STATUS_SPINNER_RING_ORDER.len();
    let scol = pick(is_run, p.running, pick(is_wait, p.warning, p.ready));
    let toks = sess.map_or(0, |s| s.total_tokens());
    let cost = sess.map_or(0, |s| s.cost_microusd);
    let tps = sess.map_or(0.0, |s| s.last_measured_tps);
    let no_price = |s: &ManagedSession| {
        !s.model.trim().is_empty()
            && PricingCatalog::global()
                .lookup_with_match(&s.model)
                .is_none()
    };
    let unp = toks > 0 && cost == 0 && sess.is_some_and(no_price);

    let mut ks: Vec<Div> = Vec::with_capacity(7);
    if cfg.show_status || cfg.show_model {
        let ind = cfg.show_status.then(|| {
            if is_run {
                render_status_matrix_spinner(frame, scol, 13.5 * u.s).into_any_element()
            } else {
                u.c("●", 9.5, scol).into_any_element()
            }
        });
        let m_el = cfg
            .show_model
            .then(|| u.sb(base, 11.5, p.telemetry.model).nw());
        let e_el = cfg.show_model.then_some(eff).flatten().map(|b| {
            tb(u, b, 8.5, p.telemetry.effort_fg)
                .pad(4.5 * u.s, 0.5 * u.s)
                .tint(p.telemetry.effort_bg, 0.14, 0.34, 3.5 * u.s)
        });
        let r = u.row(5.5).children(ind).child(mark(kind, 13.5 * u.s, p));
        ks.push(r.children(m_el).children(e_el));
    }
    if cfg.show_quota {
        if let Some(q) = sess.and_then(|s| s.quota_5h.clone()) {
            ks.extend([sdiv(u), cap_quota(u, q, now)]);
        }
        if let Some(q) = sess.filter(|_| ext).and_then(|s| s.quota_7d.clone()) {
            ks.push(cap_quota(u, q, now).ml(u.px(2.0)));
        }
    }
    if ext && (cfg.show_tokens || cfg.show_cost) && toks > 0 {
        let ul = pick(lang == Language::En, "Unpriced", "未定价");
        let tc = [
            cfg.show_tokens.then(|| u.sb(ftok(toks), 11.0, p.telemetry.cost)),
            (cfg.show_tokens && cfg.show_cost && (cost > 0 || unp)).then(|| u.m("·", 11.0)),
            (cfg.show_cost && cost > 0).then(|| u.sb(fcost(cost), 11.0, p.telemetry.cost)),
            (cfg.show_cost && unp).then(|| u.c(ul, 11.0, p.warning).font_weight(FW::MEDIUM)),
        ];
        ks.extend([sdiv(u), u.row(4.5).nw().children(tc.into_iter().flatten())]);
    }
    if cfg.show_tps && tps >= 0.1 {
        ks.extend([
            sdiv(u),
            u.sb(format!("{tps:.1} t/s"), 11.0, p.telemetry.speed).nw(),
        ]);
    }
    let pop = v.show_telemetry_popover;
    let bd = u.a(
        pick(pop, p.cyan, p.telemetry.capsule_border),
        pick(pop, 0.72, pick(p.is_light(), 0.75, 0.42)),
    );
    let el = cap_btn("statusline-telemetry-capsule", 8.5, bd, 0.62);
    el.children(ks).into_any_element()
}

fn right_wing(v: &Ws, u: Ui<'_>, cx: &Context<Ws>) -> Div {
    let (coord, p) = (&v.coordinator, u.pal);
    let en = coord.settings.language == Language::En;
    let s = v.update_snapshot();
    let upd_spec: Option<(String, u32)> = match s.phase {
        snaildock_domain::UpdatePhase::Downloading => {
            let lbl = if s.expected_bytes > 0 {
                let pct = ((s.downloaded_bytes.min(s.expected_bytes) as f64
                    / s.expected_bytes as f64)
                    * 100.0)
                    .round() as u8;
                format!("{} {pct}%", pick(en, "DL", "下载"))
            } else {
                pick(en, "Downloading…", "下载更新中…").into()
            };
            Some((lbl, p.accent))
        }
        snaildock_domain::UpdatePhase::Verifying
        | snaildock_domain::UpdatePhase::Staging
        | snaildock_domain::UpdatePhase::Preparing
        | snaildock_domain::UpdatePhase::Activating
        | snaildock_domain::UpdatePhase::Observing
        | snaildock_domain::UpdatePhase::Installing
        | snaildock_domain::UpdatePhase::Recovering => {
            Some((pick(en, "Updating…", "更新中…").into(), p.accent))
        }
        snaildock_domain::UpdatePhase::AwaitingShellRestart => {
            Some((pick(en, "↻ Restart Shell", "↻ 重启外壳").into(), p.accent))
        }
        snaildock_domain::UpdatePhase::RecoveryRequired => {
            Some((pick(en, "⚠ Recovery", "⚠ 需恢复").into(), p.danger))
        }
        snaildock_domain::UpdatePhase::PartialCompatible => {
            Some((pick(en, "⚠ Partial Update", "⚠ 部分热更新").into(), p.warning))
        }
        snaildock_domain::UpdatePhase::WaitingSafe => {
            Some((pick(en, "⏳ Update Waiting", "⏳ 待切换").into(), p.warning))
        }
        snaildock_domain::UpdatePhase::RuntimeCommitted if s.bundle_sync_pending => {
            Some((pick(en, "⚠ Sync Pending", "⚠ 磁盘待同步").into(), p.warning))
        }
        _ if s.partial_compatible => {
            Some((pick(en, "⚠ Partial Update", "⚠ 部分热更新").into(), p.warning))
        }
        _ if s.bundle_sync_pending => {
            Some((pick(en, "⚠ Sync Pending", "⚠ 磁盘待同步").into(), p.warning))
        }
        _ if s.shell_restart_required => {
            Some((pick(en, "↻ Restart Shell", "↻ 重启外壳").into(), p.accent))
        }
        _ => crate::remote_hooks::actionable_update_release(&s).map(|a| {
            let cur_app = s
                .runtime_components
                .iter()
                .find(|c| c.role == "app" || c.role == "shell");
            let cur_ver = cur_app
                .map(|c| c.version.as_str())
                .unwrap_or(env!("CARGO_PKG_VERSION"));
            let cur_build = cur_app
                .map(|c| c.build)
                .unwrap_or_else(snaildock_domain::compiled_build_number);
            let (_, ver_lbl) =
                crate::remote_hooks::format_update_version_transition(cur_ver, cur_build, a);
            (
                format!("↑ {ver_lbl} {}", pick(en, "Update", "热更新")),
                p.ready,
            )
        }),
    };
    let upd_el = upd_spec.map(|(lbl, col)| {
        let clk = on_stop(cx, |v, cx| v.check_and_apply_hot_update(true, cx));
        let el = u
            .row(0.0)
            .id("statusline-hot-update-pill")
            .pill(u, 7.5, 2.5, col, 0.18, 0.46);
        el.txt_sb(10.5 * u.s, col)
            .hover(move |s| s.bg(ha(col, 0.28)))
            .on_click(clk)
            .child(lbl)
    });
    let n_lbl = |bps: f64, hex: u32, pfx: &str| {
        let lo = pick(bps >= 32.0, u.a(hex, 0.72), ha(p.text_muted, 1.0));
        let c = pick(bps >= 1024.0, ha(hex, 1.0), lo);
        let txt = format!("{pfx}{}", format_net_rate_compact(bps));
        u.mono(txt, 10.5, hex)
            .font_weight(FW::SEMIBOLD)
            .text_color(c)
    };
    let sys_el = coord.settings.statusline.show_system_metrics.then(|| {
        let m = &coord.metrics;
        let bg = pick(v.show_system_popover, u.a(p.accent, 0.16), u.a(0, 0.0));
        let clk = on_stop(cx, |v, _| {
            v.show_system_popover = !v.show_system_popover;
            let act =
                v.show_system_popover && v.win_track.window_active && !v.is_effectively_occluded();
            v.coordinator.metrics.set_network_monitoring_active(act);
            (v.show_telemetry_popover, v.show_app_menu_popover) = (false, false);
        });
        let pill = u
            .row(4.5)
            .id("statusline-sys-metrics")
            .rbg(u, 6.0, 2.0, 6.0, bg);
        let sp = spark(u, &m.cpu_history, 16, 28.0, 13.0);
        let cpu = u.sb(format!("{:.0}%", m.cpu_percent), 11.0, p.telemetry.window);
        let tail = [
            u.m("· MEM", 10.0),
            u.sb(format!("{:.1}G", m.mem_used_gib), 11.0, p.telemetry.mem_value),
            u.m("·", 10.0),
            n_lbl(m.net_down_bps, p.telemetry.net_down, "↓"),
            n_lbl(m.net_up_bps, p.telemetry.net_up, "↑"),
        ];
        pill.hov(p)
            .on_click(clk)
            .children([u.m("CPU", 10.0), cpu])
            .child(sp)
            .children(tail)
    });
    let split_el = (v.route != MR::MissionControl && v.route != MR::Dashboard).then(|| {
        let lang = coord.settings.language;
        let tr = |k: &'static str| I18n::global().get(lang, k);
        let layout = coord.settings.split_workspace_layout;
        let in_split = v.route == MR::SplitWorkspace;
        let main_ic = split_layout_icon_path(layout);
        if !in_split {
            let clk = on_stop(cx, |v, cx| v.toggle_split_workspace(None, cx));
            let b = tbtn(u, "toolbar-toggle-split", main_ic, 14.0, false).on_click(clk);
            sl_tip(b, tr("split.tooltip.open"), u).into_any_element()
        } else {
            let sub = |id: &'static str, ic: &'static str, sz: f32, col: u32, act: bool| {
                let bg = pick(act, u.a(p.accent, 0.22), u.a(0, 0.0));
                let el = u.center().id(id).wh(20.0 * u.s, 19.0 * u.s).fs0();
                el.rounded(u.px(4.5))
                    .bg(bg)
                    .cursor_pointer()
                    .hover(move |s| s.bg(u.a(p.accent, 0.26)))
                    .child(u.icon(ic, sz, col))
            };
            let b_tog = sub("toolbar-toggle-split", main_ic, 13.5, p.accent, true)
                .on_click(on_stop(cx, |v, cx| v.toggle_split_workspace(None, cx)));
            let b_tog = sl_tip(b_tog, tr("split.tooltip.exit"), u);

            let ori_ic = split_orientation_toggle_icon_path(layout);
            let ori_tip = pick(
                layout.is_horizontal(),
                tr("split.tooltip.toVertical"),
                tr("split.tooltip.toHorizontal"),
            );
            let b_ori = sub(
                "toolbar-split-orientation",
                ori_ic,
                13.0,
                p.text_primary,
                false,
            )
            .on_click(on_stop(cx, |v, cx| v.toggle_split_workspace_orientation(cx)));
            let b_ori = sl_tip(b_ori, ori_tip, u);

            let swp_ic = split_swap_icon_path(layout);
            let swp_tip = pick(
                layout.is_horizontal(),
                tr("split.tooltip.swapH"),
                tr("split.tooltip.swapV"),
            );
            let b_swp = sub("toolbar-split-swap", swp_ic, 12.5, p.text_primary, false)
                .on_click(on_stop(cx, |v, cx| v.swap_split_workspace_panes(cx)));
            let b_swp = sl_tip(b_swp, swp_tip, u);

            u.row(2.0)
                .id("toolbar-split-controls")
                .fs0()
                .p(u.px(1.5))
                .surface_a(u.a(p.accent, 0.11), u.a(p.accent, 0.36), 6.0 * u.s)
                .children([b_tog, b_ori, b_swp])
                .into_any_element()
        }
    });
    let pr_el = (v.route != MR::MissionControl).then(|| {
        let on = v.active_drawer == Some(ActiveDrawer::Prompts);
        let clk = on_stop(cx, |v, cx| v.toggle_drawer(ActiveDrawer::Prompts, cx));
        tbtn(u, "toolbar-drawer-prompts", ic!("history"), 13.0, on).on_click(clk)
    });
    u.row(6.0)
        .children(upd_el)
        .children(sys_el)
        .children(split_el)
        .children(pr_el)
}

fn status_matrix_spinner_metrics(h: f32) -> (f32, f32, f32) {
    let gap = (h * (1.5 / 13.5)).max(1.2);
    let cell = ((h - 2.0 * gap) / 3.0).max(2.5);
    (2.0 * cell + gap, cell, gap)
}
/// Crisp 2×3 rotating square-matrix running spinner matched to the `13.5 * scale` Agent mark height.
pub(crate) fn render_status_matrix_spinner(frame: usize, hex: u32, h: f32) -> impl IntoElement {
    let (w_px, cell, gap) = status_matrix_spinner_metrics(h);
    let (n, st) = (STATUS_SPINNER_RING_ORDER.len(), cell + gap);
    let (hd, md, tl) = (frame % n, (frame + n - 1) % n, (frame + n - 2) % n);
    cv(move |b, win| {
        let [ox, oy, bw, bh] = br(b);
        let sx = ox + (bw.max(w_px) - (2.0 * cell + gap)) * 0.5;
        let sy = oy + (bh.max(h) - (3.0 * cell + 2.0 * gap)) * 0.5;
        let rad = (cell * 0.22).max(0.6);
        win.paint_layer(b, |w| {
            for (i, &(c, r)) in STATUS_SPINNER_RING_ORDER.iter().enumerate() {
                let a = pick(i == hd, 1.0, pick(i == md, 0.78, pick(i == tl, 0.46, 0.15)));
                let (x, y) = (sx + c as f32 * st, sy + r as f32 * st);
                rq(w, [x, y, cell, cell, rad], ha(hex, a));
            }
        });
    })
    .wh(w_px, h)
    .fs0()
}

type QuotaRingCacheEntry = ([u32; 4], u8, Option<GPath<Pixels>>, Option<GPath<Pixels>>);
type CpuSparklineCacheEntry = ([u32; 4], u64, Option<GPath<Pixels>>, Option<GPath<Pixels>>);

thread_local! {
    static QUOTA_RING_PATH_CACHE: RefCell<Vec<QuotaRingCacheEntry>> = const { RefCell::new(Vec::new()) };
    static CPU_SPARKLINE_PATH_CACHE: RefCell<Option<CpuSparklineCacheEntry>> = const { RefCell::new(None) };
}

fn render_quota_ring(used_pct: u8, ring_hex: u32, track_hex: u32, sz: f32) -> impl IntoElement {
    let frac = (used_pct as f32 / 100.0).clamp(0.04, 1.0);
    cv(move |b, win| {
        let [ox, oy, bw, bh] = br(b);
        let gk = [ox, oy, bw, bh].map(f32::to_bits);
        let (tp, ap) = QUOTA_RING_PATH_CACHE.with(|cell| {
            let mut cache = cell.borrow_mut();
            if let Some((_, _, tp, ap)) =
                cache.iter().find(|(k, p, _, _)| *k == gk && *p == used_pct)
            {
                return (tp.clone(), ap.clone());
            }
            let (cx, cy, r) = (ox + bw * 0.5, oy + bh * 0.5, (bw.min(bh) * 0.38).max(3.6));
            let arc = |sw, segs, st: f32, sweep: f32| {
                let pts = (0..=segs).map(|i| {
                    let a = st + i as f32 / segs as f32 * sweep;
                    point(px(cx + r * a.cos()), px(cy + r * a.sin()))
                });
                stroke_pts(sw, pts)
            };
            let segs = ((24.0 * frac).ceil() as usize).max(2);
            let (t, a) = (
                arc(1.35, 24, 0.0, TAU),
                arc(1.65, segs, -PI * 0.5, frac * TAU),
            );
            if cache.len() >= 8 {
                cache.remove(0);
            }
            cache.push((gk, used_pct, t.clone(), a.clone()));
            (t, a)
        });
        paint2(win, b, (tp, ha(track_hex, 0.42)), (ap, ha(ring_hex, 0.96)));
    })
    .wh(sz, sz)
}

/// Compute normalized vertical positions in `[0.08, 0.96]` for CPU sparkline samples (`0..=100`).
pub(crate) fn normalize_cpu_sparkline_samples(samples: &[f32]) -> Vec<f32> {
    if samples.is_empty() {
        return Vec::new();
    }
    let (mut lo, mut hi) = (f32::INFINITY, f32::NEG_INFINITY);
    for &r in samples {
        let v = r.clamp(0.0, 100.0);
        (lo, hi) = (lo.min(v), hi.max(v));
    }
    let (mid, span) = ((lo + hi) * 0.5, (hi - lo).max(6.0));
    let ctr = 0.42 + 0.36 * (mid / 100.0).clamp(0.0, 1.0);
    samples
        .iter()
        .map(|&r| (ctr + ((r.clamp(0.0, 100.0) - mid) / span) * 0.76).clamp(0.08, 0.96))
        .collect()
}

fn spark(u: Ui<'_>, hist: &VecDeque<f32>, n: usize, w_px: f32, h_px: f32) -> impl IntoElement {
    let start = hist.len().saturating_sub(n);
    let samples: Vec<f32> = hist.range(start..).copied().collect();
    let mut h = DefaultHasher::new();
    samples.len().hash(&mut h);
    for &s in &samples {
        s.to_bits().hash(&mut h);
    }
    let shash = h.finish();
    let col = u.pal.telemetry.window;
    cv(move |b, win| {
        if samples.is_empty() {
            return;
        }
        let [ox, oy, bw, bh] = br(b);
        let (w, h) = (bw.max(12.0), bh.max(8.0));
        let gkey = [ox, oy, w, h].map(f32::to_bits);
        let (fp, lp) = CPU_SPARKLINE_PATH_CACHE.with(|cell| {
            let mut br = cell.borrow_mut();
            if let Some((_, _, fp, lp)) = br
                .as_ref()
                .filter(|(gk, sh, _, _)| *gk == gkey && *sh == shash)
            {
                return (fp.clone(), lp.clone());
            }
            let norms = normalize_cpu_sparkline_samples(&samples);
            if norms.is_empty() {
                return (None, None);
            }
            let sx = pick(norms.len() > 1, w / (norms.len() - 1).max(1) as f32, w);
            let mut pts: Vec<_> = norms
                .iter()
                .enumerate()
                .map(|(i, &nm)| point(px(ox + i as f32 * sx), px(oy + h - (1.0 + nm * (h - 2.0)))))
                .collect();
            if pts.len() == 1 {
                pts.push(point(px(ox + w), pts[0].y));
            }
            let mut fpb = PathBuilder::fill();
            fpb.move_to(point(px(ox), px(oy + h)));
            for &p in &pts {
                fpb.line_to(p);
            }
            fpb.line_to(point(px(ox + w), px(oy + h)));
            fpb.close();
            let res = (fpb.build().ok(), stroke_pts(1.25, pts));
            *br = Some((gkey, shash, res.0.clone(), res.1.clone()));
            res
        });
        paint2(win, b, (fp, ha(col, 0.24)), (lp, ha(col, 0.92)));
    })
    .wh(w_px * u.s, h_px * u.s)
}

/// Telemetry Usage Popover
pub fn render_telemetry_popover(
    view: &Ws,
    p: &ThemePalette,
    cx: &mut Context<Ws>,
) -> impl IntoElement {
    let coord = &view.coordinator;
    let sc = coord.settings.ui_scale.max(0.75);
    let l = coord.settings.language;
    let now = Local::now().timestamp();
    let (u, m, s) = (Ui::new(sc, p), p.text_muted, coord.active_session());
    let (kind, base, eff) = model_info(s, false);
    let state = s.map_or(SS::Ready, |x| x.state.clone());
    let st_hex = state_col(&state, p);

    let wcap = s.map_or(0, |x| x.context_window_capacity);
    let toks = s.map_or(0, |x| x.total_tokens());
    let cost = s.map_or(0, |x| x.cost_microusd);
    let tps = s.map_or(0.0, |x| x.last_measured_tps);
    let cache = s.map_or(0.0, |x| x.cache_hit_pct());
    let cread = s.map_or(0, |x| x.last_turn_cache_read);
    let tout = s.map_or(0, |x| x.last_turn_output_tokens);
    let pcnt = s.map_or(0, |x| x.prompts.len());
    let (hc, ht, hs, has_c) = (cost > 0, toks > 0, tps >= 0.1, toks > 0 && cache > 0.0);
    let elapsed = s.map_or_else(|| "0s".into(), |x| fmt_elapsed(x.created_at, now));
    let (tok_n, tok_u) = pick(ht, split_tokens_num_and_unit(toks), ("—".into(), ""));
    let dash = |b: bool, v: String| pick(b, v, "—".into());
    let cost_n = dash(hc, format!("{:.2}", cost as f64 / 1e6));
    let spd_n = dash(hs, format!("{tps:.1}"));
    let cache_n = dash(has_c, format!("{cache:.0}"));
    let wcap_s = dash(wcap > 0, ftok(wcap));

    let eff_el = eff.map(|b| {
        tb(u, b, 9.5, p.telemetry.popover_effort)
            .rbg(u, 5.0, 1.0, 4.0, u.a(p.telemetry.effort_bg, 0.14))
    });
    let ibd = u.a(agent_brand_hex(kind, p), 0.42);
    let ibox = u.center().wh(34.0 * sc, 34.0 * sc).fs0();
    let ibox = ibox
        .surface_a(u.a(p.capsule_bg, 1.0), ibd, 9.0 * sc)
        .child(mark(kind, 18.0 * sc, p));
    let b_el = u.b(base, 15.0).nw().text_ellipsis();
    let hl = u.row(6.0).overflow_hidden().child(b_el).children(eff_el);
    let st_el = u.sb(state.localized_compact(l), 11.0, st_hex);
    let hr = u.row(4.5).fs0().children([u.dot(6.0, st_hex), st_el]);
    let et = I18n::format_template(tk!(l, "elapsed"), &[&elapsed]);
    let sub = format!("{} · {et}", kind.display_name());
    let htop = btw(hl, hr).gap(u.px(6.0));
    let hcol = u.col(2.5).f1().children([htop, u.sec(sub, 11.0)]);
    let hdr = u.row(10.0).w_full().children([ibox, hcol]);

    let kpi = |hdr: Div, pf: &str, val: String, un: &str, col: u32, big: bool| {
        let (vsz, usz, uw, g, pb) = pick(
            big,
            (19.0, 11.5, FW::MEDIUM, 2.5, 1.5),
            (15.5, 11.0, FW::NORMAL, 2.0, 1.0),
        );
        let tl = |t: String, sz: f32, w: FW| {
            div()
                .txt(sz * sc, col)
                .font_weight(w)
                .line_height(u.px(sz))
                .child(t)
        };
        let pe = (!pf.is_empty()).then(|| tl(pf.into(), 13.0, FW::SEMIBOLD).pb(u.px(1.5)));
        let ue = (!un.is_empty()).then(|| tl(un.into(), usz, uw).pb(u.px(pb)));
        let vr = div().flex().flex_row().items_end().gap(u.px(g));
        let vr = vr
            .children(pe)
            .child(tl(val, vsz, FW::BOLD).nw())
            .children(ue);
        let bc = u.a(col, 0.72);
        let bar = big.then(|| div().wh(18.0 * sc, 2.0 * sc).rounded_full().bg(bc));
        u.col(pick(big, 4.0, 3.0))
            .f1()
            .children([hdr, vr])
            .children(bar)
    };
    let cm = |b, c| pick(b, c, m);
    let (l1, l2, l3) = (tk!(l, "cost"), "Tokens", tk!(l, "speed"));
    let (c1, c2, c3) = (
        cm(hc, p.telemetry.cost),
        cm(ht, p.telemetry.tokens),
        cm(hs, p.telemetry.speed_kpi),
    );
    let r1 = [
        (l1, pick(hc, "$", ""), cost_n, "", c1),
        (l2, "", tok_n, tok_u, c2),
        (l3, "", spd_n, pick(hs, "t/s", ""), c3),
    ];
    let kpi_r1 = frow()
        .items_start()
        .children(r1.map(|(lb, pf, v, un, c)| kpi(u.m(lb, 10.5), pf, v, un, c, true)));
    let ksm = |h, v, un, c| kpi(h, "", v, un, c, false);
    let (l4, l5, l6) = (
        tk!(l, "cacheRate"),
        tk!(l, "prompts"),
        tk!(l, "modelWindow"),
    );
    let chev = u.icon(ic!("chevron-right"), 10.0, m);
    let p_hdr = u.row(3.0).child(u.m(l5, 10.5)).child(chev);
    let (cu, cc) = (pick(has_c, "%", ""), cm(has_c, p.telemetry.cache));
    let k4 = ksm(u.m(l4, 10.5), cache_n, cu, cc);
    let open_p = on_click(cx, |v| {
        v.show_telemetry_popover = false;
        v.active_drawer = Some(ActiveDrawer::Prompts);
    });
    let k5 = ksm(p_hdr, pcnt.to_string(), tk!(l, "promptsUnit"), p.telemetry.prompts)
        .id("telemetry-popover-open-prompts")
        .cursor_pointer()
        .on_click(open_p);
    let k6 = ksm(u.m(l6, 10.5), wcap_s, "", p.telemetry.window);
    let kpi_r2 = frow().items_start().child(k4).child(k5).child(k6);

    let fast = tk!(l, "paceFastShort");
    let mut q_rows = Vec::new();
    if let Some(x) = s {
        for (qo, sec) in [(&x.quota_5h, 5 * 3600), (&x.quota_7d, 7 * 86_400)] {
            if let Some(q) = qo {
                q_rows.push(quota_row(u, q, sec, now, fast));
            }
        }
    }
    let kbox = u
        .col(10.0)
        .w_full()
        .children([kpi_r1, u.div_h(0.35), kpi_r2]);
    let mut bkids = vec![hdr, u.div_h(0.65), kbox];
    if !q_rows.is_empty() {
        bkids.extend([u.div_h(0.65), u.col(10.0).w_full().children(q_rows)]);
    }
    if let Some(sess) = s.filter(|_| kind != AK::Shell) {
        bkids.extend([u.div_h(0.65), ctx_sec(u, l, sess, cx)]);
    }
    let body = u
        .col(12.0)
        .id("telemetry-popover-body")
        .pad(16.0 * sc, 14.0 * sc);
    let body = body.children(bkids);

    let fl = u.row(4.0).children([
        u.m(tk!(l, "turnCacheRead"), 11.0),
        u.sb(ftok(cread), 11.0, p.telemetry.cache),
        u.m("·", 11.0),
        u.m(tk!(l, "turnOutput"), 11.0),
        u.sb(ftok(tout), 11.0, p.telemetry.tokens),
    ]);
    let go_dash = on_click(cx, |v| {
        v.show_telemetry_popover = false;
        v.refresh_dashboard_cache();
        v.route = MR::Dashboard;
    });
    let dash_hov = p.accent_hover;
    let fr = u.sb(tk!(l, "openDashboard"), 11.5, p.accent);
    let fr = fr.id("telemetry-popover-open-dashboard").cursor_pointer();
    let fr = fr.hover(move |s| s.text_color(rgb(dash_hov))).on_click(go_dash);
    let foot = btw(fl, fr)
        .pad(16.0 * sc, 10.0 * sc)
        .bg(u.a(p.topbar_bg, 0.55));
    let card = pop_box(u, "statusline-telemetry-popover", 360.0, 13.0, body, foot);
    let wrap = frow().w_full().pt(u.px(40.0)).justify_center().child(card);
    let close = on_down(cx, |v| v.show_telemetry_popover = false);
    popover_scrim("telemetry-popover-backdrop", close).child(wrap)
}

fn ctx_sec(u: Ui<'_>, l: Language, sess: &ManagedSession, cx: &Context<Ws>) -> Div {
    let wcap = sess.context_window_capacity;
    let used = sess.last_turn_context_tokens;
    let pct = sess.context_fill_pct();
    let ratio = (pct / 100.0).clamp(0.0, 1.0);
    let bcol = pick(
        pct >= 85.0,
        u.pal.danger,
        pick(pct >= 70.0, u.pal.warning, u.pal.telemetry.context_bar),
    );
    let rem = pick(wcap > 0, ftok(wcap.saturating_sub(used)), "—".into());
    let handoff_chip = {
        let sid = sess.id.clone();
        let col = u.pal.telemetry.speed;
        let lbl = I18n::global()
            .get(l, "handoff.telemetry.handoffShort")
            .to_string();
        let el = u
            .sb(lbl, 10.0, col)
            .id("telemetry-popover-handoff")
            .pad(6.5 * u.s, 1.5 * u.s);
        let el = el
            .tint(col, 0.14, 0.36, 4.5 * u.s)
            .cursor_pointer()
            .hover(move |s| s.bg(ha(col, 0.25)));
        el.on_click(on_click_cx(cx, move |v, cx| {
            v.show_telemetry_popover = false;
            v.open_handoff_modal(&sid, cx);
        }))
    };
    let cap_el = (wcap > 0).then(|| u.sec(format!("{} / {}", ftok(used), ftok(wcap)), 11.0));
    let hl = u
        .row(6.5)
        .child(u.b(tk!(l, "context"), 12.0))
        .child(handoff_chip)
        .children(cap_el);
    let rem_s = I18n::format_template(tk!(l, "remaining"), &[&rem]);
    let hr = hrow(u, 6.0).children([
        u.sec(rem_s, 11.0),
        tb(u, format!("{pct:.0}%"), 13.0, u.pal.telemetry.context_pct),
    ]);
    let (track_hex, tail_hex, track_a) = (
        u.pal.telemetry.progress_track,
        u.pal.telemetry.speed,
        pick(u.pal.is_light(), 0.85, 0.72),
    );
    let bar = cv(move |b, win| {
        let [ox, oy, bw, bh] = br(b);
        let (w, h) = (bw.max(16.0), bh.max(4.0));
        rq(win, [ox, oy, w, h, h * 0.5], ha(track_hex, track_a));
        if ratio > 0.001 {
            let fw = (w * ratio).clamp(5.0, w);
            rq(win, [ox, oy, fw, h, h * 0.5], ha(bcol, 0.95));
            if fw > 16.0 {
                let tw = (fw * 0.42).min(64.0);
                rq(win, [ox + fw - tw, oy, tw, h, h * 0.5], ha(tail_hex, 0.85));
            }
        }
    })
    .w_full()
    .h(u.px(5.5));
    u.col(7.0).w_full().child(btw(hl, hr)).child(bar)
}

fn quota_row(u: Ui<'_>, q: &QuotaWindowSample, secs: i64, now: i64, fast_txt: &str) -> Div {
    let (pct, s, mbg) = (q.used_percent, u.s, u.pal.modal_bg);
    let qc = qcol(pct, u.pal);
    let ratio = (pct as f32 / 100.0).clamp(0.0, 1.0);
    let elapsed = quota_elapsed_ratio(secs, q.resets_at_epoch, now);
    let fast = is_pace_fast(pct, secs, q.resets_at_epoch, now).then(|| {
        let c = u.pal.warning;
        tb(u, format!("! {fast_txt}"), 9.5, c).rbg(u, 4.5, 0.5, 3.5, u.a(c, 0.20))
    });
    let rst = format_reset_clock_and_countdown(q.resets_at_epoch, now).map(|r| u.sec(r, 11.0));
    let left = hrow(u, 6.5)
        .child(u.b(q.label.clone(), 12.5))
        .children(rst)
        .children(fast);
    let (track_hex, marker_hex, track_a) = (
        u.pal.telemetry.progress_track,
        u.pal.telemetry.progress_marker,
        pick(u.pal.is_light(), 0.85, 0.72),
    );
    let bar = cv(move |b, win| {
        let [ox, oy, bw, bh_r] = br(b);
        let (w, h, bh) = (bw.max(16.0), bh_r.max(9.0), (4.5 * s).max(4.0));
        let by = oy + (h - bh) * 0.5;
        rq(win, [ox, by, w, bh, bh * 0.5], ha(track_hex, track_a));
        if ratio > 0.001 {
            let fw = (w * ratio).clamp(5.0, w);
            rq(win, [ox, by, fw, bh, bh * 0.5], ha(qc, 0.95));
        }
        if let Some(er) = elapsed {
            let dr = 3.5 * s;
            let (cx_d, cy_d) = (ox + (er * w).clamp(dr, (w - dr).max(dr)), oy + h * 0.5);
            for (r, col, a) in [(dr + 1.4, mbg, 0.92), (dr, marker_hex, 0.96)] {
                rq(win, [cx_d - r, cy_d - r, r * 2.0, r * 2.0, r], ha(col, a));
            }
        }
    })
    .w_full()
    .h(u.px(10.0));
    let top = btw(left, tb(u, format!("{pct}%"), 13.0, qc));
    u.col(4.5).w_full().child(top).child(bar)
}

/// System Resource & Active Agent Process Tree Popover
pub fn render_system_metrics_popover(
    view: &Ws,
    p: &ThemePalette,
    cx: &mut Context<Ws>,
) -> impl IntoElement {
    let (coord, m) = (&view.coordinator, &view.coordinator.metrics);
    let sc = coord.settings.ui_scale.max(0.75);
    let l = coord.settings.language;
    let mem_tot = m.mem_total_gib.max(1.0);
    let (u, vis) = (Ui::new(sc, p), coord.visible_sessions());
    let mem_ratio = (m.mem_used_gib / mem_tot).clamp(0.04, 1.0);
    let pids: Vec<i32> = vis
        .iter()
        .filter_map(|s| Some(s.live_pty()?.child_pid()).filter(|&x| x > 0))
        .collect();
    let pmet = m.sample_session_process_metrics(&pids);
    let pnet = m.sample_session_net_rates(&pids);
    let rows: Vec<_> = vis
        .into_iter()
        .take(8)
        .map(|s| {
            let pid = s.live_pty().map_or(0, |pt| pt.child_pid());
            let (kind, sid) = (s.effective_agent_kind(), s.id.clone());
            let proj = Path::new(&s.project_path)
                .file_name()
                .map_or_else(|| s.display_title(), |n| n.to_string_lossy().into_owned());
            let (pc, pr) = pmet.get(&pid).copied().unwrap_or((0.0, 0));
            let (dn, up) = pnet.get(&pid).copied().unwrap_or((0.0, 0.0));
            let stop = matches!(s.state, SS::Stopped(_));
            let fg = pick(stop, p.text_muted, p.text_primary);
            let lbl = format!("{} · {proj}", kind.display_name());
            let name = u.c(lbl, 11.5, fg).overflow_hidden().nw().text_ellipsis();
            let lf = u.row(7.0).f1().overflow_hidden();
            let lf = lf.child(mark(kind, 13.5 * sc, p)).child(name);
            let st_s = format!("{pc:.1}% · {}", fmt_rss(pr));
            let st = u.mono(st_s, 10.5, p.text_secondary);
            let np = net_pair(u, dn, up, true, 9.5, 6.0);
            let rt = u.col(1.5).fs0().items_end().children([st, np]);
            let id = SharedString::from(format!("sys-proc-{sid}"));
            let el = btw(lf, rt).id(id).gap(u.px(8.0)).rbox(u, 6.0, 5.0, 6.0);
            let clk = on_click_cx(cx, move |v, cx| {
                v.show_system_popover = false;
                v.switch_to_agent_workspace(Some(&sid), cx);
            });
            el.hov(p).on_click(clk)
        })
        .collect();

    let mcard = |g: f32| {
        let (bg, bd) = (u.a(p.card_bg, 1.0), u.a(p.border_subtle, 0.65));
        u.col(g)
            .flex_1()
            .p(u.px(10.0))
            .justify_between()
            .surface_a(bg, bd, 8.5 * sc)
    };
    let sp = spark(u, &m.cpu_history, 24, 126.0, 22.0);
    let cpu_v = u.b(format!("{:.1}%", m.cpu_percent), 13.5);
    let cpu_c = mcard(8.0).child(btw(u.m("CPU", 10.5), cpu_v)).child(sp);
    let tot_l = u.m(format!("{mem_tot:.0} GB"), 10.5);
    let m_hdr = btw(u.m(sk!(l, "memory"), 10.5), tot_l);
    let m_bar = u.bar(mem_ratio, 4.5, p.telemetry.tokens, u.a(p.border_subtle, 0.65));
    let mem_c = mcard(5.0).children([m_hdr, u.b(format!("{:.1} GB", m.mem_used_gib), 13.5), m_bar]);
    let np = net_pair(u, m.net_down_bps, m.net_up_bps, false, 10.0, 8.0);
    let hdr = btw(u.b(sk!(l, "title"), 12.0), np);
    let cards = frow().gap(u.px(8.0)).children([cpu_c, mem_c]);
    let empty = rows
        .is_empty()
        .then(|| u.m(sk!(l, "noProcesses"), 11.5).py(u.px(8.0)));
    let ptitle = u.m(sk!(l, "processTreeTitle"), 10.5).pt(u.px(2.0));
    let b = u
        .col(10.0)
        .id("statusline-system-popover-body")
        .p(u.px(14.0));
    let body = b
        .children([hdr, cards, ptitle])
        .children(empty)
        .children(rows);
    let hint = u
        .m(sk!(l, "samplingHint"), 10.0)
        .w_full()
        .pad(14.0 * sc, 7.5 * sc);
    let hint = hint.bg(u.a(p.topbar_bg, 0.55));
    let card = pop_box(u, "statusline-system-popover", 356.0, 12.0, body, hint);
    let card = card.absolute().top(u.px(40.0)).right(u.px(12.0));
    let close = on_down(cx, |v| {
        v.show_system_popover = false;
        v.coordinator.metrics.set_network_monitoring_active(false);
    });
    popover_scrim("system-popover-backdrop", close).child(card)
}

#[cfg(test)]
mod tests {
    use super::{
        format_net_rate_compact, format_statusline_active_session_title,
        normalize_cpu_sparkline_samples, status_matrix_spinner_metrics,
        truncate_statusline_tooltip,
    };

    #[test]
    fn active_session_title_and_tooltip_formatting() {
        assert_eq!(
            format_statusline_active_session_title("许愿式编程").as_deref(),
            Some("许愿式编程")
        );
        assert_eq!(
            format_statusline_active_session_title("  修复 bug \n\t 第一阶段  ").as_deref(),
            Some("修复 bug 第一阶段")
        );
        assert_eq!(format_statusline_active_session_title("   \n\t "), None);
        assert_eq!(truncate_statusline_tooltip("许愿式编程", 10), "许愿式编程");
        assert_eq!(truncate_statusline_tooltip("一二三四五六", 4), "一二三四…");
    }

    #[test]
    fn status_spinner_cpu_sparkline_and_net_rate_formatting() {
        let (w, cell, gap) = status_matrix_spinner_metrics(13.5);
        assert!(
            (3.0 * cell + 2.0 * gap - 13.5).abs() < 1e-4
                && (cell - 3.5).abs() < 1e-4
                && (gap - 1.5).abs() < 1e-4
                && (w - 8.5).abs() < 1e-4
        );

        let span = |xs: &[f32]| {
            xs.iter().copied().fold(f32::NEG_INFINITY, f32::max)
                - xs.iter().copied().fold(f32::INFINITY, f32::min)
        };
        let wave = normalize_cpu_sparkline_samples(&[8.0, 12.0, 15.0, 10.0, 14.0, 9.0, 12.0]);
        let idle = normalize_cpu_sparkline_samples(&[5.0, 5.1, 4.9, 5.0, 5.1]);
        let high = normalize_cpu_sparkline_samples(&[94.0, 95.0, 96.0, 95.0]);
        assert!(span(&wave) > 0.70 && span(&idle) < 0.05);
        assert!(
            high.iter().sum::<f32>() / high.len() as f32
                > idle.iter().sum::<f32>() / idle.len() as f32 + 0.25
        );

        for (v, exp) in [
            (0.0, "0B"),
            (512.0, "512B"),
            (2.5 * 1024.0, "2.5K"),
            (128.4 * 1024.0, "128K"),
            (5.6 * 1024.0 * 1024.0, "5.6M"),
        ] {
            assert_eq!(format_net_rate_compact(v), exp);
        }
    }
}
