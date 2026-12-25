//! Custom GPUI `Element` rendering one visual code line via `TextSystem::shape_line`
//! (merged contiguous `TextRun`s — never 1 Element per token) and recording real shaped
//! `LineLayout` geometry for accurate mouse hit-testing across CJK, emoji, and Tabs.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    fill, font, point, px, quad, size, App, BorderStyle, Bounds, Element, ElementId,
    GlobalElementId, Hsla, InspectorElementId, IntoElement, LayoutId, LineLayout, Pixels,
    ShapedLine, SharedString, Style, TextRun, UnderlineStyle, Window,
};
use snaildock_code::TokenIndex;
use snaildock_document::SourceSpan;

use crate::display_map::DisplayRow;
use crate::theme::CodeTheme;

/// Per-frame shaped geometry registry mapping visible `display_row_idx -> (bounds, LineLayout)`.
pub type RowGeometryRegistry = Rc<RefCell<HashMap<usize, (Bounds<Pixels>, Arc<LineLayout>)>>>;

#[derive(Debug, Clone)]
pub struct RowHighlightOverlay {
    pub selection_disp: Option<(usize, usize)>,
    pub search_matches_disp: Vec<(usize, usize, bool)>, // (start, end, is_active)
    pub bracket_disp: Vec<(usize, usize)>,
    pub caret_disp: Option<usize>,
    pub ime_preedit: Option<String>,
    pub tab_size: usize,
    pub show_indent_guides: bool,
    pub scroll_x_px: f32,
}

impl Default for RowHighlightOverlay {
    fn default() -> Self {
        Self {
            selection_disp: None,
            search_matches_disp: Vec::new(),
            bracket_disp: Vec::new(),
            caret_disp: None,
            ime_preedit: None,
            tab_size: 4,
            show_indent_guides: true,
            scroll_x_px: 0.0,
        }
    }
}

/// Custom single-row GPUI element shaped through `TextSystem::shape_line`.
pub struct ShapedCodeLineElement {
    display_idx: usize,
    text: SharedString,
    runs: Vec<TextRun>,
    font_size: Pixels,
    line_height: Pixels,
    indent_cols: usize,
    fold_placeholder: Option<SharedString>,
    overlay: RowHighlightOverlay,
    theme: CodeTheme,
    geometry: Option<RowGeometryRegistry>,
}

impl ShapedCodeLineElement {
    pub fn from_display_row(
        display_idx: usize,
        row: &DisplayRow,
        tokens: &TokenIndex,
        theme: &CodeTheme,
        mut overlay: RowHighlightOverlay,
        geometry: Option<RowGeometryRegistry>,
    ) -> Self {
        let mut display_text = row.display_text.clone();
        // If active edit caret has IME marked preedit text, splice it visually at caret position
        // without mutating `SourceSnapshot` AND shift post-caret overlays while keeping syntax colors.
        let mut preedit_range: Option<(usize, usize)> = None;
        if let (Some(caret), Some(ref preedit)) = (overlay.caret_disp, &overlay.ime_preedit) {
            if !preedit.is_empty() {
                let mut ins = caret.min(display_text.len());
                while ins > 0 && !display_text.is_char_boundary(ins) {
                    ins -= 1;
                }
                let plen = preedit.len();
                display_text.insert_str(ins, preedit);
                preedit_range = Some((ins, ins + plen));
                overlay.caret_disp = Some(ins + plen);
                let shift = |pos: usize| if pos >= ins { pos + plen } else { pos };
                if let Some((s, e)) = overlay.selection_disp {
                    overlay.selection_disp = Some((shift(s), shift(e)));
                }
                for (s, e, _) in &mut overlay.search_matches_disp {
                    *s = shift(*s);
                    *e = shift(*e);
                }
                for (s, e) in &mut overlay.bracket_disp {
                    *s = shift(*s);
                    *e = shift(*e);
                }
            }
        }

        let runs = build_merged_text_runs(&display_text, row, tokens, theme, preedit_range);
        let placeholder = match (&row.fold_placeholder, row.segmented_long_line) {
            (Some(fp), _) => Some(SharedString::from(fp.clone())),
            (None, true) => Some(SharedString::from("… 16KiB segment")),
            (None, false) => None,
        };

        Self {
            display_idx,
            text: SharedString::from(display_text),
            runs,
            font_size: px(theme.font_size_px),
            line_height: px(theme.line_height_px),
            indent_cols: row.indent_cols,
            fold_placeholder: placeholder,
            overlay,
            theme: theme.clone(),
            geometry,
        }
    }
}

fn build_merged_text_runs(
    display_text: &str,
    row: &DisplayRow,
    tokens: &TokenIndex,
    theme: &CodeTheme,
    preedit_range: Option<(usize, usize)>,
) -> Vec<TextRun> {
    if display_text.is_empty() {
        return Vec::new();
    }

    let make_run = |len: usize,
                    color: Hsla,
                    weight: gpui::FontWeight,
                    style: gpui::FontStyle,
                    underline: bool|
     -> TextRun {
        let mut f = font(theme.font_family.clone());
        f.weight = weight;
        f.style = style;
        TextRun {
            len,
            font: f,
            color,
            background_color: None,
            underline: underline.then_some(UnderlineStyle {
                color: Some(theme.accent),
                thickness: px(1.5),
                wavy: false,
            }),
            strikethrough: None,
        }
    };

    let line_tokens = tokens.tokens_in_range(row.source_span);
    let mut base_runs: Vec<TextRun> = if line_tokens.is_empty() {
        vec![make_run(
            row.display_text.len(),
            theme.text_primary,
            gpui::FontWeight::NORMAL,
            gpui::FontStyle::Normal,
            false,
        )]
    } else {
        let mut runs: Vec<TextRun> = Vec::with_capacity(line_tokens.len() + 2);
        let mut cursor = 0usize;
        let base_len = row.display_text.len();

        let push_merged = |runs: &mut Vec<TextRun>, run: TextRun| {
            if run.len == 0 {
                return;
            }
            if let Some(last) = runs.last_mut() {
                if last.color == run.color
                    && last.font.weight == run.font.weight
                    && last.font.style == run.font.style
                    && last.underline == run.underline
                {
                    last.len += run.len;
                    return;
                }
            }
            runs.push(run);
        };

        for tok in line_tokens {
            let clipped = SourceSpan::new(
                tok.span.start.max(row.source_span.start),
                tok.span.end.min(row.source_span.end),
            );
            if clipped.is_empty() {
                continue;
            }
            let d_start = row.source_byte_to_display_byte(clipped.start).min(base_len);
            let d_end = row.source_byte_to_display_byte(clipped.end).min(base_len);
            if d_start > cursor {
                push_merged(
                    &mut runs,
                    make_run(
                        d_start - cursor,
                        theme.text_primary,
                        gpui::FontWeight::NORMAL,
                        gpui::FontStyle::Normal,
                        false,
                    ),
                );
                cursor = d_start;
            }
            if d_end > cursor {
                let (col, fw, fs) = theme.token_style(tok.kind);
                push_merged(&mut runs, make_run(d_end - cursor, col, fw, fs, false));
                cursor = d_end;
            }
        }

        if cursor < base_len {
            push_merged(
                &mut runs,
                make_run(
                    base_len - cursor,
                    theme.text_primary,
                    gpui::FontWeight::NORMAL,
                    gpui::FontStyle::Normal,
                    false,
                ),
            );
        }
        runs
    };

    // If IME preedit is active, splice the underlined preedit run while preserving surrounding syntax runs.
    if let Some((ps, pe)) = preedit_range {
        if pe > ps {
            let mut spliced = Vec::with_capacity(base_runs.len() + 2);
            let mut acc = 0usize;
            let mut inserted = false;
            let preedit_run = make_run(
                pe - ps,
                theme.accent,
                gpui::FontWeight::MEDIUM,
                gpui::FontStyle::Normal,
                true,
            );
            for mut r in base_runs.drain(..) {
                if r.len == 0 {
                    continue;
                }
                if !inserted && ps <= acc {
                    spliced.push(preedit_run.clone());
                    inserted = true;
                }
                if !inserted && ps > acc && ps < acc + r.len {
                    let left_len = ps - acc;
                    let right_len = r.len - left_len;
                    let mut left = r.clone();
                    left.len = left_len;
                    r.len = right_len;
                    spliced.push(left);
                    spliced.push(preedit_run.clone());
                    inserted = true;
                    spliced.push(r);
                    acc += left_len + right_len;
                } else {
                    acc += r.len;
                    spliced.push(r);
                }
            }
            if !inserted {
                spliced.push(preedit_run);
            }
            return spliced;
        }
    }

    base_runs
}

pub struct ShapedCodeLinePrepaint {
    shaped: ShapedLine,
    fold_badge: Option<ShapedLine>,
    space_advance: Pixels,
}

impl IntoElement for ShapedCodeLineElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for ShapedCodeLineElement {
    type RequestLayoutState = ();
    type PrepaintState = ShapedCodeLinePrepaint;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = gpui::relative(1.0).into();
        style.size.height = self.line_height.into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let wts = window.text_system();
        let shaped = if self.text.is_empty() {
            ShapedLine::default()
        } else {
            // Contract (Doc 05 §5.2): `shape_line` NEVER receives `\n`.
            debug_assert!(!self.text.contains('\n'));
            wts.shape_line(self.text.clone(), self.font_size, &self.runs, None)
        };

        let mono_font = font(self.theme.font_family.clone());
        let font_id = wts.resolve_font(&mono_font);
        let space_advance = wts
            .advance(font_id, self.font_size, ' ')
            .map(|s| s.width)
            .unwrap_or(px(self.theme.font_size_px * 0.6));

        let fold_badge = self.fold_placeholder.as_ref().map(|summary| {
            let mut bf = font(self.theme.font_family.clone());
            bf.weight = gpui::FontWeight::MEDIUM;
            let run = TextRun {
                len: summary.len(),
                font: bf,
                color: self.theme.accent,
                background_color: None,
                underline: None,
                strikethrough: None,
            };
            wts.shape_line(
                summary.clone(),
                px((self.theme.font_size_px - 1.0).max(9.5)),
                &[run],
                None,
            )
        });
        let _ = cx;

        if let Some(ref reg) = self.geometry {
            let text_origin = point(
                bounds.origin.x - px(self.overlay.scroll_x_px),
                bounds.origin.y,
            );
            let shifted_bounds = Bounds::new(text_origin, bounds.size);
            // `ShapedLine` derefs to `LineLayout`; clone the layout via `Arc::new` isn't needed if we copy fields.
            let layout_copy = LineLayout {
                font_size: shaped.font_size,
                width: shaped.width,
                ascent: shaped.ascent,
                descent: shaped.descent,
                runs: shaped.runs.clone(),
                len: shaped.len(),
            };
            reg.borrow_mut()
                .insert(self.display_idx, (shifted_bounds, Arc::new(layout_copy)));
        }

        ShapedCodeLinePrepaint {
            shaped,
            fold_badge,
            space_advance,
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let origin = point(
            bounds.origin.x - px(self.overlay.scroll_x_px),
            bounds.origin.y,
        );
        let line_h = self.line_height;

        // 1. Subtle vertical indent guides at each tab stop (strictly `< indent_cols` so guides
        // never paint on top of the first non-whitespace character).
        if self.overlay.show_indent_guides && self.indent_cols > self.overlay.tab_size {
            let step = self.overlay.tab_size.max(2);
            let mut col = step;
            while col < self.indent_cols {
                let gx = origin.x + prepaint.space_advance * (col as f32);
                if gx >= bounds.origin.x && gx <= bounds.origin.x + bounds.size.width {
                    window.paint_quad(fill(
                        Bounds::new(point(gx, bounds.origin.y), size(px(1.0), line_h)),
                        self.theme.indent_guide,
                    ));
                }
                col += step;
            }
        }

        // Helper to paint an x-span quad using exact shaped glyph geometry.
        let mut paint_range_quad = |s: usize, e: usize, color: Hsla| {
            let x0 = prepaint.shaped.x_for_index(s);
            let x1 = if e > self.text.len() {
                prepaint.shaped.width + prepaint.space_advance
            } else {
                prepaint.shaped.x_for_index(e)
            };
            let w = (x1 - x0).max(px(4.0));
            window.paint_quad(fill(
                Bounds::new(point(origin.x + x0, origin.y), size(w, line_h)),
                color,
            ));
        };

        // 2. Matching bracket highlight.
        for &(bs, be) in &self.overlay.bracket_disp {
            paint_range_quad(bs, be, self.theme.bracket_match_bg);
        }

        // 3. Search match highlights.
        for &(ms, me, active) in &self.overlay.search_matches_disp {
            paint_range_quad(
                ms,
                me,
                if active {
                    self.theme.active_match_bg
                } else {
                    self.theme.search_match_bg
                },
            );
        }

        // 4. Selection highlight.
        if let Some((ss, se)) = self.overlay.selection_disp {
            if se > ss {
                paint_range_quad(ss, se, self.theme.selection_bg);
            }
        }

        // 5. Paint shaped text line in one call.
        if !self.text.is_empty() {
            let _ = prepaint.shaped.paint(origin, line_h, window, cx);
        }

        // 6. Fold placeholder badge at end of folded header line.
        if let Some(ref badge) = prepaint.fold_badge {
            let bx = origin.x + prepaint.shaped.width + px(8.0);
            let bw = badge.width + px(10.0);
            let bh = (line_h - px(4.0)).max(px(12.0));
            let by = origin.y + (line_h - bh) * 0.5;
            window.paint_quad(quad(
                Bounds::new(point(bx, by), size(bw, bh)),
                px(4.0),
                self.theme.fold_badge_bg,
                px(1.0),
                self.theme.border_active,
                BorderStyle::default(),
            ));
            let _ = badge.paint(point(bx + px(5.0), origin.y), line_h, window, cx);
        }

        // 7. Caret bar in explicit Edit mode.
        if let Some(caret_idx) = self.overlay.caret_disp {
            let cx_px = origin.x + prepaint.shaped.x_for_index(caret_idx);
            window.paint_quad(fill(
                Bounds::new(
                    point(cx_px, origin.y + px(1.5)),
                    size(px(1.8), (line_h - px(3.0)).max(px(10.0))),
                ),
                self.theme.accent,
            ));
        }
    }
}
