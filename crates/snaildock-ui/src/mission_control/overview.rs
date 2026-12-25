use std::{cell::Cell, collections::HashSet, rc::Rc, sync::Arc};

use gpui::{canvas, div, prelude::*, px, rgb, Context, Div, IntoElement, SharedString, Stateful};
use snaildock_domain::{AgentKind, I18n, Language, SessionState};
use snaildock_runtime::ManagedSession;

use super::pane::{measure_mono_cell_width, paint_grid};
use super::{accent_mono_pill, project_display_name, ss, McDiv};
use crate::icons::render_agent_mark;
use crate::theme::ThemePalette;
use crate::ui_kit::{on_click, on_click_cx, pick, Ui, UiExt};
use crate::workspace::{SnailDockWorkspaceView, MainRoute};

type Ws = SnailDockWorkspaceView;
type Ms = ManagedSession;
type CardCfg = (f32, f32, usize, SharedString, Rc<Cell<Option<(u32, f32)>>>);

pub fn compute_matrix_grid_for_screen(w: f32, h: f32, x: f32, y: f32, s: f32) -> (usize, f32, f32) {
    let z = s.max(0.5);
    let (gap, aw, ah) = (14.0 * z, w.max(220.0 * z), h.max(200.0 * z));
    let ar = (x / y.max(1.0)).clamp(0.4, 4.0);
    let aspect = pick(x > 100.0 && y > 100.0, ar, 1.6);
    let min_w = (280.0 * z).max(200.0 * z * aspect);
    let max_w = ((ah * 0.42).clamp(256.0 * z, 360.0 * z) * aspect).max(min_w);
    let max_cols = (((aw + gap) / (min_w + gap)).floor() as usize).max(1);
    let min_cols = (((aw + gap) / (max_w + gap)).ceil() as usize).max(1);
    let cols = min_cols.max(3usize.min(max_cols)).min(max_cols).max(1);
    let slot_w = ((aw - gap * (cols.saturating_sub(1) as f32)) / cols as f32).floor();
    let card_w = slot_w.min(max_w).min(aw).max(aw.min(220.0 * z)).round();
    (cols, card_w, (card_w / aspect).round().max(120.0))
}

fn tile_footer(s: &Ms, k: AgentKind, l: Language, p: &ThemePalette) -> (&'static str, String, u32) {
    let g = |key| I18n::global().get(l, key);
    let sh = s.state.localized_short(l);
    let (ok, dn) = (g("status.ready"), g("status.detail.done"));
    use SessionState as S;
    match &s.state {
        _ if s.is_dormant() => ("○", "待唤醒".into(), p.text_muted),
        _ if k == AgentKind::Shell => (">_", "zsh".into(), p.text_muted),
        st if st.is_waiting() => ("●", sh, p.warning),
        S::Thinking | S::ToolUse(_) => ("⠿", format!("{} · {sh}", g("status.running")), p.running),
        st if st.is_running() => ("⠿", sh, p.running),
        S::Done => ("●", format!("{ok} · {dn}"), p.ready),
        S::Error(_) | S::Blocked(_) => ("●", sh, p.danger),
        S::Stopped(_) | S::Canceled => ("●", sh, p.text_muted),
        _ => ("●", sh, p.ready),
    }
}

fn render_card(v: &Ws, sess: &Ms, u: Ui<'_>, cfg: &CardCfg, cx: &Context<Ws>) -> Stateful<Div> {
    let (c, p, s, lang) = (&v.coordinator, u.pal, u.s, v.coordinator.settings.language);
    let (cw_px, ch_px, cap, open_lbl, cw_cache) = cfg;
    let pname = project_display_name(&c.projects, &sess.project_path);
    let proj = c.projects.iter().find(|x| x.path == sess.project_path);
    let badge = match proj.and_then(|x| x.git_branch.as_deref()) {
        Some(b) if !b.is_empty() && b != "HEAD" => format!("{pname} · {b}"),
        _ => pname.clone(),
    };
    let (kind, raw) = (sess.effective_agent_kind(), sess.display_title());
    let is_sh = kind == AgentKind::Shell && (raw.starts_with(['/', '~']) || raw == "zsh");
    let title = pick(is_sh, format!("Shell · {pname}"), raw);
    let (is_run, is_wait) = (sess.state.is_running(), sess.state.is_waiting());
    let is_act = c.active_session_id.as_deref() == Some(sess.id.as_str());
    let (bc, ba) = match (is_wait, is_run, is_act) {
        (true, _, _) => (p.warning, 0.65),
        (_, true, _) => (p.running, 0.55),
        (_, _, true) => (p.border_active, 0.72),
        _ => (p.border_subtle, 0.78),
    };

    let (fs, lh) = ((10.0 * s).clamp(8.5, 16.0), (14.0 * s).clamp(11.5, 22.0));
    let (px_v, py_v, pal_c, bits) = (12.5 * s, 9.0 * s, *p, fs.to_bits());
    let ff = SharedString::from("MesloLGS NF");
    let preview = sess.live_pty().and_then(|pty| {
        let snap = pty.shared_snapshot();
        let mut cache = v.term_paint_cache.borrow_mut();
        let rows = cache.build_or_reuse_overview_rows(&sess.id, &snap, *cap);
        (!rows.is_empty()).then_some((rows, snap.cols.max(1)))
    });
    let preview_el = match preview {
        None => {
            let e = u.mono("❯", fs / s, p.text_muted).pad(px_v, py_v);
            let e = e.line_height(px(lh)).text_color(u.a(p.text_muted, 0.6));
            e.into_any_element()
        }
        Some((rows, cols)) => {
            let (ff_m, cache) = (ff.clone(), Rc::clone(cw_cache));
            let cv = canvas(
                move |b, w, _| {
                    if !matches!(cache.get(), Some((k, _)) if k == bits) {
                        cache.set(Some((bits, measure_mono_cell_width(w, &ff_m, fs))));
                    }
                    (b, cache.get().map_or(fs * 0.6, |x| x.1))
                },
                move |_, (b, cw), w, cx| {
                    let g = (cols, [px_v, py_v, cw, lh, fs]);
                    let f = (ff.clone(), pal_c, (0, false, false));
                    paint_grid(b, Arc::clone(&rows), g, f, (w, cx));
                },
            );
            cv.size_full().into_any_element()
        }
    };

    let (sid_click, sid_close) = (sess.id.clone(), sess.id.clone());
    let close_click = on_click_cx(cx, move |t, cx| {
        cx.stop_propagation();
        t.request_close_session(&sid_close, cx);
    });
    let cb = div().id(ss(format!("mc-close-{}", sess.id)));
    let cb = cb.wh(18.0 * s, 18.0 * s).rounded(u.px(4.5)).centered();
    let cb = cb.text_size(u.px(10.5)).text_color(u.a(p.text_muted, 0.65));
    let cb = cb.hover(|st| st.bg(u.a(p.danger, 0.18)).text_color(rgb(p.danger)));
    let close_btn = cb.on_click(close_click).child("✕");

    let t_el = u.b(title, 12.5).flex_1().min_w(px(0.0)).truncate();
    let hdr_l = u.row(8.0).flex_1().min_w(px(0.0));
    let hdr_l = hdr_l.ch2(render_agent_mark(kind, 14.5 * s, u.pal), t_el);
    let b_el = accent_mono_pill(u, badge, false);
    let hdr_r = u.row(5.0).flex_shrink_0().ch2(b_el, close_btn);
    let hdr = u.between().card_bar(u, 8.5, false).ch2(hdr_l, hdr_r);

    let (fdot, fstat, fcol) = tile_footer(sess, kind, lang, p);
    let fstat_c = pick(is_run || is_wait, fcol, p.text_secondary);
    let (d_el, s_el) = (u.c(fdot, 10.5, fcol), u.c(fstat, 10.5, fstat_c));
    let ftr_l = u.row(5.5).ch2(d_el, s_el);
    let m_el = u.mono(sess.display_model_name(), 10.0, p.text_muted);
    let model = (kind != AgentKind::Shell).then(|| m_el.max_w(u.px(180.0)).truncate());
    let ftr_r = u.row(10.0).opt(model).child(u.sec(open_lbl.clone(), 10.5));
    let ftr = u.between().card_bar(u, 6.5, true).ch2(ftr_l, ftr_r);

    let open = on_click_cx(cx, move |t, cx| {
        t.switch_to_agent_workspace(Some(&sid_click), cx)
    });
    let id = ss(format!("mc-tile-{}", sess.id));
    let tile = div().id(id).wh(*cw_px, *ch_px).col(0.0).overflow_hidden();
    let tile = tile.click_card(rgb(p.card_bg).into(), u.a(bc, ba), 11.0 * s, p.accent);
    let body_el = div().term_box(p.term_bg).child(preview_el);
    tile.on_click(open).ch3(hdr, body_el, ftr)
}

pub fn render_mission_control(
    view: &SnailDockWorkspaceView,
    p: &ThemePalette,
    cx: &mut Context<SnailDockWorkspaceView>,
) -> impl IntoElement {
    let c = &view.coordinator;
    let s = c.settings.ui_scale.max(0.75);
    let (u, lang, i18n) = (Ui::new(s, p), c.settings.language, I18n::global());
    let t = |k: &str| i18n.get(lang, k).to_string();
    let tf = |k: &str, n: usize| i18n.format(lang, k, &[&n.to_string()]);
    let cx_r: &Context<Ws> = cx;

    let visible = c.visible_sessions();
    let live_sids: HashSet<&str> = visible.iter().map(|x| x.id.as_str()).collect();
    view.term_paint_cache
        .borrow_mut()
        .prune_overview_panes(&live_sids);
    let cw_cache: Rc<Cell<Option<(u32, f32)>>> = Rc::new(Cell::new(None));
    let total = visible.len();
    let running = visible.iter().filter(|x| x.state.is_running()).count();
    let waiting = visible.iter().filter(|x| x.state.is_waiting()).count();

    let pos = |v: f32, d: f32| pick(v > 100.0, v, d);
    let ww = pos(view.last_window_width, 1100.0);
    let wh = pos(view.last_window_height, 760.0);
    let sw = pos(view.last_screen_width, ww);
    let sh = pos(view.last_screen_height, wh);
    let (pad_x, gap) = (24.0 * s, 14.0 * s);
    let aw = (ww - view.presented_sidebar_width() - pad_x * 2.0 - 12.0).max(280.0);
    let ah = (wh - 206.0 * s).max(220.0 * s);
    let (_, cw, ch) = compute_matrix_grid_for_screen(aw, ah, sw, sh, s);
    let line_cap = ((ch - 82.0 * s) / (14.0 * s)).floor().clamp(6.0, 32.0) as usize;

    let pill = |n: usize, ic, k, col, a| {
        (n > 0).then(|| {
            let d = div().pad(8.5 * s, 2.5 * s).tint(col, a, a * 2.2, 6.0 * s);
            d.txt(11.0 * s, col).child(format!("{ic} {}", tf(k, n)))
        })
    };
    let tp = div().pad(8.5 * s, 2.5 * s).txt(11.0 * s, p.text_secondary);
    let tp = tp.surface_a(u.a(p.card_bg, 0.85), u.a(p.border_subtle, 0.8), 6.0 * s);
    let tot_pill = tp.child(tf("matrix.liveCount", total));
    let dot = div().txt_b(22.0 * s, p.accent).child(".");
    let title = div().flex().flex_row().items_baseline();
    let title = title.ch2(u.b("Mission Control", 22.0), dot);
    let run_p = pill(running, "⠿", "matrix.runningCount", p.accent, 0.16);
    let wait_p = pill(waiting, "●", "matrix.waitingCount", p.warning, 0.18);
    let title_row = u.row(10.0).ch2(title, tot_pill).opt(run_p).opt(wait_p);

    let bb = u.row(7.0).id("mc-back-terminal");
    let bb = bb.click_row(u, (12.0, 6.0), u.a(p.card_bg, 0.85), 0.85, 7.5);
    let bb = bb.on_click(on_click(cx_r, |x| x.route = MainRoute::Workspace));
    let bl = u.t(t("matrix.backToTerminal"), 11.5);
    let esc = u.mono("Esc", 10.5, p.text_muted);
    let back_btn = bb.ch2(bl, esc);
    let hdr_l = u.col(5.0).ch2(title_row, u.m(t("matrix.subtitle"), 11.5));
    let header = div().w_full().flex().flex_row().items_start();
    let header = header.justify_between().ch2(hdr_l, back_btn);

    let body = if visible.is_empty() {
        let (bg, bd) = (rgb(p.modal_bg).into(), u.a(p.border_subtle, 0.8));
        let add_btns = AgentKind::ALL.into_iter().map(|kind| {
            let click = on_click_cx(cx_r, move |t, cx| {
                if let Some(proj) = t.coordinator.active_project_path() {
                    let _ = t.coordinator.spawn_session(&proj, kind, None);
                    t.route = MainRoute::Workspace;
                } else {
                    t.open_new_project_modal(cx);
                }
            });
            let b = u.row(6.5).id(ss(format!("mc-empty-add-{}", kind.id())));
            let b = b.pad(12.0 * s, 7.0 * s);
            let b = b.click_card(bg, bd, 8.0 * s, p.accent).on_click(click);
            let mk = render_agent_mark(kind, 15.0 * s, u.pal);
            b.ch2(mk, u.t(kind.compact_name(), 12.0))
        });
        let btns = div().wrap_row(8.0 * s).justify_center().children(add_btns);
        let card = u.card(24.0, 14.0).py(u.px(54.0)).items_center();
        card.ch2(u.b(t("matrix.emptyTitle"), 16.0), btns)
    } else {
        let open_lbl: SharedString = format!("{} ↵", t("matrix.openCard")).into();
        let cfg = (cw, ch, line_cap, open_lbl, cw_cache);
        let mk = |se| render_card(view, se, u, &cfg, cx_r);
        div().wrap_row(gap).children(visible.into_iter().map(mk))
    };

    let st = u.col(18.0).id("mission-control-stage").fill().h_full();
    let st = st.pad(pad_x, 20.0 * s).overflow_y_scroll();
    let st = st.overflow_x_hidden().bg(u.a(p.window_bg, 0.94));
    st.ch2(header, body)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn matrix_grid_keeps_screen_aspect_ratio_and_avoids_full_width_stretch() {
        for (aw, ah, sw, sh, min_cols, max_w) in [
            (2060.0, 1144.0, 2560.0, 1440.0, 3, 700.0),
            (1140.0, 694.0, 1512.0, 982.0, 3, 500.0),
            (2460.0, 1094.0, 3440.0, 1440.0, 2, 900.0),
            (340.0, 400.0, 2560.0, 1440.0, 1, 340.0),
            (900.0, 1594.0, 1440.0, 2560.0, 1, 900.0),
        ] {
            let (cols, w, h) = compute_matrix_grid_for_screen(aw, ah, sw, sh, 1.0);
            assert!(cols >= min_cols && w <= max_w && ((w / h) - (sw / sh)).abs() < 0.02);
        }
    }
}
