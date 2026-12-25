//! Native GPUI Markdown workbench: secondary virtualized ListState projection,
//! baseline-aligned inline RaTeX math, Merman Mermaid diagrams, shared embedded CodeSurface,
//! and TOC/search/anchor navigation.

pub mod paragraph;
pub mod projection;
pub mod render_image;
pub mod theme;
pub mod workbench;

pub use paragraph::{
    prepare_inline_math, render_rich_inlines, render_rich_inlines_ext,
    BaselineInlineParagraphElement, PreparedInlineMath,
};
pub use projection::{
    build_view_projection, build_view_projection_with_folds, compute_shared_table_column_widths,
    compute_table_column_fractions, compute_table_min_width_px, heading_section_block_count,
    map_block_index_to_projected_index, map_source_byte_to_projected_index,
    snippet_parent_line_numbers, LayoutItemId, ProjectedBlockItem, ProjectedItemKind,
    CODE_CHUNK_LINES, TABLE_CHUNK_ROWS,
};
pub use render_image::raster_to_render_image;
pub use theme::MarkdownTheme;
pub use workbench::{
    render_markdown_virtual_body, DiagramCamera, MarkdownAction, MarkdownViewState,
    PreparedDiagram, PreparedEquation,
};

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::Arc;

    use snaildock_document::{
        DocumentId, DocumentScope, ResourceBudget, Revision, SourceSnapshot, TrustScope,
    };
    use snaildock_markdown::parse_markdown_snapshot;

    use super::*;

    #[test]
    fn secondary_projection_chunks_120_line_code_block_with_exact_line_90_mapping() {
        let mut md = String::from("# Demo\n\n```rust\n");
        for i in 1..=120 {
            md.push_str(&format!("let v_{i} = {i};\n"));
        }
        md.push_str("```\n");
        let snap = Arc::new(SourceSnapshot::from_utf8(
            DocumentId::next(),
            DocumentScope::standalone(None, TrustScope::Untrusted),
            Revision::INITIAL,
            md,
        ));
        let doc = parse_markdown_snapshot(snap, &ResourceBudget::default());
        let items = build_view_projection(&doc, &HashSet::new(), 760.0);

        // Heading + CodeHeader + 3 CodeChunks (48 + 48 + 24 = 120) = 5 projected items!
        assert_eq!(items.len(), 5);
        // Find source byte of `let v_90 = 90;`
        let byte_90 = doc.source.text.as_str().find("let v_90 = 90;").unwrap();
        let proj_ix = map_source_byte_to_projected_index(&items, byte_90);
        // Must land in chunk 2 (index 3: 0=Heading, 1=CodeHeader, 2=Chunk0[0..48], 3=Chunk1[48..96])!
        assert_eq!(proj_ix, 3);
        match &items[proj_ix].kind {
            ProjectedItemKind::CodeChunk { line_range, .. } => {
                assert_eq!(*line_range, 48..96);
            }
            other => panic!("expected CodeChunk 48..96, got {other:?}"),
        }
    }

    #[test]
    fn table_virtualization_shares_identical_column_widths_across_chunks() {
        let mut md = String::from("| Name | Description | Score |\n| :--- | :---: | ---: |\n");
        for i in 0..60 {
            md.push_str(&format!("| item_{i} | long value text {i} | {i} |\n"));
        }
        let snap = Arc::new(SourceSnapshot::from_utf8(
            DocumentId::next(),
            DocumentScope::standalone(None, TrustScope::Untrusted),
            Revision::INITIAL,
            md,
        ));
        let doc = parse_markdown_snapshot(snap, &ResourceBudget::default());
        let items = build_view_projection(&doc, &HashSet::new(), 680.0);
        // TableHeader + 3 row chunks (24 + 24 + 12 = 60)
        assert_eq!(items.len(), 4);
        let header_w = match &items[0].kind {
            ProjectedItemKind::TableHeader { col_widths_px, .. } => col_widths_px.clone(),
            _ => panic!("expected table header"),
        };
        for chunk in &items[1..] {
            match &chunk.kind {
                ProjectedItemKind::TableRowsChunk { col_widths_px, .. } => {
                    assert_eq!(col_widths_px, &header_w);
                }
                _ => panic!("expected table chunk"),
            }
        }
    }

    #[test]
    fn table_column_widths_scale_down_for_narrow_panes_and_weight_cjk_descriptions() {
        let md = "\
| 目录 | 说明 |
| :--- | :--- |
| `crates/snaildock-ui` | GPUI + Metal 桌面界面（ui_kit 原语库、工作区、终端画布、Project Deck、Dashboard、编排看板） |
| `crates/snaildock-runtime` | 核心状态协调、多窗 Hub、编排 CTL 服务、Worktree 管理与热更新客户端（zed-reqwest） |
| `crates/snaildock-terminal` | POSIX PTY、VT/ANSI 解析器、屏幕网格、固定底部输入区、SDC4 二进制检查点 + 旧版回放兼容 |
| `apps/snaildock · snaildock-muxd · snaildock-hook` | 桌面主程序、常驻 PTY 复用/原子热更新守护进程、L3 Hook/CTL CLI |
";
        let snap = Arc::new(SourceSnapshot::from_utf8(
            DocumentId::next(),
            DocumentScope::standalone(None, TrustScope::Untrusted),
            Revision::INITIAL,
            md,
        ));
        let doc = parse_markdown_snapshot(snap, &ResourceBudget::default());
        let tbl = match &doc.blocks[0].kind {
            snaildock_markdown::BlockKind::Table(t) => t,
            other => panic!("expected table, got {other:?}"),
        };

        // Must scale DOWN cleanly when viewport is narrow (e.g. Split Workspace at 420px).
        let narrow = compute_shared_table_column_widths(tbl, 420.0);
        let narrow_sum: f32 = narrow.iter().sum();
        assert!(
            (narrow_sum - 420.0).abs() <= 2.0,
            "narrow table width sum {narrow_sum} must fit 420px viewport"
        );
        // Wide CJK description column must get more width than the narrow directory column.
        assert!(
            narrow[1] > narrow[0] * 1.5,
            "expected description column ({}) to significantly exceed directory column ({})",
            narrow[1],
            narrow[0]
        );

        let fracs = compute_table_column_fractions(&narrow);
        let frac_sum: f32 = fracs.iter().sum();
        assert!((frac_sum - 1.0).abs() < 1e-4);
        assert!(fracs[1] > 0.60 && fracs[0] < 0.40);
    }

    #[test]
    fn md_001_math_001_diagram_001_view_state_cache_folding_search_reveal_and_copy() {
        let md = "\
# Intro

Inline math $\\alpha + \\beta$ in prose.

```rust
let secret_token = 42;
```

```json
{\"a\":1,\"b\":[2,3]}
```

```mermaid title=\"Flow\"
flowchart LR
  A[Start] --> B[End]
```

<details><summary>More</summary>

Hidden detail keyword_xyz inside details.

</details>

## Next Section

Final paragraph.
";
        let snap = Arc::new(SourceSnapshot::from_utf8(
            DocumentId::next(),
            DocumentScope::standalone(None, TrustScope::Untrusted),
            Revision::INITIAL,
            md,
        ));
        let doc = Arc::new(parse_markdown_snapshot(snap, &ResourceBudget::default()));
        let mut mv = MarkdownViewState::new(
            snaildock_document::ViewId::next(),
            Arc::clone(&doc),
            None,
            None,
        );

        // 1. Theme cache tag incorporates both body font size AND scale factor, and avoids
        //    re-rasterizing inline-math-only documents on repeated frames.
        let theme_1x = MarkdownTheme::from_palette_rgb(
            false, 0x111111, 0x181818, 0x202020, 0x242424, 0x2a2a2a, 0x303030, 0x333333, 0x444444,
            0xeeeeee, 0xbbbbbb, 0x888888, 0x3b82f6, 0x22c55e, 0xf59e0b, 0xef4444, 0xa855f7,
            0x06b6d4, 0x38bdf8, "Menlo", 1.0, 1.0,
        );
        let theme_big = MarkdownTheme::from_palette_rgb(
            false, 0x111111, 0x181818, 0x202020, 0x242424, 0x2a2a2a, 0x303030, 0x333333, 0x444444,
            0xeeeeee, 0xbbbbbb, 0x888888, 0x3b82f6, 0x22c55e, 0xf59e0b, 0xef4444, 0xa855f7,
            0x06b6d4, 0x38bdf8, "Menlo", 1.0, 1.25,
        );
        assert_ne!(
            theme_1x.theme_cache_tag_for_scale(1.0),
            theme_1x.theme_cache_tag_for_scale(2.0)
        );
        assert_ne!(theme_1x.theme_cache_tag(), theme_big.theme_cache_tag());

        let budget = ResourceBudget::default();
        mv.ensure_artifacts_for_theme(&theme_1x, 2.0, &budget);
        assert_eq!(mv.artifacts_prepared_for_revision, Some(Revision::INITIAL));
        assert!(!mv.inline_math_cache.is_empty());
        assert!(mv.diagram_cache.values().any(|r| r.is_ok()));

        // 2. Fold Rust code block -> copy visible text MUST skip folded code & replace Mermaid with placeholder!
        let rust_code_node = doc
            .blocks
            .iter()
            .find_map(|b| match &b.kind {
                snaildock_markdown::BlockKind::Code(s)
                    if s.language == snaildock_code::LanguageId::Rust =>
                {
                    Some(b.id)
                }
                _ => None,
            })
            .unwrap();
        assert!(mv.handle_local_action(&MarkdownAction::ToggleCodeFold(rust_code_node)));
        mv.select_all();
        let vis = mv.copy_selection(false).unwrap();
        assert!(
            !vis.contains("secret_token"),
            "folded code block must be omitted from visible copy: {vis}"
        );
        assert!(vis.contains("[Mermaid Diagram]"));
        let raw_md = mv.copy_selection(true).unwrap();
        assert!(raw_md.contains("secret_token"));

        // 3. Search inside folded code block & collapsed `<details>` & collapsed heading auto-reveals them!
        let h1_node = doc.blocks[0].id;
        assert!(mv.handle_local_action(&MarkdownAction::ToggleHeadingCollapse(h1_node)));
        assert!(mv.collapsed_heading_nodes.contains(&h1_node));
        mv.search_query = "secret_token".into();
        mv.run_search();
        assert!(!mv.collapsed_heading_nodes.contains(&h1_node));
        assert!(!mv.folded_code_nodes.contains(&rust_code_node));

        mv.search_query = "keyword_xyz".into();
        mv.run_search();
        let details_node = doc
            .blocks
            .iter()
            .find(|b| matches!(b.kind, snaildock_markdown::BlockKind::Details { .. }))
            .unwrap()
            .id;
        assert!(mv.expanded_details_nodes.contains(&details_node));

        // 4. Cached JSON pretty fence & Diagram Fit/Zoom/Pan/Retry actions
        let json_node = doc
            .blocks
            .iter()
            .find_map(|b| match &b.kind {
                snaildock_markdown::BlockKind::Code(s) if s.language.is_json() => Some(b.id),
                _ => None,
            })
            .unwrap();
        assert!(mv.handle_local_action(&MarkdownAction::ToggleCodeJsonPretty(json_node)));
        assert!(mv
            .json_fence_pretty_cache
            .get(&json_node)
            .is_some_and(|r| r.is_ok()));

        let diag_node = doc
            .blocks
            .iter()
            .find(|b| matches!(b.kind, snaildock_markdown::BlockKind::Diagram(_)))
            .unwrap()
            .id;
        let dig = snaildock_document::ContentDigest::from_bytes(b"d");
        mv.handle_local_action(&MarkdownAction::DiagramZoom {
            node_id: diag_node,
            digest: dig,
            delta: 0.4,
        });
        assert!(!mv.diagram_cameras[&(diag_node, dig)].fit_mode);
        mv.handle_local_action(&MarkdownAction::DiagramPan {
            node_id: diag_node,
            digest: dig,
            dx: 100.0,
            dy: -50.0,
        });
        assert_eq!(mv.diagram_cameras[&(diag_node, dig)].pan_x, 100.0);
        mv.handle_local_action(&MarkdownAction::DiagramFit {
            node_id: diag_node,
            digest: dig,
        });
        assert!(mv.diagram_cameras[&(diag_node, dig)].fit_mode);
        assert_eq!(mv.diagram_cameras[&(diag_node, dig)].pan_x, 0.0);

        let (words, mins, _diags) = mv.document_stats();
        assert!(words >= 10 && mins >= 1);
    }
}
