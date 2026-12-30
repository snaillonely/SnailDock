use crate::grid::ScreenGrid;
use crate::types::{char_w, str_cols, DetectedLink, TermCell};

impl ScreenGrid {
    fwd! {
        fn softwrap_span(&self, target: usize, lim: usize) -> (usize, usize) => {
            let (mut s, mut e, last) = (target, target, self.total_buffer_lines().saturating_sub(1));
            let w = |i| self.row_by_buffer_index(i).is_some_and(|r| r.wrapped);
            while s > 0 && target - s < lim && w(s - 1) { s -= 1; }
            while e < last && e - target < lim && w(e) { e += 1; }
            (s, e)
        };
        pub(crate) fn line_abs_range_at_vis_row(&self, vr: usize) -> Option<((usize, usize), (usize, usize))> => {
            ret!(vr >= self.rows => None);
            let (s, e) = self.softwrap_span(self.abs_line_to_buf_idx(self.first_visible_abs_line() + vr), usize::MAX);
            let b = self.base_evicted();
            Some(((b + s, 0), (b + e, self.cols.saturating_sub(1))))
        };
        pub(crate) fn select_all_abs_range(&self) -> Option<((usize, usize), (usize, usize))> => {
            let t = self.total_buffer_lines();
            ret!(t == 0 || self.cols == 0 => None);
            let b = self.base_evicted();
            Some(((b, 0), (b + t - 1, self.cols - 1)))
        };
        pub(crate) fn word_abs_range_at_vis_cell(&self, vr: usize, col: usize) -> Option<((usize, usize), (usize, usize))> => {
            ret!(vr >= self.rows => None);
            let (abs, row) = (self.first_visible_abs_line() + vr, &self.visible_row(vr).cells);
            let items: Vec<_> = row.iter().enumerate().filter(|(_, c)| !c.wide_continuation()).map(|(i, c)| (c.ch, i, i + char_w(c.ch) - 1)).collect();
            let idx = items.iter().position(|&(_, cs, ce)| col >= cs && col <= ce)?;
            ret!(items[idx].0 == ' ' => Some(((abs, items[idx].1), (abs, items[idx].2))));
            let is_w = |c: char| c.is_alphanumeric() || "_-./:~@#".contains(c);
            let (tw, mut s, mut e) = (is_w(items[idx].0), idx, idx);
            while s > 0 && items[s - 1].0 != ' ' && is_w(items[s - 1].0) == tw { s -= 1; }
            while e + 1 < items.len() && items[e + 1].0 != ' ' && is_w(items[e + 1].0) == tw { e += 1; }
            Some(((abs, items[s].1), (abs, items[e].2)))
        };
    }

    pub(crate) fn extract_text_abs_range(&self, a: (usize, usize), b: (usize, usize)) -> String {
        ret!(self.rows == 0 || self.cols == 0 => String::new());
        let ((a0, c0), (a1, c1)) = if a <= b { (a, b) } else { (b, a) };
        let (b0, b1, mut out) = (
            self.abs_line_to_buf_idx(a0),
            self.abs_line_to_buf_idx(a1),
            String::new(),
        );
        for bi in b0..=b1 {
            let Some(row) = self.row_by_buffer_index(bi) else {
                break;
            };
            let last = row.cells.len().saturating_sub(1);
            let sc = if bi == b0 { c0.min(row.cells.len()) } else { 0 };
            let ec = if bi == b1 { c1.min(last) } else { last };
            let mut line = String::new();
            for c in sc..=ec.min(last) {
                stop!(sc > ec || c >= row.cells.len());
                let cell = &row.cells[c];
                if !cell.wide_continuation() {
                    line.push(cell.ch);
                } else if c == sc && c > 0 && !row.cells[c - 1].wide_continuation() {
                    line.push(row.cells[c - 1].ch);
                }
            }
            if bi < b1 && row.wrapped {
                out.push_str(&line);
            } else {
                out.push_str(line.trim_end());
                when!(bi < b1 => out.push('\n'));
            }
        }
        out
    }

    pub(crate) fn extract_tui_inverse_selection(&self) -> Option<String> {
        ret!(self.meta.mouse_tracking == 0 || self.rows == 0 || self.cols == 0 => None);
        let mut inv_rows: Vec<(usize, bool, String, usize)> = Vec::new();
        let (mut total_glyphs, mut non_space_glyphs) = (0usize, 0usize);
        for vr in 0..self.rows {
            let row = self.visible_row(vr);
            let mut inv_cols = 0usize;
            let mut line = String::new();
            for (c, cell) in row.cells.iter().enumerate() {
                if !cell.inverse() {
                    continue;
                }
                inv_cols += 1;
                if !cell.wide_continuation() {
                    total_glyphs += 1;
                    when!(cell.ch != ' ' => non_space_glyphs += 1);
                    line.push(cell.ch);
                } else if line.is_empty() && c > 0 && !row.cells[c - 1].wide_continuation() {
                    total_glyphs += 1;
                    when!(row.cells[c - 1].ch != ' ' => non_space_glyphs += 1);
                    line.push(row.cells[c - 1].ch);
                }
            }
            if inv_cols > 0 {
                inv_rows.push((vr, row.wrapped, line, inv_cols));
            }
        }
        ret!(inv_rows.is_empty() || (total_glyphs <= 1 && non_space_glyphs == 0) => None);
        if inv_rows.len() == 1 {
            let (vr, _, _, inv_cols) = inv_rows[0];
            let edge_bar = vr == 0 || vr >= self.rows.saturating_sub(2);
            ret!(edge_bar && inv_cols >= self.cols => None);
        }
        let mut out = String::new();
        for (idx, (vr, wrapped, line, _)) in inv_rows.iter().enumerate() {
            if idx > 0 {
                let prev_vr = inv_rows[idx - 1].0;
                if *vr > prev_vr + 1 {
                    for mid in (prev_vr + 1)..*vr {
                        if crate::types::row_is_blank(&self.visible_row(mid).cells) {
                            out.push('\n');
                        }
                    }
                }
            }
            let next_contiguous = inv_rows.get(idx + 1).is_some_and(|n| n.0 == vr + 1);
            if *wrapped && next_contiguous {
                out.push_str(line);
            } else {
                out.push_str(line.trim_end());
                when!(idx + 1 < inv_rows.len() => out.push('\n'));
            }
        }
        (!out.is_empty()).then_some(out)
    }

    pub(crate) fn extract_link_at_grid_cell(&self, row: usize, col: usize) -> Option<String> {
        ret!(row >= self.rows => None);
        let tbuf = self.abs_line_to_buf_idx(self.first_visible_abs_line() + row);
        if let Some(r) = self
            .row_by_buffer_index(tbuf)
            .filter(|r| col < r.cells.len())
        {
            let anc = col - usize::from(r.cells[col].wide_continuation() && col > 0);
            let lid = r.cells[anc].hyperlink_id;
            if let Some(uri) = self.resolve_hyperlink(lid) {
                if uri.starts_with("file://") && !uri_has_line_suffix(uri) {
                    let (mut s, mut e) = (anc, anc + 1);
                    while s > 0 && r.cells[s - 1].hyperlink_id == lid {
                        s -= 1;
                    }
                    while e < r.cells.len() && r.cells[e].hyperlink_id == lid {
                        e += 1;
                    }
                    let lbl: String = r.cells[s..e]
                        .iter()
                        .filter(|c| !c.wide_continuation())
                        .map(|c| c.ch)
                        .collect();
                    if let Some((ls, le)) = extract_trailing_line_range(lbl.trim()) {
                        return Some(if le > ls {
                            format!("{uri}#L{ls}-L{le}")
                        } else {
                            format!("{uri}#L{ls}")
                        });
                    }
                }
                return Some(uri.into());
            }
        }
        let (sb, eb) = self.softwrap_span(tbuf, 6);
        let mut items = Vec::with_capacity((eb - sb + 1) * self.cols);
        for bi in sb..=eb {
            let Some(r) = self.row_by_buffer_index(bi) else {
                continue;
            };
            let end = if r.wrapped {
                r.cells.len()
            } else {
                r.cells
                    .iter()
                    .rposition(|c| c.ch != ' ' || c.wide_continuation())
                    .map_or(0, |p| p + 1)
            };
            for (ci, c) in r.cells[..end].iter().enumerate() {
                when!(!c.wide_continuation() => items.push((c.ch, bi, ci, ci + char_w(c.ch) - 1)));
            }
        }
        let ti = items
            .iter()
            .position(|&(_, b, cs, ce)| b == tbuf && col >= cs && col <= ce)?;
        let delim = |i: usize| {
            !(items[i].0 == ' ' && i > 0 && items[i - 1].0 == '\\') && is_link_delim(items[i].0)
        };
        ret!(delim(ti) => None);
        let (mut s, mut e) = (ti, ti + 1);
        while s > 0 && !delim(s - 1) {
            s -= 1;
        }
        while e < items.len() && !delim(e) {
            e += 1;
        }
        let tok: String = items[s..e].iter().map(|x| x.0).collect();
        let trimmed = tok.trim_end_matches(['.', ':', ',']);
        (trimmed.len() >= 3).then(|| trimmed.into())
    }
}

pub const LOCAL_PATH_PREFIXES: &[&str] = &[
    "/Applications/",
    "/Users/",
    "/System/",
    "/Library/",
    "/Volumes/",
    "/opt/",
    "/usr/",
    "/etc/",
    "/var/",
    "/private/",
    "/tmp/",
    "~/",
    "./",
    "../",
];
const SCHEMES: &[&str] = &["https://", "http://", "file://", "mailto:"];
const LINK_DELIMS: &str = "\"'<>()[]{}`,;（）【】《》「」『』，。；：、“”‘’！？";

fwd! { fn
    fn uri_has_line_suffix(u: &str) -> bool => u.contains("#L") || extract_trailing_line_range(u.strip_prefix("file://").unwrap_or(u)).is_some();
    fn extract_trailing_line_range(t: &str) -> Option<(usize, usize)> => split_trailing_line_range(t.trim().trim_end_matches(['.', ',', ';', ')', ']'])).1;
    #[inline] fn is_link_delim(c: char) -> bool => c.is_whitespace() || LINK_DELIMS.contains(c);
    pub(crate) fn collect_row_osc8_ranges(cells: &[TermCell]) -> Vec<(usize, usize)> => {
        let (mut out, mut c) = (Vec::new(), 0);
        while c < cells.len() {
            let id = cells[c].hyperlink_id;
            if id != 0 && !cells[c].wide_continuation() {
                let s = c;
                c += 1;
                while c < cells.len() && (cells[c].hyperlink_id == id || cells[c].wide_continuation()) { c += 1; }
                out.push((s, c - 1));
            } else { c += 1; }
        }
        out
    };
    pub fn split_trailing_line_range(raw: &str) -> (&str, Option<(usize, usize)>) => {
        let pnum = |s: &str, l: bool| {
            let s = if l { s.trim_start_matches('L').split(|c: char| !c.is_ascii_digit()).next().unwrap_or("") } else { s };
            s.parse::<usize>().ok().filter(|&n| n > 0)
        };
        let prng = |s: &str, l: bool| {
            let mut p = s.split('-');
            let st = p.next().and_then(|x| pnum(x, l))?;
            Some((st, p.next().and_then(|x| pnum(x, l)).unwrap_or(st).max(st)))
        };
        when!(let Some((p, r)) = raw.split_once("#L") => return (p, prng(r, true)));
        let Some((before, after)) = raw.rsplit_once(':').filter(|(_, a)| !a.is_empty()) else { return (raw, None) };
        if after.bytes().all(|b| b.is_ascii_digit()) {
            let digs = |p: &str| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit());
            if let Some((bp, prev)) = before.rsplit_once(':').filter(|(_, p)| digs(p)) {
                when!(let Some(ln) = pnum(prev, false) => return (bp, Some((ln, ln))));
            }
            when!(let Some(ln) = pnum(after, false) => return (before, Some((ln, ln))));
        } else if after.bytes().all(|b| b.is_ascii_digit() || b == b'-') {
            when!(let Some(rng) = prng(after, false) => return (before, Some(rng)));
        }
        (raw, None)
    };
}

pub fn detect_links_in_plain_line(plain: &str) -> Vec<DetectedLink> {
    const EXTS: &[&str] = &[
        "rs", "toml", "json", "md", "ts", "tsx", "js", "jsx", "py", "go", "sh", "zsh", "yml",
        "yaml", "html", "css", "sql", "swift", "c", "cc", "cpp", "h", "hpp", "java", "kt", "rb",
        "png", "jpg", "jpeg", "gif", "webp", "heic", "svg", "ico", "icns", "pdf", "lock", "txt",
        "log", "app", "pkg", "dmg", "zip", "gz", "tar", "mp4", "mov", "mp3", "wav", "doc", "docx",
        "xls", "xlsx", "ppt", "pptx", "csv", "xml", "plist", "conf", "cfg", "ini", "env", "zshrc",
        "zprofile", "bashrc",
    ];
    let mut links = Vec::new();
    let flush = |tok: &str, mut sc: usize, mut w: usize, out: &mut Vec<DetectedLink>| {
        ret!(tok.is_empty());
        let mut s = tok;
        if let Some(pos) = SCHEMES
            .iter()
            .find_map(|sch| s.find(sch))
            .filter(|&p| p > 0)
        {
            let pc = str_cols(&s[..pos]);
            (sc, w, s) = (sc + pc, w.saturating_sub(pc), &s[pos..]);
        }
        let t = s.trim_end_matches(['.', ':', ',']);
        w = w.saturating_sub(str_cols(&s[t.len()..]));
        ret!(t.len() < 4 || w == 0);
        let is_url = SCHEMES.iter().any(|sch| t.starts_with(sch))
            || (t.starts_with("www.") && t[4..].contains('.'));
        let is_path = !is_url && {
            let c1 = t
                .strip_prefix('@')
                .unwrap_or(t)
                .split("#L")
                .next()
                .unwrap_or(t);
            let core = c1.split(':').next().unwrap_or(c1);
            match core.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()) {
                Some(ref ext) if EXTS.contains(&ext.as_str()) => {
                    core.contains('/') || core.len() >= 5
                }
                _ => LOCAL_PATH_PREFIXES.iter().any(|p| core.starts_with(p)) && core.len() >= 5,
            }
        };
        when!(is_url || is_path => out.push(DetectedLink { start_col: sc, end_col: sc + w - 1, target: t.into() }));
    };
    let (mut col, mut sb, mut tsc, mut tw) = (0, 0, 0, 0);
    for (byte, ch) in plain.char_indices() {
        let w = char_w(ch);
        if is_link_delim(ch) {
            flush(&plain[sb..byte], tsc, tw, &mut links);
            (sb, tw) = (byte + ch.len_utf8(), 0);
        } else {
            when!(tw == 0 => tsc = col);
            tw += w;
        }
        col += w;
    }
    flush(&plain[sb..], tsc, tw, &mut links);
    links
}

pub fn detect_visible_links_with_softwrap(
    plain_lines: &[String],
    row_soft_wrapped: &[bool],
    cols: usize,
) -> Vec<Vec<(usize, usize)>> {
    let (n, mut per_row, mut i) = (plain_lines.len(), vec![Vec::new(); plain_lines.len()], 0);
    while i < n {
        let gs = i;
        while i + 1 < n && row_soft_wrapped.get(i).copied().unwrap_or(false) {
            i += 1;
        }
        if gs == i {
            let det = detect_links_in_plain_line(&plain_lines[i]);
            per_row[i].extend(det.into_iter().map(|d| (d.start_col, d.end_col)));
        } else {
            let (mut stitched, mut offs, mut acc) = (String::new(), Vec::new(), 0);
            for (r, s) in plain_lines[..=i].iter().enumerate().skip(gs) {
                let mut rw = str_cols(s);
                stitched.push_str(s);
                if r < i && rw < cols {
                    stitched.extend(std::iter::repeat_n(' ', cols - rw));
                    rw = cols;
                }
                offs.push((r, acc, rw));
                acc += rw;
            }
            for dl in detect_links_in_plain_line(&stitched) {
                for &(r, rs, rw) in &offs {
                    when!(rw > 0 && dl.start_col < rs + rw && dl.end_col >= rs => per_row[r].push((dl.start_col.saturating_sub(rs), dl.end_col.min(rs + rw - 1) - rs)));
                }
            }
        }
        i += 1;
    }
    per_row
}
