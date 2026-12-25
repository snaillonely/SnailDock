use gpui::{rgb, rgba, Hsla, SharedString};
use snaildock_code_gpui::CodeTheme;

/// Complete theme specification for `snaildock-markdown-gpui`, derived from host `ThemePalette`.
#[derive(Debug, Clone)]
pub struct MarkdownTheme {
    pub is_light: bool,
    pub bg: Hsla,
    pub surface_bg: Hsla,
    pub card_bg: Hsla,
    pub topbar_bg: Hsla,
    pub border_subtle: Hsla,
    pub border_active: Hsla,
    pub text_primary: Hsla,
    pub text_secondary: Hsla,
    pub text_muted: Hsla,
    pub text_primary_rgb: u32,
    pub accent: Hsla,
    pub ready: Hsla,
    pub warning: Hsla,
    pub danger: Hsla,
    pub purple: Hsla,
    pub cyan: Hsla,
    pub info: Hsla,
    pub selection_bg: Hsla,
    pub search_match_bg: Hsla,
    pub inline_code_bg: Hsla,
    pub quote_bg: Hsla,
    pub table_header_bg: Hsla,
    pub table_stripe_bg: Hsla,
    pub body_font_family: SharedString,
    pub mono_font_family: SharedString,
    pub body_font_size: f32,
    pub ui_scale: f32,
    pub font_scale: f32,
    pub code_theme: CodeTheme,
}

impl MarkdownTheme {
    #[allow(clippy::too_many_arguments)]
    pub fn from_palette_rgb(
        is_light: bool,
        window_bg: u32,
        drawer_bg: u32,
        topbar_bg: u32,
        card_bg: u32,
        row_hover_bg: u32,
        row_active_bg: u32,
        border_subtle: u32,
        border_active: u32,
        text_primary: u32,
        text_secondary: u32,
        text_muted: u32,
        accent: u32,
        ready: u32,
        warning: u32,
        danger: u32,
        purple: u32,
        cyan: u32,
        info: u32,
        mono_font_family: impl Into<SharedString>,
        ui_scale: f32,
        font_scale: f32,
    ) -> Self {
        let with_alpha = |hex: u32, a: f32| -> Hsla {
            let alpha_u8 = (a.clamp(0.0, 1.0) * 255.0).round() as u32;
            rgba((hex << 8) | alpha_u8).into()
        };
        let us = ui_scale.max(0.75);
        let fs = font_scale.clamp(0.80, 1.50);
        let body_font_size = (13.5 * us * fs).clamp(10.0, 26.0);
        let code_font_size = (12.0 * us * fs).clamp(9.5, 24.0);
        let mono: SharedString = mono_font_family.into();

        let code_theme = CodeTheme::from_palette_rgb(
            is_light,
            window_bg,
            drawer_bg,
            topbar_bg,
            card_bg,
            row_hover_bg,
            row_active_bg,
            border_subtle,
            border_active,
            text_primary,
            text_secondary,
            text_muted,
            accent,
            ready,
            warning,
            danger,
            purple,
            cyan,
            info,
            mono.clone(),
            code_font_size,
            us,
        );

        Self {
            is_light,
            bg: rgb(window_bg).into(),
            surface_bg: rgb(drawer_bg).into(),
            card_bg: rgb(card_bg).into(),
            topbar_bg: rgb(topbar_bg).into(),
            border_subtle: with_alpha(border_subtle, 0.72),
            border_active: with_alpha(border_active, 0.85),
            text_primary: rgb(text_primary).into(),
            text_secondary: rgb(text_secondary).into(),
            text_muted: rgb(text_muted).into(),
            text_primary_rgb: text_primary,
            accent: rgb(accent).into(),
            ready: rgb(ready).into(),
            warning: rgb(warning).into(),
            danger: rgb(danger).into(),
            purple: rgb(purple).into(),
            cyan: rgb(cyan).into(),
            info: rgb(info).into(),
            selection_bg: with_alpha(accent, if is_light { 0.24 } else { 0.34 }),
            search_match_bg: with_alpha(warning, if is_light { 0.32 } else { 0.28 }),
            inline_code_bg: with_alpha(card_bg, 0.92),
            quote_bg: with_alpha(card_bg, 0.55),
            table_header_bg: with_alpha(topbar_bg, 0.85),
            table_stripe_bg: with_alpha(card_bg, 0.45),
            body_font_family: SharedString::from(".SystemUIFont"),
            mono_font_family: mono,
            body_font_size,
            ui_scale: us,
            font_scale: fs,
            code_theme,
        }
    }

    pub fn heading_size(&self, level: u8) -> f32 {
        let mult = match level {
            1 => 1.65,
            2 => 1.38,
            3 => 1.18,
            4 => 1.06,
            5 => 0.98,
            _ => 0.92,
        };
        (self.body_font_size * mult).round()
    }

    pub fn theme_cache_tag(&self) -> u64 {
        self.theme_cache_tag_for_scale(1.0)
    }

    pub fn theme_cache_tag_for_scale(&self, scale_factor: f32) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        let mix = |acc: &mut u64, v: u64| {
            *acc ^= v;
            *acc = acc.wrapping_mul(0x0000_0100_0000_01b3);
        };
        mix(&mut h, self.is_light as u64);
        mix(&mut h, self.text_primary_rgb as u64);
        mix(&mut h, (self.body_font_size * 10.0).round() as u64);
        mix(
            &mut h,
            (scale_factor.clamp(0.5, 4.0) * 100.0).round() as u64,
        );
        h
    }
}
