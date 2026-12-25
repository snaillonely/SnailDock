use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};

use gpui::{
    fill, outline, point, px, rgb, size, App, BorderStyle, Bounds, Font, FontId, FontStyle,
    FontWeight, GlyphId, Hsla, Pixels, Point, SharedString, TextRun, Window,
};
use snaildock_terminal::{
    split_span_at_grid_col, PinnedBottomComposer, SearchMatch, StyledSpan, TermColor,
    TerminalSnapshot,
};

pub use super::text_layout::is_geometric_box_char;
use super::text_layout::{
    build_char_cell_slots, compute_cluster_draw_x, grid_col_left_px, is_single_cell_inverse_cursor,
    lookup_char_slot_index, mask_segments_for_preedit, refine_segments, resolve_segment_colors_ext,
    split_text_into_grid_pieces, text_display_cols, utf16_offset_display_cols, CharCellSlot,
    GridPiece, GridPieceKind, RenderSegment,
};
use crate::theme::ThemePalette;
use crate::ui_kit::pick;

type Rows = Vec<TerminalPaintRow>;
type RowArc = Arc<Rows>;
type SegRow = Arc<Vec<RenderSegment>>;
type CKey = (bool, usize, bool, bool, String);
type SelRange = Option<((usize, usize), (usize, usize))>;
type CurCfg = (Option<usize>, Option<usize>, bool);
type StageHl<'a> = (SelRange, &'a [SearchMatch], Option<SearchMatch>);
type Pe<'a> = (usize, &'a str, Option<TermColor>);
type Snap = TerminalSnapshot;
type Grid = TerminalGridPaintData;

#[derive(Clone)]
pub(crate) struct TerminalPaintRow {
    pub(crate) segments: SegRow,
    pub(crate) hw_cursor_col: Option<usize>,
    pub(crate) blink_hide_software_cursor_col: Option<usize>,
    pub(crate) preedit: Option<(usize, String)>,
}

pub(crate) fn empty_search_matches() -> Arc<Vec<SearchMatch>> {
    static EMPTY: OnceLock<Arc<Vec<SearchMatch>>> = OnceLock::new();
    Arc::clone(EMPTY.get_or_init(|| Arc::new(Vec::new())))
}

fn plain_segs(spans: &[StyledSpan]) -> SegRow {
    Arc::new(spans.iter().cloned().map(RenderSegment::plain).collect())
}
fn plain_rows(lines: &[Vec<StyledSpan>]) -> Vec<SegRow> {
    lines.iter().map(|s| plain_segs(s)).collect()
}
fn cap_clear<V>(m: &mut HashMap<String, V>, max: usize, k: &str) {
    if m.len() > max && !m.contains_key(k) {
        m.clear();
    }
}

fn mk_row(segs: SegRow, pe: Option<(usize, String)>, (hw, sw, bl): CurCfg) -> TerminalPaintRow {
    let hw = pe.is_none().then_some(hw).flatten();
    let hide = (bl && pe.is_none()).then(|| hw.or(sw)).flatten();
    TerminalPaintRow {
        segments: segs,
        hw_cursor_col: hw,
        blink_hide_software_cursor_col: hide,
        preedit: pe,
    }
}

fn cached_or(slot: &mut Option<(CKey, RowArc)>, k: CKey, f: impl FnOnce() -> Rows) -> RowArc {
    if let Some((ck, r)) = slot {
        if *ck == k {
            return Arc::clone(r);
        }
    }
    let r = Arc::new(f());
    *slot = Some((k, Arc::clone(&r)));
    r
}

fn assemble_rows(base: &[SegRow], snap: &Snap, f: (bool, bool, bool, bool), pre: &str) -> Rows {
    let (stage, act, ime_on, blink) = f;
    let allow_b = act && ime_on && !blink;
    let allow_p = act && (stage || ime_on) && !pre.is_empty();
    let hw_vis = (stage || act) && snap.cursor_visible;
    let synth = act && snap.synthetic_composer_cursor && !snap.in_alt_screen;
    let row = |(r, segs): (usize, &SegRow)| {
        let ime = (r == snap.ime_cursor_row).then_some(snap.ime_cursor_col);
        let pe = ime.filter(|_| allow_p).map(|c| (c, pre.to_string()));
        let hw_r = (hw_vis && r == snap.cursor_row).then_some(snap.cursor_col);
        let hw = hw_r.or_else(|| ime.filter(|_| synth));
        let sw = ime.filter(|_| !snap.cursor_visible);
        mk_row(Arc::clone(segs), pe, (hw, sw, allow_b))
    };
    base.iter().enumerate().map(row).collect()
}

fn stage_row_segs(r: usize, spans: &[StyledSpan], snap: &Snap, hl: StageHl<'_>) -> SegRow {
    let (sel, ms, am) = hl;
    let abs = snap.first_visible_abs_line + r;
    let mut segs: Vec<_> = spans.iter().cloned().map(RenderSegment::plain).collect();
    if let Some(links) = snap.visible_link_ranges.get(r) {
        for &(a, b) in links {
            segs = refine_segments(segs, a, b, |s| s.is_link = true);
        }
    }
    if !ms.is_empty() {
        let i0 = ms.partition_point(|m| m.abs_line < abs);
        for m in ms[i0..].iter().take_while(|m| m.abs_line == abs) {
            let foc = Some(*m) == am;
            segs = refine_segments(segs, m.start_col, m.end_col, |s| s.search_hit = Some(foc));
        }
    }
    if let Some(((a0, c0), (a1, c1))) = sel {
        if abs >= a0 && abs <= a1 {
            let (sc, ec) = (pick(abs == a0, c0, 0), pick(abs == a1, c1, usize::MAX / 2));
            segs = refine_segments(segs, sc, ec, |s| s.selected = true);
        }
    }
    Arc::new(segs)
}

struct StageCache(
    String,
    Arc<TerminalSnapshot>,
    usize,
    SelRange,
    Arc<Vec<SearchMatch>>,
    Option<SearchMatch>,
    Vec<SegRow>,
    Vec<SegRow>,
    Option<(CKey, RowArc)>,
    Option<(CKey, RowArc)>,
);
struct MatrixCache(Arc<TerminalSnapshot>, Vec<SegRow>, Option<(CKey, RowArc)>);

#[derive(Default)]
pub(crate) struct TerminalPaintCache {
    stage: Option<StageCache>,
    matrix_panes: HashMap<String, MatrixCache>,
    overview_panes: HashMap<String, (Arc<TerminalSnapshot>, usize, RowArc)>,
}

impl TerminalPaintCache {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn build_or_reuse_stage_rows(
        &mut self,
        sid: &str,
        snap: &Arc<TerminalSnapshot>,
        limit: usize,
        dock_rows: usize,
        sel: SelRange,
        ms: &Arc<Vec<SearchMatch>>,
        am: Option<SearchMatch>,
        owns_ime: bool,
        blink: bool,
        pre: &str,
    ) -> RowArc {
        let hit = self.stage.as_ref().is_some_and(|e| {
            let sm = (e.4.is_empty() && ms.is_empty()) || Arc::ptr_eq(&e.4, ms);
            e.0 == sid && Arc::ptr_eq(&e.1, snap) && e.2 == limit && e.3 == sel && sm && e.5 == am
        });
        if !hit {
            let ls = snap.visible_lines.iter().take(limit).enumerate();
            let base = ls
                .map(|(r, sp)| stage_row_segs(r, sp, snap, (sel, ms, am)))
                .collect();
            let pc = snap.pinned_composer.as_ref();
            let db = pc.map_or_else(Vec::new, |d| plain_rows(&d.lines));
            let entry = StageCache(
                sid.into(),
                Arc::clone(snap),
                limit,
                sel,
                Arc::clone(ms),
                am,
                base,
                db,
                None,
                None,
            );
            self.stage = Some(entry);
        }
        let e = self.stage.as_mut().unwrap();
        let active = dock_rows == 0 && snap.scroll_offset == 0;
        let key = (true, dock_rows, owns_ime, blink, pre.into());
        let f = || assemble_rows(&e.6, snap, (true, active, owns_ime, blink), pre);
        cached_or(&mut e.8, key, f)
    }

    pub(crate) fn build_or_reuse_dock_rows(
        &mut self,
        snap: &Arc<TerminalSnapshot>,
        dock: &PinnedBottomComposer,
        dock_rows: usize,
        owns_ime: bool,
        blink: bool,
        pre: &str,
    ) -> RowArc {
        let build = |rows: &[SegRow]| {
            let no_cur = dock.cursor.is_none();
            let row = |(d, segs): (usize, &SegRow)| {
                let ime = dock.ime_cursor.and_then(|(r, c)| (r == d).then_some(c));
                let pe = ime
                    .filter(|_| !pre.is_empty())
                    .map(|c| (c, pre.to_string()));
                let sw = ime.filter(|_| no_cur);
                let hw_d = dock.cursor.and_then(|(r, c)| (r == d).then_some(c));
                let hw = hw_d.or_else(|| sw.filter(|_| !dock.has_cursor_inside));
                mk_row(Arc::clone(segs), pe, (hw, sw, owns_ime && !blink))
            };
            rows.iter().enumerate().map(row).collect()
        };
        if let Some(e) = &mut self.stage {
            if Arc::ptr_eq(&e.1, snap) && e.7.len() == dock.lines.len() {
                let key = (true, dock_rows, owns_ime, blink, pre.into());
                return cached_or(&mut e.9, key, || build(&e.7));
            }
        }
        Arc::new(build(&plain_rows(&dock.lines)))
    }

    pub(crate) fn build_or_reuse_matrix_rows(
        &mut self,
        sid: &str,
        snap: &Arc<TerminalSnapshot>,
        focused: bool,
        owns_ime: bool,
        blink: bool,
        pre: &str,
    ) -> RowArc {
        cap_clear(&mut self.matrix_panes, 64, sid);
        let cur = self.matrix_panes.get(sid);
        if !cur.is_some_and(|e| Arc::ptr_eq(&e.0, snap)) {
            let entry = MatrixCache(Arc::clone(snap), plain_rows(&snap.visible_lines), None);
            self.matrix_panes.insert(sid.into(), entry);
        }
        let e = self.matrix_panes.get_mut(sid).unwrap();
        let pk = pick(focused, pre, "").into();
        let key = (focused, 0, focused && owns_ime, focused && blink, pk);
        let act = focused && snap.scroll_offset == 0;
        let f = || assemble_rows(&e.1, snap, (false, act, owns_ime, blink), pre);
        cached_or(&mut e.2, key, f)
    }

    pub(crate) fn prune_overview_panes(&mut self, live_ids: &HashSet<&str>) {
        let m = &mut self.overview_panes;
        if m.len() > live_ids.len() {
            m.retain(|s, _| live_ids.contains(s.as_str()));
        }
    }

    pub(crate) fn build_or_reuse_overview_rows(
        &mut self,
        sid: &str,
        snap: &Arc<TerminalSnapshot>,
        cap: usize,
    ) -> RowArc {
        cap_clear(&mut self.overview_panes, 256, sid);
        if let Some((cs, cc, cr)) = self.overview_panes.get(sid) {
            if Arc::ptr_eq(cs, snap) && *cc == cap {
                return Arc::clone(cr);
            }
        }
        let last = snap.plain_lines.iter().rposition(|l| !l.trim().is_empty());
        let end = last.map_or(0, |i| i + 1).min(snap.visible_lines.len());
        let sl = &snap.visible_lines[end.saturating_sub(cap)..end];
        let mk = |s: &Vec<StyledSpan>| mk_row(plain_segs(s), None, (None, None, false));
        let rows = Arc::new(sl.iter().map(mk).collect());
        let entry = (Arc::clone(snap), cap, Arc::clone(&rows));
        self.overview_panes.insert(sid.into(), entry);
        rows
    }
}

pub(crate) fn build_matrix_paint_rows_uncached(
    snap: &TerminalSnapshot,
    focused: bool,
    owns_ime: bool,
    blink: bool,
    pre: &str,
) -> Vec<TerminalPaintRow> {
    let base = plain_rows(&snap.visible_lines);
    let act = focused && snap.scroll_offset == 0;
    assemble_rows(&base, snap, (false, act, owns_ime, blink), pre)
}

pub(crate) struct TerminalGridPaintData {
    pub(crate) rows: RowArc,
    pub(crate) pad_x: f32,
    pub(crate) pad_y: f32,
    pub(crate) max_cols: usize,
    pub(crate) cell_w: f32,
    pub(crate) line_height: f32,
    pub(crate) font_size: f32,
    pub(crate) font_family: SharedString,
    pub(crate) ime_preedit_caret_utf16: usize,
    pub(crate) terminal_owns_ime: bool,
    pub(crate) cursor_blink_on: bool,
    pub(crate) palette: ThemePalette,
}

#[derive(Clone, Copy)]
struct FlatGlyph(FontId, GlyphId, f32, f32, usize, bool);
struct Painter {
    x0: f32,
    ry: f32,
    cw: f32,
    lh: f32,
    fs: f32,
    cur: Hsla,
    solid: bool,
    slots: Vec<CharCellSlot>,
    glyphs: Vec<FlatGlyph>,
}

fn rect_b(x: f32, y: f32, rw: f32, rh: f32) -> Bounds<Pixels> {
    Bounds::new(point(px(x), px(y)), size(px(rw), px(rh)))
}
fn rect(w: &mut Window, x: f32, y: f32, rw: f32, rh: f32, col: Hsla) {
    if rw > 0.0 && rh > 0.0 {
        w.paint_quad(fill(rect_b(x, y, rw, rh), col));
    }
}
fn draw_g(w: &mut Window, p: Point<Pixels>, id: (FontId, GlyphId, bool), fs: Pixels, fg: Hsla) {
    if id.2 {
        _ = w.paint_emoji(p, id.0, id.1, fs);
    } else {
        _ = w.paint_glyph(p, id.0, id.1, fs, fg);
    }
}

impl Painter {
    fn col_x(&self, c: usize) -> f32 {
        self.x0 + grid_col_left_px(c, self.cw)
    }
    fn cur(&self, w: &mut Window, col: usize, wc: usize) {
        let b = rect_b(self.col_x(col), self.ry, wc as f32 * self.cw, self.lh);
        let (a, o) = (fill(b, self.cur), outline(b, self.cur, BorderStyle::Solid));
        w.paint_quad(pick(self.solid, a, o));
    }

    fn box_run(&self, w: &mut Window, text: &str, sx: f32, col: Hsla) {
        let (ry, cw, lh, t) = (self.ry, self.cw, self.lh, (self.fs / 12.0).clamp(1.0, 2.0));
        let th = (t * 1.8).clamp(2.0, 3.5);
        let (mut chars, mut off) = (text.chars().peekable(), 0usize);
        while let Some(ch) = chars.next() {
            let x = sx + off as f32 * cw;
            if let Some(i) = "─━█▀▄".chars().position(|c| c == ch) {
                let n = 1 + std::iter::from_fn(|| chars.next_if_eq(&ch)).count();
                let yh = [
                    (ry + (lh - t) * 0.5, t),
                    (ry + (lh - th) * 0.5, th),
                    (ry, lh),
                    (ry, lh * 0.5),
                    (ry + lh * 0.5, lh * 0.5),
                ][i];
                rect(w, x, yh.0, n as f32 * cw, yh.1, col);
                off += n;
                continue;
            }
            if let Some(i) = "│┌┐└┘├┤┬┴┼".chars().position(|c| c == ch) {
                let m = [3usize, 10, 6, 9, 5, 11, 7, 14, 13, 15][i];
                let (cx, cy) = (x + (cw - t) * 0.5, ry + (lh - t) * 0.5);
                let (vy, vh) = [(0.0, 0.0), (ry, cy + t - ry), (cy, ry + lh - cy), (ry, lh)][m & 3];
                let (hx, hw) = [(0.0, 0.0), (x, cx + t - x), (cx, x + cw - cx), (x, cw)][m >> 2];
                rect(w, cx, vy, t, vh, col);
                rect(w, hx, cy, hw, t, col);
            } else if ch == '┃' {
                rect(w, x + (cw - th) * 0.5, ry, th, lh, col);
            } else if ch == '▌' || ch == '▐' {
                rect(w, x + pick(ch == '▐', cw * 0.5, 0.0), ry, cw * 0.5, lh, col);
            }
            off += 1;
        }
    }

    fn text(&mut self, w: &mut Window, text: &str, col0: usize, font: &Font, fg: Hsla) {
        let mut pieces: Vec<GridPiece<'_>> = Vec::new();
        split_text_into_grid_pieces(text, col0, &mut pieces);
        for pc in pieces {
            let px0 = self.col_x(pc.start_col);
            let GridPieceKind::ShapedText { all_fast_monospace } = pc.kind else {
                self.box_run(w, pc.text, px0, fg);
                continue;
            };
            let run = TextRun {
                len: pc.text.len(),
                font: font.clone(),
                color: Hsla::default(),
                background_color: None,
                underline: None,
                strikethrough: None,
            };
            let ts = w.text_system();
            let lay = ts.layout_line(pc.text, px(self.fs), &[run], None);
            if lay.runs.is_empty() {
                continue;
            }
            let asc = (px(self.lh) - lay.ascent - lay.descent) * 0.5 + lay.ascent;
            let by = self.ry + f32::from(asc);
            if all_fast_monospace && lay.runs.len() == 1 {
                let (r, bs) = (&lay.runs[0], pc.text.as_bytes());
                for g in &r.glyphs {
                    if bs.get(g.index) != Some(&b' ') {
                        let pt = point(px(px0) + g.position.x, px(by) + g.position.y);
                        draw_g(w, pt, (r.font_id, g.id, g.is_emoji), lay.font_size, fg);
                    }
                }
                continue;
            }
            build_char_cell_slots(pc.text, pc.start_col, &mut self.slots);
            if self.slots.is_empty() {
                continue;
            }
            self.glyphs.clear();
            let mut hint = 0;
            for r in &lay.runs {
                for g in &r.glyphs {
                    if let Some(si) = lookup_char_slot_index(&self.slots, g.index, &mut hint) {
                        let (cx, cy) = (f32::from(g.position.x), f32::from(g.position.y));
                        let fg_i = FlatGlyph(r.font_id, g.id, cx, cy, si, g.is_emoji);
                        self.glyphs.push(fg_i);
                    }
                }
            }
            let (tw, n, mut i) = (f32::from(lay.width), self.glyphs.len(), 0);
            while i < n {
                let (si, s_ct) = (self.glyphs[i].4, self.glyphs[i].2);
                let mut j = i + 1;
                while j < n && self.glyphs[j].4 == si {
                    j += 1;
                }
                let e_ct = self.glyphs.get(j).map_or_else(|| tw.max(s_ct), |g| g.2);
                let slot = &self.slots[si];
                if !slot.is_space {
                    for g in &self.glyphs[i..j] {
                        let gx = compute_cluster_draw_x(self.x0, self.cw, slot, s_ct, e_ct, g.2);
                        let pt = point(px(gx), px(by + g.3));
                        draw_g(w, pt, (g.0, g.1, g.5), lay.font_size, fg);
                    }
                }
                i = j;
            }
        }
    }

    fn span(&mut self, w: &mut Window, t: &str, col: usize, ul_w: usize, f: &Font, fg: Hsla) {
        if ul_w > 0 {
            let uw = ul_w as f32 * self.cw;
            rect(w, self.col_x(col), self.ry + self.lh - 2.0, uw, 1.0, fg);
        }
        if !t.is_empty() && !t.bytes().all(|b| b == b' ') {
            self.text(w, t, col, f, fg);
        }
    }

    fn preedit(&mut self, w: &mut Window, pe: Pe<'_>, d: &Grid, f: &Font) {
        let (pc, pre, amb) = pe;
        let pcols = text_display_cols(pre).max(1);
        let ccols = utf16_offset_display_cols(pre, d.ime_preedit_caret_utf16).min(pcols);
        let (px0, pw, st) = (self.col_x(pc), pcols as f32 * self.cw, 1.5f32);
        let max_x = self.x0 + d.max_cols as f32 * self.cw;
        let caret_x = self.col_x(pc + ccols).min((max_x - st).max(px0));
        let full = ccols >= pcols && d.cursor_blink_on;
        let ul_w = pick(full, (caret_x + st - px0).max(pw), pw);
        let pb = rect_b(px0, self.ry, ul_w.max(pw) + st + 2.0, self.lh);
        let ch = (self.lh - 1.0).max(1.0);
        let (ry, lh, cur) = (self.ry, self.lh, self.cur);
        w.paint_layer(pb, |w| {
            if let Some(bg) = amb {
                let c = d.palette.resolve_term_color(bg, false).into();
                rect(w, px0, ry, pw, lh, c);
            }
            self.text(w, pre, pc, f, rgb(d.palette.term_fg).into());
            let ul = |w: &mut Window| rect(w, px0, ry + lh - st, ul_w, st, cur);
            if d.cursor_blink_on {
                w.paint_layer(pb, |w| {
                    ul(w);
                    rect(w, caret_x, ry + 1.0, st, ch, cur);
                });
            } else {
                ul(w);
            }
        });
    }
}

pub(crate) fn paint_terminal_grid(
    bounds: Bounds<Pixels>,
    data: &TerminalGridPaintData,
    window: &mut Window,
    _cx: &mut App,
) {
    let x0 = f32::from(bounds.origin.x) + data.pad_x;
    let y0 = f32::from(bounds.origin.y) + data.pad_y;
    let right_x = f32::from(bounds.origin.x) + f32::from(bounds.size.width);
    let pal = &data.palette;
    let mut base = window.text_style().font();
    base.family = data.font_family.clone();
    (base.weight, base.style) = (FontWeight::NORMAL, FontStyle::Normal);
    let mk_f = |wt, st| {
        let mut f = base.clone();
        (f.weight, f.style) = (wt, st);
        f
    };
    let fonts = [
        base.clone(),
        mk_f(FontWeight::BOLD, FontStyle::Normal),
        mk_f(FontWeight::NORMAL, FontStyle::Italic),
        mk_f(FontWeight::BOLD, FontStyle::Italic),
    ];
    let mut p = Painter {
        x0,
        ry: y0,
        cw: data.cell_w,
        lh: data.line_height,
        fs: data.font_size,
        cur: rgb(pal.term_cursor).into(),
        solid: data.terminal_owns_ime,
        slots: Vec::with_capacity(128),
        glyphs: Vec::with_capacity(128),
    };
    window.paint_layer(bounds, |w| {
        for (r_idx, row) in data.rows.iter().enumerate() {
            p.ry = y0 + r_idx as f32 * p.lh;
            let masked_buf;
            let (segs, amb_bg): (&[RenderSegment], _) = if let Some((pc, pre)) = &row.preedit {
                let pc_w = text_display_cols(pre).max(1);
                let (m, ab) = mask_segments_for_preedit(&row.segments, *pc, pc_w);
                masked_buf = m;
                (&masked_buf, ab)
            } else {
                (&row.segments, None)
            };
            let blink_ok = !data.terminal_owns_ime || data.cursor_blink_on;
            let show_hw = row.hw_cursor_col.is_some() && blink_ok;
            let (cur_col, mut cur_done) = (row.hw_cursor_col.unwrap_or(usize::MAX), false);

            for seg in segs {
                let sp = &seg.span;
                let sx = p.col_x(sp.start_col);
                let end = sp.start_col + sp.col_width;
                let inside = show_hw && cur_col >= sp.start_col && cur_col < end;
                if sx >= right_x && !inside {
                    continue;
                }
                let hide = row.blink_hide_software_cursor_col;
                let sup = hide.is_some_and(|c| is_single_cell_inverse_cursor(seg, c));
                let (fg_r, bg_o, ul) = resolve_segment_colors_ext(seg, sup, pal);
                let fg = Hsla::from(fg_r);
                let f = &fonts[usize::from(sp.bold) + usize::from(sp.italic) * 2];
                if let Some(bg) = bg_o {
                    rect(w, sx, p.ry, sp.col_width as f32 * p.cw, p.lh, bg.into());
                }
                if inside {
                    cur_done = true;
                    let (bef, ch, aft) = split_span_at_grid_col(sp, cur_col);
                    let bc = text_display_cols(&bef);
                    let (cs, cc) = (sp.start_col + bc, text_display_cols(&ch).max(1));
                    let ac = end.saturating_sub(cs + cc);
                    p.span(w, &bef, sp.start_col, pick(ul, bc, 0), f, fg);
                    p.cur(w, cs, cc);
                    p.span(w, &ch, cs, 0, f, pick(p.solid, rgb(pal.term_bg).into(), fg));
                    p.span(w, &aft, cs + cc, pick(ul, ac, 0), f, fg);
                } else {
                    p.span(w, &sp.text, sp.start_col, pick(ul, sp.col_width, 0), f, fg);
                }
            }
            if show_hw && !cur_done && cur_col < data.max_cols {
                p.cur(w, cur_col, 1);
            }
            if let Some((pc, pre)) = &row.preedit {
                p.preedit(w, (*pc, pre, amb_bg), data, &fonts[0]);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_paint_cache_and_box_classifier() {
        assert!("─━│┃┌┐└┘├┤┬┴┼█▀▄▌▐".chars().all(is_geometric_box_char));
        assert!(!"A >❯╭╮╰╯文⠋".chars().any(is_geometric_box_char));
        let span = StyledSpan {
            text: "hello https://example.com".into(),
            fg: TermColor::DefaultFg,
            bg: TermColor::DefaultBg,
            bold: false,
            dim: false,
            italic: false,
            underline: false,
            inverse: false,
            start_col: 0,
            col_width: 25,
        };
        let snap = Arc::new(TerminalSnapshot {
            visible_lines: vec![vec![span]],
            plain_lines: vec!["hello https://example.com".into()],
            visible_link_ranges: Arc::new(vec![vec![(6, 24)]]),
            rows: 1,
            cols: 80,
            cursor_row: 0,
            cursor_col: 25,
            cursor_visible: true,
            ime_cursor_row: 0,
            ime_cursor_col: 25,
            synthetic_composer_cursor: false,
            scroll_offset: 0,
            scrollback_len: 0,
            first_visible_abs_line: 0,
            in_alt_screen: false,
            cwd: String::new(),
            inline_images: Vec::new(),
            pinned_composer: None,
        });
        let (mut c, e) = (TerminalPaintCache::default(), empty_search_matches());
        let mut go =
            |b| c.build_or_reuse_stage_rows("sess-1", &snap, 1, 0, None, &e, None, true, b, "");
        let (f1, f2, off) = (go(true), go(true), go(false));
        assert!(Arc::ptr_eq(&f1, &f2));
        assert!(!Arc::ptr_eq(&f1, &off) && Arc::ptr_eq(&f1[0].segments, &off[0].segments));
        assert_eq!(off[0].blink_hide_software_cursor_col, Some(25));
    }
}
