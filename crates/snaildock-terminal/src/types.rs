use std::path::PathBuf;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use unicode_width::UnicodeWidthChar;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TermColor {
    DefaultFg,
    DefaultBg,
    Ansi(u8),
    Rgb(u8, u8, u8),
}

pub const CELL_FLAG_BOLD: u8 = 1 << 0;
pub const CELL_FLAG_DIM: u8 = 1 << 1;
pub const CELL_FLAG_ITALIC: u8 = 1 << 2;
pub const CELL_FLAG_UNDERLINE: u8 = 1 << 3;
pub const CELL_FLAG_INVERSE: u8 = 1 << 4;
pub const CELL_FLAG_WIDE_CONT: u8 = 1 << 5;
pub const CELL_STYLE_MASK: u8 =
    CELL_FLAG_BOLD | CELL_FLAG_DIM | CELL_FLAG_ITALIC | CELL_FLAG_UNDERLINE | CELL_FLAG_INVERSE;

pub_struct! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    pub struct TermCell { ch: char, fg: TermColor, bg: TermColor, hyperlink_id: u16, flags: u8 }
    #[derive(Debug, Clone)]
    pub struct StyledSpan {
        text: String, fg: TermColor, bg: TermColor, bold: bool, dim: bool, italic: bool,
        underline: bool, inverse: bool, start_col: usize, col_width: usize,
    }
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct SearchMatch { abs_line: usize, start_col: usize, end_col: usize }
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct DetectedLink { start_col: usize, end_col: usize, target: String }
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    pub struct TerminalColorPalette { fg: (u8, u8, u8), bg: (u8, u8, u8), cursor: (u8, u8, u8) }
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    pub struct PromptMark { abs_line: usize, exit_code: Option<i32> }
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct PinnedComposerStatus {
        live_start_row: usize, live_end_row: usize, dock_rows: usize, dock_start_vis_row: usize,
        footer_rows: usize, has_cursor_inside: bool, cursor: Option<(usize, usize)>,
        ime_cursor: Option<(usize, usize)>,
    }
    #[derive(Debug, Clone)]
    pub struct PinnedBottomComposer {
        live_start_row: usize, live_end_row: usize, footer_rows: usize, has_cursor_inside: bool,
        lines: Vec<Vec<StyledSpan>>, cursor: Option<(usize, usize)>, ime_cursor: Option<(usize, usize)>,
    }
    #[derive(Debug, Clone)]
    pub struct TerminalSnapshot {
        rows: usize, cols: usize, cursor_row: usize, cursor_col: usize, cursor_visible: bool,
        synthetic_composer_cursor: bool, ime_cursor_row: usize, ime_cursor_col: usize,
        in_alt_screen: bool, scroll_offset: usize, scrollback_len: usize,
        first_visible_abs_line: usize, cwd: String, visible_lines: Vec<Vec<StyledSpan>>,
        plain_lines: Vec<String>, inline_images: Vec<(usize, PathBuf)>,
        visible_link_ranges: Arc<Vec<Vec<(usize, usize)>>>,
        pinned_composer: Option<PinnedBottomComposer>,
    }
}

const _: [(); 16] = [(); std::mem::size_of::<TermCell>()];

impl Default for TermCell {
    fwd! { fn #[inline] fn default() -> Self => Self { ch: ' ', fg: TermColor::DefaultFg, bg: TermColor::DefaultBg, hyperlink_id: 0, flags: 0 }; }
}

macro_rules! cell_flags {
    ($(($g:ident, $s:ident, $m:ident)),* $(,)?) => {
        impl TermCell {
            $(
                #[inline] pub const fn $g(self) -> bool { (self.flags & $m) != 0 }
                #[inline] pub fn $s(&mut self, v: bool) { if v { self.flags |= $m; } else { self.flags &= !$m; } }
            )*
            #[inline] pub const fn style_flags(self) -> u8 { self.flags & CELL_STYLE_MASK }
        }
    };
}
cell_flags! {
    (bold, set_bold, CELL_FLAG_BOLD), (dim, set_dim, CELL_FLAG_DIM), (italic, set_italic, CELL_FLAG_ITALIC),
    (underline, set_underline, CELL_FLAG_UNDERLINE), (inverse, set_inverse, CELL_FLAG_INVERSE),
    (wide_continuation, set_wide_continuation, CELL_FLAG_WIDE_CONT),
}

impl Default for TerminalColorPalette {
    fwd! { fn fn default() -> Self => Self::from_hex(0xC0CAF5, 0x1A1D2A, 0xC0CAF5); }
}
impl TerminalColorPalette {
    fwd! { fn pub fn from_hex(fg: u32, bg: u32, cur: u32) -> Self => { let c = |h: u32| ((h >> 16) as u8, (h >> 8) as u8, h as u8); Self { fg: c(fg), bg: c(bg), cursor: c(cur) } }; }
}
impl StyledSpan {
    fwd! { fn
        pub(crate) fn from_cell(c: TermCell, start_col: usize, col_width: usize) -> Self => Self {
            text: c.ch.to_string(), fg: c.fg, bg: c.bg, bold: c.bold(), dim: c.dim(),
            italic: c.italic(), underline: c.underline(), inverse: c.inverse(), start_col, col_width,
        };
    }
}
impl PinnedBottomComposer {
    fwd! {
        pub(crate) fn to_status(&self, rows: usize) -> PinnedComposerStatus => {
            let dock_rows = self.lines.len();
            PinnedComposerStatus {
                live_start_row: self.live_start_row, live_end_row: self.live_end_row, dock_rows,
                dock_start_vis_row: rows.saturating_sub(dock_rows), footer_rows: self.footer_rows,
                has_cursor_inside: self.has_cursor_inside, cursor: self.cursor, ime_cursor: self.ime_cursor,
            }
        };
    }
}

pub fn split_span_by_col_range(span: &StyledSpan, s: usize, e: usize) -> Vec<(StyledSpan, bool)> {
    ret!(span.col_width == 0 || span.text.is_empty() => vec![(span.clone(), false)]);
    let end = span.start_col + span.col_width - 1;
    ret!(e < span.start_col || s > end => vec![(span.clone(), false)]);
    ret!(s <= span.start_col && e >= end => vec![(span.clone(), true)]);
    let (mut out, mut col, mut ss) = (Vec::with_capacity(3), span.start_col, span.start_col);
    let (mut sw, mut text, mut cur) = (0, String::new(), None);
    let mk = |text, start_col, col_width| StyledSpan {
        text,
        start_col,
        col_width,
        ..span.clone()
    };
    for ch in span.text.chars() {
        let w = char_w(ch);
        let in_s = col <= e && col + w > s;
        if let Some(p) = cur.filter(|&p| p != in_s) {
            out.push((mk(std::mem::take(&mut text), ss, sw), p));
            (ss, sw) = (col, 0);
        }
        (cur, sw, col) = (Some(in_s), sw + w, col + w);
        text.push(ch);
    }
    when!(let (Some(p), false) = (cur, text.is_empty()) => out.push((mk(text, ss, sw), p)));
    out
}

pub(crate) fn row_to_spans(cells: &[TermCell]) -> (Vec<StyledSpan>, String) {
    let (mut spans, mut plain, mut last_st) = (Vec::new(), String::with_capacity(cells.len()), 0u8);
    for (ci, &c) in cells.iter().enumerate() {
        skip!(c.wide_continuation());
        plain.push(c.ch);
        let (w, st) = (char_w(c.ch), c.style_flags());
        let same = |l: &&mut StyledSpan| last_st == st && l.fg == c.fg && l.bg == c.bg;
        if let Some(l) = spans.last_mut().filter(same) {
            l.text.push(c.ch);
            l.col_width += w;
            continue;
        }
        last_st = st;
        spans.push(StyledSpan::from_cell(c, ci, w));
    }
    plain.truncate(plain.trim_end().len());
    (spans, plain)
}

pub fn split_span_at_grid_col(span: &StyledSpan, target_col: usize) -> (String, String, String) {
    let (mut pre, mut cur, mut post, mut col) =
        (String::new(), String::new(), String::new(), span.start_col);
    for ch in span.text.chars() {
        let w = char_w(ch);
        let dst = if !cur.is_empty() {
            &mut post
        } else if target_col >= col && target_col < col + w {
            &mut cur
        } else {
            &mut pre
        };
        dst.push(ch);
        col += w;
    }
    when!(cur.is_empty() => cur.push(' '));
    (pre, cur, post)
}

pub fn percent_decode(s: &str) -> String {
    let (b, mut out, mut i) = (s.as_bytes(), Vec::with_capacity(s.len()), 0);
    while i < b.len() {
        let hex = (b[i] == b'%' && i + 2 < b.len())
            .then(|| std::str::from_utf8(&b[i + 1..i + 3]).ok())
            .flatten()
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        if let Some(v) = hex {
            out.push(v);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fwd! { fn
    #[inline] pub fn char_display_width(ch: char) -> usize => if ch.is_ascii() { usize::from(!ch.is_ascii_control()) } else if ch.is_control() { 0 } else { UnicodeWidthChar::width(ch).unwrap_or(1) };
    #[inline] pub(crate) fn char_w(ch: char) -> usize => char_display_width(ch).max(1);
    #[inline] pub(crate) fn str_cols(s: &str) -> usize => s.chars().map(char_w).sum();
    #[inline] pub(crate) fn cell_is_blank(c: &TermCell) -> bool => (c.ch == ' ' || c.wide_continuation()) && c.bg == TermColor::DefaultBg && !c.inverse();
    pub(crate) fn row_is_blank(row: &[TermCell]) -> bool => row.iter().all(cell_is_blank);
    pub(crate) fn row_plain_trimmed(cells: &[TermCell]) -> String => { let mut s: String = cells.iter().filter(|c| !c.wide_continuation()).map(|c| c.ch).collect(); s.truncate(s.trim_end().len()); s };
    #[inline] pub(crate) fn pack_dims(r: usize, c: usize) -> u32 => ((r.min(u16::MAX as usize) as u32) << 16) | (c.min(u16::MAX as usize) as u32);
    pub(crate) fn xterm_256_to_color(idx: u8) -> TermColor => match idx {
        0..=15 => TermColor::Ansi(idx),
        16..=231 => {
            let (n, m) = (idx - 16, |v: u8| if v == 0 { 0 } else { 55 + v * 40 });
            TermColor::Rgb(m((n / 36) % 6), m((n / 6) % 6), m(n % 6))
        }
        _ => { let g = 8 + (idx - 232) * 10; TermColor::Rgb(g, g, g) }
    };
    pub(crate) fn spawn_named(name: impl Into<String>, f: impl FnOnce() + Send + 'static) -> std::io::Result<std::thread::JoinHandle<()>> => std::thread::Builder::new().name(name.into()).spawn(f);
}

pub(crate) struct Defer<F: FnOnce()>(Option<F>);
impl<F: FnOnce()> Defer<F> {
    fwd! { mut pub(crate) fn disarm(&mut self) => self.0 = None; }
}
impl<F: FnOnce()> Drop for Defer<F> {
    fwd! { mut fn drop(&mut self) => when!(let Some(f) = self.0.take() => f()); }
}
pub(crate) fn defer<F: FnOnce()>(f: F) -> Defer<F> {
    Defer(Some(f))
}
