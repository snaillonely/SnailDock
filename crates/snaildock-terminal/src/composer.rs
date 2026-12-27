use std::ops::Range;

use crate::grid::ScreenGrid;
use crate::mux_protocol::GridRow;
use crate::types::{
    char_w, row_is_blank, row_to_spans, PinnedBottomComposer, PinnedComposerStatus, TermCell,
    TermColor,
};

type Bounds = (usize, usize, usize, usize, usize);

impl ScreenGrid {
    fn detect_composer_bounds(&self) -> Option<Bounds> {
        ret!(self.in_alt_screen || self.rows < 8 || self.cols < 24 => None);
        let (rows, cols) = (self.rows, self.cols);
        let rule = |r: usize, t: bool| is_rule(&self.cells[r].cells, cols, t);
        let last = (0..rows)
            .rev()
            .find(|&r| !row_is_blank(&self.cells[r].cells))?;
        let bot = (last.saturating_sub(8)..=last)
            .rev()
            .find(|&r| rule(r, false))?;
        let max_b = (rows / 2).clamp(4, 16);
        let top = (bot.saturating_sub(max_b + 1)..bot)
            .rev()
            .find(|&r| rule(r, true))?;
        let dock = last - top + 1;
        ret!(bot < top + 2 || dock > (rows * 45 / 100).clamp(4, 18) || rows.saturating_sub(dock) < 4 => None);
        let mut skipped = 0;
        for r in (top + 1)..bot {
            let row = &self.cells[r].cells;
            skip!(row_is_blank(row));
            when!(let Some(col) = detect_prompt_col(row) => return (skipped < 2).then_some((top, bot, last, r, col)));
            skipped += 1;
        }
        None
    }

    pub(crate) fn detect_live_software_cursor(&self) -> Option<(usize, usize, bool)> {
        ret!(self.cursor_visible || self.rows == 0 || self.cols == 0 => None);
        if let Some((top, bot, _, prompt, col)) = self.detect_composer_bounds() {
            let body = (top + 1)..bot;
            when!(let Some((r, c)) = find_sw_cursor(&self.cells, body.clone(), col) => return Some((r, c, false)));
            ret!(body.contains(&self.last_visible_cursor.0) => None);
            return find_text_end(&self.cells, body, prompt, col, self.cols)
                .map(|(r, c)| (r, c, true));
        }
        let mut inv = (0..self.rows).filter(|&r| self.cells[r].cells.iter().any(|c| c.inverse()));
        let r = inv.next()?;
        ret!(inv.next().is_some() => None);
        find_single_run(&self.cells[r].cells, |c| c.inverse().then_some(())).map(|c| (r, c, false))
    }

    fwd! {
        pub(crate) fn detect_pinned_bottom_composer_status(&self, off: usize) -> Option<PinnedComposerStatus> => {
            ret!(off == 0 => None);
            let (top, bot, last, prompt, col) = self.detect_composer_bounds()?;
            ret!(last + off < self.rows => None);
            let (dock, body, rel) = (last - top + 1, (top + 1)..bot, |(r, c): (usize, usize)| (r - top, c));
            let (mr, mc) = (self.rows - 1, self.cols - 1);
            let (cr, cc) = (self.cursor_row.min(mr), self.cursor_col.min(mc));
            let (lr, lc) = (self.last_visible_cursor.0, self.last_visible_cursor.1.min(mc));
            let hw = (self.cursor_visible && body.contains(&cr)).then(|| rel((cr, cc)));
            let sw = find_sw_cursor(&self.cells, body.clone(), col).map(rel);
            let lv = (!self.cursor_visible && body.contains(&lr)).then(|| rel((lr, lc)));
            let ime = hw.or(sw).or(lv).or_else(|| find_text_end(&self.cells, body, prompt, col, self.cols).map(rel)).or(Some(rel((prompt, col))));
            Some(PinnedComposerStatus {
                live_start_row: top, live_end_row: last, dock_rows: dock, dock_start_vis_row: self.rows.saturating_sub(dock),
                footer_rows: last.saturating_sub(bot), has_cursor_inside: hw.is_some() || sw.is_some() || lv.is_some(), cursor: hw, ime_cursor: ime,
            })
        };
        pub(crate) fn build_pinned_bottom_composer(&self, off: usize) -> Option<PinnedBottomComposer> => {
            let s = self.detect_pinned_bottom_composer_status(off)?;
            let lines = (s.live_start_row..=s.live_end_row).map(|r| row_to_spans(&self.cells[r].cells).0).collect();
            Some(PinnedBottomComposer {
                live_start_row: s.live_start_row, live_end_row: s.live_end_row, footer_rows: s.footer_rows,
                has_cursor_inside: s.has_cursor_inside, lines, cursor: s.cursor, ime_cursor: s.ime_cursor,
            })
        };
    }
}

fwd! { fn
    #[inline] fn is_sp(c: char) -> bool => c == ' ' || c == '\u{00a0}';
    fn is_isolated_right(row: &[TermCell], col: usize, pc: usize) -> bool => {
        col >= pc.saturating_add(8)
            && row[col - 8..col].iter().all(|c| !c.wide_continuation() && is_sp(c.ch) && !c.inverse() && c.bg == TermColor::DefaultBg)
    };
    fn is_muted(c: &TermCell) -> bool => !c.inverse() && c.bg == TermColor::DefaultBg && (c.dim() || match c.fg {
        TermColor::Ansi(8 | 236..=248) => true,
        TermColor::Rgb(r, g, b) => r.max(g).max(b) - r.min(g).min(b) <= 24 && (r as u16 + g as u16 + b as u16) / 3 <= 170,
        _ => false,
    });
    fn is_rule(row: &[TermCell], cols: usize, is_top: bool) -> bool => {
        let vis = |c: &TermCell| !c.wide_continuation() && !is_sp(c.ch);
        let (Some(first), Some(last)) = (row.iter().position(vis), row.iter().rposition(vis)) else { return false };
        let (lc, rc) = if is_top { ("╭┌┏╔", "╮┐┓╗") } else { ("╰└┗╚", "╯┘┛╝") };
        let mut rules = 0;
        for (c, cell) in row[..=last].iter().enumerate().skip(first) {
            skip!(cell.wide_continuation() || (c == first && lc.contains(cell.ch)) || (c == last && rc.contains(cell.ch)));
            ret!(!"─━═┄┅┈┉╌╍▔▁-".contains(cell.ch) => false);
            rules += 1;
        }
        rules >= (cols * 6 / 10).max(16)
    };
    fn detect_prompt_col(row: &[TermCell]) -> Option<usize> => {
        let mut border = false;
        for (c, &cell) in row.iter().enumerate() {
            skip!(cell.wide_continuation() || is_sp(cell.ch));
            if !border && "│┃║".contains(cell.ch) { border = true; continue; }
            if ">❯›".contains(cell.ch) {
                let next = c + char_w(cell.ch);
                ret!(next >= row.len() => Some(c));
                ret!(is_sp(row[next].ch) || row[next].inverse() => Some((next + 1).min(row.len() - 1)));
            }
            return None;
        }
        None
    };
}

fn find_single_run<K: PartialEq>(
    row: &[TermCell],
    key_fn: impl Fn(&TermCell) -> Option<K>,
) -> Option<usize> {
    let (mut c, mut runs, mut col) = (0, 0, None);
    while c < row.len() {
        let Some(key) = key_fn(&row[c]) else {
            c += 1;
            continue;
        };
        let (start, mut glyphs) = (c, 0);
        while c < row.len() && key_fn(&row[c]).as_ref() == Some(&key) {
            (glyphs, c) = (glyphs + usize::from(!row[c].wide_continuation()), c + 1);
        }
        runs += 1;
        ret!(glyphs != 1 || runs > 1 => None);
        col = Some(start);
    }
    col
}

type CursorRowPass = fn(&[TermCell]) -> Option<usize>;

fn find_sw_cursor(cells: &[GridRow], rows: Range<usize>, pc: usize) -> Option<(usize, usize)> {
    let passes: [CursorRowPass; 3] = [
        |r| find_single_run(r, |c| c.inverse().then_some(())),
        |r| find_single_run(r, |c| (c.bg != TermColor::DefaultBg).then_some(c.bg)),
        |r| find_single_run(r, |c| (!c.wide_continuation() && c.ch == '█').then_some(())),
    ];
    for pass in passes {
        let (mut pos, mut cnt) = (None, 0);
        for r in rows.clone() {
            let row = &cells[r].cells;
            when!(let Some(col) = pass(row).filter(|&c| !is_isolated_right(row, c, pc)) => (pos, cnt) = (Some((r, col)), cnt + 1));
        }
        ret!(cnt == 1 => pos);
    }
    None
}

fn find_text_end(
    cells: &[GridRow],
    rows: Range<usize>,
    pr: usize,
    fb: usize,
    cols: usize,
) -> Option<(usize, usize)> {
    let mc = cols.saturating_sub(1);
    let fc = cells.get(pr).and_then(|r| r.cells.get(fb));
    ret!(fc.is_some_and(|c| !c.wide_continuation() && !is_sp(c.ch) && is_muted(c)) => Some((pr, fb.min(mc))));
    for r in rows.rev() {
        let row = &cells[r].cells;
        let lead = |c: &&TermCell| is_sp(c.ch) || "│┃║".contains(c.ch);
        let start = if r == pr {
            fb
        } else {
            row.iter().take(4).take_while(lead).count()
        };
        let (mut c, mut sp, mut end) = (start, 0, None);
        while c < row.len() {
            let cell = row[c];
            if cell.wide_continuation() {
                c += 1;
            } else if is_sp(cell.ch) {
                (sp, c) = (sp + 1, c + 1);
                stop!(sp >= 6);
            } else if "│┃║".contains(cell.ch) || is_muted(&cell) {
                break;
            } else {
                let w = char_w(cell.ch);
                (sp, end, c) = (0, Some((c + w).min(mc)), c + w);
            }
        }
        when!(let Some(ec) = end => return Some((r, ec)));
    }
    Some((pr, fb.min(mc)))
}
