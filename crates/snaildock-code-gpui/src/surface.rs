//! Shared native GPUI `CodeSurface` supporting both Standalone Code/JSON reading+editing
//! and Embedded read-only Markdown code block presentation.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    div, prelude::*, px, svg, uniform_list, AnyElement, ClickEvent, Div, FontWeight, MouseButton,
    MouseDownEvent, MouseMoveEvent, Pixels, ScrollDelta, ScrollStrategy, ScrollWheelEvent,
    SharedString, UniformListScrollHandle, Window,
};
use snaildock_code::{
    decode_json_string, find_matching_bracket, format_json_strict, shared_code_engine,
    AnalysisSnapshot, FormatProposal, IndentStyle, JsonDocument, JsonKind, JsonNodeId,
    JsonParseError, JsonPointerInfo, LanguageId, SemanticStatus,
};
use snaildock_document::{
    CancellationToken, ResourceBudget, Revision, ScrollAnchor, SearchOptions, SearchResult,
    SourceSelection, SourceSnapshot, SourceSpan, ViewId,
};

use crate::display_map::{DisplayConfig, DisplayMap, DisplayRow, FoldMap};
use crate::json_tree::{JsonTreeRow, JsonTreeState};
use crate::line_element::{RowGeometryRegistry, RowHighlightOverlay, ShapedCodeLineElement};
use crate::theme::CodeTheme;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresentationMode {
    Standalone,
    Embedded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum JsonViewTab {
    #[default]
    Raw,
    Pretty,
    Tree,
}

/// Interactive state for a single `ViewId` rendering code or JSON over a shared `SourceSnapshot`.
pub struct CodeSurfaceState {
    pub view_id: ViewId,
    pub mode: PresentationMode,
    pub snapshot: Arc<SourceSnapshot>,
    pub language: LanguageId,
    pub analysis: Arc<AnalysisSnapshot>,
    pub fold_map: FoldMap,
    pub display_map: Arc<DisplayMap>,
    pub wrap: bool,
    pub wrap_columns: usize,
    pub viewport_width_px: f32,
    pub tab_size: usize,
    pub show_whitespace: bool,
    pub show_indent_guides: bool,
    pub show_outline: bool,
    pub editable_mode: bool,
    pub selection: SourceSelection,
    pub dragging_selection: bool,
    pub anchor: ScrollAnchor,
    pub scroll_handle: UniformListScrollHandle,
    pub outline_scroll_handle: UniformListScrollHandle,
    pub tree_scroll_handle: UniformListScrollHandle,
    pub scroll_x_px: f32,
    pub search_query: String,
    pub search_options: SearchOptions,
    pub search_result: Option<Arc<SearchResult>>,
    pub active_match_idx: usize,
    pub search_open: bool,
    pub goto_line_open: bool,
    pub git_line_marks: Arc<HashMap<usize, char>>,
    pub semantic_status: SemanticStatus,
    /// JSON structured state (populated only when `language == LanguageId::Json`).
    pub json_tab: JsonViewTab,
    pub json_indent: IndentStyle,
    pub json_doc_revision: Option<Revision>,
    pub json_doc: Option<Arc<JsonDocument>>,
    pub json_error: Option<JsonParseError>,
    pub json_proposal: Option<Arc<FormatProposal>>,
    pub json_pretty_snapshot: Option<Arc<SourceSnapshot>>,
    pub json_pretty_analysis: Option<Arc<AnalysisSnapshot>>,
    pub json_pretty_display_map: Option<Arc<DisplayMap>>,
    pub json_tree_state: JsonTreeState,
    pub json_tree_rows: Arc<Vec<JsonTreeRow>>,
    /// Per-frame shaped line geometry for exact glyph hit testing.
    pub row_geometry: RowGeometryRegistry,
    pub ime_preedit: String,
}

impl CodeSurfaceState {
    pub fn new(
        view_id: ViewId,
        mode: PresentationMode,
        snapshot: Arc<SourceSnapshot>,
        language: LanguageId,
        analysis: Arc<AnalysisSnapshot>,
    ) -> Self {
        let fold_map = FoldMap::default();
        let display_map = Arc::new(DisplayMap::build(
            &snapshot,
            &analysis.folds,
            &fold_map,
            DisplayConfig::default(),
        ));
        let mut this = Self {
            view_id,
            mode,
            snapshot,
            language,
            analysis,
            fold_map,
            display_map,
            wrap: false,
            wrap_columns: 100,
            viewport_width_px: 880.0,
            tab_size: 4,
            show_whitespace: false,
            show_indent_guides: true,
            show_outline: false,
            editable_mode: false,
            selection: SourceSelection::caret(0),
            dragging_selection: false,
            anchor: ScrollAnchor::at_byte(0),
            scroll_handle: UniformListScrollHandle::new(),
            outline_scroll_handle: UniformListScrollHandle::new(),
            tree_scroll_handle: UniformListScrollHandle::new(),
            scroll_x_px: 0.0,
            search_query: String::new(),
            search_options: SearchOptions::default(),
            search_result: None,
            active_match_idx: 0,
            search_open: false,
            goto_line_open: false,
            git_line_marks: Arc::new(HashMap::new()),
            semantic_status: SemanticStatus::NotConfigured,
            json_tab: JsonViewTab::Raw,
            json_indent: IndentStyle::Spaces(2),
            json_doc_revision: None,
            json_doc: None,
            json_error: None,
            json_proposal: None,
            json_pretty_snapshot: None,
            json_pretty_analysis: None,
            json_pretty_display_map: None,
            json_tree_state: JsonTreeState::default(),
            json_tree_rows: Arc::new(Vec::new()),
            row_geometry: Rc::new(RefCell::new(HashMap::new())),
            ime_preedit: String::new(),
        };
        if this.language.is_json() {
            this.recompute_json_state(&ResourceBudget::default());
        }
        this
    }

    pub fn display_config(&self) -> DisplayConfig {
        DisplayConfig {
            wrap_columns: self.wrap.then_some(self.wrap_columns.max(24)),
            tab_size: self.tab_size,
            show_whitespace: self.show_whitespace,
            max_segment_bytes: crate::display_map::MAX_SEGMENT_SOURCE_BYTES,
        }
    }

    /// Update viewport width in pixels so soft-wrap columns and horizontal scroll bounds track
    /// live window / split-pane resizing accurately.
    pub fn set_viewport_width(&mut self, width_px: f32, char_width_px: f32) {
        let clamped_w = width_px.clamp(240.0, 4800.0);
        let cw = char_width_px.max(5.5);
        self.viewport_width_px = clamped_w;
        let usable = (clamped_w - 96.0).max(160.0);
        let cols = (usable / cw).floor().clamp(28.0, 400.0) as usize;
        if self.wrap && cols != self.wrap_columns {
            self.wrap_columns = cols;
            self.rebuild_display_map_preserving_anchor();
        } else if !self.wrap {
            let max_x = self.max_scroll_x_px(cw);
            if self.scroll_x_px > max_x {
                self.scroll_x_px = max_x;
            }
        }
    }

    pub fn max_scroll_x_px(&self, char_width_px: f32) -> f32 {
        if self.wrap {
            return 0.0;
        }
        let cw = char_width_px.max(6.0);
        let content_w = self.active_display_map().max_visual_cols() as f32 * cw + 64.0;
        let visible_w = (self.viewport_width_px - 96.0).max(200.0);
        (content_w - visible_w).max(0.0)
    }

    /// Apply a horizontal scroll delta (positive scrolls content left / moves viewport right).
    pub fn scroll_horizontal_by(&mut self, delta_px: f32, char_width_px: f32) -> bool {
        if self.wrap {
            if self.scroll_x_px.abs() > 0.1 {
                self.scroll_x_px = 0.0;
                return true;
            }
            return false;
        }
        let max_x = self.max_scroll_x_px(char_width_px);
        let next = (self.scroll_x_px + delta_px).clamp(0.0, max_x);
        if (next - self.scroll_x_px).abs() > 0.25 {
            self.scroll_x_px = next;
            true
        } else {
            false
        }
    }

    pub fn rebuild_display_map(&mut self) {
        self.display_map = Arc::new(DisplayMap::build(
            &self.snapshot,
            &self.analysis.folds,
            &self.fold_map,
            self.display_config(),
        ));
        if let (Some(ref snap), Some(ref anal)) =
            (&self.json_pretty_snapshot, &self.json_pretty_analysis)
        {
            self.json_pretty_display_map = Some(Arc::new(DisplayMap::build(
                snap,
                &anal.folds,
                &FoldMap::default(),
                self.display_config(),
            )));
        }
        if self.wrap {
            self.scroll_x_px = 0.0;
        }
    }

    /// Rebuild DisplayMap while preserving `self.anchor` visual position across wrap/fold toggles.
    pub fn rebuild_display_map_preserving_anchor(&mut self) {
        let anchor_byte = self.anchor.byte.min(self.snapshot.byte_len());
        self.rebuild_display_map();
        if anchor_byte > 0 {
            if self.is_showing_json_pretty() {
                if let (Some(ref prop), Some(ref dm)) =
                    (&self.json_proposal, &self.json_pretty_display_map)
                {
                    if let Some(pretty_span) = prop.mapping.raw_to_pretty(anchor_byte) {
                        let row = dm.source_byte_to_display_row(pretty_span.start);
                        self.scroll_handle.scroll_to_item(row, ScrollStrategy::Top);
                        return;
                    }
                }
            }
            let row = self.display_map.source_byte_to_display_row(anchor_byte);
            self.scroll_handle.scroll_to_item(row, ScrollStrategy::Top);
        }
    }

    pub fn update_snapshot(
        &mut self,
        snapshot: Arc<SourceSnapshot>,
        language: LanguageId,
        analysis: Arc<AnalysisSnapshot>,
        budget: &ResourceBudget,
    ) {
        let max_b = snapshot.byte_len();
        self.snapshot = snapshot;
        self.language = language;
        self.analysis = analysis;
        self.selection = self.selection.clamp(max_b);
        self.anchor.byte = self.anchor.byte.min(max_b);
        // Migrate semantic FoldKeys across edits: surviving regions stay folded, broken ones unfold.
        self.fold_map.migrate_to_index(&self.analysis.folds);
        self.rebuild_display_map();
        if !self.search_query.is_empty() {
            self.run_search();
        }
        if self.language.is_json() {
            self.recompute_json_state(budget);
        } else {
            self.json_doc_revision = None;
            self.json_doc = None;
            self.json_error = None;
            self.json_proposal = None;
            self.json_pretty_snapshot = None;
            self.json_pretty_analysis = None;
            self.json_pretty_display_map = None;
            self.json_tree_rows = Arc::new(Vec::new());
        }
    }

    pub fn recompute_json_state(&mut self, budget: &ResourceBudget) {
        let raw = self.snapshot.text.as_str();
        let cancel = CancellationToken::new();
        let revision_changed =
            self.json_doc.is_none() || self.json_doc_revision != Some(self.snapshot.revision);
        match format_json_strict(
            &raw,
            self.snapshot.revision,
            self.json_indent,
            self.snapshot.encoding.newline,
            self.snapshot.encoding.has_trailing_newline,
            budget,
            &cancel,
        ) {
            Ok((doc, proposal)) => {
                let doc = Arc::new(doc);
                if revision_changed {
                    self.json_tree_state.reset_for_document(&doc);
                }
                self.json_tree_rows = Arc::new(self.json_tree_state.flatten(&doc, &raw));
                let pretty_snap = Arc::new(SourceSnapshot::from_utf8(
                    self.snapshot.id,
                    self.snapshot.scope.clone(),
                    self.snapshot.revision,
                    proposal.formatted_text.clone(),
                ));
                let pretty_anal = Arc::new(shared_code_engine().analyze(
                    &pretty_snap,
                    LanguageId::Json,
                    *budget,
                    &cancel,
                ));
                let pretty_dm = Arc::new(DisplayMap::build(
                    &pretty_snap,
                    &pretty_anal.folds,
                    &FoldMap::default(),
                    self.display_config(),
                ));
                self.json_doc_revision = Some(self.snapshot.revision);
                self.json_doc = Some(doc);
                self.json_error = None;
                self.json_proposal = Some(Arc::new(proposal));
                self.json_pretty_snapshot = Some(pretty_snap);
                self.json_pretty_analysis = Some(pretty_anal);
                self.json_pretty_display_map = Some(pretty_dm);
            }
            Err(snaildock_code::JsonFormatError::Parse(err)) => {
                self.json_doc_revision = None;
                self.json_doc = None;
                self.json_error = Some(err);
                self.json_proposal = None;
                self.json_pretty_snapshot = None;
                self.json_pretty_analysis = None;
                self.json_pretty_display_map = None;
                self.json_tree_rows = Arc::new(Vec::new());
                // Keep Raw active on invalid JSON (never guess-fix!).
                self.json_tab = JsonViewTab::Raw;
            }
            Err(_) => {
                self.json_proposal = None;
                self.json_pretty_snapshot = None;
                self.json_pretty_analysis = None;
                self.json_pretty_display_map = None;
            }
        }
    }

    pub fn refresh_json_tree_rows(&mut self) {
        if let Some(ref doc) = self.json_doc {
            let raw = self.snapshot.text.as_str();
            self.json_tree_rows = Arc::new(self.json_tree_state.flatten(doc, &raw));
        }
    }

    fn sync_json_tree_to_raw_byte(&mut self, raw_byte: usize) {
        if let Some(doc) = self.json_doc.clone() {
            if let Some(node_id) = doc.node_at_byte(raw_byte) {
                self.json_tree_state.reveal_node(&doc, node_id);
                self.refresh_json_tree_rows();
                if let Some(row_idx) = self
                    .json_tree_state
                    .row_index_for_node(&self.json_tree_rows, node_id)
                {
                    self.tree_scroll_handle
                        .scroll_to_item(row_idx, ScrollStrategy::Center);
                }
            }
        }
    }

    pub fn is_showing_json_pretty(&self) -> bool {
        self.language.is_json()
            && self.json_tab == JsonViewTab::Pretty
            && self.json_pretty_display_map.is_some()
    }

    pub fn active_display_map(&self) -> &DisplayMap {
        if self.is_showing_json_pretty() {
            self.json_pretty_display_map
                .as_deref()
                .unwrap_or(&self.display_map)
        } else {
            &self.display_map
        }
    }

    pub fn active_display_map_arc(&self) -> Arc<DisplayMap> {
        if self.is_showing_json_pretty() {
            self.json_pretty_display_map
                .clone()
                .unwrap_or_else(|| Arc::clone(&self.display_map))
        } else {
            Arc::clone(&self.display_map)
        }
    }

    pub fn active_snapshot(&self) -> &SourceSnapshot {
        if self.is_showing_json_pretty() {
            self.json_pretty_snapshot
                .as_deref()
                .unwrap_or(&self.snapshot)
        } else {
            &self.snapshot
        }
    }

    pub fn active_analysis(&self) -> &AnalysisSnapshot {
        if self.is_showing_json_pretty() {
            self.json_pretty_analysis
                .as_deref()
                .unwrap_or(&self.analysis)
        } else {
            &self.analysis
        }
    }

    pub fn active_analysis_arc(&self) -> Arc<AnalysisSnapshot> {
        if self.is_showing_json_pretty() {
            self.json_pretty_analysis
                .clone()
                .unwrap_or_else(|| Arc::clone(&self.analysis))
        } else {
            Arc::clone(&self.analysis)
        }
    }

    pub fn toggle_fold_at_source_line(&mut self, source_line: usize) -> bool {
        if let Some(region) = self.analysis.folds.region_starting_at(source_line) {
            let key = region.key.clone();
            self.fold_map.toggle(&key);
            self.rebuild_display_map_preserving_anchor();
            return true;
        }
        false
    }

    pub fn fold_all(&mut self) {
        self.fold_map.fold_all(&self.analysis.folds);
        self.rebuild_display_map_preserving_anchor();
    }

    pub fn unfold_all(&mut self) {
        self.fold_map.unfold_all();
        self.rebuild_display_map_preserving_anchor();
    }

    /// Fold all semantic blocks at nesting depth `>= min_depth` (0 = all top-level, 1 = nested bodies).
    pub fn fold_to_level(&mut self, min_depth: usize) {
        self.fold_map.fold_to_level(&self.analysis.folds, min_depth);
        self.rebuild_display_map_preserving_anchor();
    }

    /// Jump caret to the matching bracket (`()`, `[]`, `{}`) at or adjacent to focus.
    pub fn jump_to_matching_bracket(&mut self) -> Option<usize> {
        let text = self.snapshot.text.as_str();
        let focus = self.selection.focus;
        let (a, b) = find_matching_bracket(&text, focus, Some(&self.analysis.tokens))?;
        let target = if focus == a || focus.saturating_sub(1) == a {
            b
        } else {
            a
        };
        self.reveal_source_byte(target);
        Some(target)
    }

    /// Jump to the next or previous symbol declaration in the current file's `SymbolIndex`.
    pub fn jump_to_adjacent_symbol(&mut self, forward: bool) -> Option<String> {
        let syms = self.analysis.symbols.symbols();
        if syms.is_empty() {
            return None;
        }
        let cur = self.selection.focus;
        let chosen = if forward {
            syms.iter()
                .find(|s| s.selection.start > cur)
                .or_else(|| syms.first())
        } else {
            syms.iter()
                .rev()
                .find(|s| s.selection.start < cur)
                .or_else(|| syms.last())
        }?;
        let target = chosen.selection.start;
        let name = chosen.name.clone();
        self.reveal_source_byte(target);
        Some(name)
    }

    /// Return `(symbol_name, source_text)` for the innermost symbol enclosing the active caret.
    pub fn enclosing_symbol_source_text(&self) -> Option<(String, String)> {
        let sym = self
            .analysis
            .symbols
            .enclosing_symbol(self.selection.focus)?;
        let span = SourceSpan::new(
            self.snapshot.text.snap_byte_floor(sym.declaration.start),
            self.snapshot.text.snap_byte_ceil(sym.declaration.end),
        );
        if span.is_empty() {
            return None;
        }
        Some((
            sym.name.clone(),
            self.snapshot.text.slice_bytes(span).into_owned(),
        ))
    }

    /// 1-based `(line, unicode_char_column)` of the active caret for bottom status bar display.
    pub fn active_char_line_col(&self) -> (usize, usize) {
        let lc = self.snapshot.lines.byte_to_line_col(
            self.selection.focus,
            &self.snapshot.text,
            snaildock_document::PositionEncoding::Utf32,
        );
        (lc.display_line(), lc.display_col())
    }

    /// Reveal a target UTF-8 byte offset in Raw source (unfolding any enclosing folds first!).
    pub fn reveal_source_byte(&mut self, byte: usize) {
        let clamped = self.snapshot.text.snap_byte_floor(byte);
        if self.fold_map.reveal_byte(&self.analysis.folds, clamped) {
            self.rebuild_display_map();
        }
        self.selection = SourceSelection::caret(clamped);
        self.anchor = ScrollAnchor::at_byte(clamped);
        self.sync_json_tree_to_raw_byte(clamped);
        if self.is_showing_json_pretty() {
            if let Some(ref prop) = self.json_proposal {
                if let Some(pretty_span) = prop.mapping.raw_to_pretty(clamped) {
                    if let Some(ref dm) = self.json_pretty_display_map {
                        let row = dm.source_byte_to_display_row(pretty_span.start);
                        self.scroll_handle
                            .scroll_to_item(row, ScrollStrategy::Center);
                        return;
                    }
                }
            }
        }
        let row = self.display_map.source_byte_to_display_row(clamped);
        self.scroll_handle
            .scroll_to_item(row, ScrollStrategy::Center);
    }

    /// Reveal a 1-based line (and optional 1-based column) in source coordinates.
    pub fn reveal_line_col(&mut self, line_1based: usize, col_1based: usize) {
        let line0 = line_1based.saturating_sub(1);
        let col0 = col_1based.saturating_sub(1);
        let byte = self.snapshot.lines.line_col_to_byte(
            snaildock_document::LineCol::new(line0, col0),
            &self.snapshot.text,
            snaildock_document::PositionEncoding::Utf32,
        );
        self.reveal_source_byte(byte);
    }

    /// Select and reveal a JSON node from the Tree view in Raw or Pretty view without confusing line numbers.
    pub fn select_json_node(&mut self, node_id: JsonNodeId) {
        let Some(doc) = self.json_doc.clone() else {
            return;
        };
        let raw_span = doc.node(node_id).span;
        self.json_tree_state.selected_node = Some(node_id);
        self.selection = SourceSelection::new(raw_span.start, raw_span.end);
        self.anchor = ScrollAnchor::at_byte(raw_span.start);
        if self.json_tab == JsonViewTab::Pretty {
            if let Some(ref prop) = self.json_proposal {
                if let Some(pretty_span) = prop.mapping.raw_to_pretty(raw_span.start) {
                    if let Some(ref dm) = self.json_pretty_display_map {
                        let row = dm.source_byte_to_display_row(pretty_span.start);
                        self.scroll_handle
                            .scroll_to_item(row, ScrollStrategy::Center);
                    }
                }
            }
        } else {
            let row = self.display_map.source_byte_to_display_row(raw_span.start);
            self.scroll_handle
                .scroll_to_item(row, ScrollStrategy::Center);
        }
    }

    /// Copy selected text directly from original `SourceSnapshot` bytes (including folded lines!).
    pub fn selected_source_text(&self) -> Option<String> {
        let range = self.selection.range();
        if range.is_empty() {
            return None;
        }
        Some(self.snapshot.text.slice_bytes(range).into_owned())
    }

    /// Copy selected text matching the active view: in JSON Pretty tab copies the formatted
    /// Pretty projection; otherwise copies exact `SourceSnapshot` bytes (including folded lines).
    pub fn selected_active_text(&self) -> Option<String> {
        let range = self.selection.range();
        if range.is_empty() {
            return None;
        }
        if self.is_showing_json_pretty() {
            if let (Some(ref prop), Some(ref pretty_snap)) =
                (&self.json_proposal, &self.json_pretty_snapshot)
            {
                if range.start == 0 && range.end >= self.snapshot.byte_len() {
                    return Some(pretty_snap.text.as_str().into_owned());
                }
                if let (Some(a), Some(b)) = (
                    prop.mapping.raw_to_pretty(range.start),
                    prop.mapping.raw_to_pretty(range.end.saturating_sub(1)),
                ) {
                    let ps = SourceSpan::new(a.start.min(b.start), a.end.max(b.end));
                    if !ps.is_empty() {
                        return Some(pretty_snap.text.slice_bytes(ps).into_owned());
                    }
                }
            }
        }
        Some(self.snapshot.text.slice_bytes(range).into_owned())
    }

    /// Full text of the currently active view (`Pretty` when on Pretty tab, else exact raw source).
    pub fn active_full_text(&self) -> String {
        self.active_snapshot().text.as_str().into_owned()
    }

    pub fn select_all_source(&mut self) {
        self.selection = SourceSelection::new(0, self.snapshot.byte_len());
    }

    pub fn copy_json_node_value(
        &self,
        node_id: JsonNodeId,
        decoded_string: bool,
    ) -> Option<String> {
        let doc = self.json_doc.as_ref()?;
        let node = doc.node(node_id);
        let raw = self.snapshot.text.slice_bytes(node.span).into_owned();
        if decoded_string {
            if let JsonKind::Scalar {
                kind: snaildock_code::JsonScalarKind::String,
                ..
            } = node.kind
            {
                return decode_json_string(&raw).ok().or(Some(raw));
            }
        }
        Some(raw)
    }

    pub fn copy_json_node_pointer_info(&self, node_id: JsonNodeId) -> Option<JsonPointerInfo> {
        let doc = self.json_doc.as_ref()?;
        let raw = self.snapshot.text.as_str();
        Some(doc.pointer_for_node(node_id, &raw))
    }

    pub fn copy_json_node_pointer(&self, node_id: JsonNodeId) -> Option<(String, bool)> {
        let info = self.copy_json_node_pointer_info(node_id)?;
        if info.ambiguous_duplicate {
            Some((info.internal_locator, true))
        } else {
            Some((info.rfc6901, false))
        }
    }

    pub fn run_search(&mut self) {
        if self.search_query.is_empty() {
            self.search_result = None;
            self.active_match_idx = 0;
            return;
        }
        if let Ok(res) = snaildock_document::search_text(
            self.snapshot.id,
            self.snapshot.revision,
            &self.snapshot.text,
            &self.snapshot.lines,
            &self.search_query,
            &self.search_options,
        ) {
            self.active_match_idx = 0;
            let first = res.matches.first().map(|m| m.span.start);
            self.search_result = Some(Arc::new(res));
            if let Some(pos) = first {
                self.reveal_source_byte(pos);
            }
        }
    }

    pub fn step_search(&mut self, forward: bool) {
        let Some(ref res) = self.search_result else {
            return;
        };
        if res.matches.is_empty() {
            return;
        }
        let n = res.matches.len();
        self.active_match_idx = if forward {
            (self.active_match_idx + 1) % n
        } else {
            (self.active_match_idx + n - 1) % n
        };
        let target = res.matches[self.active_match_idx].span;
        self.reveal_source_byte(target.start);
        self.selection = SourceSelection::new(target.start, target.end);
    }

    /// Hit-test a mouse point `(x, display_row_idx)` via real shaped `LineLayout::closest_index_for_x`.
    pub fn hit_test_source_byte(&self, display_idx: usize, x: Pixels) -> usize {
        let dm = self.active_display_map();
        let Some(row) = dm.row(display_idx) else {
            return self.snapshot.byte_len();
        };
        let disp_byte = self
            .row_geometry
            .borrow()
            .get(&display_idx)
            .map(|(bounds, layout)| {
                let rel_x = (x - bounds.origin.x).max(px(0.0));
                layout.closest_index_for_x(rel_x)
            })
            .unwrap_or(0);
        let active_byte = row.display_byte_to_source_byte(disp_byte);
        if self.is_showing_json_pretty() {
            if let Some(ref prop) = self.json_proposal {
                if let Some(raw_span) = prop.mapping.pretty_to_raw(active_byte) {
                    return raw_span.start;
                }
            }
        }
        active_byte
    }

    pub fn handle_row_mouse_down(&mut self, display_idx: usize, ev: &MouseDownEvent) {
        let byte = self.hit_test_source_byte(display_idx, ev.position.x);
        match (ev.click_count, ev.modifiers.shift) {
            (3.., _) => {
                let lc = self.snapshot.lines.byte_to_line_col_utf8(byte);
                let line_span = self.snapshot.lines.line_full_span(lc.line);
                self.selection = SourceSelection::new(line_span.start, line_span.end);
                self.dragging_selection = false;
            }
            (2, _) => {
                let (ws, we) = word_span_around(&self.snapshot, byte);
                self.selection = SourceSelection::new(ws, we);
                self.dragging_selection = false;
            }
            (_, true) => {
                self.selection.focus = byte;
                self.dragging_selection = true;
            }
            _ => {
                self.selection = SourceSelection::caret(byte);
                self.dragging_selection = true;
            }
        }
        self.anchor = ScrollAnchor::at_byte(byte);
        self.sync_json_tree_to_raw_byte(byte);
    }

    pub fn handle_row_mouse_move(&mut self, display_idx: usize, ev: &MouseMoveEvent) -> bool {
        if !self.dragging_selection || !ev.dragging() {
            return false;
        }
        let byte = self.hit_test_source_byte(display_idx, ev.position.x);
        if self.selection.focus != byte {
            self.selection.focus = byte;
            return true;
        }
        false
    }

    fn active_selection_span(&self) -> SourceSpan {
        if self.is_showing_json_pretty() {
            self.json_proposal
                .as_ref()
                .and_then(|p| {
                    let sr = self.selection.range();
                    if sr.is_empty() {
                        return None;
                    }
                    let a = p.mapping.raw_to_pretty(sr.start)?.start;
                    let b = p.mapping.raw_to_pretty(sr.end.saturating_sub(1))?.end;
                    Some(SourceSpan::new(a.min(b), a.max(b)))
                })
                .unwrap_or_default()
        } else {
            self.selection.range()
        }
    }

    fn compute_frame_bracket_pair(&self) -> Option<(usize, usize)> {
        if self.is_showing_json_pretty() {
            let prop = self.json_proposal.as_ref()?;
            let pretty_snap = self.json_pretty_snapshot.as_ref()?;
            let pretty_anal = self.json_pretty_analysis.as_ref()?;
            let focus_pretty = prop.mapping.raw_to_pretty(self.selection.focus)?.start;
            let text_cow = pretty_snap.text.as_str();
            find_matching_bracket(&text_cow, focus_pretty, Some(&pretty_anal.tokens))
        } else {
            let text_cow = self.snapshot.text.as_str();
            find_matching_bracket(&text_cow, self.selection.focus, Some(&self.analysis.tokens))
        }
    }

    /// Build overlay descriptors (selection, search hits, bracket pair, caret) for a single `DisplayRow`.
    pub fn build_row_overlay(&self, row: &DisplayRow) -> RowHighlightOverlay {
        let is_pretty = self.is_showing_json_pretty();
        let active_sel = self.active_selection_span();
        let bracket_pair = self.compute_frame_bracket_pair();
        let caret_focus = (self.editable_mode && !is_pretty).then_some(self.selection.focus);
        build_row_overlay_lazy(
            row,
            is_pretty,
            active_sel,
            bracket_pair,
            self.search_result.as_deref(),
            self.active_match_idx,
            self.json_proposal.as_deref(),
            caret_focus,
            &self.ime_preedit,
            self.tab_size,
            self.show_indent_guides,
            if self.wrap { 0.0 } else { self.scroll_x_px },
        )
    }
}

#[allow(clippy::too_many_arguments)]
fn build_row_overlay_lazy(
    row: &DisplayRow,
    is_pretty: bool,
    active_sel: SourceSpan,
    bracket_pair: Option<(usize, usize)>,
    search_result: Option<&SearchResult>,
    active_match_idx: usize,
    json_proposal: Option<&FormatProposal>,
    caret_focus: Option<usize>,
    ime_preedit: &str,
    tab_size: usize,
    show_indent_guides: bool,
    scroll_x_px: f32,
) -> RowHighlightOverlay {
    let selection_disp = if !active_sel.is_empty() && active_sel.overlaps(row.source_span) {
        let s = row.source_byte_to_display_byte(active_sel.start.max(row.source_span.start));
        let e = if active_sel.end > row.source_span.end {
            row.display_text.len() + 1
        } else {
            row.source_byte_to_display_byte(active_sel.end)
        };
        Some((s, e))
    } else {
        None
    };

    let mut search_matches_disp = Vec::new();
    if let Some(sr) = search_result {
        if !sr.matches.is_empty() {
            if !is_pretty {
                let start_idx = sr
                    .matches
                    .partition_point(|m| m.span.end <= row.source_span.start);
                for (i, m) in sr.matches[start_idx..].iter().enumerate() {
                    if m.span.start >= row.source_span.end {
                        break;
                    }
                    if m.span.overlaps(row.source_span) {
                        let s = row
                            .source_byte_to_display_byte(m.span.start.max(row.source_span.start));
                        let e =
                            row.source_byte_to_display_byte(m.span.end.min(row.source_span.end));
                        if e > s {
                            search_matches_disp.push((s, e, start_idx + i == active_match_idx));
                        }
                    }
                }
            } else if let Some(prop) = json_proposal {
                // Map raw byte window covering this Pretty row back to raw matches cleanly.
                let raw_lo = prop
                    .mapping
                    .pretty_to_raw(row.source_span.start)
                    .map(|sp| sp.start);
                let raw_hi = prop
                    .mapping
                    .pretty_to_raw(row.source_span.end.saturating_sub(1))
                    .map(|sp| sp.end);
                if let (Some(lo), Some(hi)) = (raw_lo, raw_hi) {
                    let raw_win = SourceSpan::new(lo.min(hi), lo.max(hi));
                    let start_idx = sr.matches.partition_point(|m| m.span.end <= raw_win.start);
                    for (i, m) in sr.matches[start_idx..].iter().enumerate() {
                        if m.span.start >= raw_win.end {
                            break;
                        }
                        if let Some(ps) = prop.mapping.raw_to_pretty(m.span.start) {
                            if ps.overlaps(row.source_span) {
                                let s = row.source_byte_to_display_byte(
                                    ps.start.max(row.source_span.start),
                                );
                                let e = row
                                    .source_byte_to_display_byte(ps.end.min(row.source_span.end));
                                if e > s {
                                    search_matches_disp.push((
                                        s,
                                        e,
                                        start_idx + i == active_match_idx,
                                    ));
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    let mut bracket_disp = Vec::new();
    if let Some((b0, b1)) = bracket_pair {
        for pos in [b0, b1] {
            if row.source_span.contains(pos) {
                let ds = row.source_byte_to_display_byte(pos);
                let de = row.source_byte_to_display_byte((pos + 1).min(row.source_span.end));
                if de > ds {
                    bracket_disp.push((ds, de));
                }
            }
        }
    }

    let caret_disp = caret_focus.and_then(|focus| {
        row.source_span
            .contains_inclusive(focus)
            .then(|| row.source_byte_to_display_byte(focus))
    });

    RowHighlightOverlay {
        selection_disp,
        search_matches_disp,
        bracket_disp,
        caret_disp,
        ime_preedit: caret_disp
            .and_then(|_| (!ime_preedit.is_empty()).then(|| ime_preedit.to_string())),
        tab_size,
        show_indent_guides,
        scroll_x_px,
    }
}

fn word_span_around(snapshot: &SourceSnapshot, byte: usize) -> (usize, usize) {
    let lc = snapshot.lines.byte_to_line_col_utf8(byte);
    let line_span = snapshot.lines.line_content_span(lc.line, &snapshot.text);
    let line = snapshot.text.slice_bytes(line_span);
    if line.is_empty() {
        return (byte, byte);
    }
    let rel = byte.saturating_sub(line_span.start).min(line.len());
    let chars: Vec<(usize, char)> = line.char_indices().collect();
    if chars.is_empty() {
        return (byte, byte);
    }
    let ci = chars
        .partition_point(|&(idx, _)| idx <= rel)
        .saturating_sub(1)
        .min(chars.len() - 1);
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    let want = is_word(chars[ci].1);
    let mut s = ci;
    while s > 0 && is_word(chars[s - 1].1) == want {
        s -= 1;
    }
    let mut e = ci;
    while e + 1 < chars.len() && is_word(chars[e + 1].1) == want {
        e += 1;
    }
    let start_b = line_span.start + chars[s].0;
    let end_b = line_span.start + chars[e].0 + chars[e].1.len_utf8();
    (start_b, end_b)
}

const ICON_CHEVRON_DOWN: &str = "icons/ui/chevron-down.svg";
const ICON_CHEVRON_RIGHT: &str = "icons/ui/chevron-right.svg";

fn decimal_digit_count(n: usize) -> usize {
    let mut v = n.max(1);
    let mut digits = 0usize;
    while v > 0 {
        v /= 10;
        digits += 1;
    }
    digits
}

/// Compute single-line gutter width for embedded Markdown code blocks so multi-digit line
/// numbers stay right-aligned on one line at every font scale (80%–150%+).
pub fn embedded_code_gutter_width_px(
    max_line_number: usize,
    gutter_font_px: f32,
    ui_scale: f32,
) -> f32 {
    let digits = decimal_digit_count(max_line_number).max(3) as f32;
    (digits * (gutter_font_px * 0.72) + 12.0 * ui_scale.max(0.75))
        .ceil()
        .max(34.0)
}

/// Compute fold chevron SVG size for standalone `CodeSurface` rows so fold indicators remain
/// crisp and legible across all font scales.
pub fn code_fold_icon_size_px(font_size_px: f32, line_height_px: f32) -> f32 {
    (font_size_px * 1.05)
        .clamp(14.0, 22.0)
        .min((line_height_px - 2.0).max(14.0))
}

/// Compute standalone `CodeSurface` gutter width covering line numbers, enlarged fold chevron
/// button, and git marker bar without wrapping or crowding.
pub fn standalone_code_gutter_width_px(
    line_count: usize,
    gutter_font_px: f32,
    fold_btn_w: f32,
    ui_scale: f32,
) -> f32 {
    let digits = decimal_digit_count(line_count).max(3) as f32;
    let s = ui_scale.max(0.75);
    (8.0 * s + digits * (gutter_font_px * 0.72) + 4.0 + fold_btn_w + 3.0 + 4.0).ceil()
}

/// Options for embedded Markdown code block rendering.
#[derive(Debug, Clone)]
pub struct EmbeddedCodeRenderOptions<'a> {
    pub show_line_numbers: bool,
    pub search_query: &'a str,
    pub search_options: SearchOptions,
}

impl Default for EmbeddedCodeRenderOptions<'_> {
    fn default() -> Self {
        Self {
            show_line_numbers: true,
            search_query: "",
            search_options: SearchOptions::default(),
        }
    }
}

/// Render a slice of an embedded Markdown code snippet using the exact same `ShapedCodeLineElement`
/// and `CodeTheme` as standalone files (Doc 05 §8.12 / §8.13).
pub fn render_embedded_code_rows(
    id_prefix: &str,
    snapshot: &SourceSnapshot,
    analysis: &AnalysisSnapshot,
    row_range: Range<usize>,
    parent_line_offset: Option<&[usize]>,
    wrap_columns: Option<usize>,
    theme: &CodeTheme,
) -> Div {
    render_embedded_code_rows_with_options(
        id_prefix,
        snapshot,
        analysis,
        row_range,
        parent_line_offset,
        wrap_columns,
        theme,
        &EmbeddedCodeRenderOptions::default(),
    )
}

/// Render embedded Markdown code rows with optional line numbers, search highlighting, and
/// horizontal scrolling when `wrap_columns.is_none()`.
#[allow(clippy::too_many_arguments)]
pub fn render_embedded_code_rows_with_options(
    id_prefix: &str,
    snapshot: &SourceSnapshot,
    analysis: &AnalysisSnapshot,
    row_range: Range<usize>,
    parent_line_offset: Option<&[usize]>,
    wrap_columns: Option<usize>,
    theme: &CodeTheme,
    opts: &EmbeddedCodeRenderOptions<'_>,
) -> Div {
    let dm = DisplayMap::build(
        snapshot,
        &analysis.folds,
        &FoldMap::default(),
        DisplayConfig {
            wrap_columns,
            tab_size: 4,
            show_whitespace: false,
            max_segment_bytes: crate::display_map::MAX_SEGMENT_SOURCE_BYTES,
        },
    );
    let search_res = if !opts.search_query.is_empty() {
        snaildock_document::search_text(
            snapshot.id,
            snapshot.revision,
            &snapshot.text,
            &snapshot.lines,
            opts.search_query,
            &opts.search_options,
        )
        .ok()
    } else {
        None
    };
    let gutter_font_px = (theme.font_size_px - 1.0).max(9.5);
    let max_shown_line = parent_line_offset
        .and_then(|v| v.iter().copied().max())
        .unwrap_or(snapshot.line_count())
        .max(1);
    let gutter_w = px(embedded_code_gutter_width_px(
        max_shown_line,
        gutter_font_px,
        theme.ui_scale,
    ));

    let mut max_chunk_cols = 0usize;
    let mut rows_col = div().w_full().flex().flex_col();
    for (disp_idx, row) in dm.rows().iter().enumerate() {
        if row.source_line < row_range.start {
            continue;
        }
        if row.source_line >= row_range.end {
            break;
        }
        max_chunk_cols = max_chunk_cols.max(row.visual_cols);
        let shown_line = parent_line_offset
            .and_then(|v| v.get(row.source_line).copied())
            .unwrap_or(row.source_line + 1);
        let gutter = if row.is_continuation {
            SharedString::from("↳")
        } else {
            SharedString::from(format!("{shown_line}"))
        };

        let mut search_matches_disp = Vec::new();
        if let Some(ref sr) = search_res {
            let start_idx = sr
                .matches
                .partition_point(|m| m.span.end <= row.source_span.start);
            for m in &sr.matches[start_idx..] {
                if m.span.start >= row.source_span.end {
                    break;
                }
                if m.span.overlaps(row.source_span) {
                    let s =
                        row.source_byte_to_display_byte(m.span.start.max(row.source_span.start));
                    let e = row.source_byte_to_display_byte(m.span.end.min(row.source_span.end));
                    if e > s {
                        search_matches_disp.push((s, e, false));
                    }
                }
            }
        }

        let line_el = ShapedCodeLineElement::from_display_row(
            disp_idx,
            row,
            &analysis.tokens,
            theme,
            RowHighlightOverlay {
                search_matches_disp,
                show_indent_guides: true,
                ..Default::default()
            },
            None,
        );
        let mut row_div = div()
            .id(SharedString::from(format!("{id_prefix}-r-{disp_idx}")))
            .w_full()
            .h(px(theme.line_height_px))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0));
        if opts.show_line_numbers {
            row_div = row_div.child(
                div()
                    .w(gutter_w)
                    .h_full()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_end()
                    .pr(px(4.0))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .font_family(theme.font_family.clone())
                    .text_size(px(gutter_font_px))
                    .text_color(theme.text_muted)
                    .child(gutter),
            );
        }
        row_div = row_div.child(div().flex_1().min_w(px(0.0)).child(line_el));
        rows_col = rows_col.child(row_div);
    }

    if wrap_columns.is_none() {
        let est_w = (max_chunk_cols as f32 * (theme.font_size_px * 0.64)
            + if opts.show_line_numbers {
                f32::from(gutter_w) + 28.0
            } else {
                20.0
            })
        .ceil();
        div().w_full().min_w(px(0.0)).child(
            div()
                .id(SharedString::from(format!("{id_prefix}-hscroll")))
                .w_full()
                .min_w(px(0.0))
                .overflow_x_scroll()
                .child(rows_col.min_w(px(est_w))),
        )
    } else {
        rows_col
    }
}

/// Render a virtualized standalone code rows list via `gpui::uniform_list`.
/// Callbacks wire row mouse/fold events back to the owning host view without coupling to `snaildock-ui`.
pub fn render_virtualized_code_list<V: 'static>(
    list_id: impl Into<SharedString>,
    state: &CodeSurfaceState,
    theme: &CodeTheme,
    cx: &gpui::Context<V>,
    on_mouse_down: impl Fn(&mut V, usize, &MouseDownEvent, &mut Window, &mut gpui::Context<V>)
        + Clone
        + 'static,
    on_mouse_move: impl Fn(&mut V, usize, &MouseMoveEvent, &mut gpui::Context<V>) + Clone + 'static,
    on_toggle_fold: impl Fn(&mut V, usize, &mut gpui::Context<V>) + Clone + 'static,
) -> AnyElement {
    render_virtualized_code_list_with_hscroll(
        list_id,
        state,
        theme,
        cx,
        on_mouse_down,
        on_mouse_move,
        on_toggle_fold,
        |_, _, _| {},
    )
}

/// Render a virtualized standalone code list with `O(visible_rows)` per-frame lazy overlay
/// computation and native horizontal wheel scrolling when `state.wrap == false`.
#[allow(clippy::too_many_arguments)]
pub fn render_virtualized_code_list_with_hscroll<V: 'static>(
    list_id: impl Into<SharedString>,
    state: &CodeSurfaceState,
    theme: &CodeTheme,
    cx: &gpui::Context<V>,
    on_mouse_down: impl Fn(&mut V, usize, &MouseDownEvent, &mut Window, &mut gpui::Context<V>)
        + Clone
        + 'static,
    on_mouse_move: impl Fn(&mut V, usize, &MouseMoveEvent, &mut gpui::Context<V>) + Clone + 'static,
    on_toggle_fold: impl Fn(&mut V, usize, &mut gpui::Context<V>) + Clone + 'static,
    on_horizontal_scroll: impl Fn(&mut V, f32, &mut gpui::Context<V>) + Clone + 'static,
) -> AnyElement {
    let list_id_ss: SharedString = list_id.into();
    let dm_arc = state.active_display_map_arc();
    let count = dm_arc.row_count();
    let analysis_arc = state.active_analysis_arc();
    let folded_keys = Arc::new(state.fold_map.folded_keys().clone());
    let git_marks = Arc::clone(&state.git_line_marks);
    let geom = Rc::clone(&state.row_geometry);
    let theme_c = theme.clone();
    let is_pretty = state.is_showing_json_pretty();

    // O(1) frame-level precomputations (NEVER clone full rows/tokens/overlays per frame!).
    let active_sel = state.active_selection_span();
    let bracket_pair = state.compute_frame_bracket_pair();
    let search_res_arc = state.search_result.clone();
    let active_match_idx = state.active_match_idx;
    let json_prop_arc = state.json_proposal.clone();
    let caret_focus = (state.editable_mode && !is_pretty).then_some(state.selection.focus);
    let ime_preedit: Arc<str> = Arc::from(state.ime_preedit.as_str());
    let tab_size = state.tab_size;
    let show_indent_guides = state.show_indent_guides;
    let wrap = state.wrap;
    let scroll_x_px = if wrap { 0.0 } else { state.scroll_x_px };

    let active_line = state
        .snapshot
        .lines
        .byte_to_line_col_utf8(state.selection.focus)
        .line;

    let gutter_font_px = (theme.font_size_px - 1.0).max(9.5);
    let fold_icon_px = code_fold_icon_size_px(theme.font_size_px, theme.line_height_px);
    let fold_btn_w = (fold_icon_px + 4.0).round();
    let gutter_w = px(standalone_code_gutter_width_px(
        state.active_snapshot().line_count().max(1),
        gutter_font_px,
        fold_btn_w,
        theme.ui_scale,
    ));

    let proc = cx.processor(move |_, range: Range<usize>, _, cx| {
        let mut out = Vec::with_capacity(range.len());
        for disp_idx in range {
            let Some(row) = dm_arc.row(disp_idx) else {
                continue;
            };
            let src_line = row.source_line;
            let fold_region = (!row.is_continuation && !is_pretty)
                .then(|| analysis_arc.folds.region_starting_at(src_line))
                .flatten();
            let is_folded = fold_region.is_some_and(|f| folded_keys.contains(&f.key));

            let git_mark = (!is_pretty)
                .then(|| git_marks.get(&(src_line + 1)).copied())
                .flatten();
            let git_color = match git_mark {
                Some('+') => theme_c.ready,
                Some('~') => theme_c.warning,
                Some('-') => theme_c.danger,
                _ => gpui::transparent_black(),
            };

            let is_active_row = !is_pretty && src_line == active_line;
            let line_num_text = if row.is_continuation {
                SharedString::from("↳")
            } else {
                SharedString::from(format!("{}", src_line + 1))
            };

            let overlay = build_row_overlay_lazy(
                row,
                is_pretty,
                active_sel,
                bracket_pair,
                search_res_arc.as_deref(),
                active_match_idx,
                json_prop_arc.as_deref(),
                caret_focus,
                &ime_preedit,
                tab_size,
                show_indent_guides,
                scroll_x_px,
            );
            let line_el = ShapedCodeLineElement::from_display_row(
                disp_idx,
                row,
                &analysis_arc.tokens,
                &theme_c,
                overlay,
                Some(Rc::clone(&geom)),
            );

            let on_dn = on_mouse_down.clone();
            let on_mv = on_mouse_move.clone();
            let on_fd = on_toggle_fold.clone();

            let fold_icon_color = if is_folded {
                theme_c.accent
            } else {
                theme_c.text_secondary
            };
            let fold_btn = div()
                .id(SharedString::from(format!("code-fold-{disp_idx}")))
                .w(px(fold_btn_w))
                .h(px((theme_c.line_height_px - 2.0).max(16.0)))
                .flex_shrink_0()
                .rounded(px(3.0))
                .flex()
                .items_center()
                .justify_center()
                .when(fold_region.is_some(), |el| {
                    let icon_path = if is_folded {
                        ICON_CHEVRON_RIGHT
                    } else {
                        ICON_CHEVRON_DOWN
                    };
                    el.cursor_pointer()
                        .hover(|s| s.bg(theme_c.row_hover_bg))
                        .on_click(cx.listener(move |v, _: &ClickEvent, _, cx| {
                            on_fd(v, src_line, cx);
                        }))
                        .child(
                            svg()
                                .path(icon_path)
                                .size(px(fold_icon_px))
                                .text_color(fold_icon_color),
                        )
                });

            let row_el = div()
                .id(SharedString::from(format!("code-row-{disp_idx}")))
                .w_full()
                .h(px(theme_c.line_height_px))
                .flex()
                .flex_row()
                .items_center()
                .bg(if is_active_row {
                    theme_c.row_hover_bg
                } else {
                    gpui::transparent_black()
                })
                .child(
                    div()
                        .w(gutter_w)
                        .h_full()
                        .flex_shrink_0()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_end()
                        .gap(px(2.0))
                        .pr(px(4.0))
                        .bg(theme_c.gutter_bg)
                        .border_r_1()
                        .border_color(theme_c.border_subtle)
                        .child(
                            div()
                                .flex_shrink_0()
                                .whitespace_nowrap()
                                .font_family(theme_c.font_family.clone())
                                .text_size(px(gutter_font_px))
                                .text_color(if is_active_row {
                                    theme_c.accent
                                } else {
                                    theme_c.text_muted
                                })
                                .child(line_num_text),
                        )
                        .child(fold_btn)
                        .child(
                            div()
                                .w(px(2.5))
                                .h(px((theme_c.line_height_px - 4.0).max(10.0)))
                                .flex_shrink_0()
                                .rounded(px(1.0))
                                .bg(git_color),
                        ),
                )
                .child(
                    div()
                        .id(SharedString::from(format!("code-text-area-{disp_idx}")))
                        .flex_1()
                        .min_w(px(0.0))
                        .h_full()
                        .pl(px(8.0))
                        .overflow_hidden()
                        .cursor_text()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |v, ev: &MouseDownEvent, w, cx| {
                                on_dn(v, disp_idx, ev, w, cx);
                            }),
                        )
                        .on_mouse_move(cx.listener(move |v, ev: &MouseMoveEvent, _, cx| {
                            on_mv(v, disp_idx, ev, cx);
                        }))
                        .child(line_el),
                );
            out.push(row_el.into_any_element());
        }
        out
    });

    let list_el = uniform_list(list_id_ss.clone(), count, proc)
        .size_full()
        .track_scroll(state.scroll_handle.clone());

    let char_w = (theme.font_size_px * 0.62).max(6.0);
    let max_x = state.max_scroll_x_px(char_w);
    let line_h = px(theme.line_height_px);
    let show_hbar = !wrap && max_x > 1.0;

    let mut container = div()
        .id(SharedString::from(format!("{list_id_ss}-wrap")))
        .size_full()
        .flex()
        .flex_col()
        .overflow_hidden()
        .when(!wrap, |el| {
            let on_hs = on_horizontal_scroll.clone();
            el.on_scroll_wheel(cx.listener(move |v, ev: &ScrollWheelEvent, _, cx| {
                let (dx, dy) = match ev.delta {
                    ScrollDelta::Pixels(p) => (f32::from(p.x), f32::from(p.y)),
                    ScrollDelta::Lines(l) => {
                        (l.x * f32::from(line_h) * 2.0, l.y * f32::from(line_h))
                    }
                };
                // Natural macOS horizontal swipe OR Shift+Wheel scrolls horizontally.
                let horiz_delta = if dx.abs() > 0.5 {
                    -dx
                } else if ev.modifiers.shift && dy.abs() > 0.5 {
                    -dy
                } else {
                    0.0
                };
                if horiz_delta.abs() > 0.5 {
                    on_hs(v, horiz_delta, cx);
                }
            }))
        })
        .child(div().flex_1().min_h(px(0.0)).w_full().child(list_el));

    if show_hbar {
        let ratio = (scroll_x_px / max_x).clamp(0.0, 1.0);
        let visible_w = (state.viewport_width_px - 96.0).max(200.0);
        let thumb_frac = (visible_w / (visible_w + max_x)).clamp(0.08, 0.92);
        let lead_frac = ratio * (1.0 - thumb_frac);
        let on_left = on_horizontal_scroll.clone();
        let on_right = on_horizontal_scroll;
        container = container.child(
            div()
                .w_full()
                .h(px(9.0))
                .flex_shrink_0()
                .bg(theme.gutter_bg)
                .border_t_1()
                .border_color(theme.border_subtle)
                .flex()
                .flex_row()
                .items_center()
                .child(
                    div()
                        .id(SharedString::from(format!("{list_id_ss}-hscroll-left")))
                        .w(gpui::relative(lead_frac))
                        .h_full()
                        .cursor_pointer()
                        .on_click(cx.listener(move |v, _: &ClickEvent, _, cx| {
                            on_left(v, -180.0, cx);
                        })),
                )
                .child(
                    div()
                        .w(gpui::relative(thumb_frac))
                        .h(px(5.0))
                        .rounded(px(2.5))
                        .bg(theme.border_active),
                )
                .child(
                    div()
                        .id(SharedString::from(format!("{list_id_ss}-hscroll-right")))
                        .flex_1()
                        .h_full()
                        .cursor_pointer()
                        .on_click(cx.listener(move |v, _: &ClickEvent, _, cx| {
                            on_right(v, 180.0, cx);
                        })),
                ),
        );
    }

    container.into_any_element()
}

/// Render the virtualized JSON Tree side/full panel with lazy array pagination and duplicate key badges.
pub fn render_json_tree_panel<V: 'static>(
    state: &CodeSurfaceState,
    theme: &CodeTheme,
    cx: &gpui::Context<V>,
    on_select_node: impl Fn(&mut V, JsonNodeId, &mut gpui::Context<V>) + Clone + 'static,
    on_toggle_node: impl Fn(&mut V, JsonNodeId, &mut gpui::Context<V>) + Clone + 'static,
    on_load_more: impl Fn(&mut V, JsonNodeId, usize, &mut gpui::Context<V>) + Clone + 'static,
    on_copy_node: impl Fn(&mut V, JsonNodeId, bool, &mut gpui::Context<V>) + Clone + 'static,
) -> AnyElement {
    let rows = Arc::clone(&state.json_tree_rows);
    let selected = state.json_tree_state.selected_node;
    let count = rows.len();
    let theme_c = theme.clone();
    let row_h = (22.0 * theme.ui_scale).round().max(18.0);

    let proc = cx.processor(move |_, range: Range<usize>, _, cx| {
        let mut out = Vec::with_capacity(range.len());
        for idx in range {
            let Some(row) = rows.get(idx) else {
                continue;
            };
            let indent = px((row.depth as f32) * 14.0 * theme_c.ui_scale + 8.0);
            let is_sel = selected == Some(row.node_id) && row.load_more_for.is_none();
            let node_id = row.node_id;

            if let Some((arr_id, next_lim)) = row.load_more_for {
                let lm = on_load_more.clone();
                let btn = div()
                    .id(SharedString::from(format!("json-tree-more-{idx}")))
                    .w_full()
                    .h(px(row_h))
                    .pl(indent)
                    .flex()
                    .items_center()
                    .cursor_pointer()
                    .text_size(px(11.0 * theme_c.ui_scale))
                    .text_color(theme_c.accent)
                    .hover(|s| s.bg(theme_c.row_hover_bg))
                    .on_click(cx.listener(move |v, _: &ClickEvent, _, cx| {
                        lm(v, arr_id, next_lim, cx);
                    }))
                    .child(format!("{} ({})", row.key_label, row.type_badge));
                out.push(btn.into_any_element());
                continue;
            }

            let on_sel = on_select_node.clone();
            let on_tog = on_toggle_node.clone();
            let on_cp = on_copy_node.clone();
            let is_exp = row.is_expandable;
            let is_expanded = row.is_expanded;
            let tree_icon_px = (13.0 * theme_c.ui_scale).clamp(12.0, 18.0);
            let dup_badge = row.duplicate_occurrence.map(|occ| {
                div()
                    .px(px(4.0))
                    .rounded(px(3.0))
                    .bg(theme_c.search_match_bg)
                    .text_size(px(9.5 * theme_c.ui_scale))
                    .text_color(theme_c.warning)
                    .child(format!("dup#{}", occ + 1))
            });

            let item = div()
                .id(SharedString::from(format!("json-tree-row-{idx}")))
                .w_full()
                .h(px(row_h))
                .pl(indent)
                .pr(px(8.0))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .bg(if is_sel {
                    theme_c.row_active_bg
                } else {
                    gpui::transparent_black()
                })
                .hover(|s| s.bg(theme_c.row_hover_bg))
                .cursor_pointer()
                .on_click(cx.listener(move |v, _: &ClickEvent, _, cx| {
                    on_sel(v, node_id, cx);
                }))
                .child(
                    div()
                        .id(SharedString::from(format!("json-tree-exp-{idx}")))
                        .w(px((tree_icon_px + 4.0).round()))
                        .h_full()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(11.0 * theme_c.ui_scale))
                        .text_color(theme_c.text_muted)
                        .when(is_exp, |el| {
                            let icon_path = if is_expanded {
                                ICON_CHEVRON_DOWN
                            } else {
                                ICON_CHEVRON_RIGHT
                            };
                            el.on_click(cx.listener(move |v, _: &ClickEvent, _, cx| {
                                cx.stop_propagation();
                                on_tog(v, node_id, cx);
                            }))
                            .child(
                                svg()
                                    .path(icon_path)
                                    .size(px(tree_icon_px))
                                    .text_color(theme_c.text_secondary),
                            )
                        })
                        .when(!is_exp, |el| el.child("·")),
                )
                .child(
                    div()
                        .font_family(theme_c.font_family.clone())
                        .text_size(px(11.5 * theme_c.ui_scale))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme_c.info)
                        .child(row.key_label.clone()),
                )
                .children(dup_badge)
                .child(
                    div()
                        .px(px(4.0))
                        .rounded(px(3.0))
                        .bg(theme_c.card_bg)
                        .text_size(px(9.5 * theme_c.ui_scale))
                        .text_color(theme_c.text_muted)
                        .child(row.type_badge.clone()),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .font_family(theme_c.font_family.clone())
                        .text_size(px(11.0 * theme_c.ui_scale))
                        .text_color(theme_c.text_secondary)
                        .child(row.value_preview.clone()),
                )
                .child(
                    div()
                        .id(SharedString::from(format!("json-tree-cp-{idx}")))
                        .px(px(5.0))
                        .py(px(1.0))
                        .rounded(px(3.0))
                        .bg(theme_c.card_bg)
                        .text_size(px(9.5 * theme_c.ui_scale))
                        .text_color(theme_c.text_muted)
                        .hover(|s| s.text_color(theme_c.text_primary))
                        .on_click(cx.listener(move |v, _: &ClickEvent, _, cx| {
                            cx.stop_propagation();
                            on_cp(v, node_id, false, cx);
                        }))
                        .child("复制"),
                );
            out.push(item.into_any_element());
        }
        out
    });

    uniform_list("json-tree-virtual-list", count, proc)
        .size_full()
        .track_scroll(state.tree_scroll_handle.clone())
        .into_any_element()
}

/// Render the virtualized Outline / Symbols side panel.
pub fn render_outline_panel<V: 'static>(
    state: &CodeSurfaceState,
    theme: &CodeTheme,
    cx: &gpui::Context<V>,
    on_jump_byte: impl Fn(&mut V, usize, &mut gpui::Context<V>) + Clone + 'static,
) -> AnyElement {
    let syms = Arc::new(state.analysis.symbols.symbols().to_vec());
    let active_sym_id = state
        .analysis
        .symbols
        .enclosing_symbol(state.selection.focus)
        .map(|s| s.id);
    let count = syms.len();
    let theme_c = theme.clone();
    let row_h = (22.0 * theme.ui_scale).round().max(18.0);

    let proc = cx.processor(move |_, range: Range<usize>, _, cx| {
        let mut out = Vec::with_capacity(range.len());
        for idx in range {
            let Some(sym) = syms.get(idx) else {
                continue;
            };
            let is_act = active_sym_id == Some(sym.id);
            let target = sym.selection.start;
            let on_j = on_jump_byte.clone();
            let row = div()
                .id(SharedString::from(format!("outline-sym-{idx}")))
                .w_full()
                .h(px(row_h))
                .pl(px((sym.depth as f32) * 12.0 + 8.0))
                .pr(px(8.0))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(5.0))
                .bg(if is_act {
                    theme_c.row_active_bg
                } else {
                    gpui::transparent_black()
                })
                .hover(|s| s.bg(theme_c.row_hover_bg))
                .cursor_pointer()
                .on_click(cx.listener(move |v, _: &ClickEvent, _, cx| {
                    on_j(v, target, cx);
                }))
                .child(
                    div()
                        .px(px(4.0))
                        .rounded(px(3.0))
                        .bg(theme_c.card_bg)
                        .text_size(px(9.5 * theme_c.ui_scale))
                        .text_color(theme_c.purple)
                        .child(sym.kind.badge()),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .font_family(theme_c.font_family.clone())
                        .text_size(px(11.0 * theme_c.ui_scale))
                        .text_color(if is_act {
                            theme_c.accent
                        } else {
                            theme_c.text_primary
                        })
                        .child(sym.name.clone()),
                )
                .child(
                    div()
                        .text_size(px(9.5 * theme_c.ui_scale))
                        .text_color(theme_c.text_muted)
                        .child(format!("L{}", sym.start_line + 1)),
                );
            out.push(row.into_any_element());
        }
        out
    });

    uniform_list("code-outline-virtual-list", count, proc)
        .size_full()
        .track_scroll(state.outline_scroll_handle.clone())
        .into_any_element()
}
