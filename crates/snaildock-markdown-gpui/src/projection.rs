//! Secondary virtualization projection for `gpui::ListState` (Doc 05 §8.9 & §8.12):
//! splits long code blocks into source-mapped chunks and large tables into row slices sharing
//! one unified column-width geometry.

use std::collections::HashSet;
use std::ops::Range;

use snaildock_document::SourceSpan;
use snaildock_markdown::{
    inlines_plain_text, Block, BlockKind, MarkdownDocumentSnapshot, NodeId, TableBlock,
};

pub const CODE_CHUNK_LINES: usize = 48;
pub const TABLE_CHUNK_ROWS: usize = 24;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LayoutItemId {
    pub node_id: NodeId,
    pub part_id: usize,
}

#[derive(Debug, Clone)]
pub enum ProjectedItemKind {
    /// Ordinary single-item block index into `doc.blocks`.
    WholeBlock { block_index: usize },
    /// Header toolbar for a fenced/indented code block.
    CodeHeader {
        block_index: usize,
        folded: bool,
        total_lines: usize,
    },
    /// Virtualized slice of lines inside a code block with exact parent line numbers.
    CodeChunk {
        block_index: usize,
        line_range: Range<usize>,
        is_last_chunk: bool,
    },
    /// Header row for a table sharing unified column widths across all row chunks.
    TableHeader {
        block_index: usize,
        col_widths_px: Vec<f32>,
    },
    /// Virtualized row slice of a table reusing the exact same `col_widths_px`.
    TableRowsChunk {
        block_index: usize,
        row_range: Range<usize>,
        col_widths_px: Vec<f32>,
        is_last_chunk: bool,
    },
}

#[derive(Debug, Clone)]
pub struct ProjectedBlockItem {
    pub id: LayoutItemId,
    pub block_index: usize,
    /// Exact source byte span in the parent Markdown document covered by this visual item.
    pub source_span: SourceSpan,
    pub kind: ProjectedItemKind,
}

/// Build the virtualized list projection for `gpui::ListState`.
pub fn build_view_projection(
    doc: &MarkdownDocumentSnapshot,
    folded_code_nodes: &HashSet<NodeId>,
    avail_width_px: f32,
) -> Vec<ProjectedBlockItem> {
    build_view_projection_with_folds(doc, folded_code_nodes, &HashSet::new(), avail_width_px)
}

/// Build the virtualized list projection respecting both folded code blocks and collapsed
/// heading sections (skipping blocks under a collapsed heading until the next heading of
/// equal or higher level).
pub fn build_view_projection_with_folds(
    doc: &MarkdownDocumentSnapshot,
    folded_code_nodes: &HashSet<NodeId>,
    collapsed_heading_nodes: &HashSet<NodeId>,
    avail_width_px: f32,
) -> Vec<ProjectedBlockItem> {
    let mut items = Vec::with_capacity(doc.blocks.len() + 16);
    let mut skip_under_level: Option<u8> = None;

    for (block_idx, block) in doc.blocks.iter().enumerate() {
        if let Some(collapsed_lvl) = skip_under_level {
            if let BlockKind::Heading { level, .. } = &block.kind {
                if *level <= collapsed_lvl {
                    skip_under_level = None;
                } else {
                    continue;
                }
            } else {
                continue;
            }
        }
        if let BlockKind::Heading { level, .. } = &block.kind {
            if collapsed_heading_nodes.contains(&block.id) {
                skip_under_level = Some(*level);
            }
        }
        match &block.kind {
            BlockKind::Code(snippet) => {
                let folded = folded_code_nodes.contains(&block.id);
                let total_lines = snippet.line_count.max(1);
                let header_end = snippet
                    .map
                    .local_line_to_parent_span(0)
                    .map_or(block.span.start, |s| s.start);
                items.push(ProjectedBlockItem {
                    id: LayoutItemId {
                        node_id: block.id,
                        part_id: 0,
                    },
                    block_index: block_idx,
                    source_span: SourceSpan::new(
                        block.span.start,
                        header_end.max(block.span.start),
                    ),
                    kind: ProjectedItemKind::CodeHeader {
                        block_index: block_idx,
                        folded,
                        total_lines,
                    },
                });
                if !folded {
                    let mut start_line = 0usize;
                    let mut part = 1usize;
                    while start_line < total_lines {
                        let end_line = (start_line + CODE_CHUNK_LINES).min(total_lines);
                        let chunk_start = snippet
                            .map
                            .local_line_to_parent_span(start_line)
                            .map_or(block.span.start, |s| s.start);
                        let chunk_end = snippet
                            .map
                            .local_line_to_parent_span(end_line.saturating_sub(1))
                            .map_or(block.span.end, |s| s.end);
                        items.push(ProjectedBlockItem {
                            id: LayoutItemId {
                                node_id: block.id,
                                part_id: part,
                            },
                            block_index: block_idx,
                            source_span: SourceSpan::new(chunk_start, chunk_end.max(chunk_start)),
                            kind: ProjectedItemKind::CodeChunk {
                                block_index: block_idx,
                                line_range: start_line..end_line,
                                is_last_chunk: end_line >= total_lines,
                            },
                        });
                        start_line = end_line;
                        part += 1;
                    }
                }
            }
            BlockKind::Table(table) => {
                let col_widths = compute_shared_table_column_widths(table, avail_width_px);
                items.push(ProjectedBlockItem {
                    id: LayoutItemId {
                        node_id: block.id,
                        part_id: 0,
                    },
                    block_index: block_idx,
                    source_span: table
                        .header
                        .first()
                        .zip(table.header.last())
                        .map(|(a, b)| SourceSpan::new(a.span.start, b.span.end))
                        .unwrap_or(block.span),
                    kind: ProjectedItemKind::TableHeader {
                        block_index: block_idx,
                        col_widths_px: col_widths.clone(),
                    },
                });
                let total_rows = table.rows.len();
                let mut start_row = 0usize;
                let mut part = 1usize;
                while start_row < total_rows {
                    let end_row = (start_row + TABLE_CHUNK_ROWS).min(total_rows);
                    let r_start = table.rows[start_row].span.start;
                    let r_end = table.rows[end_row - 1].span.end;
                    items.push(ProjectedBlockItem {
                        id: LayoutItemId {
                            node_id: block.id,
                            part_id: part,
                        },
                        block_index: block_idx,
                        source_span: SourceSpan::new(r_start, r_end.max(r_start)),
                        kind: ProjectedItemKind::TableRowsChunk {
                            block_index: block_idx,
                            row_range: start_row..end_row,
                            col_widths_px: col_widths.clone(),
                            is_last_chunk: end_row >= total_rows,
                        },
                    });
                    start_row = end_row;
                    part += 1;
                }
            }
            _ => {
                items.push(ProjectedBlockItem {
                    id: LayoutItemId {
                        node_id: block.id,
                        part_id: 0,
                    },
                    block_index: block_idx,
                    source_span: block.span,
                    kind: ProjectedItemKind::WholeBlock {
                        block_index: block_idx,
                    },
                });
            }
        }
    }

    items
}

/// Count how many subsequent top-level blocks belong to the heading section at `block_index`.
pub fn heading_section_block_count(doc: &MarkdownDocumentSnapshot, block_index: usize) -> usize {
    let Some(Block {
        kind: BlockKind::Heading { level, .. },
        ..
    }) = doc.blocks.get(block_index)
    else {
        return 0;
    };
    let mut count = 0usize;
    for blk in &doc.blocks[(block_index + 1)..] {
        if let BlockKind::Heading {
            level: next_lvl, ..
        } = &blk.kind
        {
            if next_lvl <= level {
                break;
            }
        }
        count += 1;
    }
    count
}

/// Compute minimum readable width for a table so wide multi-column tables trigger horizontal
/// scroll instead of crushing columns below legible widths.
pub fn compute_table_min_width_px(table: &TableBlock) -> f32 {
    let col_count = table
        .header
        .len()
        .max(table.alignments.len())
        .max(table.rows.iter().map(|r| r.cells.len()).max().unwrap_or(0));
    if col_count <= 4 {
        return 0.0;
    }
    (col_count as f32) * 110.0
}

fn visual_text_columns(s: &str) -> f32 {
    s.chars()
        .map(|c| {
            if c.is_ascii() {
                1.0
            } else if (c as u32) >= 0x1100 {
                1.85
            } else {
                1.1
            }
        })
        .sum()
}

/// Compute ONE uniform column-width geometry across header + all rows so row virtualization
/// never causes shifting columns (Doc 05 §8.7).
///
/// Weights columns by CJK-aware visual width (blending 75th-percentile typical row width with max
/// width so a single outlier cell never starves wider prose columns) and scales both up AND down
/// to fit `avail_width_px`.
pub fn compute_shared_table_column_widths(table: &TableBlock, avail_width_px: f32) -> Vec<f32> {
    let col_count = table
        .header
        .len()
        .max(table.alignments.len())
        .max(table.rows.iter().map(|r| r.cells.len()).max().unwrap_or(0));
    if col_count == 0 {
        return Vec::new();
    }

    let mut hdr_cols = vec![4.0f32; col_count];
    for (ci, cell) in table.header.iter().enumerate() {
        let w = visual_text_columns(&inlines_plain_text(&cell.inlines));
        hdr_cols[ci] = hdr_cols[ci].max(w);
    }

    let mut per_col_rows: Vec<Vec<f32>> = vec![Vec::new(); col_count];
    for row in table.rows.iter().take(500) {
        for (ci, cell) in row.cells.iter().enumerate() {
            if ci < col_count {
                per_col_rows[ci].push(visual_text_columns(&inlines_plain_text(&cell.inlines)));
            }
        }
    }

    let raw_px: Vec<f32> = (0..col_count)
        .map(|ci| {
            let mut ws = std::mem::take(&mut per_col_rows[ci]);
            let rep = if ws.is_empty() {
                hdr_cols[ci]
            } else {
                ws.sort_by(|a, b| a.total_cmp(b));
                let max_w = *ws.last().unwrap_or(&hdr_cols[ci]);
                let p75_idx = ((ws.len() - 1) * 3) / 4;
                let p75_w = ws[p75_idx];
                hdr_cols[ci].max(p75_w * 0.7 + max_w * 0.3)
            };
            (rep.clamp(4.0, 120.0) * 8.0 + 28.0).clamp(72.0, 560.0)
        })
        .collect();

    let total_raw: f32 = raw_px.iter().sum();
    let target_w = avail_width_px.max(200.0);
    if total_raw > 1.0 {
        let scale = target_w / total_raw;
        raw_px
            .into_iter()
            .map(|w| (w * scale).round().max(1.0))
            .collect()
    } else {
        raw_px
    }
}

/// Convert shared table column widths into normalized responsive width fractions summing to `1.0`.
///
/// Using proportional fractions (`gpui::relative(frac)`) on every table cell keeps header and all
/// virtualized row chunks aligned while allowing tables to reflow immediately whenever the window,
/// sidebar, split pane, or reading-width mode changes.
pub fn compute_table_column_fractions(col_widths: &[f32]) -> Vec<f32> {
    let n = col_widths.len();
    if n == 0 {
        return Vec::new();
    }
    if n == 1 {
        return vec![1.0];
    }
    let total: f32 = col_widths.iter().copied().map(|w| w.max(1.0)).sum();
    let min_frac = (1.0 / (n as f32 * 2.2)).min(0.08);
    let clamped: Vec<f32> = col_widths
        .iter()
        .copied()
        .map(|w| (w.max(1.0) / total).max(min_frac))
        .collect();
    let norm: f32 = clamped.iter().sum::<f32>().max(1e-6);
    clamped.into_iter().map(|f| f / norm).collect()
}

/// Precisely map a source byte offset to the projected virtual item (including exact code chunk!).
pub fn map_source_byte_to_projected_index(
    items: &[ProjectedBlockItem],
    source_byte: usize,
) -> usize {
    if items.is_empty() {
        return 0;
    }
    for (idx, item) in items.iter().enumerate() {
        if item.source_span.contains_inclusive(source_byte) {
            return idx;
        }
        if item.source_span.start > source_byte {
            return idx.saturating_sub(1);
        }
    }
    items.len() - 1
}

/// Map a top-level AST block index (e.g. TOC heading `block_index`) to its first projected item.
pub fn map_block_index_to_projected_index(
    items: &[ProjectedBlockItem],
    block_index: usize,
) -> usize {
    items
        .iter()
        .position(|it| it.block_index == block_index)
        .unwrap_or(0)
}

/// Collect the 1-based parent source line numbers for every line in a `CodeSnippet`.
pub fn snippet_parent_line_numbers(doc: &MarkdownDocumentSnapshot, block: &Block) -> Vec<usize> {
    let BlockKind::Code(ref snippet) = block.kind else {
        return Vec::new();
    };
    (0..snippet.line_count)
        .map(|local_line| {
            snippet
                .map
                .local_line_to_parent_span(local_line)
                .map(|sp| {
                    doc.source
                        .lines
                        .byte_to_line_col_utf8(sp.start)
                        .display_line()
                })
                .unwrap_or(local_line + 1)
        })
        .collect()
}
