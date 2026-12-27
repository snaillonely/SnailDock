use std::sync::Arc;

use gpui::{
    canvas, div, font, prelude::*, px, rgb, AnyElement, App, Bounds, Context, ElementInputHandler,
    FontWeight, Hsla, IntoElement, MouseButton, Pixels, ScrollDelta, ScrollWheelEvent,
    SharedString, Window,
};
use snaildock_domain::Language;
use snaildock_runtime::ManagedSession;
use snaildock_terminal::{PtyTerminal, TerminalColorPalette as Tcp};

use super::{accent_mono_pill, drag_sess, ss, state::DraggedMatrixSession as Drag, McDiv};
use crate::icons::render_agent_mark;
use crate::terminal::canvas::{
    build_matrix_paint_rows_uncached, paint_terminal_grid, TerminalGridPaintData, TerminalPaintRow,
};
use crate::terminal::text_layout::{
    accumulate_terminal_wheel_lines, effective_cell_width, pixel_to_cell,
};
use crate::text_input::InputSurfaceId;
use crate::theme::ThemePalette;
use crate::ui_kit::{on_click_cx, on_down_cx, on_down_win, pick, Ui, UiExt};
use crate::workspace::{SnailDockWorkspaceView, MainRoute};

type Ws = SnailDockWorkspaceView;

pub(crate) struct MatrixDragGhost {
    pub title: String,
    pub bg: u32,
    pub border: u32,
    pub fg: u32,
}
impl gpui::Render for MatrixDragGhost {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let d = div().pad(10.0, 5.0).surface(self.bg, self.border, 7.0);
        d.txt(11.5, self.fg).child(self.title.clone())
    }
}

pub(crate) fn measure_mono_cell_width(w: &mut Window, ff: &SharedString, fs: f32) -> f32 {
    let ts = w.text_system();
    let r = ts.advance(ts.resolve_font(&font(ff.clone())), px(fs), 'M');
    effective_cell_width(r.map_or(0.0, |s| f32::from(s.width)), fs)
}

pub(crate) fn paint_grid(
    b: Bounds<Pixels>,
    rows: Arc<Vec<TerminalPaintRow>>,
    (max_cols, [pad_x, pad_y, cell_w, line_height, font_size]): (usize, [f32; 5]),
    (font_family, palette, ime): (SharedString, ThemePalette, (usize, bool, bool)),
    (w, cx): (&mut Window, &mut App),
) {
    let d = TerminalGridPaintData {
        rows,
        pad_x,
        pad_y,
        max_cols,
        cell_w,
        line_height,
        font_size,
        font_family,
        ime_preedit_caret_utf16: ime.0,
        terminal_owns_ime: ime.1,
        cursor_blink_on: ime.2,
        palette,
    };
    paint_terminal_grid(b, &d, w, cx);
}

fn live_pty<'a>(ws: &'a Ws, sid: &str) -> Option<&'a Arc<PtyTerminal>> {
    let s = ws.coordinator.sessions.iter().find(|s| s.id == sid)?;
    s.live_pty()
}

fn pane_act(t: &mut Ws, sid: &str, op: u8, cx: &mut Context<Ws>) {
    match op {
        0 => t.matrix_state.step_font_size(sid, -1.0),
        1 => t.matrix_state.reset_font_size(sid),
        2 => t.matrix_state.step_font_size(sid, 1.0),
        3 => {
            t.coordinator.select_session(sid);
            t.route = MainRoute::Workspace;
        }
        _ => t.request_close_session(sid, cx),
    }
}

fn render_pty(
    v: &Ws,
    pty: &Arc<PtyTerminal>,
    sid: &str,
    u: Ui<'_>,
    cfg: (usize, bool, f32),
    cx: &mut Context<Ws>,
) -> AnyElement {
    let ((s, p), (slot, foc, fs)) = ((u.s, u.pal), cfg);
    let tp = Tcp::from_hex(p.term_fg, p.term_bg, p.term_cursor);
    pty.set_palette(tp);
    let snap = pty.shared_snapshot();
    let (s_rows, s_cols, off) = (snap.rows.max(1), snap.cols.max(1), snap.scroll_offset);
    let ff: SharedString = v.coordinator.settings.font_family.clone().into();
    let lh = (fs * 1.42).round().max(14.0);
    let term_ime = v.effective_input_surface() == InputSurfaceId::Terminal;
    let ime_on = foc && term_ime;
    let pre = pick(ime_on, v.ime_marked_text.as_str(), "").to_string();
    let u16_n = pre.encode_utf16().count();
    let sel_r = &v.ime_marked_selection_utf16;
    let caret = pick(ime_on, sel_r.as_ref().map_or(u16_n, |r| r.end), 0);
    let blink = v.cursor_blink_on;
    let mut cache = v.term_paint_cache.borrow_mut();
    let paint_rows = cache.build_or_reuse_matrix_rows(sid, &snap, foc, term_ime, blink, &pre);

    let (px_v, py_v, pty_r) = (8.0 * s, 6.0 * s, Arc::clone(pty));
    let other_win = v.coordinator.other_window_owning_session(sid).is_some();
    let gated = v.win_track.pending_restore_window_mode.is_some()
        || other_win
        || v.is_sidebar_live_resizing();
    let ent = cx.entity().clone();
    let (e_p, fh) = (ent.clone(), v.focus_handle.clone());
    let (ff_m, pre_m, pal_c) = (ff.clone(), pre, *p);
    let (sb, sw, sbot) = (sid.to_string(), sid.to_string(), sid.to_string());

    let cv = canvas(
        move |b, w, cx| {
            let cw = measure_mono_cell_width(w, &ff_m, fs);
            let (bw, bh) = (f32::from(b.size.width), f32::from(b.size.height));
            let big = bw > 40.0 && bh > 40.0;
            if foc && big {
                ent.update(cx, |t, _| t.term_canvas_bounds = b);
            }
            let (mut rows, mut cols) = (Arc::clone(&paint_rows), s_cols);
            if !gated && big {
                let tc = (((bw - px_v * 2.0).max(80.0) / cw.max(5.0)) as usize).clamp(20, 420);
                let tr = (((bh - py_v * 2.0).max(40.0) / lh) as usize).clamp(6, 180);
                if tr != s_rows || tc != s_cols {
                    pty_r.resize(tr as u16, tc as u16);
                    let fresh = pty_r.shared_snapshot();
                    cols = fresh.cols.max(1);
                    let r = build_matrix_paint_rows_uncached(&fresh, foc, term_ime, blink, &pre_m);
                    rows = Arc::new(r);
                }
            }
            (b, cw, rows, cols)
        },
        move |_, (b, cw, rows, cols), w, cx| {
            if ime_on {
                w.handle_input(&fh, ElementInputHandler::new(b, e_p.clone()), cx);
            }
            let g = (cols, [px_v, py_v, cw, lh, fs]);
            let f = (ff.clone(), pal_c, (caret, ime_on, blink));
            paint_grid(b, rows, g, f, (w, cx));
        },
    );
    let term_canvas = cv.absolute().inset_0();

    let on_wheel = cx.listener(move |t, ev: &ScrollWheelEvent, _, cx| {
        if t.active_modal.is_some() {
            return;
        }
        let dy = match ev.delta {
            ScrollDelta::Pixels(pt) => f32::from(pt.y) / lh.max(14.0),
            ScrollDelta::Lines(l) => l.y * 2.0,
        };
        let n = accumulate_terminal_wheel_lines(&mut t.term_scroll_accum_y, dy);
        if let Some(p) = (n != 0).then(|| live_pty(t, &sw)).flatten() {
            let cw = effective_cell_width(t.measured_char_width, fs);
            let (c, r) = pixel_to_cell(ev.position, t.term_canvas_bounds, cw, lh, s_rows, s_cols);
            p.handle_wheel(n, r + 1, c + 1);
            t.notify_terminal_only(cx);
        }
    });
    let pill = (off > 0).then(|| {
        let (id, bg) = (format!("matrix-pane-bottom-{slot}"), u.a(p.modal_bg, 0.92));
        let b = u.btn_on(id, format!("↓ {off}L"), p.accent, bg, cx, move |t| {
            let _ = live_pty(t, &sbot).map(|p| p.scroll_to_bottom());
        });
        let b = b.absolute().right(u.px(8.0)).bottom(u.px(8.0));
        let b = b.pad(8.0 * s, 3.0 * s).border_1();
        b.border_color(rgb(p.accent)).text_size(u.px(10.5))
    });
    let on_down = on_down_win(cx, move |t, w, cx| {
        t.active_modal = None;
        t.active_input_surface = Some(InputSurfaceId::Terminal);
        t.reset_cursor_blink();
        w.focus(&t.focus_handle);
        t.focus_matrix_slot(slot, Some(&sb), cx);
    });
    let el = div().id(ss(format!("matrix-pane-term-{slot}")));
    let el = el.relative().fill().term_box(p.term_bg);
    let el = el.on_mouse_down(MouseButton::Left, on_down);
    let el = el.on_scroll_wheel(on_wheel).child(term_canvas);
    el.opt(pill).into_any_element()
}

#[allow(clippy::too_many_arguments)]
pub fn render_live_matrix_pane(
    view: &SnailDockWorkspaceView,
    sess: &ManagedSession,
    scope_key: &str,
    project_badge: Option<String>,
    slot: usize,
    foc: bool,
    s: f32,
    p: &ThemePalette,
    cx: &mut Context<SnailDockWorkspaceView>,
) -> impl IntoElement {
    let (u, sid, title) = (Ui::new(s, p), &sess.id, sess.display_title());
    let bi = |e, z| pick(view.coordinator.settings.language == Language::En, e, z);
    let base_fs = view.coordinator.settings.font_size.clamp(10.0, 32.0);
    let fs = view.matrix_state.font_size_for(sid, base_fs);
    let has_custom = view.matrix_state.pane_font_delta.contains_key(sid);

    let body = if let Some(pty) = sess.live_pty() {
        render_pty(view, pty, sid, u, (slot, foc, fs), cx)
    } else {
        let (sb, sw) = (sid.clone(), sid.clone());
        let m_en = "Dormant session — wake on demand";
        let msg = bi(m_en, "休眠会话 · 按需唤醒终端");
        let w_click = on_click_cx(cx, move |t, cx| {
            let _ = t.coordinator.wake_dormant_session(&sw);
            t.focus_matrix_slot(slot, None, cx);
        });
        let w_id = format!("matrix-pane-wake-{slot}");
        let wl = bi("Wake (↵)", "唤醒 (↵)");
        let wake = u.cta(w_id, wl, p.accent, p.on_solid(p.accent)).on_click(w_click);
        let focus = on_down_cx(cx, move |t, cx| t.focus_matrix_slot(slot, Some(&sb), cx));
        let mark = render_agent_mark(sess.effective_agent_kind(), 22.0 * s, p);
        let d = u.col(10.0).term_box(p.term_bg).centered();
        let d = d.on_mouse_down(MouseButton::Left, focus);
        d.ch3(mark, u.sec(msg, 12.0), wake).into_any_element()
    };

    let sk = scope_key.to_string();
    let on_drop_h = cx.listener(move |t, d: &Drag, _, cx| {
        t.matrix_state
            .assign_session_to_slot(&sk, slot, &d.session_id);
        t.coordinator.select_session(&d.session_id);
        cx.notify();
    });
    let cx_r: &Context<Ws> = cx;
    let (hv, dhv): (Hsla, Hsla) = (rgb(p.row_hover_bg).into(), u.a(p.danger, 0.25));
    let rst = format!("{}pt", fs.round() as i32);
    let rl: &str = &rst;
    let btns = [
        (true, "fs-dec", "A-", 4.5, 10.0, p.text_muted, hv, 0u8),
        (has_custom, "fs-rst", rl, 4.0, 9.5, p.accent, hv, 1),
        (true, "fs-inc", "A+", 4.5, 10.0, p.text_muted, hv, 2),
        (true, "solo", "↗", 5.0, 10.0, p.text_secondary, hv, 3),
        (true, "close", "×", 5.0, 10.5, p.text_muted, dhv, 4),
    ];

    let s_bg = pick(foc, u.a(p.accent, 0.25), u.a(p.border_subtle, 0.5));
    let s_fg = pick(foc, p.accent, p.text_muted);
    let slot_c = u.mono(format!("⌘{}", slot + 1), 10.0, s_fg);
    let slot_c = slot_c.pad(4.5 * s, 1.0 * s).rounded(u.px(4.0)).bg(s_bg);
    let fw = pick(foc, FontWeight::BOLD, FontWeight::MEDIUM);
    let title_e = u.trunc(title.clone(), 11.5, p.text_primary);
    let title_e = title_e.font_weight(fw).truncate();
    let rev = sess.review_parent_id.is_some();
    let rev_t = rev.then(|| u.tag(bi("Review", "审查"), p.purple, 0.22));
    let dorm = sess.is_dormant();
    let dorm_t = dorm.then(|| u.tag(bi("Dormant", "休眠"), p.text_muted, 0.16));
    let mark = render_agent_mark(sess.effective_agent_kind(), 13.0 * s, p);
    let p_tag = project_badge.map(|b| accent_mono_pill(u, b, true));
    let hl = u.row(6.0).fill().overflow_hidden();
    let hl = hl.ch3(slot_c, mark, title_e).opt(p_tag);
    let hdr_left = hl.opt(rev_t).opt(dorm_t);

    let tr = gpui::transparent_black();
    let it = btns.into_iter().filter(|x| x.0);
    let r_btns = it.map(|(_, tag, lbl, pv, sz, fg, hb, op)| {
        let sid_c = sid.clone();
        let clk = on_click_cx(cx_r, move |t, cx| {
            cx.stop_propagation();
            pane_act(t, &sid_c, op, cx);
        });
        let id = format!("mp-{tag}-{slot}");
        let b = u.btn(id, lbl.to_owned(), fg, tr).pad(pv * s, 1.5 * s);
        let b = b.rounded(u.px(4.0)).text_size(u.px(sz));
        b.hover(move |st| st.bg(hb)).on_click(clk)
    });
    let hdr_right = u.row(3.0).children(r_btns);

    let s_foc = sid.clone();
    let hdr_bg = pick(foc, u.a(p.accent, 0.14), u.a(p.topbar_bg, 0.92));
    let hc = on_click_cx(cx_r, move |t, cx| {
        t.focus_matrix_slot(slot, Some(&s_foc), cx)
    });
    let h = u.between().id(ss(format!("matrix-pane-hdr-{slot}")));
    let h = h.topbar(u, 9.0, 0.0, false).h(u.px(30.0)).bg(hdr_bg);
    let h = h.border_color(u.a(p.border_subtle, 0.7)).gap(u.px(6.0));
    let h = h.cursor_pointer().on_click(hc);
    let hdr = drag_sess(h.ch2(hdr_left, hdr_right), sid.clone(), title, p);

    let bd = pick(foc, u.a(p.accent, 0.85), u.a(p.border_subtle, 0.75));
    let drop_bd = p.accent;
    let id = ss(format!("matrix-live-pane-{slot}"));
    let pane = div().id(id).stage_box().flex_col().overflow_hidden();
    let pane = pane.surface_a(rgb(p.card_bg).into(), bd, 9.0 * s);
    let pane = pane.drag_over::<Drag>(move |st, _, _, _| st.border_2().border_color(rgb(drop_bd)));
    pane.on_drop(on_drop_h).ch2(hdr, body)
}
