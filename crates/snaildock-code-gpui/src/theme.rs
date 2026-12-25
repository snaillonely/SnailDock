use gpui::{rgb, rgba, FontStyle, FontWeight, Hsla, SharedString};
use snaildock_code::TokenKind;

/// Complete theme specification for `CodeSurface` & JSON panels, constructed by the host
/// from `ThemePalette` (zero hardcoded hex literals inside UI production crates).
#[derive(Debug, Clone)]
pub struct CodeTheme {
    pub is_light: bool,
    pub bg: Hsla,
    pub gutter_bg: Hsla,
    pub topbar_bg: Hsla,
    pub card_bg: Hsla,
    pub row_hover_bg: Hsla,
    pub row_active_bg: Hsla,
    pub border_subtle: Hsla,
    pub border_active: Hsla,
    pub text_primary: Hsla,
    pub text_secondary: Hsla,
    pub text_muted: Hsla,
    pub accent: Hsla,
    pub ready: Hsla,
    pub warning: Hsla,
    pub danger: Hsla,
    pub purple: Hsla,
    pub cyan: Hsla,
    pub info: Hsla,
    pub selection_bg: Hsla,
    pub search_match_bg: Hsla,
    pub active_match_bg: Hsla,
    pub bracket_match_bg: Hsla,
    pub fold_badge_bg: Hsla,
    pub indent_guide: Hsla,
    pub font_family: SharedString,
    pub ui_font_family: SharedString,
    pub font_size_px: f32,
    pub line_height_px: f32,
    pub ui_scale: f32,
}

impl CodeTheme {
    /// Construct a `CodeTheme` from RGB hex tokens supplied by the host theme palette.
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
        font_family: impl Into<SharedString>,
        font_size_px: f32,
        ui_scale: f32,
    ) -> Self {
        let with_alpha = |hex: u32, a: f32| -> Hsla {
            let alpha_u8 = (a.clamp(0.0, 1.0) * 255.0).round() as u32;
            rgba((hex << 8) | alpha_u8).into()
        };
        let fs = font_size_px.clamp(9.0, 28.0);
        let lh = (fs * 1.52).round().max(15.0);
        Self {
            is_light,
            bg: rgb(window_bg).into(),
            gutter_bg: rgb(drawer_bg).into(),
            topbar_bg: rgb(topbar_bg).into(),
            card_bg: rgb(card_bg).into(),
            row_hover_bg: rgb(row_hover_bg).into(),
            row_active_bg: rgb(row_active_bg).into(),
            border_subtle: with_alpha(border_subtle, 0.72),
            border_active: with_alpha(border_active, 0.85),
            text_primary: rgb(text_primary).into(),
            text_secondary: rgb(text_secondary).into(),
            text_muted: rgb(text_muted).into(),
            accent: rgb(accent).into(),
            ready: rgb(ready).into(),
            warning: rgb(warning).into(),
            danger: rgb(danger).into(),
            purple: rgb(purple).into(),
            cyan: rgb(cyan).into(),
            info: rgb(info).into(),
            selection_bg: with_alpha(accent, if is_light { 0.24 } else { 0.34 }),
            search_match_bg: with_alpha(warning, if is_light { 0.28 } else { 0.24 }),
            active_match_bg: with_alpha(warning, if is_light { 0.56 } else { 0.48 }),
            bracket_match_bg: with_alpha(cyan, if is_light { 0.22 } else { 0.26 }),
            fold_badge_bg: with_alpha(accent, 0.16),
            indent_guide: with_alpha(border_subtle, 0.45),
            font_family: font_family.into(),
            ui_font_family: SharedString::from(".SystemUIFont"),
            font_size_px: fs,
            line_height_px: lh,
            ui_scale: ui_scale.max(0.75),
        }
    }

    pub fn token_style(&self, kind: TokenKind) -> (Hsla, FontWeight, FontStyle) {
        match kind {
            TokenKind::Plain => (self.text_primary, FontWeight::NORMAL, FontStyle::Normal),
            TokenKind::Keyword | TokenKind::KeywordControl => {
                (self.purple, FontWeight::MEDIUM, FontStyle::Normal)
            }
            TokenKind::Type | TokenKind::Namespace => {
                (self.warning, FontWeight::MEDIUM, FontStyle::Normal)
            }
            TokenKind::Function | TokenKind::Method => {
                (self.accent, FontWeight::NORMAL, FontStyle::Normal)
            }
            TokenKind::Macro | TokenKind::Lifetime | TokenKind::Label => {
                (self.cyan, FontWeight::MEDIUM, FontStyle::Normal)
            }
            TokenKind::String => (self.ready, FontWeight::NORMAL, FontStyle::Normal),
            TokenKind::Escape | TokenKind::Regex => {
                (self.cyan, FontWeight::SEMIBOLD, FontStyle::Normal)
            }
            TokenKind::Number | TokenKind::Boolean | TokenKind::Constant => {
                (self.warning, FontWeight::NORMAL, FontStyle::Normal)
            }
            TokenKind::Comment => (self.text_muted, FontWeight::NORMAL, FontStyle::Italic),
            TokenKind::DocComment => (self.text_secondary, FontWeight::NORMAL, FontStyle::Italic),
            TokenKind::Operator => (self.cyan, FontWeight::NORMAL, FontStyle::Normal),
            TokenKind::Punctuation | TokenKind::Bracket => {
                (self.text_secondary, FontWeight::NORMAL, FontStyle::Normal)
            }
            TokenKind::Tag => (self.danger, FontWeight::MEDIUM, FontStyle::Normal),
            TokenKind::Attribute | TokenKind::Property => {
                (self.info, FontWeight::NORMAL, FontStyle::Normal)
            }
            TokenKind::Parameter => (self.text_primary, FontWeight::NORMAL, FontStyle::Italic),
            TokenKind::Variable => (self.text_primary, FontWeight::NORMAL, FontStyle::Normal),
            TokenKind::Heading | TokenKind::Strong => {
                (self.accent, FontWeight::BOLD, FontStyle::Normal)
            }
            TokenKind::Emphasis => (self.purple, FontWeight::NORMAL, FontStyle::Italic),
            TokenKind::Link => (self.info, FontWeight::NORMAL, FontStyle::Normal),
            TokenKind::Invalid => (self.danger, FontWeight::BOLD, FontStyle::Normal),
        }
    }
}
