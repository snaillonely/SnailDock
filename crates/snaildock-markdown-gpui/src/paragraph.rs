//! True baseline-aligned inline paragraph element (Doc 05 §8.5 & §8.8):
//! composes GPUI shaped text runs and atomic RaTeX inline math boxes onto shared line baselines
//! without flex-wrapping hackery or clipped tall fractions.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    div, fill, font, point, prelude::*, px, quad, size, AnyElement, App, AvailableSpace,
    BorderStyle, Bounds, Element, ElementId, FontStyle, FontWeight, GlobalElementId,
    HighlightStyle, Hsla, InspectorElementId, InteractiveText, IntoElement, LayoutId, MouseButton,
    MouseDownEvent, Pixels, RenderImage, ShapedLine, SharedString, StrikethroughStyle, Style,
    StyledText, TextRun, UnderlineStyle, Window,
};
use snaildock_document::{
    DocumentId, DocumentScope, LinkTarget, Revision, SearchOptions, SourceSnapshot, SourceSpan,
    TrustScope,
};
use snaildock_markdown::{Inline, InlineKind, InlineMetrics, MathRenderOutput, MathSource};

use crate::theme::MarkdownTheme;

#[derive(Debug, Clone)]
pub struct PreparedInlineMath {
    pub source: MathSource,
    pub metrics: InlineMetrics,
    pub image: Arc<RenderImage>,
}

#[derive(Debug, Clone)]
enum FlatInlineAtom {
    Text {
        text: String,
        bold: bool,
        italic: bool,
        strike: bool,
        code: bool,
        sup: bool,
        sub: bool,
        link: Option<LinkTarget>,
        footnote: Option<String>,
    },
    Math {
        source: MathSource,
        prepared: Option<PreparedInlineMath>,
        error: Option<String>,
    },
    HardBreak,
}

#[derive(Debug, Clone, Copy, Default)]
struct InlineStyleFlags {
    bold: bool,
    italic: bool,
    strike: bool,
    sup: bool,
    sub: bool,
}

fn flatten_inlines(
    inlines: &[Inline],
    flags: InlineStyleFlags,
    active_link: Option<&LinkTarget>,
    math_map: &HashMap<SourceSpan, Result<PreparedInlineMath, String>>,
    out: &mut Vec<FlatInlineAtom>,
) {
    for inl in inlines {
        match &inl.kind {
            InlineKind::Text(t) => out.push(FlatInlineAtom::Text {
                text: t.clone(),
                bold: flags.bold,
                italic: flags.italic,
                strike: flags.strike,
                code: false,
                sup: flags.sup,
                sub: flags.sub,
                link: active_link.cloned(),
                footnote: None,
            }),
            InlineKind::SoftBreak => out.push(FlatInlineAtom::Text {
                text: " ".into(),
                bold: flags.bold,
                italic: flags.italic,
                strike: flags.strike,
                code: false,
                sup: flags.sup,
                sub: flags.sub,
                link: active_link.cloned(),
                footnote: None,
            }),
            InlineKind::HardBreak => out.push(FlatInlineAtom::HardBreak),
            InlineKind::Code(c) => out.push(FlatInlineAtom::Text {
                text: c.clone(),
                bold: flags.bold,
                italic: false,
                strike: flags.strike,
                code: true,
                sup: flags.sup,
                sub: flags.sub,
                link: active_link.cloned(),
                footnote: None,
            }),
            InlineKind::Strong(ch) => {
                let mut f = flags;
                f.bold = true;
                flatten_inlines(ch, f, active_link, math_map, out);
            }
            InlineKind::Emphasis(ch) => {
                let mut f = flags;
                f.italic = true;
                flatten_inlines(ch, f, active_link, math_map, out);
            }
            InlineKind::Strike(ch) => {
                let mut f = flags;
                f.strike = true;
                flatten_inlines(ch, f, active_link, math_map, out);
            }
            InlineKind::Superscript(ch) => {
                let mut f = flags;
                f.sup = true;
                flatten_inlines(ch, f, active_link, math_map, out);
            }
            InlineKind::Subscript(ch) => {
                let mut f = flags;
                f.sub = true;
                flatten_inlines(ch, f, active_link, math_map, out);
            }
            InlineKind::Link {
                target, children, ..
            } => {
                flatten_inlines(children, flags, Some(target), math_map, out);
            }
            InlineKind::Image(r) => {
                let label = if r.alt.is_empty() {
                    format!("[image: {}]", r.raw_url)
                } else {
                    format!("[image: {}]", r.alt)
                };
                out.push(FlatInlineAtom::Text {
                    text: label,
                    bold: false,
                    italic: true,
                    strike: false,
                    code: false,
                    sup: false,
                    sub: false,
                    link: None,
                    footnote: None,
                });
            }
            InlineKind::Math(m) => match math_map.get(&m.raw_span) {
                Some(Ok(prep)) => out.push(FlatInlineAtom::Math {
                    source: m.clone(),
                    prepared: Some(prep.clone()),
                    error: None,
                }),
                Some(Err(err)) => out.push(FlatInlineAtom::Math {
                    source: m.clone(),
                    prepared: None,
                    error: Some(err.clone()),
                }),
                None => out.push(FlatInlineAtom::Math {
                    source: m.clone(),
                    prepared: None,
                    error: None,
                }),
            },
            InlineKind::FootnoteRef(label) => out.push(FlatInlineAtom::Text {
                text: format!("[{label}]"),
                bold: false,
                italic: false,
                strike: false,
                code: false,
                sup: true,
                sub: false,
                link: None,
                footnote: Some(label.clone()),
            }),
            InlineKind::Unsupported(_) => {}
        }
    }
}

/// Find highlight byte ranges inside rendered inline text respecting full `SearchOptions`
/// (`case_sensitive`, `whole_word`, `regex`).
fn find_inline_search_ranges(
    text: &str,
    query: &str,
    options: &SearchOptions,
) -> Vec<Range<usize>> {
    if query.is_empty() || text.is_empty() {
        return Vec::new();
    }
    let snap = SourceSnapshot::from_utf8(
        DocumentId(0),
        DocumentScope::standalone(None, TrustScope::Untrusted),
        Revision::INITIAL,
        text,
    );
    snaildock_document::search_text(
        snap.id,
        snap.revision,
        &snap.text,
        &snap.lines,
        query,
        options,
    )
    .map(|res| res.matches.into_iter().map(|m| m.span.as_range()).collect())
    .unwrap_or_default()
}

/// Render a rich Markdown inline sequence. Uses `BaselineInlineParagraphElement` whenever
/// inline LaTeX math or superscript/subscript is present, and GPUI `InteractiveText` / `StyledText`
/// otherwise.
#[allow(clippy::too_many_arguments)]
pub fn render_rich_inlines<V: 'static>(
    id: impl Into<SharedString>,
    inlines: &[Inline],
    font_size_px: f32,
    base_color: Hsla,
    base_weight: FontWeight,
    math_map: &HashMap<SourceSpan, Result<PreparedInlineMath, String>>,
    search_query: &str,
    theme: &MarkdownTheme,
    cx: &gpui::Context<V>,
    on_link: impl Fn(&mut V, LinkTarget, &mut gpui::Context<V>) + Clone + 'static,
    on_footnote: impl Fn(&mut V, String, &mut gpui::Context<V>) + Clone + 'static,
) -> AnyElement {
    render_rich_inlines_ext(
        id,
        inlines,
        font_size_px,
        base_color,
        base_weight,
        math_map,
        search_query,
        &SearchOptions::default(),
        theme,
        cx,
        on_link,
        on_footnote,
        |_, _, _| {},
    )
}

/// Extended inline renderer supporting full `SearchOptions` (`Aa`/`W`/Regex), clickable links and
/// footnotes inside math paragraphs, scaled superscript/subscript positioning, and click-to-copy
/// inline LaTeX math.
#[allow(clippy::too_many_arguments)]
pub fn render_rich_inlines_ext<V: 'static>(
    id: impl Into<SharedString>,
    inlines: &[Inline],
    font_size_px: f32,
    base_color: Hsla,
    base_weight: FontWeight,
    math_map: &HashMap<SourceSpan, Result<PreparedInlineMath, String>>,
    search_query: &str,
    search_options: &SearchOptions,
    theme: &MarkdownTheme,
    cx: &gpui::Context<V>,
    on_link: impl Fn(&mut V, LinkTarget, &mut gpui::Context<V>) + Clone + 'static,
    on_footnote: impl Fn(&mut V, String, &mut gpui::Context<V>) + Clone + 'static,
    on_copy_math: impl Fn(&mut V, String, &mut gpui::Context<V>) + Clone + 'static,
) -> AnyElement {
    let id_ss: SharedString = id.into();
    let mut atoms = Vec::new();
    flatten_inlines(
        inlines,
        InlineStyleFlags {
            bold: base_weight >= FontWeight::SEMIBOLD,
            ..Default::default()
        },
        None,
        math_map,
        &mut atoms,
    );

    let needs_baseline_layout = atoms.iter().any(|a| {
        matches!(
            a,
            FlatInlineAtom::Math { .. }
                | FlatInlineAtom::Text { sup: true, .. }
                | FlatInlineAtom::Text { sub: true, .. }
        )
    });
    if needs_baseline_layout {
        let hit_registry: InlineHitRegistry = Rc::new(RefCell::new(Vec::new()));
        let hit_for_click = Rc::clone(&hit_registry);
        let elem = BaselineInlineParagraphElement {
            atoms: Arc::from(atoms),
            font_size_px,
            base_color,
            search_query: Arc::from(search_query),
            search_options: search_options.clone(),
            theme: theme.clone(),
            hit_registry: Some(hit_registry),
        };
        return div()
            .id(id_ss)
            .w_full()
            .min_w(px(0.0))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |v, ev: &MouseDownEvent, _, cx| {
                    let hit = hit_for_click
                        .borrow()
                        .iter()
                        .find(|(b, _)| b.contains(&ev.position))
                        .map(|(_, a)| a.clone());
                    if let Some(action) = hit {
                        cx.stop_propagation();
                        match action {
                            InlineClickAction::Link(target) => on_link(v, target, cx),
                            InlineClickAction::Footnote(label) => on_footnote(v, label, cx),
                            InlineClickAction::MathLatex(latex) => on_copy_math(v, latex, cx),
                        }
                    }
                }),
            )
            .child(elem)
            .into_any_element();
    }

    // Standard rich text path via `StyledText` + `InteractiveText` for clickable links & footnotes.
    let mut full_text = String::new();
    let mut highlights: Vec<(Range<usize>, HighlightStyle)> = Vec::new();
    let mut click_ranges: Vec<Range<usize>> = Vec::new();
    let mut click_actions: Vec<InlineClickAction> = Vec::new();

    for atom in atoms {
        match atom {
            FlatInlineAtom::HardBreak => {
                full_text.push('\n');
            }
            FlatInlineAtom::Text {
                text,
                bold,
                italic,
                strike,
                code,
                sup,
                sub,
                link,
                footnote,
                ..
            } => {
                if text.is_empty() {
                    continue;
                }
                let start = full_text.len();
                full_text.push_str(&text);
                let end = full_text.len();
                let range = start..end;

                let mut hs = HighlightStyle::default();
                let mut styled = false;
                if bold {
                    hs.font_weight = Some(FontWeight::BOLD);
                    styled = true;
                }
                if italic {
                    hs.font_style = Some(FontStyle::Italic);
                    styled = true;
                }
                if strike {
                    hs.strikethrough = Some(StrikethroughStyle {
                        thickness: px(1.2),
                        color: Some(theme.text_muted),
                    });
                    styled = true;
                }
                if code {
                    hs.color = Some(theme.cyan);
                    hs.background_color = Some(theme.inline_code_bg);
                    styled = true;
                } else if link.is_some() || footnote.is_some() {
                    hs.color = Some(theme.accent);
                    hs.underline = Some(UnderlineStyle {
                        thickness: px(1.0),
                        color: Some(theme.accent),
                        wavy: false,
                    });
                    styled = true;
                } else if sup || sub {
                    hs.color = Some(theme.text_secondary);
                    styled = true;
                }
                if styled {
                    highlights.push((range.clone(), hs));
                }
                if let Some(target) = link {
                    click_ranges.push(range);
                    click_actions.push(InlineClickAction::Link(target));
                } else if let Some(fn_label) = footnote {
                    click_ranges.push(range);
                    click_actions.push(InlineClickAction::Footnote(fn_label));
                }
            }
            FlatInlineAtom::Math { .. } => {}
        }
    }

    // Highlight inline search matches cleanly across rendered text respecting SearchOptions.
    for r in find_inline_search_ranges(&full_text, search_query, search_options) {
        highlights.push((
            r,
            HighlightStyle {
                background_color: Some(theme.search_match_bg),
                ..Default::default()
            },
        ));
    }

    let styled_text = StyledText::new(full_text).with_highlights(highlights);
    let line_h = px((font_size_px * 1.62).round().max(18.0));

    if click_ranges.is_empty() {
        return div()
            .w_full()
            .min_w(px(0.0))
            .font_family(theme.body_font_family.clone())
            .text_size(px(font_size_px))
            .line_height(line_h)
            .font_weight(base_weight)
            .text_color(base_color)
            .child(styled_text)
            .into_any_element();
    }

    let eid = ElementId::Name(id_ss);
    let actions_arc = Arc::new(click_actions);
    let wk = cx.entity().downgrade();
    let interactive =
        InteractiveText::new(eid, styled_text).on_click(click_ranges, move |idx, _window, app| {
            if let Some(action) = actions_arc.get(idx).cloned() {
                let on_l = on_link.clone();
                let on_f = on_footnote.clone();
                let _ = wk.update(app, |v, cx| match action {
                    InlineClickAction::Link(target) => on_l(v, target, cx),
                    InlineClickAction::Footnote(label) => on_f(v, label, cx),
                    InlineClickAction::MathLatex(_) => {}
                });
            }
        });

    div()
        .w_full()
        .min_w(px(0.0))
        .font_family(theme.body_font_family.clone())
        .text_size(px(font_size_px))
        .line_height(line_h)
        .font_weight(base_weight)
        .text_color(base_color)
        .child(interactive)
        .into_any_element()
}

#[derive(Clone)]
enum InlineClickAction {
    Link(LinkTarget),
    Footnote(String),
    MathLatex(String),
}

type InlineHitRegistry = Rc<RefCell<Vec<(Bounds<Pixels>, InlineClickAction)>>>;

/// Custom GPUI `Element` performing true baseline-aligned line composition for paragraphs
/// mixing CJK/Latin text, RaTeX inline math boxes, superscript/subscript runs, clickable links,
/// footnotes, and search highlights.
#[derive(Clone)]
pub struct BaselineInlineParagraphElement {
    atoms: Arc<[FlatInlineAtom]>,
    font_size_px: f32,
    base_color: Hsla,
    search_query: Arc<str>,
    search_options: SearchOptions,
    theme: MarkdownTheme,
    hit_registry: Option<InlineHitRegistry>,
}

enum ComposedRun {
    Text {
        shaped: ShapedLine,
        x: Pixels,
        ascent: Pixels,
        y_shift: Pixels,
        is_code: bool,
        search_ranges: Vec<Range<usize>>,
        hit_action: Option<InlineClickAction>,
    },
    Math {
        image: Arc<RenderImage>,
        x: Pixels,
        metrics: InlineMetrics,
        latex: String,
    },
}

struct ComposedLine {
    runs: Vec<ComposedRun>,
    ascent: Pixels,
    descent: Pixels,
    y_top: Pixels,
}

pub struct BaselineParagraphPrepaint {
    lines: Vec<ComposedLine>,
}

impl IntoElement for BaselineInlineParagraphElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl BaselineInlineParagraphElement {
    fn compose_lines(&self, avail_w: Pixels, window: &mut Window) -> (Vec<ComposedLine>, Pixels) {
        let wts = window.text_system();
        let max_w = avail_w.max(px(40.0));
        let default_ascent = px(self.font_size_px * 0.92);
        let default_descent = px(self.font_size_px * 0.34);
        let line_gap = px((self.font_size_px * 0.38).round().max(4.0));

        let mut lines: Vec<ComposedLine> = Vec::new();
        let mut cur_runs: Vec<ComposedRun> = Vec::new();
        let mut cur_x = px(0.0);
        let mut cur_ascent = default_ascent;
        let mut cur_descent = default_descent;

        let flush_line = |lines: &mut Vec<ComposedLine>,
                          cur_runs: &mut Vec<ComposedRun>,
                          cur_x: &mut Pixels,
                          cur_ascent: &mut Pixels,
                          cur_descent: &mut Pixels| {
            let y_top = lines.last().map_or(px(0.0), |prev| {
                prev.y_top + prev.ascent + prev.descent + line_gap
            });
            lines.push(ComposedLine {
                runs: std::mem::take(cur_runs),
                ascent: *cur_ascent,
                descent: *cur_descent,
                y_top,
            });
            *cur_x = px(0.0);
            *cur_ascent = default_ascent;
            *cur_descent = default_descent;
        };

        for atom in self.atoms.iter() {
            match atom {
                FlatInlineAtom::HardBreak => {
                    flush_line(
                        &mut lines,
                        &mut cur_runs,
                        &mut cur_x,
                        &mut cur_ascent,
                        &mut cur_descent,
                    );
                }
                FlatInlineAtom::Math {
                    source,
                    prepared,
                    error,
                } => {
                    if let Some(prep) = prepared {
                        let w = px(prep.metrics.advance);
                        if cur_x > px(0.0) && cur_x + w > max_w {
                            flush_line(
                                &mut lines,
                                &mut cur_runs,
                                &mut cur_x,
                                &mut cur_ascent,
                                &mut cur_descent,
                            );
                        }
                        let a = px(prep.metrics.ascent);
                        let d = px(prep.metrics.descent);
                        cur_ascent = cur_ascent.max(a);
                        cur_descent = cur_descent.max(d);
                        cur_runs.push(ComposedRun::Math {
                            image: Arc::clone(&prep.image),
                            x: cur_x,
                            metrics: prep.metrics,
                            latex: source.latex.clone(),
                        });
                        cur_x += w + px(2.0);
                    } else {
                        // Pending or error: display raw LaTeX cleanly with warning tint on error.
                        let fallback = if error.is_some() {
                            format!("⚠ ${}$", source.latex)
                        } else {
                            format!("${}$", source.latex)
                        };
                        let col = if error.is_some() {
                            self.theme.warning
                        } else {
                            self.theme.text_muted
                        };
                        let f = font(self.theme.mono_font_family.clone());
                        let run = TextRun {
                            len: fallback.len(),
                            font: f,
                            color: col,
                            background_color: None,
                            underline: None,
                            strikethrough: None,
                        };
                        let shaped = wts.shape_line(
                            SharedString::from(fallback),
                            px((self.font_size_px - 1.0).max(10.0)),
                            &[run],
                            None,
                        );
                        if cur_x > px(0.0) && cur_x + shaped.width > max_w {
                            flush_line(
                                &mut lines,
                                &mut cur_runs,
                                &mut cur_x,
                                &mut cur_ascent,
                                &mut cur_descent,
                            );
                        }
                        let a = shaped.ascent.max(default_ascent);
                        let d = shaped.descent.max(default_descent);
                        cur_ascent = cur_ascent.max(a);
                        cur_descent = cur_descent.max(d);
                        let w = shaped.width;
                        cur_runs.push(ComposedRun::Text {
                            shaped,
                            x: cur_x,
                            ascent: a,
                            y_shift: px(0.0),
                            is_code: true,
                            search_ranges: Vec::new(),
                            hit_action: Some(InlineClickAction::MathLatex(source.latex.clone())),
                        });
                        cur_x += w + px(2.0);
                    }
                }
                FlatInlineAtom::Text {
                    text,
                    bold,
                    italic,
                    strike,
                    code,
                    sup,
                    sub,
                    link,
                    footnote,
                } => {
                    // Pre-compute search highlight spans over this text atom before splitting.
                    let atom_matches =
                        find_inline_search_ranges(text, &self.search_query, &self.search_options);
                    let pieces = split_wrappable_pieces(text);
                    let mut f = font(if *code {
                        self.theme.mono_font_family.clone()
                    } else {
                        self.theme.body_font_family.clone()
                    });
                    if *bold {
                        f.weight = FontWeight::BOLD;
                    }
                    if *italic {
                        f.style = FontStyle::Italic;
                    }
                    let color = if *code {
                        self.theme.cyan
                    } else if link.is_some() || footnote.is_some() {
                        self.theme.accent
                    } else {
                        self.base_color
                    };
                    let is_script = *sup || *sub;
                    let fs_num = if is_script {
                        (self.font_size_px * 0.74).max(9.0)
                    } else if *code {
                        (self.font_size_px - 0.8).max(10.0)
                    } else {
                        self.font_size_px
                    };
                    let fs = px(fs_num);
                    let y_shift = if *sup {
                        px(-self.font_size_px * 0.34)
                    } else if *sub {
                        px(self.font_size_px * 0.16)
                    } else {
                        px(0.0)
                    };
                    let hit_action = if let Some(tgt) = link {
                        Some(InlineClickAction::Link(tgt.clone()))
                    } else {
                        footnote
                            .as_ref()
                            .map(|lbl| InlineClickAction::Footnote(lbl.clone()))
                    };

                    let base_ptr = text.as_ptr() as usize;
                    for piece in pieces {
                        if piece.is_empty() {
                            continue;
                        }
                        let p_start = (piece.as_ptr() as usize).saturating_sub(base_ptr);
                        let p_end = p_start + piece.len();
                        let piece_search: Vec<Range<usize>> = atom_matches
                            .iter()
                            .filter_map(|r| {
                                let s = r.start.max(p_start);
                                let e = r.end.min(p_end);
                                (e > s).then_some((s - p_start)..(e - p_start))
                            })
                            .collect();
                        let run = TextRun {
                            len: piece.len(),
                            font: f.clone(),
                            color,
                            background_color: None,
                            underline: (link.is_some() || footnote.is_some()).then_some(
                                UnderlineStyle {
                                    thickness: px(1.0),
                                    color: Some(self.theme.accent),
                                    wavy: false,
                                },
                            ),
                            strikethrough: strike.then_some(StrikethroughStyle {
                                thickness: px(1.2),
                                color: Some(self.theme.text_muted),
                            }),
                        };
                        let shaped =
                            wts.shape_line(SharedString::from(piece.to_string()), fs, &[run], None);
                        if cur_x > px(0.0) && cur_x + shaped.width > max_w {
                            flush_line(
                                &mut lines,
                                &mut cur_runs,
                                &mut cur_x,
                                &mut cur_ascent,
                                &mut cur_descent,
                            );
                        }
                        let a = if *sup {
                            (shaped.ascent - y_shift).max(default_ascent)
                        } else {
                            shaped.ascent.max(default_ascent)
                        };
                        let d = if *sub {
                            (shaped.descent + y_shift).max(default_descent)
                        } else {
                            shaped.descent.max(default_descent)
                        };
                        cur_ascent = cur_ascent.max(a);
                        cur_descent = cur_descent.max(d);
                        let w = shaped.width;
                        let shaped_ascent = shaped.ascent;
                        cur_runs.push(ComposedRun::Text {
                            shaped,
                            x: cur_x,
                            ascent: shaped_ascent,
                            y_shift,
                            is_code: *code,
                            search_ranges: piece_search,
                            hit_action: hit_action.clone(),
                        });
                        cur_x += w;
                    }
                }
            }
        }

        if !cur_runs.is_empty() || lines.is_empty() {
            flush_line(
                &mut lines,
                &mut cur_runs,
                &mut cur_x,
                &mut cur_ascent,
                &mut cur_descent,
            );
        }

        let total_h = lines.last().map_or(default_ascent + default_descent, |l| {
            l.y_top + l.ascent + l.descent
        });
        (lines, total_h.max(px(16.0)))
    }
}

impl Element for BaselineInlineParagraphElement {
    type RequestLayoutState = ();
    type PrepaintState = BaselineParagraphPrepaint;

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
        _cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = gpui::relative(1.0).into();
        style.min_size.width = px(0.0).into();
        let this = self.clone();
        let layout_id = window.request_measured_layout(
            style,
            move |known_dimensions, available_space, window, _cx| {
                let avail_w = known_dimensions
                    .width
                    .or(match available_space.width {
                        AvailableSpace::Definite(w) => Some(w),
                        _ => None,
                    })
                    .unwrap_or_else(|| {
                        (window.viewport_size().width - px(80.0)).clamp(px(280.0), px(960.0))
                    });
                let (_lines, total_h) = this.compose_lines(avail_w, window);
                size(avail_w, total_h)
            },
        );
        (layout_id, ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        _cx: &mut App,
    ) -> Self::PrepaintState {
        let (lines, _) = self.compose_lines(bounds.size.width, window);
        BaselineParagraphPrepaint { lines }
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
        if let Some(ref reg) = self.hit_registry {
            reg.borrow_mut().clear();
        }
        for line in &prepaint.lines {
            let baseline_y = bounds.origin.y + line.y_top + line.ascent;
            for run in &line.runs {
                match run {
                    ComposedRun::Text {
                        shaped,
                        x,
                        ascent,
                        y_shift,
                        is_code,
                        search_ranges,
                        hit_action,
                    } => {
                        let line_h = (shaped.ascent + shaped.descent).max(px(14.0));
                        let top_y = baseline_y - *ascent + *y_shift;
                        let run_bounds = Bounds::new(
                            point(bounds.origin.x + *x, top_y),
                            size(shaped.width, line_h),
                        );
                        if *is_code {
                            window.paint_quad(quad(
                                Bounds::new(
                                    point(bounds.origin.x + *x - px(2.0), top_y),
                                    size(shaped.width + px(4.0), line_h),
                                ),
                                px(3.0),
                                self.theme.inline_code_bg,
                                px(0.0),
                                gpui::transparent_black(),
                                BorderStyle::default(),
                            ));
                        }
                        for r in search_ranges {
                            let x0 = shaped.x_for_index(r.start);
                            let x1 = shaped.x_for_index(r.end);
                            let w = (x1 - x0).max(px(4.0));
                            window.paint_quad(fill(
                                Bounds::new(
                                    point(bounds.origin.x + *x + x0, top_y),
                                    size(w, line_h),
                                ),
                                self.theme.search_match_bg,
                            ));
                        }
                        let _ =
                            shaped.paint(point(bounds.origin.x + *x, top_y), line_h, window, cx);
                        if let (Some(ref reg), Some(act)) = (&self.hit_registry, hit_action) {
                            reg.borrow_mut().push((run_bounds, act.clone()));
                        }
                    }
                    ComposedRun::Math {
                        image,
                        x,
                        metrics,
                        latex,
                    } => {
                        // True mathematical baseline alignment: align RaTeX `ascent` right onto `baseline_y`!
                        let img_y = baseline_y - px(metrics.ascent);
                        let img_bounds = Bounds::new(
                            point(bounds.origin.x + *x, img_y),
                            size(px(metrics.advance), px(metrics.total_height())),
                        );
                        let _ = window.paint_image(
                            img_bounds,
                            px(0.0).into(),
                            Arc::clone(image),
                            0,
                            false,
                        );
                        if let Some(ref reg) = self.hit_registry {
                            reg.borrow_mut()
                                .push((img_bounds, InlineClickAction::MathLatex(latex.clone())));
                        }
                    }
                }
            }
        }
    }
}

/// Helper converting `MathRenderOutput` into `PreparedInlineMath`.
pub fn prepare_inline_math(
    source: MathSource,
    output: &MathRenderOutput,
    image: Arc<RenderImage>,
) -> PreparedInlineMath {
    PreparedInlineMath {
        source,
        metrics: output.metrics,
        image,
    }
}

/// Split text into wrappable pieces: whitespace-delimited Latin words and individual CJK characters.
fn split_wrappable_pieces(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut chars = text.char_indices().peekable();
    while let Some((idx, ch)) = chars.next() {
        let is_cjk = matches!(
            ch as u32,
            0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0x3000..=0x30FF | 0xFF00..=0xFFEF
        );
        if is_cjk {
            if idx > start {
                out.push(&text[start..idx]);
            }
            let end = idx + ch.len_utf8();
            out.push(&text[idx..end]);
            start = end;
        } else if ch.is_whitespace() {
            let end = idx + ch.len_utf8();
            out.push(&text[start..end]);
            start = end;
        }
    }
    if start < text.len() {
        out.push(&text[start..]);
    }
    out
}
