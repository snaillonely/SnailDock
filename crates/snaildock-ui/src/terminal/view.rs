use std::path::PathBuf;
use std::sync::Arc;

use gpui::{
    canvas, div, img, prelude::*, px, rgb, transparent_black, AnyElement, App, ClickEvent,
    ClipboardItem, Context, Div, ElementInputHandler, FontWeight, Hsla, InteractiveElement,
    IntoElement, Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    ParentElement, Pixels, Point, ScrollDelta, ScrollWheelEvent, SharedString, Stateful,
    StatefulInteractiveElement, Styled, Window,
};
use snaildock_domain::{AgentKind, HandoffScope, I18n, Language, SessionState};
use snaildock_runtime::{is_review_report_finalized, ManagedSession, ReviewSendBackOutcome};
use snaildock_terminal::{PtyTerminal, TerminalColorPalette};

use super::canvas::{empty_search_matches, paint_terminal_grid, TerminalGridPaintData};
use super::links::{
    is_previewable_local_file, resolve_terminal_link, ResolvedTerminalLink as RLink,
};
use super::text_layout::{
    accumulate_terminal_wheel_lines, effective_cell_width, pixel_to_cell, TERM_PAD_X, TERM_PAD_Y,
};
use crate::icons::render_agent_mark;
use crate::split_workspace::SplitPaneFocus;
use crate::text_input::{render_single_line_input, InputSurfaceId};
use crate::theme::ThemePalette;
use crate::ui_kit::{on_click, on_click_cx, on_click_win, pick, Ui, UiExt};
use crate::workspace::{
    focus_window_for_session, open_file_preview_window, ActiveModal, SnailDockWorkspaceView,
    MainRoute,
};

type Ws = SnailDockWorkspaceView;
type Cx<'a, 'b> = &'a mut Context<'b, Ws>;

macro_rules! tx {
    ($b:expr, h $k:literal) => {
        $b.t(concat!("handoff.banner.", $k))
    };
    ($b:expr, l $k:literal) => {
        $b.t(concat!("handoff.lineage.", $k))
    };
    ($b:expr, r $k:literal) => {
        $b.t(concat!("review.banner.", $k))
    };
}

trait TermExt: Styled + Sized {
    fn abs_fill(self) -> Self {
        self.absolute().inset_0()
    }
    fn ellip(self) -> Self {
        self.overflow_hidden().whitespace_nowrap().text_ellipsis()
    }
    fn bar_pad(self, s: f32, y: f32) -> Self {
        self.w_full().pad(14.0 * s, y * s)
    }
    fn card_a(self, u: Ui<'_>, r: f32) -> Self {
        let bd = u.a(u.pal.border_subtle, 0.8);
        self.surface_a(rgb(u.pal.card_bg).into(), bd, r * u.s)
    }
}
impl<T: Styled + Sized> TermExt for T {}
trait TermHv: InteractiveElement + Styled + Sized {
    fn hov(self, bg: Hsla) -> Self {
        self.cursor_pointer().hover(move |s| s.bg(bg))
    }
}
impl<T: InteractiveElement + Styled + Sized> TermHv for T {}

trait ElExt: ParentElement + Sized {
    fn ch2(self, a: impl IntoElement, b: impl IntoElement) -> Self {
        self.child(a).child(b)
    }
    fn ch3(self, a: impl IntoElement, b: impl IntoElement, c: impl IntoElement) -> Self {
        self.child(a).child(b).child(c)
    }
    fn opt(self, x: Option<impl IntoElement>) -> Self {
        if let Some(e) = x {
            self.child(e)
        } else {
            self
        }
    }
}
impl<T: ParentElement + Sized> ElExt for T {}

fn active_pty(ws: &Ws) -> Option<&Arc<PtyTerminal>> {
    ws.coordinator.active_session().and_then(|s| s.live_pty())
}
fn tr(lang: Language, k: &'static str) -> &'static str {
    I18n::global().get(lang, k)
}
fn clear_sel(ws: &mut Ws) {
    ws.term_is_selecting = false;
    ws.term_selection_session_id = None;
    (ws.term_selection_anchor, ws.term_selection_end) = (None, None);
}
fn vis_to_abs(ws: &Ws, c: (usize, usize)) -> (usize, usize) {
    let r = active_pty(ws).map_or(c.0, |p| p.vis_row_to_abs_line(c.0));
    (r, c.1)
}
fn push_el(v: &mut Vec<AnyElement>, el: impl IntoElement) {
    v.push(el.into_any_element());
}
fn wake_sess(ws: &mut Ws, sid: &str, pfx: &str) {
    if let Err(e) = ws.coordinator.wake_dormant_session(sid) {
        ws.coordinator.show_toast(format!("{pfx}：{e}"));
    }
}
fn copy_sel(ws: &Ws, cx: Cx<'_, '_>) {
    if ws.coordinator.settings.copy_on_select {
        if let Some(s) = ws.selected_terminal_text().filter(|s| !s.is_empty()) {
            cx.write_to_clipboard(ClipboardItem::new_string(s));
        }
    }
}
fn focus_term(ws: &mut Ws, win: &mut Window, blur: bool) {
    (ws.active_modal, ws.active_input_surface) = (None, Some(InputSurfaceId::Terminal));
    ws.split_focused_pane = SplitPaneFocus::Agent;
    ws.reset_cursor_blink();
    (ws.show_system_popover, ws.show_telemetry_popover) = (false, false);
    (ws.show_app_menu_popover, ws.term_context_menu) = (false, None);
    if blur {
        win.blur();
    }
    win.focus(&ws.focus_handle);
}
fn send_mouse(ws: &Ws, press: bool, drag: bool, m: &Modifiers, c: (usize, usize)) -> bool {
    active_pty(ws).is_some_and(|p| {
        p.handle_mouse_event(0, press, drag, m.shift, m.alt, m.control, c.1 + 1, c.0 + 1)
    })
}
fn defer_focus(sid: String, cx: Cx<'_, '_>) {
    cx.defer(move |cx| _ = focus_window_for_session(cx, &sid));
}
fn jump_session(ws: &mut Ws, sid: &str, select: bool, cx: Cx<'_, '_>) {
    if ws.coordinator.is_session_visible(sid) {
        if select {
            ws.coordinator.select_session(sid);
        }
        ws.route = MainRoute::Workspace;
    } else {
        defer_focus(sid.into(), cx);
    }
}
fn handle_send_back(ws: &mut Ws, sid: &str, cx: Cx<'_, '_>) {
    use ReviewSendBackOutcome as Out;
    let (cp, df) = match ws.coordinator.send_review_back_to_parent_checked(sid) {
        Out::InjectedToParent {
            parent_id: p,
            in_other_window: true,
        } => (None, Some(p)),
        Out::InjectedToParent { .. } => {
            ws.route = MainRoute::Workspace;
            return;
        }
        Out::ParentBusyCopied { prompt, .. } | Out::ParentDeletedCopied { prompt } => {
            (Some(prompt), None)
        }
        Out::ParentNotReadyCopied {
            parent_id: p,
            in_other_window: o,
            prompt,
        } => (Some(prompt), o.then_some(p)),
        Out::ReviewInProgress | Out::ParentNotFound => return,
    };
    if let Some(p) = cp {
        cx.write_to_clipboard(ClipboardItem::new_string(p));
    }
    if let Some(id) = df {
        defer_focus(id, cx);
    }
}

#[derive(Clone, Copy)]
struct Geom(f32, f32, usize, usize, usize, usize, f32);

impl Geom {
    fn cell(self, ws: &Ws, pos: Point<Pixels>, rows: usize) -> (usize, usize) {
        let cw = effective_cell_width(ws.measured_char_width, self.0);
        pixel_to_cell(pos, ws.term_canvas_bounds, cw, self.1, rows, self.3)
    }
    fn rel_y(self, ws: &Ws, pos: Point<Pixels>) -> f32 {
        f32::from(pos.y) - f32::from(ws.term_canvas_bounds.origin.y)
    }
    fn in_dock(self, ws: &Ws, pos: Point<Pixels>) -> bool {
        self.5 > 0 && self.rel_y(ws, pos) >= self.6
    }
}

struct StageCtx {
    g: Geom,
    sid: String,
    ver: u64,
    cwd: String,
    root: String,
    links: Arc<Vec<Vec<(usize, usize)>>>,
}

impl StageCtx {
    fn link_at(&self, ws: &Ws, c: (usize, usize)) -> Option<RLink> {
        let tok = active_pty(ws)?.extract_link_at_cell(c.0, c.1)?;
        resolve_terminal_link(&tok, &self.cwd, &self.root)
    }
}

#[derive(Clone, Copy)]
struct B<'a, 'b, 'c>(Ui<'a>, Language, &'b Context<'c, Ws>);

impl<'a, 'b, 'c> B<'a, 'b, 'c> {
    fn t(self, k: &'static str) -> &'static str {
        tr(self.1, k)
    }
    fn on(
        self,
        f: impl Fn(&mut Ws) + 'static,
    ) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
        on_click(self.2, f)
    }
    fn cx(
        self,
        f: impl Fn(&mut Ws, &mut Context<Ws>) + 'static,
    ) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
        on_click_cx(self.2, f)
    }
    fn k(self, id: &'static str, lbl: &str, bg: Hsla) -> Stateful<Div> {
        self.0.btn(id, lbl.to_string(), self.0.pal.text_primary, bg)
    }
    fn g(self, id: &'static str, lbl: &str) -> Stateful<Div> {
        let fg = self.0.pal.text_muted;
        self.0.btn(id, lbl.to_string(), fg, transparent_black())
    }
    fn bar(self, bg: Hsla, bd: Hsla, l: impl IntoElement, r: impl IntoElement) -> Div {
        let d = self.0.between().bar_pad(self.0.s, 6.0).bg(bg);
        d.border_b_1().border_color(bd).ch2(l, r)
    }
}

fn stop_prop<E>(_: &E, _: &mut Window, cx: &mut App) {
    cx.stop_propagation();
}
fn handle_left_down(
    ws: &mut Ws,
    ev: &MouseDownEvent,
    win: &mut Window,
    c: &StageCtx,
    cx: Cx<'_, '_>,
) {
    focus_term(ws, win, true);
    let cell = c.g.cell(ws, ev.position, c.g.2);
    let res = ev.modifiers.platform.then(|| c.link_at(ws, cell)).flatten();
    if let Some(res) = res {
        let msg = match res {
            RLink::Url(url) => {
                snaildock_platform::open_external_url(&url);
                I18n::global().format(
                    ws.coordinator.settings.language,
                    "toast.deck.openedBrowser",
                    &[&url],
                )
            }
            RLink::LocalPath { path, .. } => {
                if ev.modifiers.alt {
                    snaildock_platform::reveal_in_finder(&path);
                } else {
                    snaildock_platform::open_in_default_app(&path);
                }
                let n = path.file_name().and_then(|n| n.to_str());
                let f = n.filter(|s| !s.is_empty());
                let lbl = f.map_or_else(|| path.display().to_string(), str::to_string);
                let verb = pick(ev.modifiers.alt, "已在 Finder 中显示", "已打开");
                format!("{verb} {lbl}")
            }
        };
        ws.coordinator.show_toast(msg);
        return cx.notify();
    }
    let mouse_tracking = active_pty(ws).is_some_and(|p| p.is_mouse_tracking());
    if send_mouse(ws, true, false, &ev.modifiers, cell) {
        ws.term_mouse_captured = true;
        clear_sel(ws);
        return cx.notify();
    }
    ws.term_mouse_captured = false;
    if ev.click_count >= 2 {
        let rng = active_pty(ws).and_then(|p| {
            if ev.click_count >= 3 {
                p.line_abs_range_at_vis_row(cell.0)
            } else {
                p.word_abs_range_at_vis_cell(cell.0, cell.1)
            }
        });
        if let Some((a, b)) = rng {
            ws.term_selection_session_id = Some(c.sid.clone());
            (ws.term_selection_anchor, ws.term_selection_end) = (Some(a), Some(b));
            ws.term_is_selecting = false;
            copy_sel(ws, cx);
            return cx.notify();
        }
    }
    let abs = vis_to_abs(ws, cell);
    let extend_existing = should_extend_existing_selection(
        ev.modifiers.shift,
        mouse_tracking,
        ws.term_selection_session_id.as_deref(),
        &c.sid,
        ws.term_selection_anchor.is_some(),
    );
    if !extend_existing {
        ws.term_selection_anchor = Some(abs);
    }
    ws.term_selection_session_id = Some(c.sid.clone());
    ws.term_selection_end = Some(abs);
    ws.term_is_selecting = true;
    cx.notify();
}

fn check_hover(ws: &mut Ws, ev: &MouseMoveEvent, c: &StageCtx) -> bool {
    if c.g.in_dock(ws, ev.position) {
        ws.term_hover_link_cache = None;
        return false;
    }
    let (cell, cmd) = (c.g.cell(ws, ev.position, c.g.4), ev.modifiers.platform);
    let ck = (cell.0, cell.1, cmd, c.ver);
    if ws.term_hover_link_cache == Some(ck) {
        return ws.term_cmd_hover_link;
    }
    ws.term_hover_link_cache = Some(ck);
    let hit = c.links.get(cell.0);
    let on = hit.is_some_and(|rs| rs.iter().any(|&(s, e)| cell.1 >= s && cell.1 <= e));
    if !on && !cmd {
        return false;
    }
    let Some(tok) = active_pty(ws).and_then(|p| p.extract_link_at_cell(cell.0, cell.1)) else {
        return false;
    };
    if let Some((id, t, v, m, h)) = &ws.term_hover_token {
        if *id == c.sid && *t == tok && *v == c.ver && *m == cmd {
            return *h;
        }
    }
    let h = match resolve_terminal_link(&tok, &c.cwd, &c.root) {
        Some(RLink::Url(_)) => cmd,
        Some(RLink::LocalPath { path, .. }) => cmd || is_previewable_local_file(&path),
        None => false,
    };
    ws.term_hover_token = Some((c.sid.clone(), tok, c.ver, cmd, h));
    h
}

fn handle_mouse_move(ws: &mut Ws, ev: &MouseMoveEvent, c: &StageCtx, cx: &mut Context<Ws>) {
    if !ev.dragging() {
        if ws.term_mouse_captured {
            ws.term_mouse_captured = false;
            let cell = c.g.cell(ws, ev.position, c.g.2);
            let _ = send_mouse(ws, false, false, &ev.modifiers, cell);
        }
        if ws.term_is_selecting {
            ws.term_is_selecting = false;
            if ws.term_selection_anchor == ws.term_selection_end {
                clear_sel(ws);
            } else {
                copy_sel(ws, cx);
            }
            ws.notify_terminal_only(cx);
        }
        let next = check_hover(ws, ev, c);
        if ws.term_cmd_hover_link != next {
            ws.term_cmd_hover_link = next;
            ws.notify_terminal_only(cx);
        }
        return;
    }
    if ws.term_mouse_captured {
        let cell = c.g.cell(ws, ev.position, c.g.2);
        let _ = send_mouse(ws, true, true, &ev.modifiers, cell);
        return;
    }
    if ws.term_is_selecting {
        let ry = c.g.rel_y(ws, ev.position);
        let ch = f32::from(ws.term_canvas_bounds.size.height);
        let bot = pick(c.g.5 > 0, c.g.6.min(ch), ch);
        let dir = pick(ry < 4.0, 1, pick(bot > 20.0 && ry > bot - 4.0, -1, 0));
        if dir != 0 {
            active_pty(ws).into_iter().for_each(|p| p.scroll_by(dir));
        }
        let abs = vis_to_abs(ws, c.g.cell(ws, ev.position, c.g.4));
        if ws.term_selection_end != Some(abs) {
            ws.term_selection_end = Some(abs);
            ws.notify_terminal_only(cx);
        }
    }
}

fn handle_left_up(
    ws: &mut Ws,
    ev: &MouseUpEvent,
    c: &StageCtx,
    in_bounds: bool,
    cx: &mut Context<Ws>,
) {
    if ws.term_mouse_captured {
        ws.term_mouse_captured = false;
        let cell = c.g.cell(ws, ev.position, c.g.2);
        let _ = send_mouse(ws, false, false, &ev.modifiers, cell);
        return;
    }
    if !ws.term_is_selecting {
        return;
    }
    ws.term_is_selecting = false;
    let m = &ev.modifiers;
    let same = ws.term_selection_anchor == ws.term_selection_end;
    let plain =
        in_bounds && same && !m.platform && !m.shift && !m.control && !m.alt && ev.click_count == 1;
    if same {
        clear_sel(ws);
    } else {
        copy_sel(ws, cx);
    }
    if plain && !c.g.in_dock(ws, ev.position) {
        let cell = c.g.cell(ws, ev.position, c.g.4);
        if let Some(RLink::LocalPath { path, line_range }) = c.link_at(ws, cell) {
            if is_previewable_local_file(&path) {
                return ws.open_file_in_deck_preview(path, line_range, cx);
            }
        }
    }
    cx.notify();
}

fn handle_right_down(ws: &mut Ws, ev: &MouseDownEvent, win: &mut Window, cx: &mut Context<Ws>) {
    ws.active_input_surface = Some(InputSurfaceId::Terminal);
    win.focus(&ws.focus_handle);
    let o = ws.term_canvas_bounds.origin;
    let rx = (f32::from(ev.position.x) - f32::from(o.x)).max(0.0);
    let ry = (f32::from(ev.position.y) - f32::from(o.y)).max(0.0);
    ws.term_context_menu = Some((rx, ry));
    cx.notify();
}

fn handle_wheel(ws: &mut Ws, ev: &ScrollWheelEvent, g: Geom, cx: &mut Context<Ws>) {
    if ws.active_modal.is_some() {
        return;
    }
    let dy = match ev.delta {
        ScrollDelta::Pixels(p) => f32::from(p.y) / g.1.max(14.0),
        ScrollDelta::Lines(l) => l.y * 2.0,
    };
    let n = accumulate_terminal_wheel_lines(&mut ws.term_scroll_accum_y, dy);
    if n != 0 {
        let c = g.cell(ws, ev.position, g.2);
        if let Some(p) = active_pty(ws) {
            p.handle_wheel(n, c.1 + 1, c.0 + 1);
            ws.notify_terminal_only(cx);
        }
    }
}

fn render_placeholder(view: &Ws, b: B<'_, '_, '_>) -> Option<AnyElement> {
    let (coord, u, p) = (&view.coordinator, b.0, b.0.pal);
    let (hbg, cbg) = (Hsla::from(rgb(p.row_hover_bg)), Hsla::from(rgb(p.card_bg)));
    let shell = || {
        let d = u.center().flex_col().flex_1().h_full();
        d.bg(rgb(p.term_bg)).gap(u.px(14.0))
    };
    let Some(sess) = coord.active_session() else {
        let chips = AgentKind::ALL.into_iter().map(|kind| {
            let ok = view.is_agent_installed(kind);
            let click = b.cx(move |ws, cx| {
                if !ok {
                    ws.onboarding_selected_agent = kind;
                    ws.onboarding_step = 1;
                    ws.active_modal = Some(ActiveModal::Onboarding);
                } else if let Some(proj) = ws.coordinator.active_project_path() {
                    let _ = ws.coordinator.spawn_session(&proj, kind, None);
                } else {
                    ws.open_new_project_modal(cx);
                }
            });
            let id = SharedString::from(format!("empty-launch-{}", kind.id()));
            let d = u.row(6.0).id(id).pad(12.0 * u.s, 7.0 * u.s).card_a(u, 8.0);
            let d = d.opacity(pick(ok, 1.0, 0.45)).cursor_pointer();
            let d = d.on_click(click).hover(|s| s.border_color(rgb(p.accent)));
            let mk = render_agent_mark(kind, 15.0 * u.s, p);
            d.ch2(mk, u.t(kind.short_name(), 12.5))
        });
        let (lbl, tb) = (
            b.t("workspace.readyStage.changeFolder"),
            transparent_black(),
        );
        let f = b.cx(|ws, cx| ws.open_new_project_modal(cx));
        let chg = u.btn("empty-stage-change-folder", lbl, p.accent, tb);
        let chg = chg.hov(hbg).on_click(f);
        let row = div().flex().flex_row().flex_wrap().justify_center();
        let row = row.gap(u.px(8.0)).children(chips);
        let t1 = u.b(b.t("workspace.readyStage.title"), 18.0);
        let t2 = u.m(b.t("workspace.readyStage.sub"), 13.0);
        return Some(shell().ch3(t1, t2, row).child(chg).into_any_element());
    };
    if let Some(slot) = coord.other_window_owning_session(&sess.id) {
        let sid = sess.id.clone();
        let f1 = b.cx(move |ws, cx| ws.focus_other_window(slot, cx));
        let l1 = b.t("workspace.otherWindow.focusWindow");
        let b1 = b.k("other-win-focus-btn", l1, cbg).border_1().hov(hbg);
        let b1 = b1.border_color(u.a(p.border_subtle, 0.9)).on_click(f1);
        let f2 = b.cx(move |ws, cx| ws.move_session_to_this_window(&sid, cx));
        let l2 = b.t("workspace.otherWindow.moveHere");
        let b2 = u.cta("other-win-claim-btn", l2, p.accent, p.on_solid(p.accent));
        let b2 = b2.on_click(f2);
        let mk = render_agent_mark(sess.effective_agent_kind(), 18.0 * u.s, p);
        let hdr = u.row(8.0).p(u.px(14.0)).card_a(u, 14.0);
        let hdr = hdr.ch2(mk, u.sb(sess.display_title(), 13.5, p.text_primary));
        let t1 = u.b(b.t("workspace.otherWindow.title"), 17.0);
        let t2 = u.m(b.t("workspace.otherWindow.subtitle"), 12.5);
        let el = shell().id("terminal-detached-other-window");
        let el = el.ch3(hdr, t1, t2);
        let acts = u.row(10.0).pt(u.px(4.0)).ch2(b1, b2);
        return Some(el.child(acts).into_any_element());
    }
    if sess.live_pty().is_none() {
        let (sid, kind) = (sess.id.clone(), sess.effective_agent_kind());
        let ok = sess.native_session_id.is_some() && kind != AgentKind::Shell;
        let tail = pick(ok, "可续接原对话", "按需唤醒终端");
        let txt = format!("已静默恢复元数据 · {tail} · {}", sess.effective_cwd());
        let sub = u.mono(txt, 11.0, p.text_muted);
        let mk = render_agent_mark(kind, 28.0 * u.s, p);
        let card = u.panel(p.card_bg, p.border_subtle, 14.0, 24.0, 12.0);
        let card = card.w(u.px(460.0)).items_center();
        let card = card.ch3(mk, u.b(sess.display_title(), 15.0), sub);
        let lp = sess.prompts.last().map(|(_, lp)| {
            let d = u.sec(format!("上次提示词：{lp}"), 11.5).w_full();
            let d = d.pad(12.0 * u.s, 8.0 * u.s).rounded(u.px(8.0));
            d.bg(u.a(p.window_bg, 0.85)).ellip()
        });
        let f = b.on(move |ws| wake_sess(ws, &sid, "唤醒会话失败"));
        let (wid, wl) = ("dormant-wake-session-btn", "唤醒会话 (↵)");
        let wake = u.cta(wid, wl, p.accent, p.on_solid(p.accent)).on_click(f);
        let el = u.center().flex_1().h_full().child(card.opt(lp).child(wake));
        return Some(el.into_any_element());
    }
    None
}

fn push_status_banners(v: &Ws, sess: &ManagedSession, b: B<'_, '_, '_>, out: &mut Vec<AnyElement>) {
    let (u, p) = (b.0, b.0.pal);
    if let Some(d) = v.coordinator.pending_handoff_distill.clone() {
        const KS: [[&str; 4]; 2] = [
            [
                "handoff.banner.distillingBadge",
                "handoff.banner.distillingText",
                "handoff.banner.distillingBackgroundText",
                "handoff.banner.skipWait",
            ],
            [
                "handoff.banner.compactingBadge",
                "handoff.banner.compactingText",
                "handoff.banner.compactingBackgroundText",
                "handoff.banner.compactSkipWait",
            ],
        ];
        let (ks, on_src) = (KS[usize::from(d.in_place)], d.source_session_id == sess.id);
        let bdg = format!("{} · {}s", b.t(ks[0]), d.started_at.elapsed().as_secs());
        let bg_msg = format!("{}（{}）", b.t(ks[2]), d.source_title);
        let body = pick(on_src, b.t(ks[1]), bg_msg.as_str()).to_string();
        let mut bs = Vec::new();
        if !on_src {
            let src = d.source_session_id;
            let f = b.on(move |ws| {
                ws.coordinator.select_session(&src);
                ws.route = MainRoute::Workspace;
            });
            let cbg = Hsla::from(rgb(p.card_bg));
            let vb = b.k("handoff-distill-view-source", tx!(b, h "viewSource"), cbg);
            bs.push(vb.on_click(f));
        }
        let fs = b.on(|ws| ws.coordinator.skip_pending_handoff_distill());
        let fc = b.on(|ws| ws.coordinator.cancel_pending_handoff_distill());
        let a28 = u.a(p.accent, 0.28);
        bs.push(b.k("handoff-distill-skip", b.t(ks[3]), a28).on_click(fs));
        let cb = b.g("handoff-distill-cancel", b.t("common.cancel"));
        bs.push(cb.on_click(fc));
        let tag = u.tag(bdg, p.accent, 0.26).font_weight(FontWeight::SEMIBOLD);
        let l = u.row(8.0).ch2(tag, u.t(body, 11.5));
        let r = u.row(6.0).children(bs);
        push_el(out, b.bar(u.a(p.accent, 0.16), u.a(p.accent, 0.45), l, r));
    }
    let (pct, (sug, crit)) = (sess.context_fill_pct(), sess.context_banner_thresholds());
    let show_ctx = sess.effective_agent_kind() != AgentKind::Shell && !sess.snoozed_handoff_banner;
    if show_ctx && pct >= sug {
        let (col, bk, tk) = if pct >= 85.0 {
            (
                p.danger,
                tx!(b, h "fallbackBadge"),
                tx!(b, h "fallbackText"),
            )
        } else if pct >= crit {
            (
                p.danger,
                tx!(b, h "criticalBadge"),
                tx!(b, h "criticalText"),
            )
        } else {
            (p.warning, tx!(b, h "suggestBadge"), tx!(b, h "suggestText"))
        };
        let (s1, s2) = (sess.id.clone(), sess.id.clone());
        let f1 = b.on(move |ws| {
            let (c, sc) = (&mut ws.coordinator, HandoffScope::RecentRecommended);
            if let Err(e) = c.request_in_place_context_compact(&s1, sc) {
                let msg = I18n::global().format(
                    c.settings.language,
                    "handoff.toast.compactFailed",
                    &[&e.to_string()],
                );
                c.show_toast(msg);
            }
        });
        let f2 = b.on(move |ws| {
            if let Some(s) = ws.coordinator.sessions.iter_mut().find(|x| x.id == s2) {
                s.snoozed_handoff_banner = true;
            }
        });
        let (k1, c28) = (tx!(b, h "compactAction"), u.a(col, 0.28));
        let b1 = b.k("ctx-banner-handoff-btn", k1, c28).on_click(f1);
        let b2 = b.g("ctx-banner-snooze-btn", tx!(b, h "snooze"));
        let b2 = b2.on_click(f2);
        let msg = I18n::format_template(tk, &[&format!("{pct:.0}%")]);
        let l = u.row(8.0).ch2(u.tag(bk, col, 0.25), u.t(msg, 11.5));
        let r = u.row(8.0).ch2(b1, b2);
        push_el(out, b.bar(u.a(col, 0.14), u.a(col, 0.4), l, r));
    }
    if let Some(txt) = &v.pending_multiline_paste {
        let n = txt.lines().count().max(2);
        let f1 = b.on(|ws| {
            if let Some(s) = ws.pending_multiline_paste.take() {
                let pin = ws.active_pinned_composer_status().is_some();
                ws.coordinator.paste_text_to_active(&s, pin);
            }
        });
        let f2 = b.on(|ws| ws.pending_multiline_paste = None);
        let (c_lbl, w3) = (b.t("workspace.pasteWarning.confirm"), u.a(p.warning, 0.3));
        let b1 = b.k("paste-warn-confirm", c_lbl, w3).on_click(f1);
        let b2 = b.g("paste-warn-cancel", b.t("common.cancel")).on_click(f2);
        let title = format!("{} ({n} 行)", b.t("workspace.pasteWarning.title"));
        let ic = u.icon("icons/ui/alert.svg", 13.5, p.warning);
        let (l, r) = (u.row(8.0).ch2(ic, u.t(title, 11.5)), u.row(8.0).ch2(b1, b2));
        push_el(out, b.bar(u.a(p.warning, 0.16), u.a(p.warning, 0.5), l, r));
    }
}

fn render_lineage_banner(view: &Ws, sess: &ManagedSession, b: B<'_, '_, '_>) -> Div {
    let (u, p, coord) = (b.0, b.0.pal, &view.coordinator);
    let is_rev = sess.review_parent_id.is_some();
    let sent = sess.review_sent_back_at.is_some();
    let fin = is_review_report_finalized(&sess.state, sess.latest_review_findings.as_deref());
    let has_find = fin || sess.review_report_doc_path.is_some();
    let hdoc = sess.handoff_doc_path.clone();
    let ok_c = !is_rev && hdoc.is_some();
    let chain = if ok_c {
        coord.handoff_lineage_chain(&sess.id)
    } else {
        Default::default()
    };
    let has_tl = chain.len() >= 2;
    let is_compact = !is_rev
        && hdoc.as_deref().is_some_and(|d| {
            let n = std::path::Path::new(d).file_name().and_then(|n| n.to_str());
            n.is_some_and(|n| n.starts_with("compact-"))
        });
    let in_place = is_compact && !has_tl && sess.parent_session_id.is_none();
    let live_pid = coord.find_live_parent_session_id(&sess.id);
    let can_par = coord.can_jump_or_resume_parent_session(&sess.id);
    let pt = coord.parent_display_title(&sess.id);
    let sfx = tx!(b, l "archivedSuffix");
    let fmt = |(s, l)| if l { s } else { format!("{s}{sfx}") };
    let p_title = pt.map_or_else(|| "上一会话".into(), fmt);
    let bcol = pick(is_rev, pick(sent, p.ready, p.purple), p.accent);
    let leg = sess.handoff_leg.max(2);
    let btxt: SharedString = if is_rev {
        pick(sent, tx!(b, r "badgeSentBack"), tx!(b, r "badge")).into()
    } else if in_place {
        tx!(b, h "compactBadge").into()
    } else {
        format!("{} · 第 {leg} 棒", tx!(b, l "handoffBadge")).into()
    };
    let rdoc = &sess.review_report_doc_path;
    let doc = pick(is_rev, rdoc.clone(), None).or(hdoc);
    let (hbg, cbg) = (Hsla::from(rgb(p.row_hover_bg)), Hsla::from(rgb(p.card_bg)));

    let mut left = vec![u.tag(btxt, bcol, 0.24).into_any_element()];
    if is_rev && sess.review_fallback_reason.is_some() {
        push_el(&mut left, u.tag("整仓回退", p.warning, 0.18));
    }
    if is_rev && has_find {
        push_el(&mut left, u.tag("审查方案 ✓", p.ready, 0.22));
    }
    if is_rev {
        let msg = format!("来自「{p_title}」· 客观 Git Diff 与任务指令已就绪");
        push_el(&mut left, u.sec(msg, 11.5));
    } else if has_tl {
        let pills = chain.into_iter().enumerate().map(|(i, n)| {
            let st: String = n.title.chars().take(12).collect();
            let lbl = format!("第 {} 棒{}{st}", n.leg, pick(st.is_empty(), "", " · "));
            let fg_other = pick(n.is_live, p.text_secondary, p.text_muted);
            let fg = pick(n.is_current, p.text_primary, fg_other);
            let bg = pick(n.is_current, u.a(p.accent, 0.24), u.a(p.card_bg, 0.85));
            let id = SharedString::from(format!("handoff-stage-pill-{i}"));
            let pl = u.c(lbl, 10.5, fg).id(id).pad(6.0 * u.s, 1.5 * u.s);
            let mut pl = pl.rounded(u.px(4.0)).bg(bg);
            if n.is_live && !n.is_current {
                pl = pl.hov(hbg);
            }
            if let Some(ts) = (!n.is_current).then_some(n.session_id).flatten() {
                pl = pl.on_click(b.cx(move |ws, cx| jump_session(ws, &ts, true, cx)));
            }
            let arr = (i > 0).then(|| u.m("→", 10.0));
            u.row(4.0).opt(arr).child(pl)
        });
        push_el(&mut left, u.row(4.0).children(pills));
    } else {
        let def = format!("来自「{p_title}」· 阶段上下文摘要已关联");
        let s = pick(in_place, tx!(b, h "compactDocText"), def.as_str());
        push_el(&mut left, u.sec(s.to_string(), 11.5));
    }

    let mut right = Vec::new();
    if let Some(dp) = doc {
        let hk = pick(is_compact, tx!(b, h "compactButton"), tx!(b, h "button"));
        let lbl = pick(is_rev, tx!(b, r "report"), hk);
        let (dp2, sp) = (dp.clone(), sess.id.clone());
        let fv = b.cx(move |ws, cx| {
            ws.request_open_file_in_deck(PathBuf::from(&dp), cx);
            if ws.route == MainRoute::SplitWorkspace {
                ws.focus_split_pane(SplitPaneFocus::Files, None, cx);
            } else {
                ws.route = MainRoute::ProjectDeck;
            }
        });
        let fp = move |_: &ClickEvent, _: &mut Window, app: &mut App| {
            open_file_preview_window(app, PathBuf::from(&dp2), Some(sp.clone()));
        };
        push_el(&mut right, b.k("banner-view-doc", lbl, cbg).on_click(fv));
        let pop = u.btn("banner-popout-doc", "独立窗口 ↗", p.accent, cbg);
        push_el(&mut right, pop.on_click(fp));
    }
    if can_par && !in_place {
        let sj = sess.id.clone();
        let lbl = pick(is_rev, "原会话", tx!(b, l "prevStage"));
        let fj = b.cx(move |ws, cx| {
            if let Some(id) = ws.coordinator.jump_or_resume_parent_session(&sj) {
                jump_session(ws, &id, false, cx);
            }
        });
        let jb = u.btn("banner-jump-parent", lbl, p.text_secondary, cbg);
        push_el(&mut right, jb.hov(hbg).on_click(fj));
    }
    if let Some(pid) = (!is_rev).then(|| live_pid.clone()).flatten() {
        let fc = b.on(move |ws| ws.coordinator.close_session(&pid));
        let (lbl, bg) = (tx!(b, l "closeOld"), u.a(p.danger, 0.16));
        let cb = u.btn("banner-close-old-parent", lbl, p.danger, bg);
        push_el(&mut right, cb.hov(u.a(p.danger, 0.26)).on_click(fc));
    }
    if in_place {
        let sd = sess.id.clone();
        let fd = b.on(move |ws| {
            if let Some(s) = ws.coordinator.sessions.iter_mut().find(|x| x.id == sd) {
                s.handoff_doc_path = None;
                ws.coordinator.persist_workspace();
            }
        });
        let db = b.g("banner-dismiss-compact-doc", "✕").hov(hbg);
        push_el(&mut right, db.on_click(fd));
    }
    if is_rev {
        if let Some(pid) = live_pid {
            let ss = sess.id.clone();
            let fs = b.cx(move |ws, cx| ws.open_review_child_side_by_side(&pid, &ss, cx));
            let sb = u.btn("banner-review-side-by-side", "并排对照", p.accent, cbg);
            push_el(&mut right, sb.hov(hbg).on_click(fs));
        }
        let slbl = pick(sent, tx!(b, r "sendBackAgain"), tx!(b, r "sendBack"));
        let (sbg, sid) = (pick(sent, cbg, u.a(p.purple, 0.25)), sess.id.clone());
        let fs = b.cx(move |ws, cx| handle_send_back(ws, &sid, cx));
        let sb = b.k("banner-send-back-parent", slbl, sbg);
        push_el(&mut right, sb.on_click(fs));
    }
    let bg = u.a(pick(is_rev, p.purple, p.accent), 0.14);
    let (l, r) = (u.row(8.0).children(left), u.row(6.0).children(right));
    b.bar(bg, u.a(p.border_subtle, 0.7), l, r)
}

fn render_find_bar(view: &Ws, u: Ui<'_>, hit: (usize, Option<usize>), cx: Cx<'_, '_>) -> Div {
    let (p, (cnt, idx), q) = (u.pal, hit, view.terminal_find_buf.as_str());
    let active = view.effective_input_surface() == InputSurfaceId::TerminalFind;
    let found = idx.map_or_else(
        || "无匹配".to_string(),
        |i| format!("{} / {cnt} 处匹配", i + 1),
    );
    let status = pick(q.is_empty(), "0 / 0".to_string(), found);
    let input = render_single_line_input(
        "term-find-input",
        InputSurfaceId::TerminalFind,
        &view.terminal_find_buf,
        "输入关键字查找终端回滚历史…",
        active,
        view.cursor_blink_on,
        &view.ime_marked_text,
        12.0 * u.s,
        p,
        cx,
    );
    let ic = u.icon("icons/ui/search.svg", 13.0, p.accent);
    let left = u.row(8.0).flex_1().max_w(u.px(380.0)).ch2(ic, input);
    let bg = u.a(p.border_subtle, 0.5);
    let spec = [("term-find-prev", "↑", -1isize), ("term-find-next", "↓", 1)];
    let steps = spec.into_iter().map(|(id, g, d)| {
        let f = on_click_cx(cx, move |ws, cx| ws.step_terminal_find_match(d, cx));
        let b = u.t(g, 11.0).id(id).pad(6.0 * u.s, 2.0 * u.s);
        b.rounded(u.px(4.0)).bg(bg).cursor_pointer().on_click(f)
    });
    let fc = on_click(cx, |ws| {
        (ws.terminal_find_open, ws.active_input_surface) = (false, None)
    });
    let close = u.m("✕", 12.0).id("term-find-close").px(u.px(4.0));
    let close = close.cursor_pointer().on_click(fc);
    let stat = u.c(status, 11.0, pick(cnt > 0, p.text_secondary, p.text_muted));
    let right = u.row(6.0).child(stat).children(steps).child(close);
    let bar = u.between().bar_pad(u.s, 5.0).bg(rgb(p.card_bg));
    let bar = bar.border_b_1().border_color(rgb(p.border_subtle));
    bar.gap(u.px(10.0)).ch2(left, right)
}

fn render_context_menu(view: &Ws, sid: &str, pos: (f32, f32), b: B<'_, '_, '_>) -> Stateful<Div> {
    let (u, cx) = (b.0, b.2);
    const ITEMS: &[(&str, &str, &str)] = &[
        ("term-ctx-copy", "复制", "⌘C"),
        ("term-ctx-paste", "粘贴", "⌘V"),
        ("term-ctx-select-all", "全选", "⌘A"),
        ("term-ctx-find", "终端内查找…", "⌘F"),
        ("term-ctx-clear", "清屏", ""),
        ("term-ctx-reset", "重置终端", ""),
        ("", "", ""),
        ("term-ctx-handoff", "交接至新会话…", ""),
        ("term-ctx-review", "发起独立审查…", ""),
    ];
    let (p, hbg) = (u.pal, Hsla::from(rgb(u.pal.row_hover_bg)));
    let (mw, mh, sz) = (196.0 * u.s, 238.0 * u.s + 4.0, view.term_canvas_bounds.size);
    let (bw, bh) = (f32::from(sz.width), f32::from(sz.height));
    let (x, y) = compute_context_menu_origin(pos.0, pos.1, mw, mh, bw, bh, 8.0 * u.s);
    let rows = ITEMS.iter().enumerate().map(|(act, &(id, lbl, sc))| {
        if id.is_empty() {
            return u.div_h(0.6).my(u.px(2.0)).into_any_element();
        }
        let s = sid.to_string();
        let click = on_click_win(cx, move |ws, win, cx| {
            ws.term_context_menu = None;
            if act <= 2 {
                ws.active_input_surface = Some(InputSurfaceId::Terminal);
                win.focus(&ws.focus_handle);
            }
            match act {
                0 => ws.copy_terminal_selection_or_screen(cx),
                1 => ws.smart_paste_to_terminal(cx),
                2 => ws.select_all_terminal_or_input(cx),
                3 => {
                    (ws.terminal_find_open, ws.active_input_surface) =
                        (true, Some(InputSurfaceId::TerminalFind))
                }
                4 => active_pty(ws).into_iter().for_each(|p| p.clear_screen()),
                5 => active_pty(ws).into_iter().for_each(|p| p.reset_terminal()),
                7 => ws.open_handoff_modal(&s, cx),
                _ => ws.open_review_modal(&s, cx),
            }
        });
        let row = u.between().id(id).w_full().h(u.px(26.0)).px(u.px(9.0));
        let row = row.rounded(u.px(6.0)).hov(hbg).on_click(click);
        let sc_el = (!sc.is_empty()).then(|| u.m(sc, 10.5));
        row.child(u.t(lbl, 12.0)).opt(sc_el).into_any_element()
    });
    let c = u.col(2.0).id("term-right-click-menu").absolute();
    let c = c.left(px(x)).top(px(y)).w(px(mw)).p(u.px(5.0));
    let c = c.surface(p.modal_bg, p.border_subtle, 9.0 * u.s);
    let c = c.font_family(".SystemUIFont").line_height(u.px(16.0));
    let c = c.on_mouse_down(MouseButton::Left, stop_prop);
    let c = c.on_mouse_up(MouseButton::Left, stop_prop);
    let c = c.on_mouse_down(MouseButton::Right, stop_prop);
    c.on_scroll_wheel(stop_prop).children(rows)
}

pub fn render_terminal_stage(
    view: &Ws,
    palette: &ThemePalette,
    cx: &mut Context<Ws>,
) -> impl IntoElement {
    let coord = &view.coordinator;
    let s = coord.settings.ui_scale.max(0.75);
    let (u, lang) = (Ui::new(s, palette), coord.settings.language);
    let fs = coord.settings.font_size.clamp(10.0, 32.0);
    let lh = (fs * 1.42).round();
    let cw = effective_cell_width(view.measured_char_width, fs);
    let ff = SharedString::from(coord.settings.font_family.clone());
    if let Some(el) = render_placeholder(view, B(u, lang, cx)) {
        return el;
    }
    let sess = coord.active_session().unwrap();
    let pty = sess.live_pty().unwrap();
    let (tfg, tbg, tcu) = (palette.term_fg, palette.term_bg, palette.term_cursor);
    pty.set_palette(TerminalColorPalette::from_hex(tfg, tbg, tcu));
    let snap = pty.shared_snapshot();
    let (rows, cols) = (snap.rows.max(1), snap.cols.max(1));
    let kind = sess.effective_agent_kind();
    let pinned = snap.pinned_composer.as_ref();
    let pinned = pinned.filter(|c| c.has_cursor_inside || kind != AgentKind::Shell);
    let dock = pinned.map_or(0, |c| c.lines.len());
    let vl = snap.visible_lines.len();
    let vis_lim = pick(dock > 0, snap.rows.saturating_sub(dock), vl);
    let hist_r = pick(dock > 0, vis_lim.max(1), rows);
    let dock_y = TERM_PAD_Y + vis_lim as f32 * lh;
    let g = Geom(fs, lh, rows, cols, hist_r, dock, dock_y);

    let sid = sess.id.clone();
    let find_open = view.terminal_find_open;
    let has_q = !view.terminal_find_buf.as_str().is_empty();
    let m_opt = (find_open && has_q).then(|| view.terminal_matches.clone());
    let matches = m_opt.unwrap_or_else(empty_search_matches);
    let fcnt = matches.len();
    let fidx = (fcnt > 0).then(|| view.terminal_find_match_idx % fcnt);
    let fmatch = fidx.and_then(|i| matches.get(i).copied());
    let owns_ime = view.effective_input_surface() == InputSurfaceId::Terminal
        && !view.is_split_files_focused();
    let blink = view.cursor_blink_on;
    let pre_opt = owns_ime.then(|| view.ime_marked_text.clone());
    let pre = pre_opt.unwrap_or_default();
    let sel_u16 = view.ime_marked_selection_utf16.as_ref().map(|r| r.end);
    let end_u16 = || sel_u16.unwrap_or_else(|| pre.encode_utf16().count());
    let pre_caret = (owns_ime && !pre.is_empty()).then(end_u16).unwrap_or(0);
    let se = (view.term_selection_session_id.as_deref() == Some(sid.as_str()))
        .then(|| view.term_selection_anchor.zip(view.term_selection_end))
        .flatten();
    let norm = |(a, b)| pick(a <= b, (a, b), (b, a));
    let sel = se.filter(|(a, b)| a != b).map(norm);
    let mk_grid = |paint_rows, pad_y| TerminalGridPaintData {
        rows: paint_rows,
        pad_x: TERM_PAD_X,
        pad_y,
        max_cols: cols,
        cell_w: cw,
        line_height: lh,
        font_size: fs,
        font_family: ff.clone(),
        ime_preedit_caret_utf16: pre_caret,
        terminal_owns_ime: owns_ime,
        cursor_blink_on: blink,
        palette: *palette,
    };
    let sc = Arc::new(StageCtx {
        g,
        sid: sid.clone(),
        ver: pty.version(),
        cwd: snap.cwd.clone(),
        root: sess.project_path.clone(),
        links: Arc::clone(&snap.visible_link_ranges),
    });
    let (sc1, sc2, sc3) = (Arc::clone(&sc), Arc::clone(&sc), Arc::clone(&sc));
    let (e1, e2) = (cx.entity().clone(), cx.entity().clone());
    let fh = view.focus_handle.clone();
    let mut cache = view.term_paint_cache.borrow_mut();
    let mrows = cache.build_or_reuse_stage_rows(
        &sid, &snap, vis_lim, dock, sel, &matches, fmatch, owns_ime, blink, &pre,
    );
    let drows =
        pinned.map(|d| cache.build_or_reuse_dock_rows(&snap, d, dock, owns_ime, blink, &pre));
    drop(cache);
    let main_grid = mk_grid(mrows, TERM_PAD_Y);
    let main_canvas = canvas(
        move |b, _, cx| {
            e1.update(cx, |ws, _| ws.term_canvas_bounds = b);
            b
        },
        move |b, _, w, cx| {
            if owns_ime {
                w.handle_input(&fh, ElementInputHandler::new(b, e2), cx);
            }
            paint_terminal_grid(b, &main_grid, w, cx);
        },
    )
    .abs_fill();
    let imgs = snap.inline_images.iter().filter(|(vr, _)| *vr < vis_lim);
    let imgs = imgs.map(|(vr, p)| {
        let top = TERM_PAD_Y + (vr + 1) as f32 * lh + 4.0;
        let im = img(p.clone()).max_h(px(200.0)).rounded(px(6.0));
        div().absolute().left(px(TERM_PAD_X)).top(px(top)).child(im)
    });
    let dock_el = drows.map(|drows| {
        let bg: Hsla = rgb(tbg).into();
        let dgrid = mk_grid(drows, 0.0);
        let cv = canvas(
            |b, _, _| b,
            move |b, _, w, cx| paint_terminal_grid(b, &dgrid, w, cx),
        )
        .abs_fill();
        let down = cx.listener(|ws, _, win, cx| {
            focus_term(ws, win, false);
            clear_sel(ws);
            cx.stop_propagation();
            cx.notify();
        });
        let el = div().id("term-pinned-composer-dock").absolute();
        let el = el.left_0().right_0().top(px(g.6)).bottom_0().bg(bg);
        el.on_mouse_down(MouseButton::Left, down).child(cv)
    });
    let scroll_el = (snap.scroll_offset > 0).then(|| {
        let off = snap.scroll_offset;
        let pfx = pick(dock > 0, "回看历史", "正在回看历史缓冲");
        let sfx = pick(dock > 0, " · 输入框已固定", "");
        let msg = format!("{pfx} (-{off} 行){sfx}");
        let to_bot = cx.listener(|ws, _, _, cx| {
            ws.term_scroll_accum_y = 0.0;
            if let Some(p) = active_pty(ws) {
                p.scroll_to_bottom();
                ws.notify_terminal_only(cx);
            }
        });
        let (w16, w28) = (u.a(palette.warning, 0.16), u.a(palette.warning, 0.28));
        let btn = div().id("term-scroll-bottom").rounded_full();
        let btn = btn.pad(7.0 * s, 1.5 * s).bg(w16).hov(w28);
        let btn = btn.child("回到底部 ↓").on_click(to_bot);
        let (bg, bd) = (u.a(palette.modal_bg, 0.92), u.a(palette.warning, 0.55));
        let pill = u.row(10.0).id("term-scrollback-overlay").absolute();
        let pill = pill.right(u.px(16.0)).pad(11.0 * s, 4.5 * s);
        let pill = pill.surface_a(bg, bd, 999.0).rounded_full();
        let pill = pill.font_family(".SystemUIFont").line_height(u.px(15.0));
        let pill = pill.txt(11.0 * s, palette.warning).ch2(msg, btn);
        let pill = pill.on_mouse_down(MouseButton::Left, stop_prop);
        let ty = (g.6 - 32.0 * s).max(8.0);
        let pill = pill.when(dock > 0, |e| e.top(px(ty)));
        pill.when(dock == 0, |e| e.bottom(u.px(12.0)))
    });
    let m_pos = view.term_context_menu;
    let menu_el = m_pos.map(|pos| render_context_menu(view, &sid, pos, B(u, lang, cx)));

    let on_ld = cx.listener(move |ws, ev, win, cx| handle_left_down(ws, ev, win, &sc1, cx));
    let on_mv = cx.listener(move |ws, ev, _, cx| handle_mouse_move(ws, ev, &sc2, cx));
    let on_lu = cx.listener(move |ws, ev, _, cx| handle_left_up(ws, ev, &sc3, true, cx));
    let on_lu_out = cx.listener(move |ws, ev, _, cx| handle_left_up(ws, ev, &sc, false, cx));
    let on_wh = cx.listener(move |ws, ev, _, cx| handle_wheel(ws, ev, g, cx));
    let sf = div().id("terminal-surface-canvas").flex_1().w_full();
    let sf = sf.relative().pad(TERM_PAD_X, TERM_PAD_Y).overflow_hidden();
    let sf = sf.font_family(ff.clone()).text_size(px(fs));
    let sf = sf.line_height(px(lh)).text_color(rgb(tfg));
    let sf = sf.when(view.term_cmd_hover_link, |e| e.cursor_pointer());
    let sf = sf.on_mouse_down(MouseButton::Left, on_ld);
    let sf = sf.on_mouse_move(on_mv).on_scroll_wheel(on_wh);
    let sf = sf
        .on_mouse_up(MouseButton::Left, on_lu)
        .on_mouse_up_out(MouseButton::Left, on_lu_out);
    let sf = sf.on_mouse_down(MouseButton::Right, cx.listener(handle_right_down));
    let sf = sf.child(main_canvas).children(imgs);
    let sf = sf.opt(dock_el).opt(scroll_el).opt(menu_el);

    use crate::orchestration::render_orchestration_status_strip as orch_bar;
    use crate::worktree_ui::render_worktree_status_banner as wt_bar;
    let wt = coord.worktree_for_session(&sid);
    let wt_el = wt.map(|w| wt_bar(w, s, palette, cx).into_any_element());
    let orch = coord.orchestration_run_for_session(&sid);
    let orch_el = orch.map(|r| orch_bar(r, s, palette, cx).into_any_element());
    let find_el = find_open.then(|| render_find_bar(view, u, (fcnt, fidx), cx).into_any_element());

    let b = B(u, lang, cx);
    let mut top = Vec::new();
    push_status_banners(view, sess, b, &mut top);
    top.extend(wt_el.into_iter().chain(orch_el));
    let lin = sess.review_parent_id.is_some() || sess.handoff_doc_path.is_some();
    if lin || sess.review_report_doc_path.is_some() {
        push_el(&mut top, render_lineage_banner(view, sess, b));
    }
    top.extend(find_el);

    let exited = if let SessionState::Stopped(code) = &sess.state {
        let res = sess.agent_kind != AgentKind::Shell && sess.native_session_id.is_some();
        let act = pick(res, "恢复原会话", "重新启动会话");
        let cmsg = format!("进程已退出（代码 {code}）");
        let pfx = pick(*code == -1, "后台连接已断开", cmsg.as_str());
        let f = b.on(move |ws| wake_sess(ws, &sid, "恢复会话失败"));
        let d = u.sec(format!("{pfx} · 按回车或点击{act}"), 11.5);
        let d = d.id("term-exited-resume-banner").bar_pad(s, 6.0);
        let bg = u.a(palette.border_subtle, 0.45);
        Some(d.bg(bg).cursor_pointer().on_click(f))
    } else {
        None
    };
    let st = div().id("terminal-main-stage").flex_1().min_w(px(0.0));
    let st = st.h_full().relative().bg(rgb(tbg)).col(0.0);
    st.children(top).child(sf).opt(exited).into_any_element()
}

pub(crate) fn should_extend_existing_selection(
    shift: bool,
    mouse_tracking: bool,
    selection_session_id: Option<&str>,
    active_session_id: &str,
    has_anchor: bool,
) -> bool {
    shift && !mouse_tracking && selection_session_id == Some(active_session_id) && has_anchor
}

pub(crate) fn compute_context_menu_origin(
    click_x: f32,
    click_y: f32,
    menu_w: f32,
    menu_h: f32,
    container_w: f32,
    container_h: f32,
    margin: f32,
) -> (f32, f32) {
    let fit = |c: f32, m: f32, w: f32| {
        let hi = (w - m - margin).max(margin);
        let alt = pick(c - m >= margin, (c - m).min(hi), hi);
        pick(w <= 0.0 || c + m + margin <= w, c.max(margin), alt)
    };
    let x = fit(click_x, menu_w, container_w);
    (x, fit(click_y, menu_h, container_h))
}

#[cfg(test)]
mod tests {
    use super::{compute_context_menu_origin, should_extend_existing_selection};

    #[test]
    fn shift_selection_never_extends_stale_anchor_under_mouse_tracking_or_other_session() {
        // Normal non-mouse-tracking terminal (e.g. agy / shell): Shift+Click extends same-session anchor
        assert!(should_extend_existing_selection(
            true,
            false,
            Some("s-agy"),
            "s-agy",
            true
        ));
        // TUI mouse tracking (e.g. codex ?1003h): Shift is the mouse-capture override modifier, so
        // Shift+Click/Drag must start a fresh selection instead of extending a previous anchor
        assert!(!should_extend_existing_selection(
            true,
            true,
            Some("s-codex"),
            "s-codex",
            true
        ));
        // Cross-session stale anchor from another tab must never extend into active session
        assert!(!should_extend_existing_selection(
            true,
            false,
            Some("s-agy"),
            "s-codex",
            true
        ));
        assert!(!should_extend_existing_selection(
            false,
            false,
            Some("s-agy"),
            "s-agy",
            true
        ));
        assert!(!should_extend_existing_selection(
            true,
            false,
            Some("s-agy"),
            "s-agy",
            false
        ));
    }

    #[test]
    fn context_menu_flips_above_bottom_and_left_of_right_edge() {
        let cases = [
            ((200.0, 150.0, 1000.0, 800.0), (200.0, 150.0)),
            ((120.0, 760.0, 1000.0, 800.0), (120.0, 490.0)),
            ((960.0, 795.0, 1000.0, 800.0), (764.0, 522.0)),
            ((200.0, 200.0, 1000.0, 320.0), (200.0, 42.0)),
            ((2.0, 3.0, 0.0, 0.0), (8.0, 8.0)),
        ];
        for ((mx, my, cw, ch), exp) in cases {
            let got = compute_context_menu_origin(mx, my, 196.0, 270.0, cw, ch, 8.0);
            assert_eq!(got, exp);
        }
    }
}
