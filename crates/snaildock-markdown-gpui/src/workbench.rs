//! Native GPUI Markdown workbench state and virtualized renderer (Doc 05 §8 & §2.4).
//!
//! Shares `snaildock-code` highlighting and `snaildock-code-gpui` embedded code rows;
//! renders real RaTeX equations, Merman Mermaid diagrams (with zoom/source/error diagnostics),
//! shared-column tables, recursive quotes/alerts/lists, and TOC/search/anchor navigation.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use gpui::{
    div, img, list, prelude::*, px, svg, AnyElement, ClickEvent, Div, FontWeight, ListAlignment,
    ListOffset, ListState, MouseButton, MouseDownEvent, ObjectFit, RenderImage, SharedString,
};
use snaildock_code::{
    format_json_strict, shared_code_engine, AnalysisSnapshot, IndentStyle, LanguageId,
};
use snaildock_code_gpui::{render_embedded_code_rows_with_options, EmbeddedCodeRenderOptions};
use snaildock_document::{
    CancellationToken, ContentDigest, LinkTarget, NewlineStyle, ResourceBudget, Revision,
    ScrollAnchor, SearchOptions, SourceSelection, SourceSnapshot, SourceSpan, ViewId,
};
use snaildock_markdown::{
    inlines_plain_text, resolve_safe_local_resource, AlertKind, Block, BlockKind, CodeSnippet,
    DiagramRenderOutput, Inline, InlineKind, MarkdownDocumentSnapshot, MathEngine,
    MathRenderOutput, MathSource, MermaidEngine, NodeId, TableAlign,
};

use crate::paragraph::{prepare_inline_math, render_rich_inlines_ext, PreparedInlineMath};
use crate::projection::{
    build_view_projection_with_folds, compute_table_min_width_px, heading_section_block_count,
    map_source_byte_to_projected_index, ProjectedBlockItem, ProjectedItemKind,
};
use crate::render_image::raster_to_render_image;
use crate::theme::MarkdownTheme;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DiagramCamera {
    pub zoom: f32,
    pub show_source: bool,
    pub fit_mode: bool,
    pub pan_x: f32,
    pub pan_y: f32,
}

impl Default for DiagramCamera {
    fn default() -> Self {
        Self {
            zoom: 1.0,
            show_source: false,
            fit_mode: true,
            pan_x: 0.0,
            pan_y: 0.0,
        }
    }
}

/// Prepared UI-thread GPU `RenderImage` bundle for a Mermaid diagram.
#[derive(Clone)]
pub struct PreparedDiagram {
    pub output: Arc<DiagramRenderOutput>,
    pub image: Arc<RenderImage>,
}

/// Prepared UI-thread GPU `RenderImage` bundle for a display equation.
#[derive(Clone)]
pub struct PreparedEquation {
    pub output: Arc<MathRenderOutput>,
    pub image: Arc<RenderImage>,
}

/// Actions emitted by interactive Markdown preview elements for the host adapter to execute.
#[derive(Debug, Clone)]
pub enum MarkdownAction {
    CopyText {
        text: String,
        label: String,
    },
    OpenLink(LinkTarget),
    JumpToAnchor(String),
    JumpToFootnote(String),
    JumpToFootnoteRef(String),
    ToggleCodeFold(NodeId),
    ToggleCodeJsonPretty(NodeId),
    ToggleCodeWrap,
    ToggleCodeLineNumbers,
    ToggleHeadingCollapse(NodeId),
    SelectBlockSpan {
        span: SourceSpan,
        extend: bool,
    },
    OpenStandaloneCode {
        language: LanguageId,
        content: String,
        title: String,
    },
    DiagramZoom {
        node_id: NodeId,
        digest: ContentDigest,
        delta: f32, // 0.0 = 100% actual size
    },
    DiagramFit {
        node_id: NodeId,
        digest: ContentDigest,
    },
    DiagramPan {
        node_id: NodeId,
        digest: ContentDigest,
        dx: f32,
        dy: f32,
    },
    DiagramRetry(NodeId),
    DiagramToggleSource {
        node_id: NodeId,
        digest: ContentDigest,
    },
    ToggleDetails(NodeId),
    OpenImageLightbox {
        path: PathBuf,
        caption: String,
    },
    RequestRemoteImage {
        url: String,
        caption: String,
    },
    ToggleTaskCheckbox {
        item_span: SourceSpan,
        currently_checked: bool,
    },
}

/// Per-`ViewId` Markdown presentation state (never owns a second writable source buffer).
pub struct MarkdownViewState {
    pub view_id: ViewId,
    pub doc: Arc<MarkdownDocumentSnapshot>,
    pub list_state: ListState,
    pub projection: Vec<ProjectedBlockItem>,
    pub active_toc_idx: usize,
    pub scroll_anchor: ScrollAnchor,
    pub selection: SourceSelection,
    pub folded_code_nodes: HashSet<NodeId>,
    pub collapsed_heading_nodes: HashSet<NodeId>,
    pub json_fence_pretty_nodes: HashSet<NodeId>,
    pub json_fence_pretty_cache:
        HashMap<NodeId, Result<(Arc<SourceSnapshot>, Arc<AnalysisSnapshot>), String>>,
    pub expanded_details_nodes: HashSet<NodeId>,
    pub diagram_cameras: HashMap<(NodeId, ContentDigest), DiagramCamera>,
    pub code_analyses: HashMap<NodeId, Arc<AnalysisSnapshot>>,
    pub code_snapshots: HashMap<NodeId, Arc<SourceSnapshot>>,
    pub equation_cache: HashMap<NodeId, Result<PreparedEquation, String>>,
    pub inline_math_cache: HashMap<SourceSpan, Result<PreparedInlineMath, String>>,
    pub diagram_cache: HashMap<NodeId, Result<PreparedDiagram, String>>,
    pub last_theme_tag: u64,
    pub artifacts_prepared_for_revision: Option<Revision>,
    pub last_avail_width: f32,
    pub code_wrap: bool,
    pub show_code_line_numbers: bool,
    pub search_query: String,
    pub search_options: SearchOptions,
    pub search_matches: Vec<(SourceSpan, usize)>,
    pub active_search_idx: usize,
    pub split_sync_token: u64,
    pub markdown_file_path: Option<PathBuf>,
    pub authorized_root: Option<PathBuf>,
}

impl MarkdownViewState {
    pub fn new(
        view_id: ViewId,
        doc: Arc<MarkdownDocumentSnapshot>,
        markdown_file_path: Option<PathBuf>,
        authorized_root: Option<PathBuf>,
    ) -> Self {
        let projection =
            build_view_projection_with_folds(&doc, &HashSet::new(), &HashSet::new(), 760.0);
        let list_state = ListState::new(projection.len(), ListAlignment::Top, px(640.0));
        Self {
            view_id,
            doc,
            list_state,
            projection,
            active_toc_idx: 0,
            scroll_anchor: ScrollAnchor::at_byte(0),
            selection: SourceSelection::caret(0),
            folded_code_nodes: HashSet::new(),
            collapsed_heading_nodes: HashSet::new(),
            json_fence_pretty_nodes: HashSet::new(),
            json_fence_pretty_cache: HashMap::new(),
            expanded_details_nodes: HashSet::new(),
            diagram_cameras: HashMap::new(),
            code_analyses: HashMap::new(),
            code_snapshots: HashMap::new(),
            equation_cache: HashMap::new(),
            inline_math_cache: HashMap::new(),
            diagram_cache: HashMap::new(),
            last_theme_tag: 0,
            artifacts_prepared_for_revision: None,
            last_avail_width: 760.0,
            code_wrap: false,
            show_code_line_numbers: true,
            search_query: String::new(),
            search_options: SearchOptions::default(),
            search_matches: Vec::new(),
            active_search_idx: 0,
            split_sync_token: 0,
            markdown_file_path,
            authorized_root,
        }
    }

    pub fn replace_document(
        &mut self,
        doc: Arc<MarkdownDocumentSnapshot>,
        avail_width: f32,
        preserve_scroll: bool,
    ) {
        let prev_top = self.list_state.logical_scroll_top();
        let prev_anchor_byte = self
            .projection
            .get(prev_top.item_ix)
            .map(|it| it.source_span.start)
            .unwrap_or(self.scroll_anchor.byte);

        self.doc = doc;
        self.last_avail_width = avail_width.max(320.0);
        self.projection = build_view_projection_with_folds(
            &self.doc,
            &self.folded_code_nodes,
            &self.collapsed_heading_nodes,
            self.last_avail_width,
        );
        self.code_analyses.clear();
        self.code_snapshots.clear();
        self.json_fence_pretty_cache.clear();
        self.equation_cache.clear();
        self.inline_math_cache.clear();
        self.diagram_cache.clear();
        self.last_theme_tag = 0;
        self.artifacts_prepared_for_revision = None;

        self.list_state.reset(self.projection.len());
        if preserve_scroll && !self.projection.is_empty() {
            let target_ix = map_source_byte_to_projected_index(&self.projection, prev_anchor_byte)
                .min(self.projection.len() - 1);
            self.list_state.scroll_to(ListOffset {
                item_ix: target_ix,
                offset_in_item: px(0.0),
            });
            let blk = self.projection[target_ix].block_index;
            self.active_toc_idx = self.doc.outline.active_index_for_block(blk);
            self.scroll_anchor =
                ScrollAnchor::at_byte(self.projection[target_ix].source_span.start);
        } else {
            self.active_toc_idx = 0;
            self.scroll_anchor = ScrollAnchor::at_byte(0);
        }
        if !self.search_query.is_empty() {
            self.run_search();
        }
    }

    pub fn rebuild_projection_preserving_anchor(&mut self, avail_width: f32) {
        let top = self.list_state.logical_scroll_top();
        let anchor_byte = self
            .projection
            .get(top.item_ix)
            .map(|it| it.source_span.start)
            .unwrap_or(self.scroll_anchor.byte);
        self.last_avail_width = avail_width.max(320.0);
        self.projection = build_view_projection_with_folds(
            &self.doc,
            &self.folded_code_nodes,
            &self.collapsed_heading_nodes,
            self.last_avail_width,
        );
        self.list_state.reset(self.projection.len());
        if !self.projection.is_empty() {
            let ix = map_source_byte_to_projected_index(&self.projection, anchor_byte)
                .min(self.projection.len() - 1);
            self.list_state.scroll_to(ListOffset {
                item_ix: ix,
                offset_in_item: px(0.0),
            });
            self.scroll_anchor = ScrollAnchor::at_byte(self.projection[ix].source_span.start);
        }
    }

    /// Refresh `scroll_anchor` and `active_toc_idx` from the live `ListState` scroll position.
    pub fn update_scroll_anchor_from_list(&mut self) -> Option<usize> {
        let top = self.list_state.logical_scroll_top();
        let item = self.projection.get(top.item_ix)?;
        self.scroll_anchor = ScrollAnchor::at_byte(item.source_span.start);
        self.active_toc_idx = self.doc.outline.active_index_for_block(item.block_index);
        Some(item.source_span.start)
    }

    /// Compute `(word_or_cjk_count, estimated_reading_minutes, diagnostic_count)` for status bar.
    pub fn document_stats(&self) -> (usize, usize, usize) {
        let txt = self.doc.text_projection.text.as_str();
        let mut units = 0usize;
        let mut in_word = false;
        for ch in txt.chars() {
            let is_cjk = matches!(
                ch as u32,
                0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0x3000..=0x30FF | 0xAC00..=0xD7AF
            );
            if is_cjk {
                units += 1;
                in_word = false;
            } else if ch.is_alphanumeric() {
                if !in_word {
                    units += 1;
                    in_word = true;
                }
            } else {
                in_word = false;
            }
        }
        let mins = ((units + 249) / 250).max(usize::from(units > 0));
        let math_errs = self.equation_cache.values().filter(|r| r.is_err()).count()
            + self
                .inline_math_cache
                .values()
                .filter(|r| r.is_err())
                .count();
        let diag_errs = self.diagram_cache.values().filter(|r| r.is_err()).count();
        let total_diags = self.doc.diagnostics.len() + math_errs + diag_errs;
        (units, mins, total_diags)
    }

    /// Ensure code syntax highlighting, RaTeX math, and Merman diagrams are prepared for current theme.
    pub fn ensure_artifacts_for_theme(
        &mut self,
        theme: &MarkdownTheme,
        scale_factor: f32,
        budget: &ResourceBudget,
    ) {
        let tag = theme.theme_cache_tag_for_scale(scale_factor);
        if self.last_theme_tag == tag
            && self.artifacts_prepared_for_revision == Some(self.doc.source.revision)
        {
            return;
        }
        self.last_theme_tag = tag;
        self.artifacts_prepared_for_revision = Some(self.doc.source.revision);
        self.equation_cache.clear();
        self.inline_math_cache.clear();
        self.diagram_cache.clear();

        let engine = shared_code_engine();
        let cancel = CancellationToken::new();
        let doc = Arc::clone(&self.doc);
        let dark = !theme.is_light;
        let math_color = theme.text_primary_rgb;
        let body_fs = theme.body_font_size;

        for block in &doc.blocks {
            self.prepare_block_artifacts(
                block,
                &engine,
                dark,
                math_color,
                body_fs,
                scale_factor,
                budget,
                &cancel,
            );
        }
        // Re-populate any active JSON pretty fence caches after document replacement.
        let pretty_ids: Vec<NodeId> = self.json_fence_pretty_nodes.iter().copied().collect();
        for nid in pretty_ids {
            self.ensure_json_fence_pretty(nid, budget);
        }
    }

    /// Compute and cache strict lossless JSON Pretty formatting for a `json` code fence.
    pub fn ensure_json_fence_pretty(&mut self, node_id: NodeId, budget: &ResourceBudget) {
        if self.json_fence_pretty_cache.contains_key(&node_id) {
            return;
        }
        let Some(snippet) = find_code_snippet_in_blocks(&self.doc.blocks, node_id) else {
            return;
        };
        let cancel = CancellationToken::new();
        let res = format_json_strict(
            &snippet.text,
            snippet.revision,
            IndentStyle::Spaces(2),
            NewlineStyle::Lf,
            false,
            budget,
            &cancel,
        )
        .map_err(|e| e.to_string())
        .map(|(_, prop)| {
            let snap = Arc::new(SourceSnapshot::from_utf8(
                snippet.parent,
                self.doc.source.scope.clone(),
                snippet.revision,
                prop.formatted_text,
            ));
            let anal =
                Arc::new(shared_code_engine().analyze(&snap, LanguageId::Json, *budget, &cancel));
            (snap, anal)
        });
        self.json_fence_pretty_cache.insert(node_id, res);
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare_block_artifacts(
        &mut self,
        block: &Block,
        code_engine: &snaildock_code::CodeEngine,
        dark: bool,
        math_color: u32,
        body_fs: f32,
        scale_factor: f32,
        budget: &ResourceBudget,
        cancel: &CancellationToken,
    ) {
        match &block.kind {
            BlockKind::Code(snippet) => {
                self.ensure_code_snippet_analysis(snippet, code_engine, budget, cancel);
            }
            BlockKind::Equation(m) => {
                let res = MathEngine::render_cached(
                    &m.latex,
                    true,
                    (body_fs * 1.18).clamp(13.0, 32.0),
                    math_color,
                    scale_factor,
                    budget,
                    cancel,
                )
                .map_err(|e| e.to_string())
                .and_then(|out| {
                    let img = raster_to_render_image(&out.raster)
                        .ok_or_else(|| "failed to build RenderImage for equation".to_string())?;
                    Ok(PreparedEquation {
                        output: out,
                        image: img,
                    })
                });
                self.equation_cache.insert(block.id, res);
            }
            BlockKind::Diagram(d) => {
                let res = MermaidEngine::render_cached(
                    &d.source,
                    dark,
                    scale_factor,
                    Some(1200.0),
                    budget,
                    cancel,
                )
                .map_err(|e| e.to_string())
                .and_then(|out| {
                    let img = raster_to_render_image(&out.raster)
                        .ok_or_else(|| "failed to build RenderImage for diagram".to_string())?;
                    Ok(PreparedDiagram {
                        output: out,
                        image: img,
                    })
                });
                self.diagram_cache.insert(block.id, res);
            }
            BlockKind::Paragraph(inlines)
            | BlockKind::Heading {
                children: inlines, ..
            } => {
                self.prepare_inline_math(
                    inlines,
                    math_color,
                    body_fs,
                    scale_factor,
                    budget,
                    cancel,
                );
            }
            BlockKind::Table(tbl) => {
                for cell in &tbl.header {
                    self.prepare_inline_math(
                        &cell.inlines,
                        math_color,
                        body_fs,
                        scale_factor,
                        budget,
                        cancel,
                    );
                }
                for row in &tbl.rows {
                    for cell in &row.cells {
                        self.prepare_inline_math(
                            &cell.inlines,
                            math_color,
                            body_fs,
                            scale_factor,
                            budget,
                            cancel,
                        );
                    }
                }
            }
            BlockKind::Quote(ch)
            | BlockKind::Alert { children: ch, .. }
            | BlockKind::FootnoteDefinition { children: ch, .. }
            | BlockKind::Details { children: ch, .. } => {
                for sub in ch {
                    self.prepare_block_artifacts(
                        sub,
                        code_engine,
                        dark,
                        math_color,
                        body_fs,
                        scale_factor,
                        budget,
                        cancel,
                    );
                }
            }
            BlockKind::List { items, .. } => {
                for it in items {
                    for sub in &it.children {
                        self.prepare_block_artifacts(
                            sub,
                            code_engine,
                            dark,
                            math_color,
                            body_fs,
                            scale_factor,
                            budget,
                            cancel,
                        );
                    }
                }
            }
            BlockKind::Rule | BlockKind::Unsupported { .. } => {}
        }
    }

    fn ensure_code_snippet_analysis(
        &mut self,
        snippet: &CodeSnippet,
        code_engine: &snaildock_code::CodeEngine,
        budget: &ResourceBudget,
        cancel: &CancellationToken,
    ) {
        if self.code_analyses.contains_key(&snippet.node) {
            return;
        }
        let snap = Arc::new(snaildock_document::SourceSnapshot::from_utf8(
            snippet.parent,
            self.doc.source.scope.clone(),
            snippet.revision,
            snippet.text.clone(),
        ));
        let anal = Arc::new(code_engine.analyze(&snap, snippet.language.clone(), *budget, cancel));
        self.code_snapshots.insert(snippet.node, snap);
        self.code_analyses.insert(snippet.node, anal);
    }

    fn prepare_inline_math(
        &mut self,
        inlines: &[Inline],
        math_color: u32,
        body_fs: f32,
        scale_factor: f32,
        budget: &ResourceBudget,
        cancel: &CancellationToken,
    ) {
        for inl in inlines {
            match &inl.kind {
                InlineKind::Math(m) => {
                    if self.inline_math_cache.contains_key(&m.raw_span) {
                        continue;
                    }
                    let res = MathEngine::render_cached(
                        &m.latex,
                        m.display_mode,
                        body_fs,
                        math_color,
                        scale_factor,
                        budget,
                        cancel,
                    )
                    .map_err(|e| e.to_string())
                    .and_then(|out| {
                        let img = raster_to_render_image(&out.raster)
                            .ok_or_else(|| "inline math raster failed".to_string())?;
                        Ok(prepare_inline_math(m.clone(), &out, img))
                    });
                    self.inline_math_cache.insert(m.raw_span, res);
                }
                InlineKind::Strong(ch)
                | InlineKind::Emphasis(ch)
                | InlineKind::Strike(ch)
                | InlineKind::Superscript(ch)
                | InlineKind::Subscript(ch)
                | InlineKind::Link { children: ch, .. } => {
                    self.prepare_inline_math(ch, math_color, body_fs, scale_factor, budget, cancel);
                }
                _ => {}
            }
        }
    }

    pub fn scroll_to_source_byte(&mut self, byte: usize) {
        if self.projection.is_empty() {
            return;
        }
        let ix = map_source_byte_to_projected_index(&self.projection, byte)
            .min(self.projection.len() - 1);
        self.list_state.scroll_to(ListOffset {
            item_ix: ix,
            offset_in_item: px(0.0),
        });
        let blk = self.projection[ix].block_index;
        self.active_toc_idx = self.doc.outline.active_index_for_block(blk);
        self.scroll_anchor = ScrollAnchor::at_byte(byte);
    }

    pub fn scroll_to_source_line(&mut self, line_1based: usize) {
        let byte = self
            .doc
            .source
            .lines
            .line_start_byte(line_1based.saturating_sub(1));
        self.scroll_to_source_byte(byte);
    }

    /// Auto-unfold any collapsed heading section, folded code block, or collapsed `<details>`
    /// enclosing `byte`, then scroll precisely to `byte`.
    pub fn reveal_source_byte(&mut self, byte: usize) {
        let mut projection_changed = false;

        // 1. Expand any collapsed heading section hiding `byte`.
        if !self.collapsed_heading_nodes.is_empty() {
            let mut active_collapsed: Option<(NodeId, u8)> = None;
            let mut to_expand = Vec::new();
            for blk in &self.doc.blocks {
                if let Some((cid, clvl)) = active_collapsed {
                    if let BlockKind::Heading { level, .. } = &blk.kind {
                        if *level <= clvl {
                            active_collapsed = None;
                        }
                    }
                    if active_collapsed.is_some() && blk.span.contains_inclusive(byte) {
                        to_expand.push(cid);
                    }
                }
                if let BlockKind::Heading { level, .. } = &blk.kind {
                    if self.collapsed_heading_nodes.contains(&blk.id) {
                        active_collapsed = Some((blk.id, *level));
                    }
                }
            }
            for id in to_expand {
                if self.collapsed_heading_nodes.remove(&id) {
                    projection_changed = true;
                }
            }
        }

        // 2. Unfold folded code blocks & expand `<details>` enclosing `byte`.
        let mut code_to_unfold = Vec::new();
        let mut details_to_expand = Vec::new();
        collect_enclosing_containers(
            &self.doc.blocks,
            byte,
            &mut code_to_unfold,
            &mut details_to_expand,
        );
        for cid in code_to_unfold {
            if self.folded_code_nodes.remove(&cid) {
                projection_changed = true;
            }
        }
        for did in details_to_expand {
            self.expanded_details_nodes.insert(did);
        }

        if projection_changed {
            self.rebuild_projection_preserving_anchor(self.last_avail_width);
        }
        self.scroll_to_source_byte(byte);
    }

    pub fn scroll_to_toc_index(&mut self, toc_idx: usize) {
        if let Some(entry) = self.doc.outline.entries().get(toc_idx) {
            let start = entry.span.start;
            self.reveal_source_byte(start);
            self.active_toc_idx = toc_idx;
        }
    }

    pub fn scroll_to_anchor(&mut self, fragment: &str) -> bool {
        if let Some(entry) = self.doc.outline.resolve_anchor(fragment) {
            let blk = entry.block_index;
            let start = entry.span.start;
            self.reveal_source_byte(start);
            self.active_toc_idx = self.doc.outline.active_index_for_block(blk);
            return true;
        }
        false
    }

    pub fn run_search(&mut self) {
        self.search_matches = self
            .doc
            .text_projection
            .find_matches_with_options(&self.search_query, &self.search_options)
            .unwrap_or_default();
        self.active_search_idx = 0;
        if let Some(&(span, _)) = self.search_matches.first() {
            self.reveal_source_byte(span.start);
        }
    }

    pub fn step_search(&mut self, forward: bool) {
        if self.search_matches.is_empty() {
            return;
        }
        let n = self.search_matches.len();
        self.active_search_idx = if forward {
            (self.active_search_idx + 1) % n
        } else {
            (self.active_search_idx + n - 1) % n
        };
        let (span, _) = self.search_matches[self.active_search_idx];
        self.reveal_source_byte(span.start);
    }

    pub fn select_all(&mut self) {
        self.selection = SourceSelection::new(0, self.doc.source.byte_len());
    }

    pub fn handle_local_action(&mut self, action: &MarkdownAction) -> bool {
        match action {
            MarkdownAction::ToggleCodeFold(node_id) => {
                if !self.folded_code_nodes.remove(node_id) {
                    self.folded_code_nodes.insert(*node_id);
                }
                self.rebuild_projection_preserving_anchor(self.last_avail_width);
                true
            }
            MarkdownAction::ToggleCodeJsonPretty(node_id) => {
                if !self.json_fence_pretty_nodes.remove(node_id) {
                    self.json_fence_pretty_nodes.insert(*node_id);
                    self.ensure_json_fence_pretty(*node_id, &ResourceBudget::default());
                }
                true
            }
            MarkdownAction::ToggleCodeWrap => {
                self.code_wrap = !self.code_wrap;
                self.rebuild_projection_preserving_anchor(self.last_avail_width);
                true
            }
            MarkdownAction::ToggleCodeLineNumbers => {
                self.show_code_line_numbers = !self.show_code_line_numbers;
                true
            }
            MarkdownAction::ToggleHeadingCollapse(node_id) => {
                if !self.collapsed_heading_nodes.remove(node_id) {
                    self.collapsed_heading_nodes.insert(*node_id);
                }
                self.rebuild_projection_preserving_anchor(self.last_avail_width);
                true
            }
            MarkdownAction::SelectBlockSpan { span, extend } => {
                if *extend && !self.selection.is_empty() {
                    let cur = self.selection.range();
                    self.selection =
                        SourceSelection::new(cur.start.min(span.start), cur.end.max(span.end));
                } else {
                    self.selection = SourceSelection::new(span.start, span.end);
                }
                true
            }
            MarkdownAction::DiagramZoom {
                node_id,
                digest,
                delta,
            } => {
                let cam = self.diagram_cameras.entry((*node_id, *digest)).or_default();
                cam.fit_mode = false;
                if delta.abs() < 1e-4 {
                    cam.zoom = 1.0;
                    cam.pan_x = 0.0;
                    cam.pan_y = 0.0;
                } else {
                    cam.zoom = (cam.zoom + *delta).clamp(0.4, 3.0);
                }
                true
            }
            MarkdownAction::DiagramFit { node_id, digest } => {
                let cam = self.diagram_cameras.entry((*node_id, *digest)).or_default();
                cam.fit_mode = true;
                cam.zoom = 1.0;
                cam.pan_x = 0.0;
                cam.pan_y = 0.0;
                true
            }
            MarkdownAction::DiagramPan {
                node_id,
                digest,
                dx,
                dy,
            } => {
                let cam = self.diagram_cameras.entry((*node_id, *digest)).or_default();
                cam.fit_mode = false;
                cam.pan_x = (cam.pan_x + *dx).clamp(-1200.0, 1200.0);
                cam.pan_y = (cam.pan_y + *dy).clamp(-900.0, 900.0);
                true
            }
            MarkdownAction::DiagramRetry(node_id) => {
                self.diagram_cache.remove(node_id);
                self.artifacts_prepared_for_revision = None;
                true
            }
            MarkdownAction::DiagramToggleSource { node_id, digest } => {
                let cam = self.diagram_cameras.entry((*node_id, *digest)).or_default();
                cam.show_source = !cam.show_source;
                true
            }
            MarkdownAction::ToggleDetails(node_id) => {
                if !self.expanded_details_nodes.remove(node_id) {
                    self.expanded_details_nodes.insert(*node_id);
                }
                true
            }
            MarkdownAction::JumpToAnchor(frag) => {
                self.scroll_to_anchor(frag);
                true
            }
            MarkdownAction::JumpToFootnote(label) => {
                if let Some(def) = self.doc.footnotes.definition(label) {
                    self.reveal_source_byte(def.span.start);
                    return true;
                }
                false
            }
            MarkdownAction::JumpToFootnoteRef(label) => {
                if let Some(orig) = self.doc.footnotes.first_reference(label) {
                    self.reveal_source_byte(orig.span.start);
                    return true;
                }
                false
            }
            _ => false,
        }
    }

    /// Copy selected cross-block text either as visible rendered text (skipping folded code
    /// blocks & replacing Mermaid diagrams with `[Mermaid Diagram]`) or exact Markdown source.
    pub fn copy_selection(&self, as_markdown_source: bool) -> Option<String> {
        let range = self.selection.range();
        if range.is_empty() {
            return None;
        }
        if as_markdown_source {
            Some(self.doc.source.text.slice_bytes(range).into_owned())
        } else {
            let vis = self
                .doc
                .text_projection
                .visible_text_for_source_span_filtered(range, &self.folded_code_nodes);
            (!vis.is_empty()).then_some(vis)
        }
    }
}

fn find_code_snippet_in_blocks<'a>(blocks: &'a [Block], target: NodeId) -> Option<&'a CodeSnippet> {
    for blk in blocks {
        match &blk.kind {
            BlockKind::Code(s) if s.node == target => return Some(s),
            BlockKind::Quote(ch)
            | BlockKind::Alert { children: ch, .. }
            | BlockKind::FootnoteDefinition { children: ch, .. }
            | BlockKind::Details { children: ch, .. } => {
                if let Some(found) = find_code_snippet_in_blocks(ch, target) {
                    return Some(found);
                }
            }
            BlockKind::List { items, .. } => {
                for it in items {
                    if let Some(found) = find_code_snippet_in_blocks(&it.children, target) {
                        return Some(found);
                    }
                }
            }
            _ => {}
        }
    }
    None
}

fn collect_enclosing_containers(
    blocks: &[Block],
    byte: usize,
    code_nodes: &mut Vec<NodeId>,
    details_nodes: &mut Vec<NodeId>,
) {
    for blk in blocks {
        if !blk.span.contains_inclusive(byte) {
            continue;
        }
        match &blk.kind {
            BlockKind::Code(s) => code_nodes.push(s.node),
            BlockKind::Details { children, .. } => {
                details_nodes.push(blk.id);
                collect_enclosing_containers(children, byte, code_nodes, details_nodes);
            }
            BlockKind::Quote(ch)
            | BlockKind::Alert { children: ch, .. }
            | BlockKind::FootnoteDefinition { children: ch, .. } => {
                collect_enclosing_containers(ch, byte, code_nodes, details_nodes);
            }
            BlockKind::List { items, .. } => {
                for it in items {
                    collect_enclosing_containers(&it.children, byte, code_nodes, details_nodes);
                }
            }
            _ => {}
        }
    }
}

/// Render the virtualized native Markdown document body (`gpui::list`) with shared CodeSurface blocks,
/// RaTeX baseline math, Merman diagrams, uniform-column tables, and recursive quotes/lists.
#[allow(clippy::too_many_arguments)]
pub fn render_markdown_virtual_body<V: 'static>(
    state: &MarkdownViewState,
    theme: &MarkdownTheme,
    max_col_width: Option<f32>,
    cx: &gpui::Context<V>,
    on_action: impl Fn(&mut V, MarkdownAction, &mut gpui::Context<V>) + Clone + 'static,
) -> AnyElement {
    let doc = Arc::clone(&state.doc);
    let proj = Arc::new(state.projection.clone());
    let theme_c = theme.clone();
    let code_analyses = Arc::new(state.code_analyses.clone());
    let code_snapshots = Arc::new(state.code_snapshots.clone());
    let eq_cache = Arc::new(state.equation_cache.clone());
    let inline_math = Arc::new(state.inline_math_cache.clone());
    let diag_cache = Arc::new(state.diagram_cache.clone());
    let cameras = Arc::new(state.diagram_cameras.clone());
    let folded_code_nodes = Arc::new(state.folded_code_nodes.clone());
    let collapsed_headings = Arc::new(state.collapsed_heading_nodes.clone());
    let json_pretty_nodes = Arc::new(state.json_fence_pretty_nodes.clone());
    let json_pretty_cache = Arc::new(state.json_fence_pretty_cache.clone());
    let expanded_details = Arc::new(state.expanded_details_nodes.clone());
    let code_wrap = state.code_wrap;
    let show_code_line_numbers = state.show_code_line_numbers;
    let search_q = Arc::new(state.search_query.clone());
    let search_opts = Arc::new(state.search_options.clone());
    let selection = state.selection;
    let avail_width = max_col_width.unwrap_or(state.last_avail_width).max(320.0);
    let md_path = state.markdown_file_path.clone();
    let auth_root = state.authorized_root.clone();
    let wk = cx.entity().downgrade();
    let pad_x = if max_col_width.is_some() {
        36.0 * theme.ui_scale
    } else {
        22.0 * theme.ui_scale
    };

    let list_el = list(state.list_state.clone(), move |ix, _win, app| {
        let Some(item) = proj.get(ix) else {
            return div().into_any_element();
        };
        let Some(block) = doc.blocks.get(item.block_index) else {
            return div().into_any_element();
        };
        let ctx_bundle = RenderCtx {
            doc: &doc,
            theme: &theme_c,
            code_analyses: &code_analyses,
            code_snapshots: &code_snapshots,
            eq_cache: &eq_cache,
            inline_math: &inline_math,
            diag_cache: &diag_cache,
            cameras: &cameras,
            folded_code_nodes: &folded_code_nodes,
            collapsed_headings: &collapsed_headings,
            json_pretty_nodes: &json_pretty_nodes,
            json_pretty_cache: &json_pretty_cache,
            expanded_details: &expanded_details,
            code_wrap,
            show_code_line_numbers,
            search_q: &search_q,
            search_opts: &search_opts,
            avail_width,
            md_path: md_path.as_deref(),
            auth_root: auth_root.as_deref(),
        };

        let Some(view_entity) = wk.upgrade() else {
            return div().into_any_element();
        };
        let is_selected = !selection.is_empty() && item.source_span.overlaps(selection.range());
        let item_span = item.source_span;
        let inner = view_entity.update(app, |_v, cx| {
            let content = render_projected_item(item, block, &ctx_bundle, cx, &on_action);
            let act_sel = on_action.clone();
            div()
                .id(SharedString::from(format!("md-proj-item-{ix}")))
                .w_full()
                .min_w(px(0.0))
                .rounded(px(4.0))
                .when(is_selected, |el| {
                    el.bg(theme_c.selection_bg)
                        .border_l_2()
                        .border_color(theme_c.accent)
                        .pl(px(4.0))
                })
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |v, ev: &MouseDownEvent, _, cx| {
                        act_sel(
                            v,
                            MarkdownAction::SelectBlockSpan {
                                span: item_span,
                                extend: ev.modifiers.shift,
                            },
                            cx,
                        );
                    }),
                )
                .child(content)
                .into_any_element()
        });

        let mut wrap_div = div().w_full().min_w(px(0.0)).px(px(pad_x));
        if let Some(mw) = max_col_width {
            wrap_div = wrap_div.child(
                div()
                    .w_full()
                    .min_w(px(0.0))
                    .max_w(px(mw))
                    .mx_auto()
                    .child(inner),
            );
        } else {
            wrap_div = wrap_div.child(inner);
        }
        wrap_div.into_any_element()
    })
    .size_full();

    div()
        .id("snaildock-native-md-body")
        .flex_1()
        .min_w(px(0.0))
        .min_h(px(0.0))
        .size_full()
        .bg(theme.bg)
        .child(list_el)
        .into_any_element()
}

struct RenderCtx<'a> {
    doc: &'a MarkdownDocumentSnapshot,
    theme: &'a MarkdownTheme,
    code_analyses: &'a HashMap<NodeId, Arc<AnalysisSnapshot>>,
    code_snapshots: &'a HashMap<NodeId, Arc<SourceSnapshot>>,
    eq_cache: &'a HashMap<NodeId, Result<PreparedEquation, String>>,
    inline_math: &'a HashMap<SourceSpan, Result<PreparedInlineMath, String>>,
    diag_cache: &'a HashMap<NodeId, Result<PreparedDiagram, String>>,
    cameras: &'a HashMap<(NodeId, ContentDigest), DiagramCamera>,
    folded_code_nodes: &'a HashSet<NodeId>,
    collapsed_headings: &'a HashSet<NodeId>,
    json_pretty_nodes: &'a HashSet<NodeId>,
    json_pretty_cache:
        &'a HashMap<NodeId, Result<(Arc<SourceSnapshot>, Arc<AnalysisSnapshot>), String>>,
    expanded_details: &'a HashSet<NodeId>,
    code_wrap: bool,
    show_code_line_numbers: bool,
    search_q: &'a str,
    search_opts: &'a SearchOptions,
    avail_width: f32,
    md_path: Option<&'a std::path::Path>,
    auth_root: Option<&'a std::path::Path>,
}

fn render_projected_item<V: 'static>(
    item: &ProjectedBlockItem,
    block: &Block,
    rc: &RenderCtx<'_>,
    cx: &gpui::Context<V>,
    on_action: &(impl Fn(&mut V, MarkdownAction, &mut gpui::Context<V>) + Clone + 'static),
) -> AnyElement {
    match &item.kind {
        ProjectedItemKind::CodeHeader {
            folded,
            total_lines,
            ..
        } => {
            if let BlockKind::Code(ref snippet) = block.kind {
                render_code_header(snippet, *folded, *total_lines, rc, cx, on_action)
            } else {
                div().into_any_element()
            }
        }
        ProjectedItemKind::CodeChunk {
            line_range,
            is_last_chunk,
            ..
        } => {
            if let BlockKind::Code(ref snippet) = block.kind {
                render_code_chunk(snippet, line_range.clone(), *is_last_chunk, rc)
            } else {
                div().into_any_element()
            }
        }
        ProjectedItemKind::TableHeader { col_widths_px, .. } => {
            if let BlockKind::Table(ref tbl) = block.kind {
                render_table_header(block, tbl, col_widths_px, rc, cx, on_action)
            } else {
                div().into_any_element()
            }
        }
        ProjectedItemKind::TableRowsChunk {
            row_range,
            col_widths_px,
            is_last_chunk,
            ..
        } => {
            if let BlockKind::Table(ref tbl) = block.kind {
                render_table_rows_chunk(
                    block.id,
                    tbl,
                    row_range.clone(),
                    col_widths_px,
                    *is_last_chunk,
                    rc,
                    cx,
                    on_action,
                )
            } else {
                div().into_any_element()
            }
        }
        ProjectedItemKind::WholeBlock { block_index } => {
            render_block_recursive(block, Some(*block_index), 0, rc, cx, on_action)
        }
    }
}

fn render_block_recursive<V: 'static>(
    block: &Block,
    top_block_index: Option<usize>,
    depth: usize,
    rc: &RenderCtx<'_>,
    cx: &gpui::Context<V>,
    on_action: &(impl Fn(&mut V, MarkdownAction, &mut gpui::Context<V>) + Clone + 'static),
) -> AnyElement {
    let t = rc.theme;
    let on_link = {
        let act = on_action.clone();
        move |v: &mut V, target: LinkTarget, cx: &mut gpui::Context<V>| match target {
            LinkTarget::Anchor(frag) => act(v, MarkdownAction::JumpToAnchor(frag), cx),
            other => act(v, MarkdownAction::OpenLink(other), cx),
        }
    };
    let on_fn = {
        let act = on_action.clone();
        move |v: &mut V, label: String, cx: &mut gpui::Context<V>| {
            act(v, MarkdownAction::JumpToFootnote(label), cx);
        }
    };
    let on_math = {
        let act = on_action.clone();
        move |v: &mut V, latex: String, cx: &mut gpui::Context<V>| {
            act(
                v,
                MarkdownAction::CopyText {
                    text: latex,
                    label: "✓ 已复制行内 LaTeX 公式源码".into(),
                },
                cx,
            );
        }
    };

    match &block.kind {
        BlockKind::Heading {
            level,
            children,
            anchor,
        } => {
            let fs = t.heading_size(*level);
            let mt = if *level == 1 {
                18.0
            } else if *level == 2 {
                15.0
            } else {
                11.0
            };
            let content = render_rich_inlines_ext(
                format!("md-h-{}-{}", block.id.0, depth),
                children,
                fs,
                t.text_primary,
                FontWeight::BOLD,
                rc.inline_math,
                rc.search_q,
                rc.search_opts,
                t,
                cx,
                on_link,
                on_fn,
                on_math,
            );
            let is_collapsed = rc.collapsed_headings.contains(&block.id);
            let hidden_count = top_block_index
                .filter(|_| is_collapsed)
                .map(|bi| heading_section_block_count(rc.doc, bi))
                .unwrap_or(0);
            let can_collapse = top_block_index
                .map(|bi| heading_section_block_count(rc.doc, bi) > 0)
                .unwrap_or(false);
            let nid = block.id;
            let act_col = on_action.clone();

            let heading_row = div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .when(can_collapse, |el| {
                    el.child(
                        div()
                            .id(SharedString::from(format!("md-h-fold-{}", nid.0)))
                            .w(px(18.0))
                            .h(px(18.0))
                            .flex_shrink_0()
                            .rounded(px(4.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(|s| s.bg(t.card_bg))
                            .on_click(cx.listener(move |v, _: &ClickEvent, _, cx| {
                                cx.stop_propagation();
                                act_col(v, MarkdownAction::ToggleHeadingCollapse(nid), cx);
                            }))
                            .child(
                                svg()
                                    .path(if is_collapsed {
                                        "icons/ui/chevron-right.svg"
                                    } else {
                                        "icons/ui/chevron-down.svg"
                                    })
                                    .size(px(13.0 * t.ui_scale))
                                    .text_color(if is_collapsed { t.accent } else { t.text_muted }),
                            ),
                    )
                })
                .child(div().flex_1().min_w(px(0.0)).child(content))
                .when(is_collapsed && hidden_count > 0, |el| {
                    el.child(
                        div()
                            .px(px(6.0))
                            .py(px(1.5))
                            .rounded(px(4.0))
                            .bg(t.card_bg)
                            .border_1()
                            .border_color(t.border_subtle)
                            .text_size(px(10.0 * t.ui_scale))
                            .text_color(t.accent)
                            .child(format!("已折叠 {hidden_count} 块")),
                    )
                });

            let mut h = div()
                .w_full()
                .pt(px(mt * t.ui_scale))
                .pb(px(6.0 * t.ui_scale))
                .flex()
                .flex_col()
                .child(heading_row);
            if *level <= 2 {
                h = h.border_b_1().border_color(t.border_subtle).mb(px(6.0));
            }
            let _ = anchor;
            h.into_any_element()
        }
        BlockKind::Paragraph(inlines) => {
            // Standalone image paragraph renders native visual image card with lightbox / remote opt-in!
            if inlines.len() == 1 {
                if let InlineKind::Image(ref res) = inlines[0].kind {
                    return render_image_block(block.id, res, rc, cx, on_action);
                }
            }
            let el = render_rich_inlines_ext(
                format!("md-p-{}-{}", block.id.0, depth),
                inlines,
                t.body_font_size,
                t.text_primary,
                FontWeight::NORMAL,
                rc.inline_math,
                rc.search_q,
                rc.search_opts,
                t,
                cx,
                on_link,
                on_fn,
                on_math,
            );
            div()
                .w_full()
                .py(px(4.5 * t.ui_scale))
                .child(el)
                .into_any_element()
        }
        BlockKind::Quote(children) => {
            let mut col = div()
                .w_full()
                .min_w(px(0.0))
                .my(px(5.0))
                .pl(px(12.0 * t.ui_scale))
                .py(px(4.0))
                .border_l_2()
                .border_color(t.border_active)
                .bg(t.quote_bg)
                .rounded_r(px(6.0))
                .flex()
                .flex_col()
                .gap(px(2.0));
            for ch in children {
                col = col.child(render_block_recursive(
                    ch,
                    None,
                    depth + 1,
                    rc,
                    cx,
                    on_action,
                ));
            }
            col.into_any_element()
        }
        BlockKind::Alert { kind, children } => {
            let (col, icon) = match kind {
                AlertKind::Note => (t.info, "ℹ"),
                AlertKind::Tip => (t.ready, "✦"),
                AlertKind::Important => (t.purple, "★"),
                AlertKind::Warning => (t.warning, "⚠"),
                AlertKind::Caution => (t.danger, "⛔"),
            };
            let mut box_el = div()
                .w_full()
                .min_w(px(0.0))
                .my(px(6.0))
                .p(px(10.0 * t.ui_scale))
                .border_l_2()
                .border_color(col)
                .bg(t.card_bg)
                .rounded_r(px(6.0))
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(
                    div()
                        .text_size(px(11.5 * t.ui_scale))
                        .font_weight(FontWeight::BOLD)
                        .text_color(col)
                        .child(format!("{icon} {}", kind.label())),
                );
            for ch in children {
                box_el = box_el.child(render_block_recursive(
                    ch,
                    None,
                    depth + 1,
                    rc,
                    cx,
                    on_action,
                ));
            }
            box_el.into_any_element()
        }
        BlockKind::List { start, items, .. } => {
            let mut list_div = div()
                .w_full()
                .py(px(3.0))
                .pl(px(if depth == 0 { 6.0 } else { 14.0 }))
                .flex()
                .flex_col()
                .gap(px(4.0));
            for (idx, item) in items.iter().enumerate() {
                let marker_el: AnyElement = if let Some(checked) = item.task {
                    let act = on_action.clone();
                    let span = item.span;
                    div()
                        .id(SharedString::from(format!(
                            "md-task-{}-{}",
                            block.id.0, idx
                        )))
                        .w(px(18.0))
                        .pt(px(4.0))
                        .flex_shrink_0()
                        .cursor_pointer()
                        .text_size(px(t.body_font_size))
                        .text_color(if checked { t.ready } else { t.text_muted })
                        .on_click(cx.listener(move |v, _: &ClickEvent, _, cx| {
                            cx.stop_propagation();
                            act(
                                v,
                                MarkdownAction::ToggleTaskCheckbox {
                                    item_span: span,
                                    currently_checked: checked,
                                },
                                cx,
                            );
                        }))
                        .child(if checked { "☑" } else { "☐" })
                        .into_any_element()
                } else {
                    let bullet = match start {
                        Some(n) => format!("{}.", n + idx as u64),
                        None => match depth % 3 {
                            0 => "•".into(),
                            1 => "◦".into(),
                            _ => "▪".into(),
                        },
                    };
                    div()
                        .w(px(22.0))
                        .pt(px(4.5 * t.ui_scale))
                        .flex_shrink_0()
                        .text_size(px(t.body_font_size - 0.5))
                        .text_color(t.text_muted)
                        .child(bullet)
                        .into_any_element()
                };
                let mut item_body = div().flex_1().min_w(px(0.0)).flex().flex_col();
                for ch in &item.children {
                    item_body = item_body.child(render_block_recursive(
                        ch,
                        None,
                        depth + 1,
                        rc,
                        cx,
                        on_action,
                    ));
                }
                list_div = list_div.child(
                    div()
                        .w_full()
                        .flex()
                        .flex_row()
                        .items_start()
                        .gap(px(4.0))
                        .child(marker_el)
                        .child(item_body),
                );
            }
            list_div.into_any_element()
        }
        BlockKind::Code(snippet) => {
            // Nested code blocks inside quotes/lists/details honor fold state too!
            let folded = rc.folded_code_nodes.contains(&block.id);
            let hdr = render_code_header(snippet, folded, snippet.line_count, rc, cx, on_action);
            let mut col = div()
                .w_full()
                .min_w(px(0.0))
                .my(px(4.0))
                .flex()
                .flex_col()
                .child(hdr);
            if !folded {
                let body = render_code_chunk(snippet, 0..snippet.line_count, true, rc);
                col = col.child(body);
            }
            col.into_any_element()
        }
        BlockKind::Table(tbl) => {
            let widths = crate::projection::compute_shared_table_column_widths(tbl, rc.avail_width);
            let hdr = render_table_header(block, tbl, &widths, rc, cx, on_action);
            let body = render_table_rows_chunk(
                block.id,
                tbl,
                0..tbl.rows.len(),
                &widths,
                true,
                rc,
                cx,
                on_action,
            );
            div()
                .w_full()
                .min_w(px(0.0))
                .my(px(4.0))
                .flex()
                .flex_col()
                .child(hdr)
                .child(body)
                .into_any_element()
        }
        BlockKind::Equation(m) => render_equation_block(block.id, m, rc, cx, on_action),
        BlockKind::Diagram(d) => render_diagram_block(block.id, d, rc, cx, on_action),
        BlockKind::FootnoteDefinition { label, children } => {
            let act = on_action.clone();
            let lbl = label.clone();
            let mut row = div()
                .w_full()
                .my(px(3.0))
                .pl(px(10.0))
                .py(px(4.0))
                .border_l_2()
                .border_color(t.border_subtle)
                .flex()
                .flex_col()
                .gap(px(2.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            div()
                                .text_size(px(11.0 * t.ui_scale))
                                .font_weight(FontWeight::BOLD)
                                .text_color(t.accent)
                                .child(format!("[^{label}]")),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!("md-fn-back-{}", block.id.0)))
                                .cursor_pointer()
                                .text_size(px(10.5 * t.ui_scale))
                                .text_color(t.text_muted)
                                .hover(|s| s.text_color(t.accent))
                                .on_click(cx.listener(move |v, _: &ClickEvent, _, cx| {
                                    cx.stop_propagation();
                                    act(v, MarkdownAction::JumpToFootnoteRef(lbl.clone()), cx);
                                }))
                                .child("↩ 返回引用"),
                        ),
                );
            for ch in children {
                row = row.child(render_block_recursive(
                    ch,
                    None,
                    depth + 1,
                    rc,
                    cx,
                    on_action,
                ));
            }
            row.into_any_element()
        }
        BlockKind::Details {
            summary,
            children,
            raw_span,
        } => {
            let expanded = rc.expanded_details.contains(&block.id);
            let act = on_action.clone();
            let nid = block.id;
            let title = summary.clone().unwrap_or_else(|| "Details".to_string());
            let mut card = div()
                .w_full()
                .my(px(6.0))
                .rounded(px(8.0))
                .border_1()
                .border_color(t.border_subtle)
                .bg(t.card_bg)
                .flex()
                .flex_col()
                .child(
                    div()
                        .id(SharedString::from(format!("md-details-{}", nid.0)))
                        .w_full()
                        .px(px(12.0))
                        .py(px(7.0))
                        .cursor_pointer()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .text_size(px(t.body_font_size))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(t.text_primary)
                        .on_click(cx.listener(move |v, _: &ClickEvent, _, cx| {
                            cx.stop_propagation();
                            act(v, MarkdownAction::ToggleDetails(nid), cx);
                        }))
                        .child(
                            svg()
                                .path(if expanded {
                                    "icons/ui/chevron-down.svg"
                                } else {
                                    "icons/ui/chevron-right.svg"
                                })
                                .size(px((t.body_font_size * 0.95).clamp(13.0, 18.0)))
                                .text_color(t.text_secondary),
                        )
                        .child(title),
                );
            if expanded {
                let mut inner = div()
                    .w_full()
                    .min_w(px(0.0))
                    .px(px(12.0))
                    .pb(px(10.0))
                    .border_t_1()
                    .border_color(t.border_subtle)
                    .flex()
                    .flex_col();
                if children.is_empty() {
                    let raw = rc.doc.source.text.slice_bytes(*raw_span).into_owned();
                    inner = inner.child(
                        div()
                            .font_family(t.mono_font_family.clone())
                            .text_size(px(11.5 * t.ui_scale))
                            .text_color(t.text_secondary)
                            .child(raw),
                    );
                } else {
                    for ch in children {
                        inner = inner.child(render_block_recursive(
                            ch,
                            None,
                            depth + 1,
                            rc,
                            cx,
                            on_action,
                        ));
                    }
                }
                card = card.child(inner);
            }
            card.into_any_element()
        }
        BlockKind::Rule => div()
            .w_full()
            .my(px(12.0))
            .h(px(1.0))
            .bg(t.border_subtle)
            .into_any_element(),
        BlockKind::Unsupported { raw_span, reason } => {
            let raw = rc.doc.source.text.slice_bytes(*raw_span).into_owned();
            div()
                .w_full()
                .my(px(6.0))
                .p(px(10.0))
                .rounded(px(8.0))
                .border_1()
                .border_color(t.warning)
                .bg(t.card_bg)
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(
                    div()
                        .text_size(px(10.5 * t.ui_scale))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(t.warning)
                        .child(format!("⚠ {reason}")),
                )
                .child(
                    div()
                        .font_family(t.mono_font_family.clone())
                        .text_size(px(11.5 * t.ui_scale))
                        .text_color(t.text_secondary)
                        .child(raw),
                )
                .into_any_element()
        }
    }
}

fn render_code_header<V: 'static>(
    snippet: &CodeSnippet,
    folded: bool,
    total_lines: usize,
    rc: &RenderCtx<'_>,
    cx: &gpui::Context<V>,
    on_action: &(impl Fn(&mut V, MarkdownAction, &mut gpui::Context<V>) + Clone + 'static),
) -> AnyElement {
    let t = rc.theme;
    let nid = snippet.node;
    let lang_label = snippet.language.display_name().to_string();
    let is_json = snippet.language.is_json();
    let json_pretty_on = rc.json_pretty_nodes.contains(&nid);

    let full_src = snippet.text.clone();
    let act_copy = on_action.clone();
    let act_fold = on_action.clone();
    let act_wrap = on_action.clone();
    let act_ln = on_action.clone();
    let act_open = on_action.clone();
    let act_json = on_action.clone();
    let lang_for_open = snippet.language.clone();
    let src_for_open = snippet.text.clone();
    let title_for_open = format!("Snippet ({lang_label}, {total_lines} lines)");

    let pill = |id: String, label: String, color: gpui::Hsla| {
        div()
            .id(SharedString::from(id))
            .px(px(7.0))
            .py(px(2.0))
            .rounded(px(4.5))
            .bg(t.card_bg)
            .border_1()
            .border_color(t.border_subtle)
            .text_size(px(10.5 * t.ui_scale))
            .text_color(color)
            .cursor_pointer()
            .child(label)
    };

    let mut right = div().flex().flex_row().items_center().gap(px(5.0));
    if is_json {
        right = right.child(
            pill(
                format!("md-code-json-{}", nid.0),
                if json_pretty_on {
                    "原始 JSON".into()
                } else {
                    "美化预览".into()
                },
                if json_pretty_on {
                    t.accent
                } else {
                    t.text_secondary
                },
            )
            .on_click(cx.listener(move |v, _: &ClickEvent, _, cx| {
                cx.stop_propagation();
                act_json(v, MarkdownAction::ToggleCodeJsonPretty(nid), cx);
            })),
        );
    }
    right = right
        .child(
            pill(
                format!("md-code-ln-{}", nid.0),
                "行号".into(),
                if rc.show_code_line_numbers {
                    t.accent
                } else {
                    t.text_muted
                },
            )
            .on_click(cx.listener(move |v, _: &ClickEvent, _, cx| {
                cx.stop_propagation();
                act_ln(v, MarkdownAction::ToggleCodeLineNumbers, cx);
            })),
        )
        .child(
            pill(
                format!("md-code-wrap-{}", nid.0),
                if rc.code_wrap { "不换行" } else { "换行" }.into(),
                if rc.code_wrap {
                    t.accent
                } else {
                    t.text_secondary
                },
            )
            .on_click(cx.listener(move |v, _: &ClickEvent, _, cx| {
                cx.stop_propagation();
                act_wrap(v, MarkdownAction::ToggleCodeWrap, cx);
            })),
        )
        .child(
            pill(
                format!("md-code-fold-{}", nid.0),
                if folded {
                    format!("展开 ({total_lines} 行)")
                } else {
                    "折叠".into()
                },
                t.text_secondary,
            )
            .on_click(cx.listener(move |v, _: &ClickEvent, _, cx| {
                cx.stop_propagation();
                act_fold(v, MarkdownAction::ToggleCodeFold(nid), cx);
            })),
        )
        .child(
            pill(
                format!("md-code-copy-{}", nid.0),
                "复制源码".into(),
                t.text_primary,
            )
            .on_click(cx.listener(move |v, _: &ClickEvent, _, cx| {
                cx.stop_propagation();
                act_copy(
                    v,
                    MarkdownAction::CopyText {
                        text: full_src.clone(),
                        label: format!("✓ 已复制 {total_lines} 行源码"),
                    },
                    cx,
                );
            })),
        )
        .child(
            pill(
                format!("md-code-open-{}", nid.0),
                "独立阅读".into(),
                t.accent,
            )
            .on_click(cx.listener(move |v, _: &ClickEvent, _, cx| {
                cx.stop_propagation();
                act_open(
                    v,
                    MarkdownAction::OpenStandaloneCode {
                        language: lang_for_open.clone(),
                        content: src_for_open.clone(),
                        title: title_for_open.clone(),
                    },
                    cx,
                );
            })),
        );

    let mut hdr = div()
        .w_full()
        .mt(px(8.0))
        .px(px(10.0))
        .py(px(5.0))
        .bg(t.topbar_bg)
        .border_1()
        .border_color(t.border_subtle)
        .rounded_t(px(8.0))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(
                    div()
                        .font_family(t.mono_font_family.clone())
                        .text_size(px(11.0 * t.ui_scale))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(t.accent)
                        .child(lang_label),
                )
                .child(
                    div()
                        .text_size(px(10.5 * t.ui_scale))
                        .text_color(t.text_muted)
                        .child(format!("{total_lines} 行")),
                ),
        )
        .child(right);
    if folded {
        hdr = hdr.rounded_b(px(8.0)).mb(px(8.0));
    }
    hdr.into_any_element()
}

fn render_code_chunk(
    snippet: &CodeSnippet,
    line_range: std::ops::Range<usize>,
    is_last_chunk: bool,
    rc: &RenderCtx<'_>,
) -> AnyElement {
    let t = rc.theme;
    let wrap_cols = rc.code_wrap.then_some(
        ((rc.avail_width - 80.0) / (t.code_theme.font_size_px * 0.62).max(6.0))
            .floor()
            .clamp(32.0, 140.0) as usize,
    );
    let emb_opts = EmbeddedCodeRenderOptions {
        show_line_numbers: rc.show_code_line_numbers,
        search_query: rc.search_q,
        search_options: rc.search_opts.clone(),
    };

    // Cached read-only JSON Pretty preview for `json` code fences (NEVER writes back to Markdown!).
    if snippet.language.is_json() && rc.json_pretty_nodes.contains(&snippet.node) {
        if line_range.start > 0 {
            return div().into_any_element();
        }
        match rc.json_pretty_cache.get(&snippet.node) {
            Some(Ok((snap, anal))) => {
                let rows = render_embedded_code_rows_with_options(
                    &format!("md-json-pretty-{}", snippet.node.0),
                    snap,
                    anal,
                    0..snap.line_count(),
                    None,
                    wrap_cols,
                    &t.code_theme,
                    &emb_opts,
                );
                return div()
                    .w_full()
                    .px(px(8.0))
                    .py(px(6.0))
                    .mb(px(8.0))
                    .bg(t.card_bg)
                    .border_l_1()
                    .border_r_1()
                    .border_b_1()
                    .border_color(t.border_subtle)
                    .rounded_b(px(8.0))
                    .child(rows)
                    .into_any_element();
            }
            Some(Err(err)) => {
                let fallback_rows = if let (Some(snap), Some(anal)) = (
                    rc.code_snapshots.get(&snippet.node),
                    rc.code_analyses.get(&snippet.node),
                ) {
                    render_embedded_code_rows_with_options(
                        &format!("md-json-err-{}", snippet.node.0),
                        snap,
                        anal,
                        0..snap.line_count(),
                        None,
                        wrap_cols,
                        &t.code_theme,
                        &emb_opts,
                    )
                } else {
                    div()
                };
                return div()
                    .w_full()
                    .px(px(8.0))
                    .py(px(6.0))
                    .mb(px(8.0))
                    .bg(t.card_bg)
                    .border_l_1()
                    .border_r_1()
                    .border_b_1()
                    .border_color(t.warning)
                    .rounded_b(px(8.0))
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(
                        div()
                            .text_size(px(10.5 * t.ui_scale))
                            .text_color(t.warning)
                            .child(format!("⚠ JSON 美化失败（保留原始代码块）：{err}")),
                    )
                    .child(fallback_rows)
                    .into_any_element();
            }
            None => {}
        }
    }

    let rows_el: Div = if let (Some(snap), Some(anal)) = (
        rc.code_snapshots.get(&snippet.node),
        rc.code_analyses.get(&snippet.node),
    ) {
        render_embedded_code_rows_with_options(
            &format!("md-code-{}-{}", snippet.node.0, line_range.start),
            snap,
            anal,
            line_range,
            None,
            wrap_cols,
            &t.code_theme,
            &emb_opts,
        )
    } else {
        // Safe plain fallback while analysis is pending.
        let snap = SourceSnapshot::from_utf8(
            snippet.parent,
            rc.doc.source.scope.clone(),
            snippet.revision,
            snippet.text.clone(),
        );
        let empty = AnalysisSnapshot {
            identity: snippet.parent,
            revision: snippet.revision,
            language: snippet.language.clone(),
            grammar_epoch: 1,
            tokens: Default::default(),
            folds: Default::default(),
            symbols: Default::default(),
            diagnostics: Vec::new(),
            coverage: snaildock_code::AnalysisCoverage::plain(snippet.text.len()),
        };
        render_embedded_code_rows_with_options(
            &format!("md-code-fb-{}-{}", snippet.node.0, line_range.start),
            &snap,
            &empty,
            line_range,
            None,
            wrap_cols,
            &t.code_theme,
            &emb_opts,
        )
    };

    let mut frame = div()
        .w_full()
        .px(px(8.0))
        .py(px(3.0))
        .bg(t.card_bg)
        .border_l_1()
        .border_r_1()
        .border_color(t.border_subtle)
        .child(rows_el);
    if is_last_chunk {
        frame = frame
            .pb(px(6.0))
            .border_b_1()
            .rounded_b(px(8.0))
            .mb(px(8.0));
    }
    frame.into_any_element()
}

fn render_equation_block<V: 'static>(
    node_id: NodeId,
    math: &MathSource,
    rc: &RenderCtx<'_>,
    cx: &gpui::Context<V>,
    on_action: &(impl Fn(&mut V, MarkdownAction, &mut gpui::Context<V>) + Clone + 'static),
) -> AnyElement {
    let t = rc.theme;
    let act_copy = on_action.clone();
    let latex_copy = math.latex.clone();

    let hdr = div()
        .w_full()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .child(
            div()
                .text_size(px(10.0 * t.ui_scale))
                .font_weight(FontWeight::MEDIUM)
                .text_color(t.accent)
                .child("LaTeX · RaTeX"),
        )
        .child(
            div()
                .id(SharedString::from(format!("md-math-cp-{}", node_id.0)))
                .px(px(6.0))
                .py(px(1.5))
                .rounded(px(4.0))
                .bg(t.surface_bg)
                .text_size(px(10.0 * t.ui_scale))
                .text_color(t.text_secondary)
                .cursor_pointer()
                .on_click(cx.listener(move |v, _: &ClickEvent, _, cx| {
                    act_copy(
                        v,
                        MarkdownAction::CopyText {
                            text: latex_copy.clone(),
                            label: "✓ 已复制 LaTeX 公式源码".into(),
                        },
                        cx,
                    );
                }))
                .child("复制 LaTeX"),
        );

    match rc.eq_cache.get(&node_id) {
        Some(Ok(prep)) => {
            let w = px(prep.output.raster.logical_width);
            let h = px(prep.output.raster.logical_height);
            div()
                .w_full()
                .my(px(8.0))
                .p(px(12.0))
                .rounded(px(8.0))
                .bg(t.card_bg)
                .border_1()
                .border_color(t.border_subtle)
                .flex()
                .flex_col()
                .gap(px(8.0))
                .child(hdr)
                .child(
                    div()
                        .id(SharedString::from(format!("md-eq-scroll-{}", node_id.0)))
                        .w_full()
                        .overflow_x_scroll()
                        .flex()
                        .justify_center()
                        .py(px(4.0))
                        .child(
                            img(Arc::clone(&prep.image))
                                .w(w)
                                .h(h)
                                .flex_shrink_0()
                                .object_fit(ObjectFit::Contain),
                        ),
                )
                .into_any_element()
        }
        Some(Err(err)) => div()
            .w_full()
            .my(px(8.0))
            .p(px(12.0))
            .rounded(px(8.0))
            .bg(t.card_bg)
            .border_1()
            .border_color(t.warning)
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(hdr)
            .child(
                div()
                    .text_size(px(11.0 * t.ui_scale))
                    .text_color(t.warning)
                    .child(format!("⚠ 公式排版诊断：{err}")),
            )
            .child(
                div()
                    .font_family(t.mono_font_family.clone())
                    .text_size(px(11.5 * t.ui_scale))
                    .text_color(t.text_secondary)
                    .child(math.latex.clone()),
            )
            .into_any_element(),
        None => div()
            .w_full()
            .my(px(8.0))
            .p(px(12.0))
            .rounded(px(8.0))
            .bg(t.card_bg)
            .border_1()
            .border_color(t.border_subtle)
            .child(
                div()
                    .text_size(px(11.0 * t.ui_scale))
                    .text_color(t.text_muted)
                    .child(format!("正在排版公式：{}", math.latex)),
            )
            .into_any_element(),
    }
}

fn render_diagram_block<V: 'static>(
    node_id: NodeId,
    diag: &snaildock_markdown::DiagramSource,
    rc: &RenderCtx<'_>,
    cx: &gpui::Context<V>,
    on_action: &(impl Fn(&mut V, MarkdownAction, &mut gpui::Context<V>) + Clone + 'static),
) -> AnyElement {
    let t = rc.theme;
    let digest = ContentDigest::from_bytes(diag.source.as_bytes());
    let cam = rc
        .cameras
        .get(&(node_id, digest))
        .copied()
        .unwrap_or_default();

    let act_zm_out = on_action.clone();
    let act_fit = on_action.clone();
    let act_zm_100 = on_action.clone();
    let act_zm_in = on_action.clone();
    let act_pan_l = on_action.clone();
    let act_pan_r = on_action.clone();
    let act_src = on_action.clone();
    let act_cp = on_action.clone();
    let act_retry = on_action.clone();
    let src_copy = diag.source.clone();

    let title_part = diag
        .title
        .as_deref()
        .map(|s| format!(" · {s}"))
        .unwrap_or_default();
    let zoom_part = if cam.fit_mode {
        "适配".to_string()
    } else {
        format!("{}%", (cam.zoom * 100.0).round() as u32)
    };
    let sem_badge = match rc.diag_cache.get(&node_id) {
        Some(Ok(prep)) => format!(
            "Mermaid{title_part} · {} · {} 节点 · {} 连线 · {zoom_part}",
            prep.output.semantics.family,
            prep.output.semantics.node_count,
            prep.output.semantics.edge_count,
        ),
        Some(Err(_)) => format!("Mermaid{title_part} · 解析诊断"),
        None => format!("Mermaid{title_part} · 渲染中"),
    };

    let btn = |id: String, txt: &'static str, col: gpui::Hsla| {
        div()
            .id(SharedString::from(id))
            .px(px(6.5))
            .py(px(2.0))
            .rounded(px(4.0))
            .bg(t.surface_bg)
            .border_1()
            .border_color(t.border_subtle)
            .text_size(px(10.0 * t.ui_scale))
            .text_color(col)
            .cursor_pointer()
            .child(txt)
    };

    let mut controls = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.0))
        .child(
            btn(format!("md-diag-zout-{}", node_id.0), "−", t.text_secondary).on_click(
                cx.listener(move |v, _: &ClickEvent, _, cx| {
                    cx.stop_propagation();
                    act_zm_out(
                        v,
                        MarkdownAction::DiagramZoom {
                            node_id,
                            digest,
                            delta: -0.2,
                        },
                        cx,
                    );
                }),
            ),
        )
        .child(
            btn(
                format!("md-diag-fit-{}", node_id.0),
                "适配",
                if cam.fit_mode {
                    t.accent
                } else {
                    t.text_secondary
                },
            )
            .on_click(cx.listener(move |v, _: &ClickEvent, _, cx| {
                cx.stop_propagation();
                act_fit(v, MarkdownAction::DiagramFit { node_id, digest }, cx);
            })),
        )
        .child(
            btn(
                format!("md-diag-100-{}", node_id.0),
                "100%",
                if !cam.fit_mode && (cam.zoom - 1.0).abs() < 0.05 {
                    t.accent
                } else {
                    t.text_secondary
                },
            )
            .on_click(cx.listener(move |v, _: &ClickEvent, _, cx| {
                cx.stop_propagation();
                act_zm_100(
                    v,
                    MarkdownAction::DiagramZoom {
                        node_id,
                        digest,
                        delta: 0.0,
                    },
                    cx,
                );
            })),
        )
        .child(
            btn(format!("md-diag-zin-{}", node_id.0), "+", t.text_secondary).on_click(cx.listener(
                move |v, _: &ClickEvent, _, cx| {
                    cx.stop_propagation();
                    act_zm_in(
                        v,
                        MarkdownAction::DiagramZoom {
                            node_id,
                            digest,
                            delta: 0.2,
                        },
                        cx,
                    );
                },
            )),
        );

    if !cam.fit_mode {
        controls = controls
            .child(
                btn(format!("md-diag-panl-{}", node_id.0), "◀", t.text_muted).on_click(
                    cx.listener(move |v, _: &ClickEvent, _, cx| {
                        cx.stop_propagation();
                        act_pan_l(
                            v,
                            MarkdownAction::DiagramPan {
                                node_id,
                                digest,
                                dx: 120.0,
                                dy: 0.0,
                            },
                            cx,
                        );
                    }),
                ),
            )
            .child(
                btn(format!("md-diag-panr-{}", node_id.0), "▶", t.text_muted).on_click(
                    cx.listener(move |v, _: &ClickEvent, _, cx| {
                        cx.stop_propagation();
                        act_pan_r(
                            v,
                            MarkdownAction::DiagramPan {
                                node_id,
                                digest,
                                dx: -120.0,
                                dy: 0.0,
                            },
                            cx,
                        );
                    }),
                ),
            );
    }

    controls = controls
        .child(
            btn(
                format!("md-diag-src-{}", node_id.0),
                if cam.show_source { "看图" } else { "源码" },
                if cam.show_source {
                    t.accent
                } else {
                    t.text_secondary
                },
            )
            .on_click(cx.listener(move |v, _: &ClickEvent, _, cx| {
                cx.stop_propagation();
                act_src(
                    v,
                    MarkdownAction::DiagramToggleSource { node_id, digest },
                    cx,
                );
            })),
        )
        .child(
            btn(format!("md-diag-cp-{}", node_id.0), "复制", t.text_primary).on_click(cx.listener(
                move |v, _: &ClickEvent, _, cx| {
                    cx.stop_propagation();
                    act_cp(
                        v,
                        MarkdownAction::CopyText {
                            text: src_copy.clone(),
                            label: "✓ 已复制 Mermaid 图表源码".into(),
                        },
                        cx,
                    );
                },
            )),
        );

    let toolbar = div()
        .w_full()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .child(
            div()
                .text_size(px(10.5 * t.ui_scale))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(t.accent)
                .child(sem_badge),
        )
        .child(controls);

    let body: AnyElement = if cam.show_source {
        div()
            .w_full()
            .p(px(8.0))
            .rounded(px(6.0))
            .bg(t.surface_bg)
            .font_family(t.mono_font_family.clone())
            .text_size(px(11.5 * t.ui_scale))
            .text_color(t.text_secondary)
            .child(diag.source.clone())
            .into_any_element()
    } else {
        match rc.diag_cache.get(&node_id) {
            Some(Ok(prep)) => {
                let nat_w = prep.output.raster.logical_width.max(1.0);
                let nat_h = prep.output.raster.logical_height.max(1.0);
                let (disp_w, disp_h) = if cam.fit_mode {
                    let max_fit_w = (rc.avail_width - 40.0).max(220.0);
                    let scale = (max_fit_w / nat_w).min(1.0);
                    (
                        (nat_w * scale).clamp(80.0, 2400.0),
                        (nat_h * scale).clamp(48.0, 2000.0),
                    )
                } else {
                    (
                        (nat_w * cam.zoom).clamp(80.0, 2400.0),
                        (nat_h * cam.zoom).clamp(48.0, 2000.0),
                    )
                };
                div()
                    .id(SharedString::from(format!("md-diag-scroll-{}", node_id.0)))
                    .w_full()
                    .overflow_x_scroll()
                    .flex()
                    .justify_center()
                    .py(px(6.0))
                    .child(
                        div()
                            .relative()
                            .left(px(cam.pan_x))
                            .top(px(cam.pan_y))
                            .flex_shrink_0()
                            .child(
                                img(Arc::clone(&prep.image))
                                    .w(px(disp_w))
                                    .h(px(disp_h))
                                    .object_fit(ObjectFit::Contain),
                            ),
                    )
                    .into_any_element()
            }
            Some(Err(err)) => div()
                .w_full()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .child(
                            div()
                                .text_size(px(11.0 * t.ui_scale))
                                .text_color(t.warning)
                                .child(format!("⚠ 图表未渲染（原文完整保留）：{err}")),
                        )
                        .child(
                            btn(format!("md-diag-retry-{}", node_id.0), "重试", t.accent).on_click(
                                cx.listener(move |v, _: &ClickEvent, _, cx| {
                                    cx.stop_propagation();
                                    act_retry(v, MarkdownAction::DiagramRetry(node_id), cx);
                                }),
                            ),
                        ),
                )
                .child(
                    div()
                        .p(px(8.0))
                        .rounded(px(6.0))
                        .bg(t.surface_bg)
                        .font_family(t.mono_font_family.clone())
                        .text_size(px(11.5 * t.ui_scale))
                        .text_color(t.text_secondary)
                        .child(diag.source.clone()),
                )
                .into_any_element(),
            None => div()
                .py(px(16.0))
                .text_size(px(11.0 * t.ui_scale))
                .text_color(t.text_muted)
                .child("正在布局 Mermaid 图表…")
                .into_any_element(),
        }
    };

    div()
        .w_full()
        .my(px(8.0))
        .p(px(12.0))
        .rounded(px(9.0))
        .bg(t.card_bg)
        .border_1()
        .border_color(t.border_subtle)
        .flex()
        .flex_col()
        .gap(px(8.0))
        .child(toolbar)
        .child(body)
        .into_any_element()
}

fn render_image_block<V: 'static>(
    node_id: NodeId,
    res: &snaildock_document::ResourceRef,
    rc: &RenderCtx<'_>,
    cx: &gpui::Context<V>,
    on_action: &(impl Fn(&mut V, MarkdownAction, &mut gpui::Context<V>) + Clone + 'static),
) -> AnyElement {
    let t = rc.theme;
    let url = res.raw_url.trim();
    if url.starts_with("http://") || url.starts_with("https://") {
        // Privacy & security default (Doc 05 §10.4): remote images never auto-fetch without explicit click!
        let act = on_action.clone();
        let u = url.to_string();
        let cap = if res.alt.is_empty() {
            u.clone()
        } else {
            res.alt.clone()
        };
        return div()
            .id(SharedString::from(format!("md-remote-img-{}", node_id.0)))
            .w_full()
            .my(px(8.0))
            .p(px(12.0))
            .rounded(px(8.0))
            .bg(t.card_bg)
            .border_1()
            .border_color(t.border_subtle)
            .cursor_pointer()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .on_click(cx.listener(move |v, _: &ClickEvent, _, cx| {
                act(
                    v,
                    MarkdownAction::RequestRemoteImage {
                        url: u.clone(),
                        caption: cap.clone(),
                    },
                    cx,
                );
            }))
            .child(
                div()
                    .text_size(px(12.0 * t.ui_scale))
                    .text_color(t.text_secondary)
                    .child(format!("🌐 远程图片（点击安全加载）：{}", res.alt)),
            )
            .child(
                div()
                    .text_size(px(11.0 * t.ui_scale))
                    .text_color(t.accent)
                    .child("灯箱加载 ↗"),
            )
            .into_any_element();
    }

    match resolve_safe_local_resource(url, rc.md_path, rc.auth_root) {
        Ok((local_path, _)) => {
            let act = on_action.clone();
            let lp = local_path.clone();
            let cap = if res.alt.is_empty() {
                local_path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default()
            } else {
                res.alt.clone()
            };
            div()
                .id(SharedString::from(format!("md-local-img-{}", node_id.0)))
                .w_full()
                .my(px(8.0))
                .p(px(8.0))
                .rounded(px(8.0))
                .bg(t.card_bg)
                .border_1()
                .border_color(t.border_subtle)
                .cursor_pointer()
                .flex()
                .flex_col()
                .items_center()
                .gap(px(6.0))
                .on_click(cx.listener(move |v, _: &ClickEvent, _, cx| {
                    act(
                        v,
                        MarkdownAction::OpenImageLightbox {
                            path: lp.clone(),
                            caption: cap.clone(),
                        },
                        cx,
                    );
                }))
                .child(
                    img(local_path)
                        .max_w(px(720.0))
                        .max_h(px(480.0))
                        .object_fit(ObjectFit::Contain)
                        .rounded(px(6.0)),
                )
                .when(!res.alt.is_empty(), |el| {
                    el.child(
                        div()
                            .text_size(px(11.0 * t.ui_scale))
                            .text_color(t.text_muted)
                            .child(res.alt.clone()),
                    )
                })
                .into_any_element()
        }
        Err(err) => div()
            .w_full()
            .my(px(6.0))
            .p(px(10.0))
            .rounded(px(8.0))
            .bg(t.card_bg)
            .border_1()
            .border_color(t.warning)
            .text_size(px(11.5 * t.ui_scale))
            .text_color(t.warning)
            .child(format!("⚠ 图片未加载（{}）：{err}", res.raw_url))
            .into_any_element(),
    }
}

fn format_table_tsv(tbl: &snaildock_markdown::TableBlock) -> String {
    let mut lines = Vec::with_capacity(tbl.rows.len() + 1);
    if !tbl.header.is_empty() {
        lines.push(
            tbl.header
                .iter()
                .map(|c| inlines_plain_text(&c.inlines).replace(['\t', '\n'], " "))
                .collect::<Vec<_>>()
                .join("\t"),
        );
    }
    for r in &tbl.rows {
        lines.push(
            r.cells
                .iter()
                .map(|c| inlines_plain_text(&c.inlines).replace(['\t', '\n'], " "))
                .collect::<Vec<_>>()
                .join("\t"),
        );
    }
    lines.join("\n")
}

fn render_table_header<V: 'static>(
    block: &Block,
    tbl: &snaildock_markdown::TableBlock,
    col_widths: &[f32],
    rc: &RenderCtx<'_>,
    cx: &gpui::Context<V>,
    on_action: &(impl Fn(&mut V, MarkdownAction, &mut gpui::Context<V>) + Clone + 'static),
) -> AnyElement {
    let node_id = block.id;
    let t = rc.theme;
    let col_count = col_widths.len().max(tbl.header.len());
    let fracs = crate::projection::compute_table_column_fractions(col_widths);
    let min_tbl_w = compute_table_min_width_px(tbl);
    let cell_px = if col_count >= 5 { 7.0 } else { 10.0 };

    let tsv_copy = format_table_tsv(tbl);
    let md_copy = rc.doc.source.text.slice_bytes(block.span).into_owned();
    let act_tsv = on_action.clone();
    let act_md = on_action.clone();
    let table_bar = div()
        .w_full()
        .mt(px(8.0))
        .pb(px(3.0))
        .flex()
        .flex_row()
        .items_center()
        .justify_end()
        .gap(px(5.0))
        .child(
            div()
                .id(SharedString::from(format!("md-tbl-cp-txt-{}", node_id.0)))
                .px(px(6.0))
                .py(px(1.5))
                .rounded(px(4.0))
                .bg(t.card_bg)
                .border_1()
                .border_color(t.border_subtle)
                .text_size(px(9.5 * t.ui_scale))
                .text_color(t.text_muted)
                .cursor_pointer()
                .hover(|s| s.text_color(t.text_primary))
                .on_click(cx.listener(move |v, _: &ClickEvent, _, cx| {
                    cx.stop_propagation();
                    act_tsv(
                        v,
                        MarkdownAction::CopyText {
                            text: tsv_copy.clone(),
                            label: "✓ 已复制表格纯文本 (TSV)".into(),
                        },
                        cx,
                    );
                }))
                .child("复制文本"),
        )
        .child(
            div()
                .id(SharedString::from(format!("md-tbl-cp-md-{}", node_id.0)))
                .px(px(6.0))
                .py(px(1.5))
                .rounded(px(4.0))
                .bg(t.card_bg)
                .border_1()
                .border_color(t.border_subtle)
                .text_size(px(9.5 * t.ui_scale))
                .text_color(t.text_muted)
                .cursor_pointer()
                .hover(|s| s.text_color(t.text_primary))
                .on_click(cx.listener(move |v, _: &ClickEvent, _, cx| {
                    cx.stop_propagation();
                    act_md(
                        v,
                        MarkdownAction::CopyText {
                            text: md_copy.clone(),
                            label: "✓ 已复制表格 Markdown 源码".into(),
                        },
                        cx,
                    );
                }))
                .child("复制 Markdown"),
        );

    let mut row_div = div()
        .w_full()
        .min_w(if min_tbl_w > rc.avail_width {
            px(min_tbl_w)
        } else {
            px(0.0)
        })
        .overflow_hidden()
        .bg(t.table_header_bg)
        .border_1()
        .border_color(t.border_subtle)
        .rounded_t(px(7.0))
        .flex()
        .flex_row();

    for ci in 0..col_count {
        let frac = fracs
            .get(ci)
            .copied()
            .unwrap_or(1.0 / (col_count.max(1) as f32));
        let align = tbl.alignments.get(ci).copied().unwrap_or(TableAlign::None);
        let content = if let Some(cell) = tbl.header.get(ci) {
            render_rich_inlines_ext(
                format!("md-th-{}-{}", node_id.0, ci),
                &cell.inlines,
                t.body_font_size - 0.5,
                t.text_primary,
                FontWeight::BOLD,
                rc.inline_math,
                rc.search_q,
                rc.search_opts,
                t,
                cx,
                {
                    let a = on_action.clone();
                    move |v, tgt, cx| a(v, MarkdownAction::OpenLink(tgt), cx)
                },
                {
                    let a = on_action.clone();
                    move |v, lbl, cx| a(v, MarkdownAction::JumpToFootnote(lbl), cx)
                },
                {
                    let a = on_action.clone();
                    move |v, latex, cx| {
                        a(
                            v,
                            MarkdownAction::CopyText {
                                text: latex,
                                label: "✓ 已复制行内 LaTeX 公式源码".into(),
                            },
                            cx,
                        )
                    }
                },
            )
        } else {
            div().into_any_element()
        };
        let mut cell_div = div()
            .w(gpui::relative(frac))
            .flex_shrink()
            .min_w(px(0.0))
            .overflow_hidden()
            .px(px(cell_px))
            .py(px(6.0))
            .when(ci > 0, |el| el.border_l_1().border_color(t.border_subtle))
            .child(content);
        cell_div = apply_table_align(cell_div, align);
        row_div = row_div.child(cell_div);
    }

    let table_head = if min_tbl_w > rc.avail_width {
        div()
            .id(SharedString::from(format!("md-th-scroll-{}", node_id.0)))
            .w_full()
            .overflow_x_scroll()
            .child(row_div)
            .into_any_element()
    } else {
        row_div.into_any_element()
    };

    div()
        .w_full()
        .flex()
        .flex_col()
        .child(table_bar)
        .child(table_head)
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_table_rows_chunk<V: 'static>(
    node_id: NodeId,
    tbl: &snaildock_markdown::TableBlock,
    row_range: std::ops::Range<usize>,
    col_widths: &[f32],
    is_last_chunk: bool,
    rc: &RenderCtx<'_>,
    cx: &gpui::Context<V>,
    on_action: &(impl Fn(&mut V, MarkdownAction, &mut gpui::Context<V>) + Clone + 'static),
) -> AnyElement {
    let t = rc.theme;
    let col_count = col_widths.len().max(tbl.header.len());
    let fracs = crate::projection::compute_table_column_fractions(col_widths);
    let min_tbl_w = compute_table_min_width_px(tbl);
    let cell_px = if col_count >= 5 { 7.0 } else { 10.0 };
    let mut chunk_col = div()
        .w_full()
        .min_w(if min_tbl_w > rc.avail_width {
            px(min_tbl_w)
        } else {
            px(0.0)
        })
        .overflow_hidden()
        .border_l_1()
        .border_r_1()
        .border_color(t.border_subtle)
        .flex()
        .flex_col();

    let end = row_range.end.min(tbl.rows.len());
    for ri in row_range.start..end {
        let row = &tbl.rows[ri];
        let mut rdiv = div()
            .w_full()
            .min_w(px(0.0))
            .overflow_hidden()
            .border_t_1()
            .border_color(t.border_subtle)
            .bg(if ri % 2 == 1 {
                t.table_stripe_bg
            } else {
                gpui::transparent_black()
            })
            .flex()
            .flex_row();
        for ci in 0..col_count {
            let frac = fracs
                .get(ci)
                .copied()
                .unwrap_or(1.0 / (col_count.max(1) as f32));
            let align = tbl.alignments.get(ci).copied().unwrap_or(TableAlign::None);
            let content = if let Some(cell) = row.cells.get(ci) {
                render_rich_inlines_ext(
                    format!("md-td-{}-{}-{}", node_id.0, ri, ci),
                    &cell.inlines,
                    t.body_font_size - 0.5,
                    t.text_secondary,
                    FontWeight::NORMAL,
                    rc.inline_math,
                    rc.search_q,
                    rc.search_opts,
                    t,
                    cx,
                    {
                        let a = on_action.clone();
                        move |v, tgt, cx| a(v, MarkdownAction::OpenLink(tgt), cx)
                    },
                    {
                        let a = on_action.clone();
                        move |v, lbl, cx| a(v, MarkdownAction::JumpToFootnote(lbl), cx)
                    },
                    {
                        let a = on_action.clone();
                        move |v, latex, cx| {
                            a(
                                v,
                                MarkdownAction::CopyText {
                                    text: latex,
                                    label: "✓ 已复制行内 LaTeX 公式源码".into(),
                                },
                                cx,
                            )
                        }
                    },
                )
            } else {
                div().into_any_element()
            };
            let mut cdiv = div()
                .w(gpui::relative(frac))
                .flex_shrink()
                .min_w(px(0.0))
                .overflow_hidden()
                .px(px(cell_px))
                .py(px(5.5))
                .when(ci > 0, |el| el.border_l_1().border_color(t.border_subtle))
                .child(content);
            cdiv = apply_table_align(cdiv, align);
            rdiv = rdiv.child(cdiv);
        }
        chunk_col = chunk_col.child(rdiv);
    }

    if is_last_chunk {
        chunk_col = chunk_col.border_b_1().rounded_b(px(7.0)).mb(px(8.0));
    }
    if min_tbl_w > rc.avail_width {
        div()
            .id(SharedString::from(format!(
                "md-tb-scroll-{}-{}",
                node_id.0, row_range.start
            )))
            .w_full()
            .overflow_x_scroll()
            .child(chunk_col)
            .into_any_element()
    } else {
        chunk_col.into_any_element()
    }
}

fn apply_table_align(d: Div, align: TableAlign) -> Div {
    match align {
        TableAlign::Center => d.text_center(),
        TableAlign::Right => d.text_right(),
        TableAlign::Left | TableAlign::None => d,
    }
}
