use gpui::{
    div, prelude::*, px, rgb, rgba, svg, AnyElement, App, ClickEvent, Context, Div, FontWeight,
    Hsla, InteractiveElement, IntoElement, MouseButton, MouseDownEvent, ParentElement,
    SharedString, Stateful, StatefulInteractiveElement, Styled, Svg, Window,
};

use crate::theme::{hex_with_alpha, ThemePalette};

pub trait UiExt: Styled + Sized {
    fn row(self, gap: f32) -> Self {
        self.flex().flex_row().items_center().gap(px(gap))
    }
    fn row_between(self) -> Self {
        self.flex().flex_row().items_center().justify_between()
    }
    fn col(self, gap: f32) -> Self {
        self.flex().flex_col().gap(px(gap))
    }
    fn centered(self) -> Self {
        self.flex().items_center().justify_center()
    }
    fn pad(self, x: f32, y: f32) -> Self {
        self.px(px(x)).py(px(y))
    }
    fn wh(self, w: f32, h: f32) -> Self {
        self.w(px(w)).h(px(h))
    }
    fn fill(self) -> Self {
        self.flex_1().min_w(px(0.0)).min_h(px(0.0))
    }
    fn surface(self, bg: u32, border: u32, r: f32) -> Self {
        self.rounded(px(r))
            .bg(rgb(bg))
            .border_1()
            .border_color(rgb(border))
    }
    fn surface_a(self, bg: Hsla, border: Hsla, r: f32) -> Self {
        self.rounded(px(r)).bg(bg).border_1().border_color(border)
    }
    fn tint(self, color: u32, bg_a: f32, border_a: f32, r: f32) -> Self {
        self.surface_a(
            hex_with_alpha(color, bg_a),
            hex_with_alpha(color, border_a),
            r,
        )
    }
    fn txt(self, sz: f32, col: u32) -> Self {
        self.text_size(px(sz)).text_color(rgb(col))
    }
    fn txt_sb(self, sz: f32, col: u32) -> Self {
        self.text_size(px(sz))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(rgb(col))
    }
    fn txt_b(self, sz: f32, col: u32) -> Self {
        self.text_size(px(sz))
            .font_weight(FontWeight::BOLD)
            .text_color(rgb(col))
    }
}

impl<T: Styled + Sized> UiExt for T {}

/// Compact inline branch helper to avoid 5-line `if/else` expressions after `cargo fmt`.
#[inline]
pub fn pick<T>(cond: bool, t: T, f: T) -> T {
    if cond {
        t
    } else {
        f
    }
}

/// Zero-cost scaled theme helper keeping GPUI calls short so `cargo fmt` stays compact.
#[derive(Clone, Copy)]
pub struct Ui<'a> {
    pub s: f32,
    pub pal: &'a ThemePalette,
}

/// Wrap a view mutation closure into a GPUI click handler that automatically calls `cx.notify()`.
pub fn on_click<V: 'static>(
    cx: &Context<V>,
    f: impl Fn(&mut V) + 'static,
) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
    let weak = cx.entity().downgrade();
    move |_, _, app| {
        let _ = weak.update(app, |v, cx| {
            f(v);
            cx.notify();
        });
    }
}

/// Wrap a view+context mutation closure into a GPUI click handler that automatically calls `cx.notify()`.
pub fn on_click_cx<V: 'static>(
    cx: &Context<V>,
    f: impl Fn(&mut V, &mut Context<V>) + 'static,
) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
    let weak = cx.entity().downgrade();
    move |_, _, app| {
        let _ = weak.update(app, |v, cx| {
            f(v, cx);
            cx.notify();
        });
    }
}

/// Wrap a view+window+context mutation closure into a GPUI click handler that calls `cx.notify()`.
pub fn on_click_win<V: 'static>(
    cx: &Context<V>,
    f: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
    let weak = cx.entity().downgrade();
    move |_, win, app| {
        let _ = weak.update(app, |v, cx| {
            f(v, win, cx);
            cx.notify();
        });
    }
}

/// Wrap a view mutation closure into a GPUI left-mouse-down handler that calls `cx.notify()`.
pub fn on_down<V: 'static>(
    cx: &Context<V>,
    f: impl Fn(&mut V) + 'static,
) -> impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static {
    let weak = cx.entity().downgrade();
    move |_, _, app| {
        let _ = weak.update(app, |v, cx| {
            f(v);
            cx.notify();
        });
    }
}

/// Wrap a view+context mutation closure into a GPUI left-mouse-down handler that calls `cx.notify()`.
pub fn on_down_cx<V: 'static>(
    cx: &Context<V>,
    f: impl Fn(&mut V, &mut Context<V>) + 'static,
) -> impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static {
    let weak = cx.entity().downgrade();
    move |_, _, app| {
        let _ = weak.update(app, |v, cx| {
            f(v, cx);
            cx.notify();
        });
    }
}

/// Wrap a view+window+context mutation closure into a GPUI left-mouse-down handler that calls `cx.notify()`.
pub fn on_down_win<V: 'static>(
    cx: &Context<V>,
    f: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
) -> impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static {
    let weak = cx.entity().downgrade();
    move |_, win, app| {
        let _ = weak.update(app, |v, cx| {
            f(v, win, cx);
            cx.notify();
        });
    }
}

impl<'a> Ui<'a> {
    pub fn new(s: f32, pal: &'a ThemePalette) -> Self {
        Self { s, pal }
    }
    pub fn px(&self, v: f32) -> gpui::Pixels {
        px(v * self.s)
    }
    pub fn a(&self, col: u32, alpha: f32) -> Hsla {
        hex_with_alpha(col, alpha)
    }
    pub fn row(&self, gap: f32) -> Div {
        div().row(gap * self.s)
    }
    pub fn between(&self) -> Div {
        div().row_between()
    }
    pub fn col(&self, gap: f32) -> Div {
        div().col(gap * self.s)
    }
    pub fn center(&self) -> Div {
        div().centered()
    }
    pub fn t(&self, text: impl Into<SharedString>, sz: f32) -> Div {
        lbl(text, sz * self.s, self.pal.text_primary)
    }
    pub fn sec(&self, text: impl Into<SharedString>, sz: f32) -> Div {
        lbl(text, sz * self.s, self.pal.text_secondary)
    }
    pub fn m(&self, text: impl Into<SharedString>, sz: f32) -> Div {
        lbl(text, sz * self.s, self.pal.text_muted)
    }
    pub fn c(&self, text: impl Into<SharedString>, sz: f32, col: u32) -> Div {
        lbl(text, sz * self.s, col)
    }
    pub fn b(&self, text: impl Into<SharedString>, sz: f32) -> Div {
        lbl_b(text, sz * self.s, self.pal.text_primary)
    }
    pub fn sb(&self, text: impl Into<SharedString>, sz: f32, col: u32) -> Div {
        lbl_sb(text, sz * self.s, col)
    }
    pub fn mono(&self, text: impl Into<SharedString>, sz: f32, col: u32) -> Div {
        lbl(text, sz * self.s, col).font_family("MesloLGS NF")
    }
    pub fn trunc(&self, text: impl Into<SharedString>, sz: f32, col: u32) -> Div {
        lbl(text, sz * self.s, col)
            .flex_1()
            .min_w(px(0.0))
            .whitespace_nowrap()
            .overflow_hidden()
    }
    pub fn icon(&self, path: &'static str, sz: f32, col: u32) -> Svg {
        icon_svg(path, sz * self.s, col)
    }
    pub fn dot(&self, sz: f32, col: u32) -> Div {
        dot(sz * self.s, col)
    }
    pub fn div_h(&self, alpha: f32) -> Div {
        divider_h(self.pal, alpha)
    }
    pub fn div_v(&self, h: f32) -> Div {
        divider_v(self.pal, h * self.s)
    }
    pub fn panel(&self, bg: u32, bd: u32, r: f32, pad: f32, gap: f32) -> Div {
        self.col(gap)
            .w_full()
            .min_w(px(0.0))
            .p(self.px(pad))
            .surface(bg, bd, r * self.s)
    }
    pub fn bar(&self, ratio: f32, h: f32, col: u32, track: Hsla) -> Div {
        let pct = (ratio.clamp(0.0, 1.0) * 100.0).max(if ratio > 0.0 { 2.0 } else { 0.0 });
        div()
            .w_full()
            .h(self.px(h))
            .rounded_full()
            .bg(track)
            .overflow_hidden()
            .child(
                div()
                    .h_full()
                    .w(gpui::relative(pct / 100.0))
                    .rounded_full()
                    .bg(rgb(col)),
            )
    }
    pub fn seg(
        &self,
        id: impl Into<SharedString>,
        label: impl Into<SharedString>,
        active: bool,
    ) -> Stateful<Div> {
        seg_tab(id, label, active, self.s, self.pal)
    }
    #[allow(clippy::too_many_arguments)]
    pub fn icon_btn<V: 'static>(
        &self,
        id: impl Into<SharedString>,
        path: &'static str,
        icon_sz: f32,
        box_sz: f32,
        col: u32,
        cx: &Context<V>,
        f: impl Fn(&mut V) + 'static,
    ) -> Stateful<Div> {
        icon_btn(
            id,
            path,
            icon_sz * self.s,
            box_sz * self.s,
            col,
            rgb(self.pal.row_hover_bg).into(),
        )
        .on_click(on_click(cx, f))
    }
    pub fn card(&self, pad: f32, gap: f32) -> Div {
        self.col(gap)
            .w_full()
            .min_w(px(0.0))
            .p(self.px(pad))
            .surface_a(
                self.a(self.pal.card_bg, 0.55),
                self.a(self.pal.border_subtle, 0.72),
                12.0 * self.s,
            )
    }
    pub fn tag(&self, text: impl Into<SharedString>, col: u32, bg_a: f32) -> Div {
        div()
            .flex_shrink_0()
            .whitespace_nowrap()
            .pad(6.5 * self.s, 2.0 * self.s)
            .rounded(self.px(4.5))
            .bg(self.a(col, bg_a))
            .txt(10.5 * self.s, col)
            .child(text.into())
    }
    pub fn pill(
        &self,
        id: impl Into<SharedString>,
        text: impl Into<SharedString>,
        active: bool,
    ) -> Stateful<Div> {
        let bg = if active {
            self.a(self.pal.accent, 0.24)
        } else {
            self.a(self.pal.topbar_bg, 0.72)
        };
        let bd = if active {
            rgb(self.pal.accent).into()
        } else {
            self.a(self.pal.border_subtle, 0.7)
        };
        div()
            .id(id.into())
            .pad(10.0 * self.s, 4.5 * self.s)
            .surface_a(bg, bd, 6.5 * self.s)
            .txt(11.5 * self.s, self.pal.text_primary)
            .cursor_pointer()
            .child(text.into())
    }
    pub fn btn(
        &self,
        id: impl Into<SharedString>,
        text: impl Into<SharedString>,
        fg: u32,
        bg: Hsla,
    ) -> Stateful<Div> {
        div()
            .id(id.into())
            .flex_shrink_0()
            .whitespace_nowrap()
            .pad(9.5 * self.s, 4.5 * self.s)
            .rounded(self.px(6.0))
            .bg(bg)
            .txt(11.5 * self.s, fg)
            .cursor_pointer()
            .child(text.into())
    }
    pub fn cta(
        &self,
        id: impl Into<SharedString>,
        text: impl Into<SharedString>,
        bg: u32,
        fg: u32,
    ) -> Stateful<Div> {
        div()
            .id(id.into())
            .pad(13.0 * self.s, 6.0 * self.s)
            .rounded(self.px(7.0))
            .bg(rgb(bg))
            .txt_sb(12.0 * self.s, fg)
            .cursor_pointer()
            .child(text.into())
    }
    pub fn toggle(
        &self,
        id: &'static str,
        title: impl Into<SharedString>,
        desc: impl Into<SharedString>,
        on: bool,
        on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Div {
        self.between()
            .w_full()
            .gap(self.px(12.0))
            .child(
                self.col(2.0)
                    .flex_1()
                    .min_w(px(0.0))
                    .child(self.t(title, 12.5).font_weight(FontWeight::MEDIUM))
                    .child(self.m(desc, 11.0)),
            )
            .child(
                toggle_switch(id, on, self.s, self.pal)
                    .flex_shrink_0()
                    .on_click(on_click),
            )
    }
    pub fn btn_on<V: 'static>(
        &self,
        id: impl Into<SharedString>,
        text: impl Into<SharedString>,
        fg: u32,
        bg: Hsla,
        cx: &Context<V>,
        f: impl Fn(&mut V) + 'static,
    ) -> Stateful<Div> {
        self.btn(id, text, fg, bg).on_click(on_click(cx, f))
    }
    pub fn pill_on<V: 'static>(
        &self,
        id: impl Into<SharedString>,
        text: impl Into<SharedString>,
        active: bool,
        cx: &Context<V>,
        f: impl Fn(&mut V) + 'static,
    ) -> Stateful<Div> {
        self.pill(id, text, active).on_click(on_click(cx, f))
    }
    pub fn cta_on<V: 'static>(
        &self,
        id: impl Into<SharedString>,
        text: impl Into<SharedString>,
        bg: u32,
        fg: u32,
        cx: &Context<V>,
        f: impl Fn(&mut V) + 'static,
    ) -> Stateful<Div> {
        self.cta(id, text, bg, fg).on_click(on_click(cx, f))
    }
    pub fn menu_row<V: 'static>(
        &self,
        id: impl Into<SharedString>,
        text: impl Into<SharedString>,
        col: u32,
        cx: &Context<V>,
        f: impl Fn(&mut V) + 'static,
    ) -> Stateful<Div> {
        self.c(text, 12.0, col)
            .id(id.into())
            .pad(9.0 * self.s, 5.5 * self.s)
            .rounded(self.px(6.0))
            .cursor_pointer()
            .hover(|st| st.bg(rgb(self.pal.row_hover_bg)))
            .on_click(on_click(cx, f))
    }
    #[allow(clippy::too_many_arguments)]
    pub fn ctx_menu<V: 'static>(
        &self,
        scrim_id: &'static str,
        card_id: &'static str,
        x: f32,
        y: f32,
        w: f32,
        items: Vec<AnyElement>,
        cx: &Context<V>,
        on_close: impl Fn(&mut V) + 'static,
    ) -> Stateful<Div> {
        popover_scrim(scrim_id, on_down(cx, on_close)).child(
            self.col(2.0)
                .id(card_id)
                .absolute()
                .left(px(x.max(8.0)))
                .top(px(y.max(8.0)))
                .w(self.px(w))
                .p(self.px(5.0))
                .surface(self.pal.modal_bg, self.pal.border_subtle, 9.0 * self.s)
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .children(items),
        )
    }
}

pub fn hstack(gap: f32) -> Div {
    div().row(gap)
}

pub fn hstack_between() -> Div {
    div().row_between()
}

pub fn vstack(gap: f32) -> Div {
    div().col(gap)
}

pub fn center() -> Div {
    div().centered()
}

pub fn lbl(text: impl Into<SharedString>, size: f32, color: u32) -> Div {
    div().txt(size, color).child(text.into())
}

pub fn lbl_sb(text: impl Into<SharedString>, size: f32, color: u32) -> Div {
    div().txt_sb(size, color).child(text.into())
}

pub fn lbl_b(text: impl Into<SharedString>, size: f32, color: u32) -> Div {
    div().txt_b(size, color).child(text.into())
}

pub fn muted(text: impl Into<SharedString>, size: f32, pal: &ThemePalette) -> Div {
    lbl(text, size, pal.text_muted)
}

pub fn icon_svg(path: &'static str, size: f32, color: u32) -> Svg {
    svg().path(path).size(px(size)).text_color(rgb(color))
}

pub fn dot(size: f32, color: u32) -> Div {
    div()
        .wh(size, size)
        .rounded_full()
        .flex_shrink_0()
        .bg(rgb(color))
}

pub fn card(pal: &ThemePalette, pad: f32, radius: f32) -> Div {
    div().p(px(pad)).surface_a(
        rgb(pal.card_bg).into(),
        hex_with_alpha(pal.border_subtle, 0.7),
        radius,
    )
}

pub fn divider_h(pal: &ThemePalette, alpha: f32) -> Div {
    div()
        .w_full()
        .h(px(1.0))
        .bg(hex_with_alpha(pal.border_subtle, alpha))
}

pub fn divider_v(pal: &ThemePalette, h: f32) -> Div {
    div().wh(1.0, h).bg(hex_with_alpha(pal.border_subtle, 0.65))
}

pub fn badge(text: impl Into<SharedString>, color: u32, bg_alpha: f32, size: f32) -> Div {
    div()
        .pad(6.0, 1.5)
        .rounded(px(4.0))
        .bg(hex_with_alpha(color, bg_alpha))
        .txt(size, color)
        .child(text.into())
}

pub fn kbd_chip(key: impl Into<SharedString>, scale: f32, pal: &ThemePalette) -> Div {
    div()
        .pad(5.0 * scale, 1.5 * scale)
        .surface_a(
            rgb(pal.card_bg).into(),
            hex_with_alpha(pal.border_subtle, 0.7),
            4.0 * scale,
        )
        .txt(10.0 * scale, pal.text_muted)
        .child(key.into())
}

pub fn pill_btn(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    scale: f32,
    active: bool,
    pal: &ThemePalette,
) -> Stateful<Div> {
    let bg: Hsla = if active {
        hex_with_alpha(pal.accent, 0.24)
    } else {
        rgb(pal.card_bg).into()
    };
    let hbg: Hsla = if active {
        hex_with_alpha(pal.accent, 0.30)
    } else {
        rgb(pal.row_hover_bg).into()
    };
    let fg = if active {
        pal.text_primary
    } else {
        pal.text_secondary
    };
    div()
        .id(id.into())
        .pad(8.0 * scale, 4.0 * scale)
        .rounded(px(6.0 * scale))
        .bg(bg)
        .hover(move |s| s.bg(hbg))
        .cursor_pointer()
        .txt(11.0 * scale, fg)
        .child(label.into())
}

pub fn accent_btn(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    scale: f32,
    color: u32,
    filled: bool,
    pal: &ThemePalette,
) -> Stateful<Div> {
    let (bg, bd, fg): (Hsla, Hsla, u32) = if filled {
        (rgb(color).into(), rgb(color).into(), pal.on_solid(color))
    } else {
        (
            hex_with_alpha(color, 0.16),
            hex_with_alpha(color, 0.48),
            color,
        )
    };
    div()
        .id(id.into())
        .pad(11.0 * scale, 5.5 * scale)
        .surface_a(bg, bd, 7.0 * scale)
        .hover(move |s| s.bg(hex_with_alpha(color, if filled { 0.88 } else { 0.26 })))
        .cursor_pointer()
        .centered()
        .txt(11.5 * scale, fg)
        .child(label.into())
}

pub fn ghost_btn(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    scale: f32,
    pal: &ThemePalette,
) -> Stateful<Div> {
    div()
        .id(id.into())
        .pad(10.0 * scale, 5.5 * scale)
        .surface_a(
            rgb(pal.card_bg).into(),
            hex_with_alpha(pal.border_subtle, 0.8),
            7.0 * scale,
        )
        .hover(|s| s.bg(rgb(pal.row_hover_bg)))
        .cursor_pointer()
        .centered()
        .txt(11.5 * scale, pal.text_secondary)
        .child(label.into())
}

pub fn btn_flat(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    sz: f32,
    fg: u32,
    bg: u32,
    scale: f32,
) -> Stateful<Div> {
    div()
        .id(id.into())
        .pad(11.0 * scale, 5.5 * scale)
        .rounded(px(7.0 * scale))
        .bg(rgb(bg))
        .txt(sz * scale, fg)
        .cursor_pointer()
        .child(label.into())
}

#[allow(clippy::too_many_arguments)]
pub fn btn_tint(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    sz: f32,
    fg: u32,
    col: u32,
    bg_a: f32,
    bd_a: f32,
    scale: f32,
) -> Stateful<Div> {
    div()
        .id(id.into())
        .pad(8.5 * scale, 3.0 * scale)
        .tint(col, bg_a, bd_a, 6.0 * scale)
        .txt(sz * scale, fg)
        .cursor_pointer()
        .child(label.into())
}

pub fn icon_btn(
    id: impl Into<SharedString>,
    path: &'static str,
    icon_sz: f32,
    box_sz: f32,
    color: u32,
    hover_bg: Hsla,
) -> Stateful<Div> {
    div()
        .id(id.into())
        .wh(box_sz, box_sz)
        .rounded(px(6.0))
        .centered()
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .child(icon_svg(path, icon_sz, color))
}

pub fn toggle_switch(
    id: impl Into<SharedString>,
    on: bool,
    scale: f32,
    pal: &ThemePalette,
) -> Stateful<Div> {
    div()
        .id(id.into())
        .wh(34.0 * scale, 19.0 * scale)
        .px(px(3.0 * scale))
        .rounded_full()
        .bg(if on {
            rgb(pal.accent).into()
        } else {
            hex_with_alpha(pal.border_subtle, 0.9)
        })
        .flex()
        .items_center()
        .when(on, |d| d.justify_end())
        .when(!on, |d| d.justify_start())
        .cursor_pointer()
        .child(dot(13.0 * scale, pal.switch_knob))
}

pub fn seg_tab(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    active: bool,
    scale: f32,
    pal: &ThemePalette,
) -> Stateful<Div> {
    let (bg, bd, fg) = if active {
        (
            hex_with_alpha(pal.accent, 0.22),
            hex_with_alpha(pal.accent, 0.55),
            pal.text_primary,
        )
    } else {
        (
            gpui::transparent_black(),
            gpui::transparent_black(),
            pal.text_secondary,
        )
    };
    div()
        .id(id.into())
        .pad(10.0 * scale, 5.0 * scale)
        .surface_a(bg, bd, 6.5 * scale)
        .hover(|s| s.bg(hex_with_alpha(pal.accent, if active { 0.26 } else { 0.1 })))
        .cursor_pointer()
        .txt(11.5 * scale, fg)
        .child(label.into())
}

pub fn scrim(id: &'static str, alpha: f32) -> Stateful<Div> {
    let a = (alpha.clamp(0.0, 1.0) * 255.0).round() as u32;
    div().id(id).absolute().inset_0().bg(rgba(a)).centered()
}

pub fn popover_scrim(
    id: &'static str,
    on_close: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    div()
        .id(id)
        .absolute()
        .inset_0()
        .on_mouse_down(MouseButton::Left, on_close)
}

pub fn modal_card(
    id: &'static str,
    w: f32,
    max_h: f32,
    scale: f32,
    pal: &ThemePalette,
) -> Stateful<Div> {
    div()
        .id(id)
        .w(px(w * scale))
        .max_h(px(max_h))
        .surface_a(
            rgb(pal.modal_bg).into(),
            hex_with_alpha(pal.border_subtle, 0.92),
            13.0 * scale,
        )
        .col(0.0)
        .overflow_hidden()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
}

pub fn modal_box(
    id: &'static str,
    w: f32,
    border: u32,
    scale: f32,
    pal: &ThemePalette,
) -> Stateful<Div> {
    div()
        .id(id)
        .w(px(w * scale))
        .p(px(20.0 * scale))
        .surface(pal.modal_bg, border, 14.0 * scale)
        .col(12.0 * scale)
        .on_click(|_, _, cx| cx.stop_propagation())
}

#[allow(clippy::too_many_arguments)]
pub fn opt_card(
    id: &'static str,
    title: impl Into<SharedString>,
    desc: impl Into<SharedString>,
    title_col: u32,
    bg: Hsla,
    border: Hsla,
    scale: f32,
    pal: &ThemePalette,
) -> Stateful<Div> {
    div()
        .id(id)
        .p(px(10.0 * scale))
        .surface_a(bg, border, 9.0 * scale)
        .cursor_pointer()
        .child(lbl_sb(title, 12.5 * scale, title_col))
        .child(lbl(desc, 11.0 * scale, pal.text_secondary))
}

pub fn close_x(
    id: &'static str,
    scale: f32,
    pal: &ThemePalette,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    div()
        .id(id)
        .wh(24.0 * scale, 24.0 * scale)
        .rounded(px(6.0 * scale))
        .centered()
        .cursor_pointer()
        .hover(|s| s.bg(rgb(pal.row_hover_bg)))
        .txt(12.0 * scale, pal.text_muted)
        .on_click(on_click)
        .child("✕")
}

pub fn modal_header(
    title: impl Into<SharedString>,
    close_id: &'static str,
    scale: f32,
    pal: &ThemePalette,
    on_close: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Div {
    div()
        .row_between()
        .pad(16.0 * scale, 12.0 * scale)
        .border_b_1()
        .border_color(hex_with_alpha(pal.border_subtle, 0.7))
        .child(lbl_sb(title, 13.5 * scale, pal.text_primary))
        .child(close_x(close_id, scale, pal, on_close))
}

pub fn section_hdr(
    title: impl Into<SharedString>,
    right: Option<SharedString>,
    scale: f32,
    pal: &ThemePalette,
) -> Div {
    div()
        .row_between()
        .child(muted(title, 11.0 * scale, pal))
        .when_some(right, |d, r| d.child(muted(r, 10.0 * scale, pal)))
}

pub fn setting_row(
    title: impl Into<SharedString>,
    desc: Option<SharedString>,
    scale: f32,
    pal: &ThemePalette,
    control: impl IntoElement,
) -> Div {
    div()
        .row_between()
        .gap(px(12.0 * scale))
        .py(px(6.0 * scale))
        .child(
            vstack(2.0 * scale)
                .flex_1()
                .child(lbl(title, 12.0 * scale, pal.text_primary))
                .when_some(desc, |d, s| d.child(muted(s, 10.5 * scale, pal))),
        )
        .child(control)
}
