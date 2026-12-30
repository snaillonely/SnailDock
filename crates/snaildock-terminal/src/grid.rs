use std::collections::VecDeque;
use std::ops::{Deref, DerefMut, Range};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

use crate::links::{collect_row_osc8_ranges, detect_visible_links_with_softwrap};
use crate::mux_protocol::{
    encode_binary_attached_payload, BinaryAttachedPayload, GridCheckpoint, GridMeta, GridRow,
    MuxTerminalModes, ParseStateSnapshot, SavedCursorSnapshot,
};
use crate::types::{
    cell_is_blank, char_display_width, pack_dims, row_is_blank, row_to_spans, spawn_named,
    PromptMark, TermCell, TermColor, TerminalColorPalette, TerminalSnapshot, CELL_FLAG_BOLD,
    CELL_FLAG_DIM, CELL_FLAG_INVERSE, CELL_FLAG_ITALIC, CELL_FLAG_UNDERLINE,
};

pub(crate) const MAX_SCROLLBACK: usize = 5000;
const RESIZE_BLANK_HOLD_MS: u64 = 150;

pub_struct! {
    pub(crate) struct TermShared {
        grid: Mutex<ScreenGrid>, dims: AtomicU32, version: AtomicU64, sync_active: AtomicBool,
        exited: Arc<AtomicBool>, exit_code: AtomicI32, wake_tx: Mutex<Option<async_channel::Sender<()>>>,
    }
    #[derive(Default)]
    pub(crate) struct ScreenGrid {
        meta: GridMeta, cells: Vec<GridRow>, scrollback: VecDeque<GridRow>,
        alt_cells: Option<Vec<GridRow>>, inline_images: Vec<(usize, PathBuf)>,
        hyperlinks: VecDeque<(u16, String)>, prompt_marks: VecDeque<PromptMark>, osc_buf: Vec<u8>,
        scroll_offset: usize, sync_output_since: Option<Instant>,
        cached_sync_snapshot: Option<Arc<TerminalSnapshot>>, cached_sync_snapshot_gen: u64,
        resize_hold_until: Option<Instant>, resize_hold_snapshot: Option<Arc<TerminalSnapshot>>,
        resize_blank_seen: bool,
        grid_mutation_gen: u64, snapshot_cache_key: Option<(u64, usize, usize, usize)>,
        headless: bool, pending_replies: Vec<u8>, pending_osc1337_images: Vec<(usize, Vec<u8>)>,
        pending_osc52_clipboard: Option<String>,
    }
}

impl TermShared {
    fwd! { fn
        pub(crate) fn new(grid: ScreenGrid, waker: Option<async_channel::Sender<()>>) -> Arc<Self> => {
            let dims = pack_dims(grid.rows, grid.cols);
            Arc::new(Self {
                grid: Mutex::new(grid), dims: AtomicU32::new(dims), version: AtomicU64::new(1),
                sync_active: AtomicBool::new(false), exited: Arc::new(AtomicBool::new(false)),
                exit_code: AtomicI32::new(0), wake_tx: Mutex::new(waker),
            })
        };
    }
    fwd! {
        pub(crate) fn wake(&self) => when!(let Some(ref tx) = *self.wake_tx.lock() => { let _ = tx.try_send(()); });
        pub(crate) fn bump_and_wake(&self) => { self.version.fetch_add(1, Ordering::Relaxed); self.wake(); };
        pub(crate) fn finish_exit(&self, code: i32) => { self.exit_code.store(code, Ordering::Release); self.sync_active.store(false, Ordering::Relaxed); self.exited.store(true, Ordering::Release); self.bump_and_wake(); };
    }
    pub(crate) fn apply_chunk_post(
        self: &Arc<Self>,
        buffering: bool,
        imgs: Vec<(usize, Vec<u8>)>,
        osc52_ready: bool,
    ) {
        when!(!imgs.is_empty() => ScreenGrid::spawn_async_osc1337_commit(self, imgs));
        self.sync_active.store(buffering, Ordering::Relaxed);
        when!(!buffering || osc52_ready => self.bump_and_wake());
    }
}

impl Deref for ScreenGrid {
    type Target = GridMeta;
    fwd! { #[inline] fn deref(&self) -> &Self::Target => &self.meta; }
}
impl DerefMut for ScreenGrid {
    fwd! { mut #[inline] fn deref_mut(&mut self) -> &mut Self::Target => &mut self.meta; }
}

fwd! { fn
    fn non_blank_end(rows: &[GridRow]) -> usize => rows.iter().rposition(|r| !row_is_blank(&r.cells)).map_or(0, |i| i + 1);
    #[inline] fn trimmed_ansi_row_len(row: &[TermCell]) -> usize => row.iter().rposition(|c| !cell_is_blank(c)).map_or(0, |i| i + 1);
    fn decode_osc1337_batch(p: Vec<(usize, Vec<u8>)>) -> Vec<(usize, PathBuf)> => p.into_iter().filter_map(|(ln, b)| crate::parser::decode_osc1337_image_to_temp_atomic(&b).map(|f| (ln, f))).collect();
    #[inline] fn push_u8_dec(out: &mut Vec<u8>, n: u8) => { when!(n >= 100 => out.push(b'0' + n / 100)); when!(n >= 10 => out.push(b'0' + (n / 10) % 10)); out.push(b'0' + n % 10); };
    #[inline] fn push_sgr_color(out: &mut Vec<u8>, color: TermColor, fg: bool) => {
        let (base, bright, ext): (u8, u8, &[u8]) = if fg { (30, 90, b";38;") } else { (40, 100, b";48;") };
        match color {
            TermColor::DefaultFg | TermColor::DefaultBg => {}
            TermColor::Ansi(n) if n < 16 => { out.push(b';'); push_u8_dec(out, if n < 8 { base + n } else { bright + n - 8 }); }
            TermColor::Ansi(n) => { out.extend_from_slice(ext); out.extend_from_slice(b"5;"); push_u8_dec(out, n); }
            TermColor::Rgb(r, g, b) => {
                out.extend_from_slice(ext); out.extend_from_slice(b"2;");
                for (i, v) in [r, g, b].into_iter().enumerate() { when!(i > 0 => out.push(b';')); push_u8_dec(out, v); }
            }
        }
    };
    fn encode_row_ansi_trimmed(row: &[TermCell], out: &mut Vec<u8>) => {
        ret!(row.is_empty());
        const FLAGS: &[(u8, &[u8])] = &[(CELL_FLAG_BOLD, b";1"), (CELL_FLAG_DIM, b";2"), (CELL_FLAG_ITALIC, b";3"), (CELL_FLAG_UNDERLINE, b";4"), (CELL_FLAG_INVERSE, b";7")];
        let (mut cfg, mut cbg, mut cst, mut any) = (TermColor::DefaultFg, TermColor::DefaultBg, 0u8, false);
        for c in row {
            skip!(c.wide_continuation());
            let st = c.style_flags();
            if st != cst || c.fg != cfg || c.bg != cbg {
                out.extend_from_slice(b"\x1b[0");
                for &(m, code) in FLAGS { when!((st & m) != 0 => out.extend_from_slice(code)); }
                push_sgr_color(out, c.fg, true); push_sgr_color(out, c.bg, false); out.push(b'm');
                (cfg, cbg, cst) = (c.fg, c.bg, st);
                any = st != 0 || cfg != TermColor::DefaultFg || cbg != TermColor::DefaultBg;
            }
            let mut buf = [0u8; 4];
            out.extend_from_slice(c.ch.encode_utf8(&mut buf).as_bytes());
        }
        when!(any => out.extend_from_slice(b"\x1b[0m"));
    };
}

impl ScreenGrid {
    fwd! { fn
        pub(crate) fn new(rows: usize, cols: usize, cwd: &str) -> Self => {
            let (rows, cols) = (rows.max(4), cols.max(16));
            let meta = GridMeta { rows, cols, scroll_bottom: rows - 1, cwd: cwd.into(), ..GridMeta::default() };
            Self { meta, cells: vec![GridRow::blank(cols); rows], scrollback: VecDeque::with_capacity(512), grid_mutation_gen: 1, ..Default::default() }
        };
        pub(crate) fn spawn_async_osc1337_commit(shared: &Arc<TermShared>, pending: Vec<(usize, Vec<u8>)>) => {
            ret!(pending.is_empty());
            let sh = shared.clone();
            let _ = spawn_named("term-osc1337-io", move || {
                let decoded = decode_osc1337_batch(pending);
                ret!(decoded.is_empty());
                let buf = { let mut g = sh.grid.lock(); g.commit_decoded_osc1337_images(decoded); g.is_frame_buffering() };
                when!(!buf => sh.bump_and_wake());
            });
        };
        pub(crate) fn from_checkpoint(cp: GridCheckpoint) -> Self => {
            let (rows, cols) = (cp.meta.rows.max(4), cp.meta.cols.max(16));
            let norm = |mut v: Vec<GridRow>| { v.resize_with(rows, || GridRow::blank(cols)); v.iter_mut().for_each(|r| r.cells.resize(cols, TermCell::default())); v };
            let (cells, alt_cells, mut sb) = (norm(cp.cells), cp.alt_cells.map(norm), cp.scrollback);
            sb.iter_mut().filter(|r| r.cells.len() < cols).for_each(|r| r.cells.resize(cols, TermCell::default()));
            let (mr, mc, mut m) = (rows - 1, cols - 1, cp.meta);
            (m.rows, m.cols, m.cursor_row, m.cursor_col) = (rows, cols, m.cursor_row.min(mr), m.cursor_col.min(mc));
            (m.scroll_top, m.scroll_bottom, m.next_hyperlink_id) = (m.scroll_top.min(mr), m.scroll_bottom.min(mr), m.next_hyperlink_id.max(1));
            m.last_visible_cursor = (m.last_visible_cursor.0.min(mr), m.last_visible_cursor.1.min(mc));
            let hyperlinks = cp.hyperlinks.into_iter().filter(|(id, _)| *id > 0).collect();
            Self { meta: m, cells, scrollback: VecDeque::from(sb), alt_cells, hyperlinks, prompt_marks: VecDeque::from(cp.prompt_marks), osc_buf: cp.osc_raw, grid_mutation_gen: 1, ..Default::default() }
        };
    }
    fwd! {
        #[inline] pub(crate) fn base_evicted(&self) -> usize => if self.meta.in_alt_screen { 0 } else { self.meta.evicted_lines };
        pub(crate) fn blank_cell(&self) -> TermCell => TermCell { bg: self.meta.cur_attr.bg, ..TermCell::default() };
        fn is_screen_text_blank(&self) -> bool => self.cells.iter().all(|r| r.cells.iter().all(|c| (c.ch == ' ' || c.wide_continuation()) && !c.inverse()));
        pub(crate) fn total_buffer_lines(&self) -> usize => if self.meta.in_alt_screen { self.meta.rows } else { self.scrollback.len() + self.meta.rows };
        pub(crate) fn first_visible_abs_line(&self) -> usize => if self.meta.in_alt_screen { 0 } else { let sb = self.scrollback.len(); self.meta.evicted_lines + (sb - self.scroll_offset.min(sb)) };
        pub(crate) fn current_saved_cursor(&self) -> SavedCursorSnapshot => SavedCursorSnapshot { row: self.meta.cursor_row, col: self.meta.cursor_col, attr: self.meta.cur_attr, pending_wrap: self.meta.pending_wrap, origin_mode: self.meta.origin_mode, auto_wrap: self.meta.auto_wrap };
        pub(crate) fn resolve_hyperlink(&self, id: u16) -> Option<&str> => (id != 0).then(|| self.hyperlinks.binary_search_by_key(&id, |(k, _)| *k).ok()).flatten().map(|i| self.hyperlinks[i].1.as_str());
        pub(crate) fn row_by_buffer_index(&self, bi: usize) -> Option<&GridRow> => if self.meta.in_alt_screen { self.cells.get(bi) } else { let sb = self.scrollback.len(); if bi < sb { self.scrollback.get(bi) } else { self.cells.get(bi - sb) } };
        pub(crate) fn abs_line_to_buf_idx(&self, abs: usize) -> usize => if self.meta.in_alt_screen { abs.min(self.meta.rows.saturating_sub(1)) } else { abs.saturating_sub(self.meta.evicted_lines).min(self.total_buffer_lines().saturating_sub(1)) };
        pub(crate) fn visible_row(&self, vr: usize) -> &GridRow => {
            let (sb, off) = (self.scrollback.len(), self.scroll_offset.min(self.scrollback.len()));
            if off > 0 && !self.meta.in_alt_screen {
                let i = (sb - off) + vr;
                if i < sb { &self.scrollback[i] } else { &self.cells[(i - sb).min(self.meta.rows - 1)] }
            } else { &self.cells[vr.min(self.meta.rows - 1)] }
        };
        #[allow(clippy::too_many_arguments)]
        pub(crate) fn encode_binary_attached_frame(
            &self, req_id: Option<u64>, sid: &str, pid: i32, exited: bool, exit_code: i32,
            gen: u64, seq: u64, owner: bool, max_sb: usize
        ) -> std::io::Result<Vec<u8>> => {
            let body = BinaryAttachedPayload {
                session_id: sid.into(), child_pid: pid, exited, exit_code, generation: gen,
                seq, owner_claimed: owner, checkpoint: self.to_checkpoint(max_sb),
            };
            encode_binary_attached_payload(req_id, &body)
        };
        pub(crate) fn to_checkpoint(&self, max_sb: usize) -> GridCheckpoint => {
            let skip = self.scrollback.len().saturating_sub(max_sb);
            let mut meta = self.meta.clone();
            meta.evicted_lines = self.meta.evicted_lines.saturating_add(skip);
            let trim = |v: &[GridRow]| v.iter().map(GridRow::trimmed).collect();
            GridCheckpoint {
                meta, cells: trim(&self.cells),
                scrollback: self.scrollback.iter().skip(skip).map(GridRow::trimmed).collect(),
                scrollback_truncated: skip > 0, alt_cells: self.alt_cells.as_deref().map(trim),
                hyperlinks: self.hyperlinks.iter().cloned().collect(),
                prompt_marks: self.prompt_marks.iter().copied().collect(), osc_raw: self.osc_buf.clone(),
            }
        };
        pub(crate) fn snapshot_history_flat(&self, max_lines: usize) -> FlatHistoryRows => {
            let rows = self.history_rows(max_lines);
            ret!(rows.is_empty() => FlatHistoryRows::default());
            let lens: Vec<usize> = rows.iter().map(|r| trimmed_ansi_row_len(r)).collect();
            let (mut cells, mut row_ends) = (Vec::with_capacity(lens.iter().sum()), Vec::with_capacity(rows.len()));
            for (r, &n) in rows.iter().zip(&lens) { cells.extend_from_slice(&r[..n]); row_ends.push(cells.len()); }
            FlatHistoryRows { cells, row_ends }
        };
        pub(crate) fn history_rows(&self, max_lines: usize) -> Vec<&[TermCell]> => {
            let mut rows: Vec<&[TermCell]> = self.scrollback.iter().map(|r| r.cells.as_slice()).collect();
            if self.meta.in_alt_screen { when!(let Some(ref sv) = self.alt_cells => rows.extend(sv[..non_blank_end(sv)].iter().map(|r| r.cells.as_slice()))); }
            rows.extend(self.cells[..non_blank_end(&self.cells)].iter().map(|r| r.cells.as_slice()));
            let s = rows.iter().position(|r| !row_is_blank(r)).unwrap_or(rows.len());
            let e = rows.iter().rposition(|r| !row_is_blank(r)).map_or(0, |i| i + 1);
            ret!(s >= e => Vec::new());
            rows.truncate(e);
            rows.drain(..s + (e - s).saturating_sub(max_lines.max(1)));
            rows
        };
        pub(crate) fn has_pending_osc52_clipboard(&self) -> bool => self.pending_osc52_clipboard.is_some();
        pub(crate) fn build_live_snapshot(&self) -> TerminalSnapshot => {
            let (sb, first_abs, rows, cols) = (self.scrollback.len(), self.first_visible_abs_line(), self.meta.rows, self.meta.cols);
            let (off, last_abs) = (self.scroll_offset.min(sb), first_abs + rows);
            let (mut vis, mut plain, mut wrap) = (Vec::with_capacity(rows), Vec::with_capacity(rows), Vec::with_capacity(rows));
            for vr in 0..rows { let row = self.visible_row(vr); let (sp, pl) = row_to_spans(&row.cells); vis.push(sp); plain.push(pl); wrap.push(row.wrapped); }
            let imgs = self.inline_images.iter().filter(|(ln, _)| *ln >= first_abs && *ln < last_abs).map(|(ln, p)| (*ln - first_abs, p.clone())).collect();
            let (mr, mc) = (rows.saturating_sub(1), cols.saturating_sub(1));
            let (cr, cc) = (self.meta.cursor_row.min(mr), self.meta.cursor_col.min(mc));
            let (ir, ic, synth) = if self.meta.cursor_visible { (cr, cc, false) }
                else if let Some((sr, sc, s)) = self.detect_live_software_cursor() { (sr.min(mr), sc.min(mc), s) }
                else { (self.meta.last_visible_cursor.0.min(mr), self.meta.last_visible_cursor.1.min(mc), false) };
            let mut links = detect_visible_links_with_softwrap(&plain, &wrap, cols.max(1));
            for (i, rl) in links.iter_mut().enumerate() { rl.extend(collect_row_osc8_ranges(&self.visible_row(i).cells)); }
            TerminalSnapshot {
                rows, cols, cursor_row: cr, cursor_col: cc, cursor_visible: self.meta.cursor_visible && off == 0,
                synthetic_composer_cursor: synth && off == 0, ime_cursor_row: ir, ime_cursor_col: ic,
                in_alt_screen: self.meta.in_alt_screen, scroll_offset: off, scrollback_len: sb, first_visible_abs_line: first_abs,
                cwd: self.meta.cwd.clone(), visible_lines: vis, plain_lines: plain, inline_images: imgs,
                visible_link_ranges: Arc::new(links), pinned_composer: self.build_pinned_bottom_composer(off),
            }
        };
    }
    fwd! { mut
        pub(crate) fn take_pending_osc1337_images(&mut self) -> Vec<(usize, Vec<u8>)> => std::mem::take(&mut self.pending_osc1337_images);
        pub(crate) fn take_pending_osc52_clipboard(&mut self) -> Option<String> => self.pending_osc52_clipboard.take();
        pub(crate) fn take_pending_replies(&mut self) -> Vec<u8> => std::mem::take(&mut self.pending_replies);
        pub(crate) fn save_cursor(&mut self) => self.meta.saved_cursor = self.current_saved_cursor();
        pub(crate) fn restore_cursor(&mut self) => { let (sc, m) = (self.meta.saved_cursor, &mut self.meta); (m.cursor_row, m.cursor_col, m.cur_attr, m.origin_mode, m.auto_wrap) = (sc.row.min(m.rows.saturating_sub(1)), sc.col.min(m.cols.saturating_sub(1)), sc.attr, sc.origin_mode, sc.auto_wrap); m.pending_wrap = sc.pending_wrap && m.cursor_col + 1 == m.cols; };
        pub(crate) fn scroll_up_region(&mut self, count: usize) => self.scroll_region(true, count);
        pub(crate) fn scroll_down_region(&mut self, count: usize) => self.scroll_region(false, count);
        pub(crate) fn record_visible_cursor(&mut self) => when!(self.meta.cursor_visible => self.meta.last_visible_cursor = (self.meta.cursor_row.min(self.meta.rows.saturating_sub(1)), self.meta.cursor_col.min(self.meta.cols.saturating_sub(1))));
        pub(crate) fn fill_rows(&mut self, range: Range<usize>, blank: TermCell) => for r in &mut self.cells[range] { r.cells.fill(blank); r.wrapped = false; };
        pub(crate) fn flush_pending_osc1337_images_inline(&mut self) => { let p = self.take_pending_osc1337_images(); when!(!p.is_empty() => self.commit_decoded_osc1337_images(decode_osc1337_batch(p))); };
        pub(crate) fn queue_reply(&mut self, b: &[u8]) => when!(self.pending_replies.len().saturating_add(b.len()) <= 16 * 1024 => self.pending_replies.extend_from_slice(b));
        pub(crate) fn end_sync_output(&mut self) => { let ws = self.sync_output_since.take().is_some(); self.snapshot_cache_key = None; when!(ws => self.grid_mutation_gen = self.grid_mutation_gen.wrapping_add(1)); self.record_visible_cursor(); };
        pub(crate) fn is_sync_buffering(&mut self) -> bool => { if let Some(s) = self.sync_output_since { ret!(s.elapsed().as_millis() < 200 => true); self.end_sync_output(); } false };
        pub(crate) fn clear_resize_hold(&mut self) => { (self.resize_hold_until, self.resize_hold_snapshot, self.resize_blank_seen) = (None, None, false); };
        pub(crate) fn arm_resize_hold(&mut self) => {
            ret!(self.headless);
            let has_text = !self.is_screen_text_blank();
            if has_text {
                let snap = self.cached_sync_snapshot.as_ref().filter(|_| self.cached_sync_snapshot_gen == self.grid_mutation_gen).cloned().unwrap_or_else(|| Arc::new(self.build_live_snapshot()));
                self.resize_hold_snapshot = Some(snap);
            }
            when!(self.resize_hold_snapshot.is_some() => (self.resize_hold_until, self.resize_blank_seen) = (Some(Instant::now() + Duration::from_millis(RESIZE_BLANK_HOLD_MS)), !has_text));
        };
        pub(crate) fn is_resize_blank_hold_active(&mut self) -> bool => {
            let Some(until) = self.resize_hold_until else { return false };
            if Instant::now() >= until || self.resize_hold_snapshot.is_none() { self.clear_resize_hold(); return false; }
            ret!(self.scroll_offset > 0 => false);
            if self.is_screen_text_blank() { self.resize_blank_seen = true; return true; }
            when!(self.resize_blank_seen && self.sync_output_since.is_none() => self.clear_resize_hold());
            false
        };
        pub(crate) fn is_frame_buffering(&mut self) -> bool => self.is_sync_buffering() || self.is_resize_blank_hold_active();
        pub(crate) fn line_feed(&mut self) => if self.meta.cursor_row == self.meta.scroll_bottom { self.scroll_up_region(1); } else if self.meta.cursor_row + 1 < self.meta.rows { self.meta.cursor_row += 1; };
        pub(crate) fn shift_rows(&mut self, rm: usize, ins: usize, cnt: usize, blank: TermCell) => for _ in 0..cnt { let mut s = self.cells.remove(rm); s.cells.fill(blank); s.wrapped = false; self.cells.insert(ins, s); };
        fn push_scrollback(&mut self, row: GridRow) -> Option<GridRow> => { let rec = (self.scrollback.len() >= MAX_SCROLLBACK).then(|| { self.meta.evicted_lines += 1; self.scrollback.pop_front() }).flatten(); self.scrollback.push_back(row); rec };
        pub(crate) fn commit_decoded_osc1337_images(&mut self, decoded: Vec<(usize, PathBuf)>) => { ret!(decoded.is_empty()); for x in decoded { self.inline_images.push(x); when!(self.inline_images.len() > 64 => { self.inline_images.remove(0); }); } self.snapshot_cache_key = None; self.grid_mutation_gen = self.grid_mutation_gen.wrapping_add(1); };
        pub(crate) fn shared_snapshot(&mut self, version: Option<u64>) -> Arc<TerminalSnapshot> => {
            let key = version.map(|v| (v, self.scroll_offset.min(self.scrollback.len()), self.meta.rows, self.meta.cols));
            if self.is_sync_buffering() { when!(let Some(frame) = &self.cached_sync_snapshot => return frame.clone()); }
            if self.is_resize_blank_hold_active() { when!(let Some(frame) = &self.resize_hold_snapshot => return frame.clone()); }
            if key.is_some() && self.snapshot_cache_key == key { when!(let Some(frame) = &self.cached_sync_snapshot => return frame.clone()); }
            self.record_visible_cursor();
            let frame = Arc::new(self.build_live_snapshot());
            (self.cached_sync_snapshot, self.cached_sync_snapshot_gen, self.snapshot_cache_key) = (Some(frame.clone()), self.grid_mutation_gen, key);
            frame
        };
        pub(crate) fn reset_all(&mut self) => {
            let (rows, cols, palette, evicted_lines, cwd) = (self.meta.rows, self.meta.cols, self.meta.palette, self.meta.evicted_lines, std::mem::take(&mut self.meta.cwd));
            self.meta = GridMeta { rows, cols, scroll_bottom: rows.saturating_sub(1), palette, cwd, evicted_lines, ..GridMeta::default() };
            self.cells = vec![GridRow::blank(cols); rows];
            self.scrollback.clear();
            self.inline_images.clear();
            self.hyperlinks.clear();
            self.prompt_marks.clear();
            self.pending_osc1337_images.clear();
            self.pending_osc52_clipboard = None;
            (self.alt_cells, self.scroll_offset, self.sync_output_since, self.cached_sync_snapshot, self.snapshot_cache_key) = (None, 0, None, None, None);
            self.clear_resize_hold();
            self.grid_mutation_gen = self.grid_mutation_gen.wrapping_add(1);
            self.clear_and_shrink_osc_buf();
        };
        pub(crate) fn seed_history_ansi(&mut self, ansi: &[u8], div: Option<&str>, sb_only: bool) => {
            ret!(ansi.is_empty());
            self.feed_bytes(ansi, -1);
            (self.meta.cur_attr, self.meta.state) = (TermCell::default(), ParseStateSnapshot::Ground);
            when!(let Some(l) = div.filter(|s| !s.trim().is_empty()) => self.feed_bytes(format!("\x1b[0;2m{l}\x1b[0m\r\n").as_bytes(), -1));
            (self.meta.cur_attr, self.meta.state, self.meta.in_alt_screen, self.scroll_offset) = (TermCell::default(), ParseStateSnapshot::Ground, false, 0);
            if sb_only {
                (0..non_blank_end(&self.cells)).for_each(|i| { let r = self.cells[i].clone(); self.push_scrollback(r); });
                self.fill_rows(0..self.cells.len(), TermCell::default());
                (self.meta.cursor_row, self.meta.cursor_col, self.meta.pending_wrap, self.meta.last_visible_cursor) = (0, 0, false, (0, 0));
            } else { self.record_visible_cursor(); }
        };
        pub(crate) fn recover_after_parse_panic(&mut self) => {
            let (rows, cols) = (self.cells.len().max(1), self.cells.first().map_or(80, |r| r.cells.len()).max(1));
            self.cells.iter_mut().filter(|r| r.cells.len() != cols).for_each(|r| r.cells.resize(cols, TermCell::default()));
            let (mr, mc, m) = (rows - 1, cols - 1, &mut self.meta);
            (m.rows, m.cols, m.cursor_row, m.cursor_col) = (rows, cols, m.cursor_row.min(mr), m.cursor_col.min(mc));
            (m.scroll_top, m.scroll_bottom) = (m.scroll_top.min(mr), m.scroll_bottom.min(mr).max(m.scroll_top.min(mr)));
            (m.pending_wrap, m.state, m.csi_overflow, m.dcs_is_dcs, m.utf8_expected) = (false, ParseStateSnapshot::Ground, false, false, 0);
            m.csi_buf.clear();
            m.dcs_buf.clear();
            m.utf8_buf.clear();
            self.clear_and_shrink_osc_buf();
            self.pending_replies.clear();
            self.pending_osc1337_images.clear();
            self.pending_osc52_clipboard = None;
            self.end_sync_output();
            self.clear_resize_hold();
            self.grid_mutation_gen = self.grid_mutation_gen.wrapping_add(1);
        };
        pub(crate) fn begin_sync_output_with_lookahead(&mut self, closes_in_same: bool) => {
            ret!(self.sync_output_since.is_some());
            if !self.headless && !closes_in_same {
                if self.is_resize_blank_hold_active() {
                    when!(let Some(hold) = self.resize_hold_snapshot.clone() => (self.cached_sync_snapshot, self.cached_sync_snapshot_gen) = (Some(hold), self.grid_mutation_gen));
                } else if self.cached_sync_snapshot.is_none() || self.cached_sync_snapshot_gen != self.grid_mutation_gen {
                    (self.cached_sync_snapshot, self.cached_sync_snapshot_gen) = (Some(Arc::new(self.build_live_snapshot())), self.grid_mutation_gen);
                }
            } else if self.cached_sync_snapshot_gen != self.grid_mutation_gen { self.cached_sync_snapshot = None; }
            self.sync_output_since = Some(Instant::now());
        };
        pub(crate) fn clear_wide_overlap(&mut self, r: usize, c: usize) => {
            ret!(c >= self.meta.cols);
            let (blank, row) = (self.blank_cell(), &mut self.cells[r].cells);
            if row[c].wide_continuation() { row[c] = blank; when!(c > 0 => row[c - 1] = blank); }
            else if char_display_width(row[c].ch) == 2 && c + 1 < self.meta.cols && row[c + 1].wide_continuation() { row[c + 1] = blank; }
        };
        pub(crate) fn intern_hyperlink(&mut self, uri: &str) -> u16 => {
            when!(let Some(&(id, _)) = self.hyperlinks.iter().rev().take(64).find(|(_, u)| u == uri) => return id);
            if self.meta.next_hyperlink_id == u16::MAX {
                self.hyperlinks.clear();
                self.meta.next_hyperlink_id = 1;
                self.cells.iter_mut().chain(&mut self.scrollback).chain(self.alt_cells.iter_mut().flatten()).for_each(|r| r.cells.iter_mut().for_each(|c| c.hyperlink_id = 0));
            }
            let id = self.meta.next_hyperlink_id.max(1);
            self.meta.next_hyperlink_id = id.saturating_add(1);
            when!(self.hyperlinks.len() >= 4096 => { self.hyperlinks.pop_front(); });
            self.hyperlinks.push_back((id, uri.into()));
            id
        };
        #[cfg(test)] pub(crate) fn snapshot(&mut self) -> TerminalSnapshot => (*self.shared_snapshot(None)).clone();
    }

    pub(crate) fn resize(&mut self, new_rows: usize, new_cols: usize) {
        let (nr, nc) = (new_rows.max(4), new_cols.max(16));
        ret!((nr, nc) == (self.meta.rows, self.meta.cols));
        let (old_r, old_c, mut next) =
            (self.meta.rows, self.meta.cols, vec![GridRow::blank(nc); nr]);
        let copy = |dst: &mut GridRow, src: &GridRow, sc: usize| {
            let n = src.cells.len().min(nc);
            dst.cells[..n].copy_from_slice(&src.cells[..n]);
            let last = &mut dst.cells[nc - 1];
            when!(!last.wide_continuation() && char_display_width(last.ch) == 2 => *last = TermCell::default());
            dst.wrapped = src.wrapped && nc <= sc;
        };
        let (dst_off, src_skip, take, delta): (usize, usize, usize, isize) = if !self
            .meta
            .in_alt_screen
            && nr < old_r
        {
            let used = non_blank_end(&self.cells)
                .saturating_sub(1)
                .max(self.meta.cursor_row.min(old_r - 1));
            let sh = (used + 1).saturating_sub(nr).min(old_r - nr);
            for r in 0..sh {
                let row = self.cells[r].clone();
                self.push_scrollback(row);
            }
            when!(sh > 0 && self.scroll_offset > 0 => self.scroll_offset = (self.scroll_offset + sh).min(self.scrollback.len()));
            (0, sh, nr, -(sh as isize))
        } else if !self.meta.in_alt_screen && nr > old_r && !self.scrollback.is_empty() {
            let pull = (nr - old_r).min(self.scrollback.len());
            let ds = self.scrollback.len() - pull;
            for (r, row) in self.scrollback.drain(ds..).enumerate() {
                copy(&mut next[r], &row, row.cells.len());
            }
            self.scroll_offset = self
                .scroll_offset
                .saturating_sub(pull)
                .min(self.scrollback.len());
            (pull, 0, nr - pull, pull as isize)
        } else {
            (0, 0, nr, 0)
        };
        for (r, s) in self.cells.iter().skip(src_skip).take(take).enumerate() {
            copy(&mut next[dst_off + r], s, old_c);
        }
        let m = &mut self.meta;
        for r in [
            &mut m.cursor_row,
            &mut m.last_visible_cursor.0,
            &mut m.saved_cursor.row,
        ] {
            *r = r.saturating_add_signed(delta).min(nr - 1);
        }
        (m.rows, m.cols, m.scroll_top, m.scroll_bottom) = (nr, nc, 0, nr - 1);
        (m.cursor_col, m.last_visible_cursor.1, m.pending_wrap) = (
            m.cursor_col.min(nc - 1),
            m.last_visible_cursor.1.min(nc - 1),
            false,
        );
        (
            self.cells,
            self.cached_sync_snapshot,
            self.snapshot_cache_key,
        ) = (next, None, None);
        self.grid_mutation_gen = self.grid_mutation_gen.wrapping_add(1);
    }

    pub(crate) fn put_char(&mut self, ch: char) {
        let w = char_display_width(ch);
        ret!(w == 0);
        if self.meta.pending_wrap {
            self.meta.pending_wrap = false;
            if self.meta.auto_wrap {
                when!(let Some(row) = self.cells.get_mut(self.meta.cursor_row) => row.wrapped = true);
                self.meta.cursor_col = 0;
                self.line_feed();
            } else {
                self.meta.cursor_col = self.meta.cols.saturating_sub(w).min(self.meta.cols - 1);
            }
        }
        if w == 2 && self.meta.cursor_col + 1 >= self.meta.cols {
            let (r, lc) = (self.meta.cursor_row, self.meta.cols - 1);
            self.clear_wide_overlap(r, lc);
            self.cells[r].cells[lc] = self.blank_cell();
            ret!(!self.meta.auto_wrap);
            (self.cells[r].wrapped, self.meta.cursor_col) = (true, 0);
            self.line_feed();
        }
        let (r, c) = (self.meta.cursor_row, self.meta.cursor_col);
        self.clear_wide_overlap(r, c);
        when!(w == 2 && c + 1 < self.meta.cols => self.clear_wide_overlap(r, c + 1));
        let mut cell = TermCell {
            ch,
            ..self.meta.cur_attr
        };
        cell.set_wide_continuation(false);
        (self.cells[r].cells[c], self.meta.last_graphic_char) = (cell, Some(ch));
        if w == 2 && c + 1 < self.meta.cols {
            let mut cont = TermCell {
                ch: ' ',
                ..self.meta.cur_attr
            };
            cont.set_wide_continuation(true);
            self.cells[r].cells[c + 1] = cont;
        }
        let at_end = c + w >= self.meta.cols;
        (self.meta.cursor_col, self.meta.pending_wrap) = (
            if at_end { self.meta.cols - 1 } else { c + w },
            at_end && self.meta.auto_wrap,
        );
    }

    pub(crate) fn scroll_region(&mut self, up: bool, count: usize) {
        let (top, bot) = (
            self.meta.scroll_top.min(self.meta.rows - 1),
            self.meta.scroll_bottom.min(self.meta.rows - 1),
        );
        ret!(top > bot);
        let blank = self.blank_cell();
        ret!(!up => self.shift_rows(bot, top, count, blank));
        for _ in 0..count {
            let rem = self.cells.remove(top);
            let mut sp = if top == 0 && !self.meta.in_alt_screen {
                let rec = self.push_scrollback(rem).unwrap_or_default();
                when!(self.scroll_offset > 0 => self.scroll_offset = (self.scroll_offset + 1).min(self.scrollback.len()));
                rec
            } else {
                rem
            };
            sp.cells.clear();
            sp.cells.resize(self.meta.cols, blank);
            sp.wrapped = false;
            self.cells.insert(bot, sp);
        }
    }
}

#[derive(Default)]
pub struct FlatHistoryRows {
    cells: Vec<TermCell>,
    row_ends: Vec<usize>,
}

impl FlatHistoryRows {
    fwd! {
        pub fn encode_ansi(&self) -> Vec<u8> => {
            ret!(self.row_ends.is_empty() => Vec::new());
            let (mut out, mut start) = (Vec::with_capacity(self.row_ends.len() * 48), 0);
            for &end in &self.row_ends { encode_row_ansi_trimmed(&self.cells[start..end], &mut out); out.extend_from_slice(b"\r\n"); start = end; }
            out
        };
    }
}

pub struct HostedGrid(ScreenGrid);

impl HostedGrid {
    fwd! { fn
        pub fn new(rows: usize, cols: usize, cwd: &str) -> Self => { let mut g = ScreenGrid::new(rows, cols, cwd); g.headless = true; Self(g) };
        pub fn from_checkpoint(cp: GridCheckpoint) -> Self => { let mut g = ScreenGrid::from_checkpoint(cp); g.headless = true; Self(g) };
    }
    fwd! { mut
        pub fn seed_history_ansi(&mut self, bytes: &[u8], divider_label: Option<&str>, scrollback_only: bool) => self.0.seed_history_ansi(bytes, divider_label, scrollback_only);
        pub fn recover_after_parse_panic(&mut self) => self.0.recover_after_parse_panic();
        pub fn feed_bytes_collect_replies(&mut self, data: &[u8]) -> Vec<u8> => self.0.feed_bytes_collect_replies(data);
        pub fn resize(&mut self, rows: usize, cols: usize) => self.0.resize(rows, cols);
        pub fn set_palette(&mut self, palette: TerminalColorPalette) => self.0.meta.palette = palette;
    }
    fwd! {
        pub fn snapshot_history_flat(&self, max_lines: usize) -> FlatHistoryRows => self.0.snapshot_history_flat(max_lines);
        pub fn export_checkpoint(&self, max_scrollback_lines: usize) -> GridCheckpoint => self.0.to_checkpoint(max_scrollback_lines);
        #[allow(clippy::too_many_arguments)]
        pub fn encode_binary_attached_frame(&self, req_id: Option<u64>, session_id: &str, child_pid: i32, exited: bool, exit_code: i32, generation: u64, seq: u64, owner_claimed: bool, max_scrollback_lines: usize) -> std::io::Result<Vec<u8>> => self.0.encode_binary_attached_frame(req_id, session_id, child_pid, exited, exit_code, generation, seq, owner_claimed, max_scrollback_lines);
        pub fn rows(&self) -> u16 => self.0.meta.rows as u16;
        pub fn cols(&self) -> u16 => self.0.meta.cols as u16;
        pub fn cwd(&self) -> &str => &self.0.meta.cwd;
        pub fn title(&self) -> &str => &self.0.meta.title;
        pub fn terminal_modes(&self) -> MuxTerminalModes => { let m = &self.0.meta; MuxTerminalModes { in_alt_screen: m.in_alt_screen, app_cursor_keys: m.app_cursor_keys, bracketed_paste: m.bracketed_paste, mouse_tracking: m.mouse_tracking, sgr_mouse: m.sgr_mouse, alt_scroll: m.alt_scroll, cursor_visible: m.cursor_visible, cursor_row: m.cursor_row, cursor_col: m.cursor_col } };
    }
}
