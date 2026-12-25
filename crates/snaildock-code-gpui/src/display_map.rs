//! Composable DisplayMap pipeline (Doc 06 §5.2):
//! `SourceBuffer/LineIndex -> InlayMap -> FoldMap -> TabMap -> WrapMap -> BlockMap -> DisplayMap`.
//!
//! Changing fold state, tab size, wrap width, or whitespace visibility NEVER mutates source bytes.

use std::collections::HashSet;

use snaildock_code::{FoldIndex, FoldKey, FoldRegion};
use snaildock_document::{SourceSnapshot, SourceSpan};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// Hard per-visual-row byte cap for ultra-long single lines (Doc 05 §9: 16 KiB segmented layout).
pub const MAX_SEGMENT_SOURCE_BYTES: usize = 16 * 1024;

/// Configuration driving display projection without altering source text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisplayConfig {
    pub wrap_columns: Option<usize>,
    pub tab_size: usize,
    pub show_whitespace: bool,
    pub max_segment_bytes: usize,
}

impl Default for DisplayConfig {
    fn default() -> Self {
        Self {
            wrap_columns: None,
            tab_size: 4,
            show_whitespace: false,
            max_segment_bytes: MAX_SEGMENT_SOURCE_BYTES,
        }
    }
}

/// Reserved InlayMap layer (Doc 06 §5.2: identity pass-through in P0).
#[derive(Debug, Clone, Default)]
pub struct InlayMap;

/// Composable TabMap layer (Doc 06 §5.2: tab stop expansion & whitespace glyphs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TabMap {
    pub tab_size: usize,
    pub show_whitespace: bool,
}

impl Default for TabMap {
    fn default() -> Self {
        Self {
            tab_size: 4,
            show_whitespace: false,
        }
    }
}

impl TabMap {
    pub fn expand_slice(
        self,
        slice: &str,
        src_base: usize,
    ) -> (String, usize, Vec<DisplayByteRun>) {
        expand_tabs_and_whitespace(
            slice,
            src_base,
            self.tab_size.clamp(1, 16),
            self.show_whitespace,
        )
    }
}

/// Composable WrapMap layer (Doc 06 §5.2: grapheme-safe soft wrap & 16 KiB long-line segmentation).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WrapMap {
    pub wrap_columns: Option<usize>,
    pub tab_size: usize,
    pub max_segment_bytes: usize,
}

impl WrapMap {
    pub fn segment_and_wrap(self, line_str: &str) -> (bool, Vec<(usize, usize)>) {
        let max_seg = self.max_segment_bytes.max(512);
        let segmented = line_str.len() > max_seg;
        let raw_segments = if segmented {
            slice_long_line_segments(line_str, max_seg)
        } else {
            vec![(0, line_str.len())]
        };
        let mut out = Vec::new();
        for (seg_s, seg_e) in raw_segments {
            let seg_str = &line_str[seg_s..seg_e];
            match self.wrap_columns {
                Some(cols) if cols >= 16 => {
                    for (ws, we) in
                        wrap_segment_graphemes(seg_str, cols, self.tab_size.clamp(1, 16))
                    {
                        out.push((seg_s + ws, seg_s + we));
                    }
                }
                _ => out.push((seg_s, seg_e)),
            }
        }
        (segmented, out)
    }
}

/// Reserved BlockMap layer (Doc 06 §5.2: identity pass-through in P0).
#[derive(Debug, Clone, Default)]
pub struct BlockMap;

/// FoldMap managing folded semantic `FoldKey`s and nested line visibility.
#[derive(Debug, Clone, Default)]
pub struct FoldMap {
    folded_keys: HashSet<FoldKey>,
}

impl FoldMap {
    pub fn is_folded(&self, key: &FoldKey) -> bool {
        self.folded_keys.contains(key)
    }

    pub fn folded_keys(&self) -> &HashSet<FoldKey> {
        &self.folded_keys
    }

    pub fn set_folded_keys(&mut self, keys: HashSet<FoldKey>) {
        self.folded_keys = keys;
    }

    pub fn toggle(&mut self, key: &FoldKey) -> bool {
        if self.folded_keys.remove(key) {
            false
        } else {
            self.folded_keys.insert(key.clone());
            true
        }
    }

    pub fn fold_all(&mut self, index: &FoldIndex) {
        self.folded_keys.clear();
        for r in index.regions() {
            self.folded_keys.insert(r.key.clone());
        }
    }

    pub fn unfold_all(&mut self) {
        self.folded_keys.clear();
    }

    /// Fold all regions at nesting depth `>= min_depth` (0 = fold top-level declarations,
    /// 1 = keep top-level open and fold nested bodies, etc.).
    pub fn fold_to_level(&mut self, index: &FoldIndex, min_depth: usize) {
        self.folded_keys.clear();
        let regions = index.regions();
        for (i, r) in regions.iter().enumerate() {
            let depth = regions[..i]
                .iter()
                .filter(|outer| outer.start_line < r.start_line && outer.end_line >= r.end_line)
                .count();
            if depth >= min_depth {
                self.folded_keys.insert(r.key.clone());
            }
        }
    }

    /// Migrate folded semantic `FoldKey`s across document edits: keep keys that still match
    /// in `next_index` and safely unfold unmatched/deleted keys (Doc 05 §5.3).
    pub fn migrate_to_index(&mut self, next_index: &FoldIndex) {
        if self.folded_keys.is_empty() {
            return;
        }
        let valid: HashSet<&FoldKey> = next_index.regions().iter().map(|r| &r.key).collect();
        self.folded_keys.retain(|k| valid.contains(k));
    }

    /// Auto-unfold every enclosing folded region hiding `source_byte`. Returns true if any fold changed.
    pub fn reveal_byte(&mut self, index: &FoldIndex, source_byte: usize) -> bool {
        let mut changed = false;
        for region in index.enclosing_hidden_regions(source_byte) {
            if self.folded_keys.remove(&region.key) {
                changed = true;
            }
        }
        changed
    }

    /// Active non-overlapping outer folded line intervals `(start_line, end_line, summary)`.
    pub fn active_folded_ranges<'a>(&self, index: &'a FoldIndex) -> Vec<&'a FoldRegion> {
        let mut active: Vec<&'a FoldRegion> = Vec::new();
        let mut covered_until: Option<usize> = None;
        for r in index.regions() {
            if !self.folded_keys.contains(&r.key) {
                continue;
            }
            if covered_until.is_some_and(|end| r.start_line <= end) {
                continue;
            }
            covered_until = Some(r.end_line);
            active.push(r);
        }
        active
    }
}

/// TabMap entry mapping a single UTF-8 display-string byte interval back to a source byte interval.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisplayByteRun {
    pub display_start: usize,
    pub display_end: usize,
    pub source_start: usize,
    pub source_end: usize,
    pub is_tab: bool,
}

/// A single visual screen row projected from a logical source line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayRow {
    /// 0-based logical source line number.
    pub source_line: usize,
    /// True for wrapped continuation segments (gutter omits line number).
    pub is_continuation: bool,
    /// Exact UTF-8 byte span in the logical `SourceSnapshot` represented by this row.
    pub source_span: SourceSpan,
    /// Display string ready for `TextSystem::shape_line` (no `\n`, tabs expanded).
    pub display_text: String,
    /// Visual column width estimate for horizontal scroll range.
    pub visual_cols: usize,
    /// Leading indent columns (for indent guides).
    pub indent_cols: usize,
    /// Active fold summary if this row starts a collapsed fold region.
    pub fold_placeholder: Option<String>,
    /// True if this line exceeded `max_segment_bytes` and was segmented for safe shaping.
    pub segmented_long_line: bool,
    /// Exact TabMap byte correspondence runs within this row.
    runs: Vec<DisplayByteRun>,
}

impl DisplayRow {
    /// Map a UTF-8 byte index within `self.display_text` back to a valid source UTF-8 byte offset.
    pub fn display_byte_to_source_byte(&self, display_byte: usize) -> usize {
        if self.runs.is_empty() {
            return self.source_span.start;
        }
        let clamped = display_byte.min(self.display_text.len());
        let idx = self.runs.partition_point(|r| r.display_end <= clamped);
        if let Some(run) = self.runs.get(idx) {
            if run.is_tab {
                // Click in left half of tab snaps to tab start; right half snaps to tab end.
                let mid = (run.display_start + run.display_end) / 2;
                if clamped <= mid {
                    return run.source_start;
                } else {
                    return run.source_end;
                }
            }
            let rel = clamped.saturating_sub(run.display_start);
            return (run.source_start + rel).min(run.source_end);
        }
        self.source_span.end
    }

    /// Map a source UTF-8 byte offset inside `self.source_span` to a display byte offset in `self.display_text`.
    pub fn source_byte_to_display_byte(&self, source_byte: usize) -> usize {
        if source_byte <= self.source_span.start {
            return 0;
        }
        if source_byte >= self.source_span.end {
            return self.display_text.len();
        }
        let idx = self.runs.partition_point(|r| r.source_end <= source_byte);
        if let Some(run) = self.runs.get(idx) {
            if run.is_tab {
                return if source_byte <= run.source_start {
                    run.display_start
                } else {
                    run.display_end
                };
            }
            let rel = source_byte.saturating_sub(run.source_start);
            return (run.display_start + rel).min(run.display_end);
        }
        self.display_text.len()
    }
}

/// Composed DisplayMap bridging `SourceSnapshot` + `FoldIndex` + `FoldMap` + `TabMap` + `WrapMap`.
#[derive(Debug, Clone, Default)]
pub struct DisplayMap {
    pub inlay: InlayMap,
    pub tab_map: TabMap,
    pub wrap_map: WrapMap,
    pub block: BlockMap,
    rows: Vec<DisplayRow>,
    max_visual_cols: usize,
    total_source_lines: usize,
    hidden_line_count: usize,
}

impl Default for WrapMap {
    fn default() -> Self {
        Self {
            wrap_columns: None,
            tab_size: 4,
            max_segment_bytes: MAX_SEGMENT_SOURCE_BYTES,
        }
    }
}

impl DisplayMap {
    pub fn build(
        snapshot: &SourceSnapshot,
        fold_index: &FoldIndex,
        fold_map: &FoldMap,
        config: DisplayConfig,
    ) -> Self {
        let total_source_lines = snapshot.line_count();
        let active_folds = fold_map.active_folded_ranges(fold_index);
        let tab_size = config.tab_size.clamp(1, 16);
        let tab_map = TabMap {
            tab_size,
            show_whitespace: config.show_whitespace,
        };
        let wrap_map = WrapMap {
            wrap_columns: config.wrap_columns,
            tab_size,
            max_segment_bytes: config.max_segment_bytes.max(512),
        };

        let mut rows = Vec::with_capacity(total_source_lines.min(131_072));
        let mut max_visual_cols = 0usize;
        let mut hidden_line_count = 0usize;
        let mut fold_cursor = 0usize;
        let mut line = 0usize;

        while line < total_source_lines {
            // Advance fold cursor past already-finished folds
            while fold_cursor < active_folds.len() && active_folds[fold_cursor].end_line < line {
                fold_cursor += 1;
            }
            let fold_here = active_folds
                .get(fold_cursor)
                .copied()
                .filter(|f| f.start_line == line);

            let line_span = snapshot.lines.line_content_span(line, &snapshot.text);
            let line_cow = snapshot.text.slice_bytes(line_span);
            let line_str: &str = line_cow.as_ref();
            let indent_cols = compute_indent_cols(line_str, tab_size);

            let (segmented_long_line, wrapped_slices) = wrap_map.segment_and_wrap(line_str);
            let last_idx = wrapped_slices.len().saturating_sub(1);
            for (wrap_idx, (ws, we)) in wrapped_slices.into_iter().enumerate() {
                let slice = &line_str[ws..we];
                let src_start = line_span.start + ws;
                let src_end = line_span.start + we;
                let (display_text, visual_cols, runs) = tab_map.expand_slice(slice, src_start);
                max_visual_cols = max_visual_cols.max(visual_cols);
                let fold_placeholder = if wrap_idx == last_idx {
                    fold_here.map(|f| f.summary.clone())
                } else {
                    None
                };
                rows.push(DisplayRow {
                    source_line: line,
                    is_continuation: wrap_idx > 0,
                    source_span: SourceSpan::new(src_start, src_end),
                    display_text,
                    visual_cols,
                    indent_cols: if wrap_idx == 0 { indent_cols } else { 0 },
                    fold_placeholder,
                    segmented_long_line,
                    runs,
                });
            }

            if let Some(f) = fold_here {
                let skipped = f.end_line.saturating_sub(line);
                hidden_line_count += skipped;
                line = f.end_line + 1;
            } else {
                line += 1;
            }
        }

        if rows.is_empty() {
            rows.push(DisplayRow {
                source_line: 0,
                is_continuation: false,
                source_span: SourceSpan::point(0),
                display_text: String::new(),
                visual_cols: 0,
                indent_cols: 0,
                fold_placeholder: None,
                segmented_long_line: false,
                runs: Vec::new(),
            });
        }

        Self {
            inlay: InlayMap,
            tab_map,
            wrap_map,
            block: BlockMap,
            rows,
            max_visual_cols,
            total_source_lines,
            hidden_line_count,
        }
    }

    pub fn row_count(&self) -> usize {
        self.rows.len()
    }

    pub fn rows(&self) -> &[DisplayRow] {
        &self.rows
    }

    pub fn row(&self, display_idx: usize) -> Option<&DisplayRow> {
        self.rows.get(display_idx)
    }

    pub fn max_visual_cols(&self) -> usize {
        self.max_visual_cols
    }

    pub fn total_source_lines(&self) -> usize {
        self.total_source_lines
    }

    pub fn hidden_line_count(&self) -> usize {
        self.hidden_line_count
    }

    /// O(log N) lookup from logical UTF-8 byte offset to visible `DisplayRow` index.
    pub fn source_byte_to_display_row(&self, source_byte: usize) -> usize {
        if self.rows.is_empty() {
            return 0;
        }
        let idx = self
            .rows
            .partition_point(|r| r.source_span.end < source_byte);
        if let Some(r) = self.rows.get(idx) {
            if r.source_span.start <= source_byte {
                return idx;
            }
        }
        idx.saturating_sub(1).min(self.rows.len() - 1)
    }

    /// O(log N) lookup from 0-based logical source line to first visible `DisplayRow` index.
    pub fn source_line_to_display_row(&self, source_line: usize) -> usize {
        if self.rows.is_empty() {
            return 0;
        }
        let idx = self.rows.partition_point(|r| r.source_line < source_line);
        idx.min(self.rows.len() - 1)
    }
}

fn compute_indent_cols(line: &str, tab_size: usize) -> usize {
    let mut cols = 0usize;
    for ch in line.chars() {
        match ch {
            ' ' => cols += 1,
            '\t' => cols += tab_size - (cols % tab_size),
            _ => break,
        }
    }
    cols
}

fn slice_long_line_segments(line: &str, max_bytes: usize) -> Vec<(usize, usize)> {
    let mut segs = Vec::new();
    let mut start = 0usize;
    while start < line.len() {
        let mut end = (start + max_bytes).min(line.len());
        while end > start && !line.is_char_boundary(end) {
            end -= 1;
        }
        if end == start {
            end = line[start..]
                .chars()
                .next()
                .map_or(line.len(), |c| start + c.len_utf8());
        }
        segs.push((start, end));
        start = end;
    }
    segs
}

/// Grapheme-safe soft wrap preserving exact byte ranges inside a line segment.
fn wrap_segment_graphemes(seg: &str, max_cols: usize, tab_size: usize) -> Vec<(usize, usize)> {
    if seg.is_empty() {
        return vec![(0, 0)];
    }
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut col = 0usize;
    let mut last_break_idx: Option<usize> = None;

    for (idx, g) in seg.grapheme_indices(true) {
        let w = if g == "\t" {
            tab_size - (col % tab_size)
        } else {
            g.width().max(1)
        };
        if col + w > max_cols && idx > start {
            let cut = last_break_idx.filter(|&b| b > start).unwrap_or(idx);
            out.push((start, cut));
            start = cut;
            // Recompute col from `start..idx`
            col = visual_width_of(&seg[start..idx], tab_size);
            last_break_idx = None;
        }
        col += w;
        if g == " " || g == "\t" || g == "," || g == ";" || g == "/" {
            last_break_idx = Some(idx + g.len());
        }
    }
    if start < seg.len() || out.is_empty() {
        out.push((start, seg.len()));
    }
    out
}

fn visual_width_of(s: &str, tab_size: usize) -> usize {
    let mut col = 0usize;
    for g in s.graphemes(true) {
        if g == "\t" {
            col += tab_size - (col % tab_size);
        } else {
            col += g.width().max(1);
        }
    }
    col
}

/// TabMap expansion producing exact `DisplayByteRun` correspondence for click hit-testing.
fn expand_tabs_and_whitespace(
    slice: &str,
    src_base: usize,
    tab_size: usize,
    show_whitespace: bool,
) -> (String, usize, Vec<DisplayByteRun>) {
    if !show_whitespace && !slice.as_bytes().contains(&b'\t') {
        let cols = slice.width();
        let runs = if slice.is_empty() {
            Vec::new()
        } else {
            vec![DisplayByteRun {
                display_start: 0,
                display_end: slice.len(),
                source_start: src_base,
                source_end: src_base + slice.len(),
                is_tab: false,
            }]
        };
        return (slice.to_string(), cols, runs);
    }

    let mut out = String::with_capacity(slice.len() + 16);
    let mut runs: Vec<DisplayByteRun> = Vec::new();
    let mut col = 0usize;
    let mut plain_src_start: Option<usize> = None;
    let mut plain_disp_start = 0usize;

    let flush_plain = |runs: &mut Vec<DisplayByteRun>,
                       plain_src_start: &mut Option<usize>,
                       plain_disp_start: usize,
                       cur_disp: usize,
                       cur_src: usize| {
        if let Some(s) = plain_src_start.take() {
            if cur_disp > plain_disp_start {
                runs.push(DisplayByteRun {
                    display_start: plain_disp_start,
                    display_end: cur_disp,
                    source_start: s,
                    source_end: cur_src,
                    is_tab: false,
                });
            }
        }
    };

    for (rel_idx, ch) in slice.char_indices() {
        let abs_src = src_base + rel_idx;
        if ch == '\t' {
            flush_plain(
                &mut runs,
                &mut plain_src_start,
                plain_disp_start,
                out.len(),
                abs_src,
            );
            let spaces = tab_size - (col % tab_size);
            let disp_start = out.len();
            if show_whitespace {
                out.push('→');
                for _ in 1..spaces {
                    out.push(' ');
                }
            } else {
                for _ in 0..spaces {
                    out.push(' ');
                }
            }
            runs.push(DisplayByteRun {
                display_start: disp_start,
                display_end: out.len(),
                source_start: abs_src,
                source_end: abs_src + 1,
                is_tab: true,
            });
            col += spaces;
        } else if show_whitespace && ch == ' ' {
            flush_plain(
                &mut runs,
                &mut plain_src_start,
                plain_disp_start,
                out.len(),
                abs_src,
            );
            let disp_start = out.len();
            out.push('·');
            runs.push(DisplayByteRun {
                display_start: disp_start,
                display_end: out.len(),
                source_start: abs_src,
                source_end: abs_src + 1,
                is_tab: true,
            });
            col += 1;
        } else {
            if plain_src_start.is_none() {
                plain_src_start = Some(abs_src);
                plain_disp_start = out.len();
            }
            out.push(ch);
            col += unicode_width::UnicodeWidthChar::width(ch)
                .unwrap_or(1)
                .max(1);
        }
    }
    flush_plain(
        &mut runs,
        &mut plain_src_start,
        plain_disp_start,
        out.len(),
        src_base + slice.len(),
    );
    (out, col, runs)
}
