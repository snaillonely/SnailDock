use std::collections::HashMap;

use snaildock_document::SourceSpan;
use serde::{Deserialize, Serialize};

use crate::model::{inlines_plain_text, Block, BlockKind, Inline, InlineKind, NodeId};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutlineEntry {
    pub node_id: NodeId,
    pub level: u8,
    pub title: String,
    pub anchor: String,
    pub span: SourceSpan,
    pub block_index: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OutlineIndex {
    entries: Vec<OutlineEntry>,
}

impl OutlineIndex {
    pub fn entries(&self) -> &[OutlineEntry] {
        &self.entries
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn resolve_anchor(&self, fragment: &str) -> Option<&OutlineEntry> {
        let decoded = percent_encoding::percent_decode_str(fragment.trim_start_matches('#'))
            .decode_utf8_lossy()
            .to_lowercase();
        self.entries
            .iter()
            .find(|e| e.anchor == decoded || e.anchor.to_lowercase() == decoded)
    }

    pub fn active_index_for_block(&self, block_index: usize) -> usize {
        let mut active = 0usize;
        for (i, e) in self.entries.iter().enumerate() {
            if e.block_index <= block_index {
                active = i;
            } else {
                break;
            }
        }
        active
    }
}

/// Deterministic GitHub/Unicode-friendly heading slugifier with duplicate disambiguation.
#[derive(Default)]
pub struct SlugGenerator {
    seen: HashMap<String, usize>,
}

impl SlugGenerator {
    pub fn generate(&mut self, heading_text: &str) -> String {
        let base = slugify_heading(heading_text);
        let base = if base.is_empty() {
            "section".to_string()
        } else {
            base
        };
        let count = self.seen.entry(base.clone()).or_insert(0);
        let idx = *count;
        *count += 1;
        if idx == 0 {
            base
        } else {
            format!("{base}-{idx}")
        }
    }
}

pub fn slugify_heading(title: &str) -> String {
    let mut out = String::with_capacity(title.len());
    let mut prev_dash = false;
    for ch in title.trim().chars() {
        if ch.is_alphanumeric() {
            for lower in ch.to_lowercase() {
                out.push(lower);
            }
            prev_dash = false;
        } else if ch == '-' || ch == '_' || ch.is_whitespace() {
            if !out.is_empty() && !prev_dash {
                out.push('-');
                prev_dash = true;
            }
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FootnoteDefTarget {
    pub label: String,
    pub node_id: NodeId,
    pub block_index: usize,
    pub span: SourceSpan,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FootnoteRefOrigin {
    pub label: String,
    pub block_index: usize,
    pub span: SourceSpan,
}

/// Bidirectional footnote lookup (ref -> def and def -> first/all refs).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FootnoteIndex {
    defs: HashMap<String, FootnoteDefTarget>,
    refs: HashMap<String, Vec<FootnoteRefOrigin>>,
}

impl FootnoteIndex {
    pub fn definition(&self, label: &str) -> Option<&FootnoteDefTarget> {
        self.defs.get(label)
    }

    pub fn references(&self, label: &str) -> &[FootnoteRefOrigin] {
        self.refs.get(label).map_or(&[], Vec::as_slice)
    }

    pub fn first_reference(&self, label: &str) -> Option<&FootnoteRefOrigin> {
        self.references(label).first()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProjectedSegment {
    pub projected: SourceSpan,
    pub source: SourceSpan,
    pub block_index: usize,
    pub node_id: Option<NodeId>,
    pub is_diagram: bool,
}

/// Visible rendered body text projection with piecewise source mapping (Doc 06 §5.5 Preview search & copy).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TextProjection {
    pub text: String,
    pub segments: Vec<ProjectedSegment>,
}

impl TextProjection {
    pub fn find_matches(&self, query: &str, case_sensitive: bool) -> Vec<(SourceSpan, usize)> {
        let opts = snaildock_document::SearchOptions {
            case_sensitive,
            whole_word: false,
            regex: false,
            max_matches: 10_000,
        };
        self.find_matches_with_options(query, &opts)
            .unwrap_or_default()
    }

    pub fn find_matches_with_options(
        &self,
        query: &str,
        options: &snaildock_document::SearchOptions,
    ) -> Result<Vec<(SourceSpan, usize)>, snaildock_document::SearchError> {
        if query.is_empty() || self.text.is_empty() {
            return Ok(Vec::new());
        }
        let imm = snaildock_document::ImmutableText::new(self.text.clone());
        let lines = snaildock_document::LineIndex::build_from_str(&self.text);
        let res = snaildock_document::search_text(
            snaildock_document::DocumentId(0),
            snaildock_document::Revision::INITIAL,
            &imm,
            &lines,
            query,
            options,
        )?;
        let mut results = Vec::with_capacity(res.matches.len());
        for m in res.matches {
            if let Some((src, blk)) = self.map_projected_range(m.span.start, m.span.end) {
                results.push((src, blk));
            }
        }
        Ok(results)
    }

    pub fn map_projected_range(
        &self,
        proj_start: usize,
        proj_end: usize,
    ) -> Option<(SourceSpan, usize)> {
        let idx = self
            .segments
            .partition_point(|s| s.projected.end <= proj_start);
        let seg = self.segments.get(idx)?;
        let rel_start = proj_start.saturating_sub(seg.projected.start);
        let src_start = (seg.source.start + rel_start).min(seg.source.end);
        let end_idx = self
            .segments
            .partition_point(|s| s.projected.end < proj_end)
            .min(self.segments.len().saturating_sub(1));
        let end_seg = self.segments.get(end_idx).unwrap_or(seg);
        let src_end = if end_idx == idx {
            let rel_len = proj_end.saturating_sub(proj_start);
            (src_start + rel_len).min(seg.source.end)
        } else {
            let rel_end = proj_end.saturating_sub(end_seg.projected.start);
            (end_seg.source.start + rel_end).min(end_seg.source.end)
        };
        Some((
            SourceSpan::new(src_start, src_end.max(src_start)),
            seg.block_index,
        ))
    }

    /// Extract visible plain text overlapping a source selection range across blocks.
    pub fn visible_text_for_source_span(&self, range: SourceSpan) -> String {
        self.visible_text_for_source_span_filtered(range, &std::collections::HashSet::new())
    }

    /// Extract visible plain text overlapping `range`, skipping hidden folded code nodes and
    /// treating Mermaid diagrams as atomic objects (Doc 05 §8.10 & Doc 06 §5.5).
    pub fn visible_text_for_source_span_filtered(
        &self,
        range: SourceSpan,
        folded_nodes: &std::collections::HashSet<NodeId>,
    ) -> String {
        let mut out = String::new();
        let mut last_blk: Option<usize> = None;
        for seg in &self.segments {
            if !seg.source.overlaps(range) {
                continue;
            }
            if seg.node_id.is_some_and(|nid| folded_nodes.contains(&nid)) {
                continue;
            }
            if let Some(prev) = last_blk {
                if prev != seg.block_index && !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
            }
            if seg.is_diagram {
                out.push_str("[Mermaid Diagram]");
                last_blk = Some(seg.block_index);
                continue;
            }
            let slice = &self.text[seg.projected.as_range()];
            if seg.source.start >= range.start && seg.source.end <= range.end {
                out.push_str(slice);
            } else {
                let rel_s = range
                    .start
                    .saturating_sub(seg.source.start)
                    .min(slice.len());
                let rel_e = range.end.saturating_sub(seg.source.start).min(slice.len());
                let s = floor_char_boundary(slice, rel_s);
                let e = ceil_char_boundary(slice, rel_e).max(s);
                out.push_str(&slice[s..e]);
            }
            last_blk = Some(seg.block_index);
        }
        out
    }
}

fn floor_char_boundary(s: &str, mut i: usize) -> usize {
    i = i.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn ceil_char_boundary(s: &str, mut i: usize) -> usize {
    i = i.min(s.len());
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

/// Build unified outline, footnote, text projection, and reading statistics from parsed AST blocks.
pub fn build_document_indices(
    blocks: &[Block],
    source_text: &str,
) -> (OutlineIndex, FootnoteIndex, TextProjection, usize, usize) {
    let mut outline = OutlineIndex::default();
    let mut footnotes = FootnoteIndex::default();
    let mut projection = TextProjection::default();

    for (top_idx, block) in blocks.iter().enumerate() {
        index_block(
            block,
            top_idx,
            source_text,
            &mut outline,
            &mut footnotes,
            &mut projection,
        );
    }

    let word_count = count_ast_words(&projection.text);
    let read_minutes = (word_count / 240).max(1);
    (outline, footnotes, projection, word_count, read_minutes)
}

fn index_block(
    block: &Block,
    top_idx: usize,
    source_text: &str,
    outline: &mut OutlineIndex,
    footnotes: &mut FootnoteIndex,
    proj: &mut TextProjection,
) {
    match &block.kind {
        BlockKind::Heading {
            level,
            children,
            anchor,
        } => {
            let title = inlines_plain_text(children);
            outline.entries.push(OutlineEntry {
                node_id: block.id,
                level: *level,
                title,
                anchor: anchor.clone(),
                span: block.span,
                block_index: top_idx,
            });
            project_inlines(children, top_idx, footnotes, proj);
            push_newline_sep(proj);
        }
        BlockKind::Paragraph(inlines) => {
            project_inlines(inlines, top_idx, footnotes, proj);
            push_newline_sep(proj);
        }
        BlockKind::Quote(children) | BlockKind::Alert { children, .. } => {
            for ch in children {
                index_block(ch, top_idx, source_text, outline, footnotes, proj);
            }
        }
        BlockKind::Details {
            summary, children, ..
        } => {
            if let Some(s) = summary {
                push_projected_segment(proj, s, block.span, top_idx);
                push_newline_sep(proj);
            }
            for ch in children {
                index_block(ch, top_idx, source_text, outline, footnotes, proj);
            }
        }
        BlockKind::List { items, .. } => {
            for item in items {
                for ch in &item.children {
                    index_block(ch, top_idx, source_text, outline, footnotes, proj);
                }
            }
        }
        BlockKind::Code(snippet) => {
            for (line_idx, line) in snippet.text.lines().enumerate() {
                let src_span = snippet
                    .map
                    .local_line_to_parent_span(line_idx)
                    .unwrap_or(block.span);
                push_projected_segment_meta(
                    proj,
                    line,
                    src_span,
                    top_idx,
                    Some(snippet.node),
                    false,
                );
                push_newline_sep(proj);
            }
        }
        BlockKind::Table(tbl) => {
            for cell in &tbl.header {
                project_inlines(&cell.inlines, top_idx, footnotes, proj);
                proj.text.push('\t');
            }
            push_newline_sep(proj);
            for row in &tbl.rows {
                for cell in &row.cells {
                    project_inlines(&cell.inlines, top_idx, footnotes, proj);
                    proj.text.push('\t');
                }
                push_newline_sep(proj);
            }
        }
        BlockKind::Equation(m) => {
            push_projected_segment(proj, &m.latex, m.raw_span, top_idx);
            push_newline_sep(proj);
        }
        BlockKind::Diagram(d) => {
            push_projected_segment_meta(proj, &d.source, d.raw_span, top_idx, Some(block.id), true);
            push_newline_sep(proj);
        }
        BlockKind::FootnoteDefinition { label, children } => {
            footnotes.defs.insert(
                label.clone(),
                FootnoteDefTarget {
                    label: label.clone(),
                    node_id: block.id,
                    block_index: top_idx,
                    span: block.span,
                },
            );
            for ch in children {
                index_block(ch, top_idx, source_text, outline, footnotes, proj);
            }
        }
        BlockKind::Unsupported { raw_span, .. } => {
            let clamped = SourceSpan::clamp(*raw_span, source_text.len());
            let raw = &source_text[clamped.as_range()];
            push_projected_segment(proj, raw, *raw_span, top_idx);
            push_newline_sep(proj);
        }
        BlockKind::Rule => {}
    }
}

fn project_inlines(
    inlines: &[Inline],
    top_idx: usize,
    footnotes: &mut FootnoteIndex,
    proj: &mut TextProjection,
) {
    for inl in inlines {
        match &inl.kind {
            InlineKind::Text(s) | InlineKind::Code(s) => {
                push_projected_segment(proj, s, inl.span, top_idx);
            }
            InlineKind::SoftBreak => {
                push_projected_segment(proj, " ", inl.span, top_idx);
            }
            InlineKind::HardBreak => {
                push_projected_segment(proj, "\n", inl.span, top_idx);
            }
            InlineKind::Strong(ch)
            | InlineKind::Emphasis(ch)
            | InlineKind::Strike(ch)
            | InlineKind::Superscript(ch)
            | InlineKind::Subscript(ch)
            | InlineKind::Link { children: ch, .. } => {
                project_inlines(ch, top_idx, footnotes, proj);
            }
            InlineKind::Image(r) => {
                if !r.alt.is_empty() {
                    push_projected_segment(proj, &r.alt, r.span, top_idx);
                }
            }
            InlineKind::Math(m) => {
                push_projected_segment(proj, &m.latex, m.raw_span, top_idx);
            }
            InlineKind::FootnoteRef(label) => {
                footnotes
                    .refs
                    .entry(label.clone())
                    .or_default()
                    .push(FootnoteRefOrigin {
                        label: label.clone(),
                        block_index: top_idx,
                        span: inl.span,
                    });
                push_projected_segment(proj, &format!("[^{label}]"), inl.span, top_idx);
            }
            InlineKind::Unsupported(_) => {}
        }
    }
}

fn push_projected_segment(
    proj: &mut TextProjection,
    text: &str,
    source: SourceSpan,
    block_index: usize,
) {
    push_projected_segment_meta(proj, text, source, block_index, None, false);
}

fn push_projected_segment_meta(
    proj: &mut TextProjection,
    text: &str,
    source: SourceSpan,
    block_index: usize,
    node_id: Option<NodeId>,
    is_diagram: bool,
) {
    if text.is_empty() {
        return;
    }
    let start = proj.text.len();
    proj.text.push_str(text);
    let end = proj.text.len();
    proj.segments.push(ProjectedSegment {
        projected: SourceSpan::new(start, end),
        source,
        block_index,
        node_id,
        is_diagram,
    });
}

fn push_newline_sep(proj: &mut TextProjection) {
    if !proj.text.is_empty() && !proj.text.ends_with('\n') {
        proj.text.push('\n');
    }
}

/// Count words across both CJK characters and space-delimited Latin words.
fn count_ast_words(text: &str) -> usize {
    let mut words = 0usize;
    let mut in_ascii_word = false;
    for ch in text.chars() {
        if is_cjk(ch) {
            words += 1;
            in_ascii_word = false;
        } else if ch.is_alphanumeric() {
            if !in_ascii_word {
                words += 1;
                in_ascii_word = true;
            }
        } else {
            in_ascii_word = false;
        }
    }
    words
}

fn is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0x3040..=0x30FF | 0xAC00..=0xD7AF
    )
}
