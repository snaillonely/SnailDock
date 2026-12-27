use gpui::{rgb, Bounds, Pixels, Point, Rgba};
use snaildock_terminal::{char_display_width, split_span_by_col_range, StyledSpan, TermColor};

use crate::theme::{hex_with_alpha, ThemePalette};
use crate::ui_kit::pick;

pub(crate) const TERM_PAD_X: f32 = 14.0;
pub(crate) const TERM_PAD_Y: f32 = 10.0;

pub(crate) fn pixel_to_cell(
    pos: Point<Pixels>,
    bounds: Bounds<Pixels>,
    char_w: f32,
    line_height: f32,
    max_rows: usize,
    max_cols: usize,
) -> (usize, usize) {
    let rx = (f32::from(pos.x) - f32::from(bounds.origin.x) - TERM_PAD_X).max(0.0);
    let ry = (f32::from(pos.y) - f32::from(bounds.origin.y) - TERM_PAD_Y).max(0.0);
    let row = ((ry / line_height.max(1.0)).floor() as usize).min(max_rows.saturating_sub(1));
    let col = ((rx / char_w.max(5.0)).floor() as usize).min(max_cols.saturating_sub(1));
    (row, col)
}

#[derive(Clone)]
pub(crate) struct RenderSegment {
    pub(crate) span: StyledSpan,
    pub(crate) selected: bool,
    pub(crate) search_hit: Option<bool>,
    pub(crate) is_link: bool,
}

impl RenderSegment {
    pub(crate) fn plain(span: StyledSpan) -> Self {
        Self {
            span,
            selected: false,
            search_hit: None,
            is_link: false,
        }
    }
    fn with_span(&self, span: StyledSpan) -> Self {
        Self {
            span,
            selected: self.selected,
            search_hit: self.search_hit,
            is_link: self.is_link,
        }
    }
}

#[inline]
pub(crate) fn effective_cell_width(measured_char_width: f32, font_size: f32) -> f32 {
    let ok = measured_char_width > 4.0 && measured_char_width < 40.0;
    pick(ok, measured_char_width, (font_size * 0.602).max(6.0))
}

pub(crate) fn accumulate_terminal_wheel_lines(accum: &mut f32, delta_lines_f: f32) -> isize {
    if delta_lines_f == 0.0 {
        return 0;
    }
    *accum = pick(*accum * delta_lines_f < 0.0, 0.0, *accum) + delta_lines_f;
    let whole = accum.trunc() as isize;
    *accum -= whole as f32;
    whole
}

#[inline]
pub fn is_geometric_box_char(ch: char) -> bool {
    ('\u{2500}'..='\u{2590}').contains(&ch) && "─━│┃┌┐└┘├┤┬┴┼█▀▄▌▐".contains(ch)
}

#[inline]
pub(crate) fn is_fast_monospace_char(ch: char) -> bool {
    matches!(ch as u32, 0x20..=0x7E)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GridPieceKind {
    GeometricBox,
    ShapedText { all_fast_monospace: bool },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct GridPiece<'a> {
    pub(crate) text: &'a str,
    pub(crate) start_col: usize,
    pub(crate) cols: usize,
    pub(crate) kind: GridPieceKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CharCellSlot {
    pub(crate) byte_start: u32,
    pub(crate) byte_end: u32,
    pub(crate) col: u32,
    pub(crate) width_cols: u8,
    pub(crate) centered: bool,
    pub(crate) is_space: bool,
}

fn push_piece<'a>(out: &mut Vec<GridPiece<'a>>, sl: &'a str, col: usize, cols: usize, bx: bool) {
    if sl.is_empty() || cols == 0 {
        return;
    }
    if bx {
        return out.push(GridPiece {
            text: sl,
            start_col: col,
            cols,
            kind: GridPieceKind::GeometricBox,
        });
    }
    let s1 = sl.trim_start_matches(' ');
    let tr = s1.trim_end_matches(' ');
    let tc = cols.saturating_sub(sl.len() - tr.len());
    if !tr.is_empty() && tc > 0 {
        let fast = tr.bytes().all(|b| (0x20..=0x7E).contains(&b));
        let kind = GridPieceKind::ShapedText {
            all_fast_monospace: fast,
        };
        out.push(GridPiece {
            text: tr,
            start_col: col + (sl.len() - s1.len()),
            cols: tc,
            kind,
        });
    }
}

pub(crate) fn split_text_into_grid_pieces<'a>(
    text: &'a str,
    start_col: usize,
    out: &mut Vec<GridPiece<'a>>,
) {
    out.clear();
    let (mut c, mut rb, mut rc, mut rcols, mut rbox) = (start_col, 0, start_col, 0, None);
    for (bi, ch) in text.char_indices() {
        let (bx, w) = (is_geometric_box_char(ch), char_display_width(ch));
        let adv = pick(rbox.is_some() && w == 0, 0, w.max(1));
        if rbox == Some(bx) {
            rcols += adv;
        } else {
            if let Some(prev) = rbox {
                push_piece(out, &text[rb..bi], rc, rcols, prev);
            }
            (rbox, rb, rc, rcols) = (Some(bx), bi, c, adv);
        }
        c += adv;
    }
    if let Some(prev) = rbox {
        push_piece(out, &text[rb..], rc, rcols, prev);
    }
}

pub(crate) fn build_char_cell_slots(text: &str, start_col: usize, out: &mut Vec<CharCellSlot>) {
    out.clear();
    let mut col = start_col;
    for (bi, ch) in text.char_indices() {
        let (rw, byte_end) = (char_display_width(ch), (bi + ch.len_utf8()) as u32);
        if rw == 0 {
            if let Some(last) = out.last_mut() {
                last.byte_end = byte_end;
                continue;
            }
        }
        let w = rw.max(1);
        out.push(CharCellSlot {
            byte_start: bi as u32,
            byte_end,
            col: col as u32,
            width_cols: w as u8,
            centered: !is_fast_monospace_char(ch),
            is_space: ch == ' ',
        });
        col += w;
    }
}

#[inline]
pub(crate) fn lookup_char_slot_index(
    slots: &[CharCellSlot],
    bi: usize,
    hint: &mut usize,
) -> Option<usize> {
    let n = slots.len();
    if n == 0 {
        return None;
    }
    let (b, h) = (bi as u32, (*hint).min(n - 1));
    let in_s = |s: &CharCellSlot| b >= s.byte_start && b < s.byte_end;
    let hit = |i| slots.get(i).is_some_and(in_s);
    let fb = || slots.partition_point(|s| s.byte_end <= b).min(n - 1);
    let idx = [h, h + 1].into_iter().find(|&i| hit(i)).unwrap_or_else(fb);
    *hint = idx;
    Some(idx)
}

#[inline]
pub(crate) fn compute_cluster_draw_x(
    origin_x: f32,
    cell_w: f32,
    slot: &CharCellSlot,
    ct0: f32,
    ct1: f32,
    glyph_ct_x: f32,
) -> f32 {
    let cx = origin_x + grid_col_left_px(slot.col as usize, cell_w);
    let pad = ((slot.width_cols as f32 * cell_w - (ct1 - ct0).max(0.0)) * 0.5).max(0.0);
    cx + pick(slot.centered, pad, 0.0) + (glyph_ct_x - ct0).max(0.0)
}

#[inline]
pub(crate) fn grid_col_left_px(col: usize, cell_w: f32) -> f32 {
    col as f32 * cell_w
}

pub(crate) fn resolve_segment_colors_ext(
    seg: &RenderSegment,
    suppress_inverse: bool,
    p: &ThemePalette,
) -> (Rgba, Option<Rgba>, bool) {
    let sp = &seg.span;
    let inv = sp.inverse && !suppress_inverse;
    let has_bg = sp.bg != TermColor::DefaultBg;
    let bg_hex = pick(has_bg, p.resolve_term_color_u32(sp.bg, false), p.term_bg);
    let mut fg = if inv || has_bg {
        p.resolve_term_color(sp.fg, true)
    } else {
        p.resolve_readable_fg(sp.fg, bg_hex)
    };
    let mut bg = has_bg.then(|| rgb(bg_hex));
    if inv {
        fg = bg.replace(fg).unwrap_or(rgb(p.term_bg));
    }
    let link = seg.is_link && bg.is_none() && !inv;
    if link && sp.fg == TermColor::DefaultFg {
        fg = rgb(p.accent);
    }
    if sp.dim {
        fg.a *= 0.62;
    }
    if let Some(foc) = seg.search_hit {
        let hb = pick(foc, rgb(p.warning), hex_with_alpha(p.cyan, 0.36).into());
        (bg, fg) = (Some(hb), rgb(pick(foc, p.on_solid(p.warning), p.text_primary)));
    }
    if seg.selected {
        bg = Some(hex_with_alpha(p.accent, 0.38).into());
    }
    (fg, bg, sp.underline || link)
}

pub(crate) fn text_display_cols(text: &str) -> usize {
    text.chars().map(|c| char_display_width(c).max(1)).sum()
}

pub(crate) fn utf16_offset_display_cols(text: &str, utf16_offset: usize) -> usize {
    let (mut u16p, mut cols) = (0, 0);
    for ch in text.chars() {
        let n = ch.len_utf16();
        if u16p + n > utf16_offset {
            break;
        }
        u16p += n;
        cols += char_display_width(ch).max(1);
    }
    cols
}

pub(crate) fn is_single_cell_inverse_cursor(seg: &RenderSegment, col: usize) -> bool {
    let sp = &seg.span;
    let ok = sp.inverse && !seg.selected && seg.search_hit.is_none();
    ok && sp.start_col == col && sp.text.chars().count() == 1
}

type Seg = RenderSegment;

fn split_segs(
    segs: &[Seg],
    a: usize,
    b: usize,
    mut f: impl FnMut(Seg, bool) -> Option<Seg>,
) -> Vec<Seg> {
    let mut out = Vec::with_capacity(segs.len() + 2);
    for seg in segs {
        for (sub, inside) in split_span_by_col_range(&seg.span, a, b) {
            out.extend(f(seg.with_span(sub), inside));
        }
    }
    out
}

pub(crate) fn mask_segments_for_preedit(
    segments: &[RenderSegment],
    pre_start: usize,
    pre_cols: usize,
) -> (Vec<RenderSegment>, Option<TermColor>) {
    if pre_cols == 0 {
        return (segments.to_vec(), None);
    }
    let bg_at = |col| {
        segments.iter().find_map(|s| {
            let sp = &s.span;
            let hit = col >= sp.start_col && col < sp.start_col + sp.col_width;
            (hit && !sp.inverse && sp.bg != TermColor::DefaultBg).then_some(sp.bg)
        })
    };
    let end = pre_start + pre_cols - 1;
    let amb = (pre_start > 0).then(|| {
        let r = bg_at(end + 1).or_else(|| bg_at(pre_start + 1));
        bg_at(pre_start - 1).filter(|c| r == Some(*c))
    });
    let masked = split_segs(segments, pre_start, end, |s, i| (!i).then_some(s));
    (masked, amb.flatten())
}

pub(crate) fn refine_segments<F: FnMut(&mut RenderSegment)>(
    segs: Vec<RenderSegment>,
    start_col: usize,
    end_col: usize,
    mut apply: F,
) -> Vec<RenderSegment> {
    split_segs(&segs, start_col, end_col, |mut s, i| {
        if i {
            apply(&mut s);
        }
        Some(s)
    })
}

#[cfg(test)]
mod tests {
    use super::GridPieceKind::{GeometricBox as GBox, ShapedText as Sh};
    use super::*;
    use gpui::{point, px, size};
    use snaildock_terminal::TermColor::{Ansi, DefaultBg as Dbg, DefaultFg as Dfg, Rgb};

    fn mk(t: &str, fg: TermColor, bg: TermColor, c: usize, w: usize, fl: u8) -> RenderSegment {
        let span = StyledSpan {
            text: t.into(),
            fg,
            bg,
            bold: false,
            dim: fl & 2 != 0,
            italic: false,
            underline: false,
            inverse: fl & 1 != 0,
            start_col: c,
            col_width: w,
        };
        RenderSegment {
            span,
            selected: false,
            search_hit: None,
            is_link: fl & 4 != 0,
        }
    }

    #[test]
    fn grid_pieces_char_slots_and_table_alignment() {
        let sh = |all_fast_monospace| Sh { all_fast_monospace };
        let bar_xs = |row: &str| -> Vec<f32> {
            let mut ps = Vec::new();
            split_text_into_grid_pieces(row, 0, &mut ps);
            let col_x = |c| grid_col_left_px(c, 8.428711);
            ps.into_iter()
                .filter(|p| p.text == "│")
                .map(|p| col_x(p.start_col))
                .collect()
        };
        let exp = bar_xs(" 类型              │ 文件数 │  总行数  │ 非空行数 │ 说明");
        assert_eq!(exp.len(), 4);
        let rows = [
            " Rust (.rs)        │    39  │  48,913  │  47,129  │ 含未跟踪的",
            " 核心代码/配置小计 │    57  │  50,179  │  48,320  │ 狭义代码",
            " JSON 数据 (.json) │     2  │  16,750  │  16,750  │ assets/",
        ];
        for r in rows {
            assert_eq!(bar_xs(r), exp);
        }
        let mut ps = Vec::new();
        let mut one = |s: &'static str, c| {
            split_text_into_grid_pieces(s, c, &mut ps);
            (ps.len(), ps[0])
        };
        let (n, p) = one("────────────────────────", 0);
        assert_eq!((n, p.start_col, p.cols, p.kind), (1, 0, 24, GBox));
        let (n, p) = one("  crates/snaildock-ui    22   ", 5);
        let g1 = (n, p.text, p.start_col, p.cols, p.kind);
        assert_eq!(g1, (1, "crates/snaildock-ui    22", 7, 25, sh(true)));
        let (n, p) = one("  1. 仔细阅读代码的实现 (v0.1.0)  ", 2);
        let g2 = (n, p.text, p.start_col, p.kind);
        assert_eq!(g2, (1, "1. 仔细阅读代码的实现 (v0.1.0)", 4, sh(false)));

        let mut sl = Vec::new();
        build_char_cell_slots(p.text, p.start_col, &mut sl);
        let a = (sl[0].col, sl[0].centered, sl[2].col, sl[2].is_space);
        assert_eq!(a, (4, false, 6, true));
        let b = (sl[3].col, sl[3].width_cols, sl[3].centered, sl[4].col);
        assert_eq!(b, (7, 2, true, 9));
        let x = compute_cluster_draw_x(10.0, 8.5, &sl[3], 25.5, 39.5, 25.5);
        assert!((x - (10.0 + 7.0 * 8.5 + (17.0 - 14.0) * 0.5)).abs() < 1e-4);
    }

    #[test]
    fn segment_colors_preedit_mask_and_inverse_cursor() {
        let tn = ThemePalette::for_theme(snaildock_domain::ThemeId::TokyoNight);
        let gb = ThemePalette::for_theme(snaildock_domain::ThemeId::GruvboxDark);
        let (a1, a4, r1) = (Ansi(1), Ansi(4), Rgb(228, 228, 228));
        let cases = [
            (
                mk("~/projects/SnailDock", r1, a4, 7, 20, 4),
                &tn,
                0xE4E4E4,
                Some(0x7AA2F7),
                false,
            ),
            (
                mk("crates/app.rs:12", a1, Dbg, 0, 16, 4),
                &tn,
                tn.ansi[1],
                None,
                true,
            ),
            (
                mk("https://example.com", Dfg, Dbg, 0, 19, 4),
                &gb,
                gb.accent,
                None,
                true,
            ),
            (
                mk("~/projects/SnailDock", Dfg, Dbg, 0, 20, 5),
                &tn,
                tn.term_bg,
                Some(tn.term_fg),
                false,
            ),
        ];
        for (s, pal, fg, bg, ul) in cases {
            let got = resolve_segment_colors_ext(&s, false, pal);
            assert_eq!(got, (rgb(fg), bg.map(rgb), ul));
        }
        let d = [
            mk("> ", a4, Dbg, 0, 2, 0),
            mk("T", Dfg, Dbg, 2, 1, 1),
            mk("ry fix", Dfg, Dbg, 3, 6, 2),
        ];
        let (m, amb) = mask_segments_for_preedit(&d, 2, 3);
        let (s0, s1) = (&m[0].span, &m[1].span);
        let g = (amb, m.len(), &*s0.text, &*s1.text, s1.start_col);
        assert_eq!(g, (None, 2, "> ", " fix", 5));
        assert!(m.iter().all(|s| !s.span.inverse));

        let bar = Rgb(36, 40, 59);
        let sb = [
            mk("> ", a4, bar, 0, 2, 0),
            mk(" ", Dfg, bar, 2, 1, 1),
            mk("     ", Dfg, bar, 3, 5, 0),
        ];
        let (mb, ab) = mask_segments_for_preedit(&sb, 2, 3);
        let got_b = (ab, mb.len(), mb[0].span.start_col, mb[1].span.start_col);
        assert_eq!(got_b, (Some(bar), 2, 0, 5));

        let mut sw = mk(" ", Dfg, Dbg, 4, 1, 1);
        assert!(is_single_cell_inverse_cursor(&sw, 4) && !is_single_cell_inverse_cursor(&sw, 5));
        let st = mk("STATUS", Dfg, Dbg, 4, 6, 1);
        assert!(!is_single_cell_inverse_cursor(&st, 4));
        sw.selected = true;
        assert!(!is_single_cell_inverse_cursor(&sw, 4));
    }

    #[test]
    fn wheel_accumulator_and_utf16_display_cols() {
        let mut acc = 0.0f32;
        for (d, exp) in [(0.4, 0), (0.4, 0), (0.4, 1)] {
            assert_eq!(accumulate_terminal_wheel_lines(&mut acc, d), exp);
        }
        assert!((acc - 0.2).abs() < 1e-4);
        assert_eq!(accumulate_terminal_wheel_lines(&mut acc, -1.2), -1);
        assert!((acc + 0.2).abs() < 1e-4);

        let cs = [
            ("zai", 0, 0),
            ("zai", 2, 2),
            ("zai", 3, 3),
            ("在a", 1, 2),
            ("在a", 2, 3),
            ("😀a", 1, 0),
            ("😀a", 2, 2),
            ("😀a", 3, 3),
        ];
        for (s, o, e) in cs {
            assert_eq!(utf16_offset_display_cols(s, o), e);
        }
        let pt = |x, y| point(px(x), px(y));
        let b = Bounds::new(pt(100.0, 50.0), size(px(800.0), px(600.0)));
        let cells = [
            (105.0, 55.0, (0, 0)),
            (158.0, 110.0, (2, 5)),
            (9999.0, 9999.0, (23, 79)),
        ];
        for (x, y, exp) in cells {
            assert_eq!(pixel_to_cell(pt(x, y), b, 8.0, 20.0, 24, 80), exp);
        }
    }
}
