use std::f32::consts::PI;
use std::path::Path;

use gpui::{
    canvas, div, point, prelude::*, px, rgb, Bounds, Context as Cx, Div, IntoElement as Ie,
    MouseButton, ParentElement, PathBuilder, Pixels, SharedString as Ss, Styled, Window,
};
use snaildock_domain::{AgentKind, I18n};

use crate::icons::{agent_brand_hex, render_agent_mark};
use crate::theme::{hex_with_alpha, ThemePalette as Pal};
use crate::ui_kit::{on_click, on_down, pick, popover_scrim, Ui, UiExt};
use crate::workspace::{ActiveModal, SnailDockWorkspaceView as Ws, MainRoute};

fn abs_wh(x: f32, y: f32, w: f32, h: f32) -> Div {
    div().absolute().left(px(x)).top(px(y)).wh(w, h)
}

fn launch_or_onboard(v: &mut Ws, proj: &str, kind: AgentKind, inst: bool) {
    snaildock_platform::perform_haptic_feedback();
    v.close_radial_launcher();
    if inst {
        let _ = v.coordinator.spawn_session(proj, kind, None);
        v.route = MainRoute::Workspace;
    } else {
        (
            v.onboarding_selected_agent,
            v.onboarding_step,
            v.active_modal,
        ) = (kind, 1, Some(ActiveModal::Onboarding));
    }
}

pub(crate) fn compute_radial_wheel_origin(
    anc: Option<(f32, f32)>,
    sw: f32,
    wsz: f32,
    s: f32,
    ww: f32,
    wh: f32,
) -> (f32, f32) {
    let (m, mt, g) = ((12.0 * s).round(), (44.0 * s).round(), (14.0 * s).round());
    let rl = match anc {
        Some((ax, _)) if ww <= 0.0 || ax + g + wsz + m <= ww => ax + g,
        Some((ax, _)) if ax - g - wsz >= m => ax - g - wsz,
        Some(_) => (ww - wsz - m).max(m),
        None => (sw - 32.0 * s).max(80.0),
    };
    let rt = anc.map_or((152.0 * s).round(), |(_, ay)| ay - wsz * 0.5);
    let cl = |v: f32, lo: f32, lim: f32| {
        pick(lim > 0.0, v.clamp(lo, (lim - wsz - m).max(lo)), v.max(lo)).round()
    };
    (cl(rl, m, ww), cl(rt, mt, wh))
}

fn paint_rings(b: Bounds<Pixels>, or: f32, s: f32, acc: u32, bsub: u32, win: &mut Window) {
    let (cx, cy) = (
        f32::from(b.origin.x) + f32::from(b.size.width) * 0.5,
        f32::from(b.origin.y) + f32::from(b.size.height) * 0.5,
    );
    let pt = |r: f32, a: f32| point(px(cx + r * a.cos()), px(cy + r * a.sin()));
    let draw = |w: &mut Window, pb: PathBuilder, h, a| {
        if let Ok(p) = pb.build() {
            w.paint_path(p, hex_with_alpha(h, a));
        }
    };
    for i in 0..6 {
        let a = -PI * 0.5 + i as f32 * (PI / 3.0);
        let mut sp = PathBuilder::stroke(px(1.0)).dash_array(&[px(2.5), px(3.5)]);
        sp.move_to(pt(32.0 * s, a));
        sp.line_to(pt(or - 24.0 * s, a));
        draw(win, sp, acc, 0.25);
    }
    for (r, w, d, h, a) in [
        (or, 1.15, [4.0, 4.0], acc, 0.42),
        (46.0 * s, 0.9, [2.5, 4.0], bsub, 0.65),
    ] {
        let mut pb = PathBuilder::stroke(px(w)).dash_array(&[px(d[0]), px(d[1])]);
        pb.move_to(pt(r, 0.0));
        for i in 1..=56 {
            pb.line_to(pt(r, (i as f32 / 56.0) * 2.0 * PI));
        }
        draw(win, pb, h, a);
    }
}

pub fn render_radial_launcher_overlay(v: &Ws, pal: &Pal, cx: &mut Cx<Ws>) -> impl Ie {
    let Some(ref proj_path) = v.radial_launcher_project else {
        return div().size(px(0.0)).into_any_element();
    };
    let (cx, proj) = (&*cx, proj_path.clone());
    let short = Path::new(&proj).file_name();
    let short = short.map_or_else(|| proj.clone(), |n| n.to_string_lossy().into_owned());
    let st = &v.coordinator.settings;
    let (s, lang, i18n) = (st.ui_scale.max(0.75), st.language, I18n::global());
    let u = Ui::new(s, pal);
    let (wsz, or, nsz) = ((256.0 * s).round(), (86.0 * s).round(), (56.0 * s).round());
    let mid = wsz * 0.5;
    let dim = |x: f32| pick(x > 100.0, x, 0.0);
    let (ww, wh) = (dim(v.last_window_width), dim(v.last_window_height));
    let (anc, sw) = (v.radial_launcher_anchor, v.presented_sidebar_width());
    let (wl, wt) = compute_radial_wheel_origin(anc, sw, wsz, s, ww, wh);
    let (acc, bsub, hbg) = (pal.accent, pal.border_subtle, pal.row_hover_bg);
    let rings = canvas(
        |b, _, _| b,
        move |b, _, w: &mut Window, _| paint_rings(b, or, s, acc, bsub, w),
    );
    let h = abs_wh(mid - 42.0 * s, mid - 24.0 * s, 84.0 * s, 48.0 * s);
    let h = h.col(0.0).centered().px(u.px(6.0));
    let h = h.surface_a(u.a(pal.card_bg, 0.96), u.a(acc, 0.45), 14.0);
    let l_t = u.c(i18n.get(lang, "radial.launch").to_string(), 9.5, acc);
    let hub = h.children([l_t, u.t(short, 11.0).max_w(u.px(72.0)).truncate()]);
    let nodes = AgentKind::ALL.into_iter().enumerate().map(|(idx, k)| {
        let a = -PI * 0.5 + idx as f32 * (PI / 3.0);
        let (nx, ny) = (
            mid + or * a.cos() - nsz * 0.5,
            mid + or * a.sin() - nsz * 0.5,
        );
        let (pc, br, inst) = (proj.clone(), agent_brand_hex(k, pal), v.is_agent_installed(k));
        let bg = u.a(pal.card_bg, pick(inst, 0.96, 0.55));
        let bd = u.a(pick(inst, br, bsub), pick(inst, 0.42, 0.55));
        let nm = pick(
            inst,
            k.compact_name(),
            i18n.get(lang, "radial.notInstalled"),
        );
        let mark = div().when(!inst, |d| d.opacity(0.45));
        let mark = mark.child(render_agent_mark(k, 18.0 * s, pal));
        let id = Ss::from(format!("radial-node-{}", k.id()));
        let d = abs_wh(nx, ny, nsz, nsz).col(2.5 * s).centered().id(id);
        let d = d.surface_a(bg, bd, 14.0).cursor_pointer();
        let d = d.hover(move |st| {
            if inst {
                st.bg(hex_with_alpha(br, 0.20)).border_color(rgb(br))
            } else {
                st.bg(rgb(hbg))
            }
        });
        let cb = on_click(cx, move |v| launch_or_onboard(v, &pc, k, inst));
        let lbl = u.c(nm, 9.5, pick(inst, pal.text_primary, pal.text_muted));
        d.on_click(cb).children([mark, lbl])
    });
    let w = abs_wh(wl, wt, wsz, wsz).id("radial-launcher-wheel");
    let w = w.rounded_full().bg(u.a(pal.modal_bg, 0.94)).border_1();
    let w = w.border_color(u.a(acc, 0.34));
    let w = w.on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());
    let wheel = w.child(rings.size_full()).child(hub).children(nodes);
    let close = on_down(cx, |v| v.close_radial_launcher());
    let sc = popover_scrim("radial-launcher-backdrop", close);
    let scrim_bg = u.a(pal.scrim, pick(pal.is_light(), 0.16, 0.34));
    sc.bg(scrim_bg).child(wheel).into_any_element()
}

#[cfg(test)]
mod tests {
    use super::compute_radial_wheel_origin;
    #[test]
    fn radial_wheel_follows_clicked_project_and_clamps_to_viewport() {
        let cases = [
            (Some((260.0, 520.0)), 300.0, 1400.0, 900.0, (274.0, 392.0)),
            (Some((260.0, 110.0)), 300.0, 1400.0, 900.0, (274.0, 44.0)),
            (Some((260.0, 840.0)), 300.0, 1400.0, 900.0, (274.0, 632.0)),
            (Some((1150.0, 520.0)), 1200.0, 1200.0, 900.0, (880.0, 392.0)),
            (None, 300.0, 1400.0, 900.0, (268.0, 152.0)),
        ];
        for (a, sw, ww, wh, exp) in cases {
            assert_eq!(compute_radial_wheel_origin(a, sw, 256.0, 1.0, ww, wh), exp);
        }
    }
}
