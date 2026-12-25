//! Native GPUI code surface, composable DisplayMap, real `TextSystem::shape_line` rows,
//! Outline panel, and paginated JSON Tree for SnailDock.

pub mod display_map;
pub mod json_tree;
pub mod line_element;
pub mod surface;
pub mod theme;

pub use display_map::{
    BlockMap, DisplayByteRun, DisplayConfig, DisplayMap, DisplayRow, FoldMap, InlayMap, TabMap,
    WrapMap, MAX_SEGMENT_SOURCE_BYTES,
};
pub use json_tree::{JsonTreeRow, JsonTreeState, DEFAULT_JSON_ARRAY_PAGE_SIZE};
pub use line_element::{RowGeometryRegistry, RowHighlightOverlay, ShapedCodeLineElement};
pub use surface::{
    code_fold_icon_size_px, embedded_code_gutter_width_px, render_embedded_code_rows,
    render_embedded_code_rows_with_options, render_json_tree_panel, render_outline_panel,
    render_virtualized_code_list, render_virtualized_code_list_with_hscroll,
    standalone_code_gutter_width_px, CodeSurfaceState, EmbeddedCodeRenderOptions, JsonViewTab,
    PresentationMode,
};
pub use theme::CodeTheme;

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Instant;

    use snaildock_code::{parse_strict_json, CodeEngine, LanguageId};
    use snaildock_document::{
        CancellationToken, DocumentId, DocumentScope, ResourceBudget, Revision, SourceSnapshot,
        TrustScope,
    };

    use super::*;

    fn scope() -> DocumentScope {
        DocumentScope::standalone(None, TrustScope::Untrusted)
    }

    #[test]
    fn spike02_display_map_nested_folds_tab_cjk_wrap_and_100k_lines() {
        let engine = CodeEngine::new();
        let budget = ResourceBudget::default();
        let cancel = CancellationToken::new();

        // 1. Nested folds + Tab + CJK + wrap roundtrip + auto-reveal
        let src =
            "fn outer() {\n\tlet 中文 = \"你好世界\";\n\tif true {\n\t\tlet deep = 42;\n\t}\n}\n";
        let snap = Arc::new(SourceSnapshot::from_utf8(
            DocumentId::next(),
            scope(),
            Revision::INITIAL,
            src,
        ));
        let analysis = engine.analyze(&snap, LanguageId::Rust, budget, &cancel);
        let mut fold_map = FoldMap::default();
        fold_map.fold_all(&analysis.folds);

        let dm_folded =
            DisplayMap::build(&snap, &analysis.folds, &fold_map, DisplayConfig::default());
        assert!(dm_folded.hidden_line_count() >= 3);
        assert!(dm_folded.row_count() < snap.line_count());

        // Reveal `deep` inside nested `if`: must auto-unfold enclosing folds!
        let deep_byte = src.find("deep").unwrap();
        assert!(fold_map.reveal_byte(&analysis.folds, deep_byte));
        let dm_revealed = DisplayMap::build(
            &snap,
            &analysis.folds,
            &fold_map,
            DisplayConfig {
                wrap_columns: Some(18),
                tab_size: 4,
                show_whitespace: true,
                ..Default::default()
            },
        );
        let row_idx = dm_revealed.source_byte_to_display_row(deep_byte);
        let row = dm_revealed.row(row_idx).unwrap();
        assert_eq!(row.source_line, 3);
        // Round-trip display <-> source byte offset across tab expansion & CJK!
        let disp_b = row.source_byte_to_display_byte(deep_byte);
        assert_eq!(row.display_byte_to_source_byte(disp_b), deep_byte);

        // Tab click boundary test on line 1 (`\tlet 中文`)
        let line1_row_idx = dm_revealed.source_line_to_display_row(1);
        let line1_row = dm_revealed.row(line1_row_idx).unwrap();
        let tab_src = line1_row.source_span.start;
        assert_eq!(line1_row.display_byte_to_source_byte(0), tab_src);
        assert_eq!(line1_row.display_byte_to_source_byte(4), tab_src + 1);

        // 2. 100,000-line DisplayMap build performance check
        let mut big = String::with_capacity(2_600_000);
        for i in 0..100_000 {
            use std::fmt::Write;
            let _ = writeln!(&mut big, "let v_{i} = {i}; // line");
        }
        let big_snap =
            SourceSnapshot::from_utf8(DocumentId::next(), scope(), Revision::INITIAL, big);
        let t0 = Instant::now();
        let dm_big = DisplayMap::build(
            &big_snap,
            &snaildock_code::FoldIndex::default(),
            &FoldMap::default(),
            DisplayConfig::default(),
        );
        let elapsed = t0.elapsed();
        assert_eq!(dm_big.row_count(), big_snap.line_count());
        assert!(
            elapsed.as_secs_f32() < 2.0,
            "100k-line DisplayMap build took {elapsed:?}"
        );
    }

    #[test]
    fn json_tree_pagination_avoids_rendering_huge_arrays_all_at_once() {
        let mut arr = String::from("[");
        for i in 0..1000 {
            if i > 0 {
                arr.push(',');
            }
            use std::fmt::Write;
            let _ = write!(&mut arr, "{i}");
        }
        arr.push(']');
        let doc =
            parse_strict_json(&arr, &ResourceBudget::default(), &CancellationToken::new()).unwrap();
        let mut tree_state = JsonTreeState::default();
        tree_state.reset_for_document(&doc);
        let rows = tree_state.flatten(&doc, &arr);
        // Root + 100 initial items + 1 "Load more" row = 102 rows (NOT 1001!)
        assert_eq!(rows.len(), 102);
        assert!(rows.last().unwrap().load_more_for.is_some());

        // Revealing element #550 auto-expands page limit to include it.
        let target = match &doc.node(doc.root).kind {
            snaildock_code::JsonKind::Array(items) => items[550],
            _ => panic!("expected array"),
        };
        tree_state.reveal_node(&doc, target);
        let rows2 = tree_state.flatten(&doc, &arr);
        assert!(tree_state.row_index_for_node(&rows2, target).is_some());
    }

    #[test]
    fn code_gutter_widths_scale_with_font_size_and_fold_icons_stay_legible() {
        // 150% preview scale (18px code -> 17px gutter font): 2-digit and 4-digit line numbers
        // must have plenty of horizontal room so digits never wrap vertically.
        let w_100 = embedded_code_gutter_width_px(55, 11.0, 1.0);
        let w_150 = embedded_code_gutter_width_px(55, 17.0, 1.0);
        let w_150_4d = embedded_code_gutter_width_px(1200, 17.0, 1.0);
        assert!(
            w_150 > w_100 + 8.0,
            "expected 150% gutter ({w_150}) > 100% ({w_100})"
        );
        assert!(
            w_150 >= 46.0,
            "150% 3-digit floor gutter too narrow: {w_150}"
        );
        assert!(
            w_150_4d > w_150,
            "4-digit gutter ({w_150_4d}) must widen beyond 3-digit ({w_150})"
        );

        // Fold chevron icon scales cleanly with font size while fitting within row height.
        let icon_100 = code_fold_icon_size_px(12.0, 18.0);
        let icon_150 = code_fold_icon_size_px(18.0, 27.0);
        assert!((14.0..=16.0).contains(&icon_100));
        assert!((18.0..=25.0).contains(&icon_150));

        let standalone_150 = standalone_code_gutter_width_px(1500, 17.0, icon_150 + 4.0, 1.0);
        assert!(standalone_150 >= 84.0);
    }

    #[test]
    fn code_002_long_line_fold_level_migration_hscroll_bracket_and_json_sync() {
        let engine = CodeEngine::new();
        let budget = ResourceBudget::default();
        let cancel = CancellationToken::new();

        // 1. >16 KiB single-line segmentation + roundtrip + horizontal scroll bounds
        let long_line = format!("let s = \"{}\";\n", "a".repeat(20_000));
        let long_snap = Arc::new(SourceSnapshot::from_utf8(
            DocumentId::next(),
            scope(),
            Revision::INITIAL,
            long_line.clone(),
        ));
        let long_anal = Arc::new(engine.analyze(&long_snap, LanguageId::Rust, budget, &cancel));
        let mut long_surf = CodeSurfaceState::new(
            snaildock_document::ViewId::next(),
            PresentationMode::Standalone,
            Arc::clone(&long_snap),
            LanguageId::Rust,
            long_anal,
        );
        assert!(
            long_surf.display_map.row_count() >= 2,
            "20KiB line must segment into >=2 16KiB rows"
        );
        assert!(long_surf.display_map.row(0).unwrap().segmented_long_line);
        assert!(long_surf.scroll_horizontal_by(240.0, 7.5));
        assert!(long_surf.scroll_x_px > 0.0);
        long_surf.wrap = true;
        long_surf.set_viewport_width(640.0, 7.5);
        assert_eq!(long_surf.scroll_x_px, 0.0);
        assert!(long_surf.wrap_columns < 100);

        // 2. Fold level, FoldKey migration across edits, hidden-line copy, bracket jump, enclosing symbol
        let rust_src = "\
fn outer() {
    let x = 1;
    if x > 0 {
        let deep = 42;
    }
}
fn second() {
    println!(\"hi\");
}
";
        let snap1 = Arc::new(SourceSnapshot::from_utf8(
            DocumentId::next(),
            scope(),
            Revision::INITIAL,
            rust_src,
        ));
        let anal1 = Arc::new(engine.analyze(&snap1, LanguageId::Rust, budget, &cancel));
        let mut surf = CodeSurfaceState::new(
            snaildock_document::ViewId::next(),
            PresentationMode::Standalone,
            Arc::clone(&snap1),
            LanguageId::Rust,
            anal1,
        );
        // fold_to_level(1): keeps top-level functions open, folds nested `if` block only!
        surf.fold_to_level(1);
        assert!(surf.display_map.hidden_line_count() >= 1);
        assert!(
            surf.display_map.row_count() > 4,
            "top-level fns should stay unfolded at level 1"
        );
        // Copy across folded span MUST still include folded lines (`let deep = 42;`)!
        surf.select_all_source();
        assert!(surf
            .selected_source_text()
            .unwrap()
            .contains("let deep = 42;"));

        // Fold all -> edit `second()` -> `outer` fold migrates cleanly while edited regions stay valid.
        surf.fold_all();
        let snap2 = Arc::new(SourceSnapshot::from_utf8(
            snap1.id,
            scope(),
            Revision(2),
            rust_src.replace("println!(\"hi\");", "println!(\"hello\");\n    let z = 3;"),
        ));
        let anal2 = Arc::new(engine.analyze(&snap2, LanguageId::Rust, budget, &cancel));
        surf.update_snapshot(snap2, LanguageId::Rust, anal2, &budget);
        assert!(surf.display_map.hidden_line_count() >= 3);

        // Unfold, test bracket jump & enclosing symbol & adjacent symbol jump
        surf.unfold_all();
        let open_brace = rust_src.find('{').unwrap();
        surf.reveal_source_byte(open_brace);
        let match_pos = surf.jump_to_matching_bracket().unwrap();
        assert_eq!(surf.snapshot.text.as_str().as_bytes()[match_pos], b'}');
        let (sym_name, sym_text) = surf.enclosing_symbol_source_text().unwrap();
        assert_eq!(sym_name, "outer");
        assert!(sym_text.contains("let deep = 42;"));
        let next_sym = surf.jump_to_adjacent_symbol(true).unwrap();
        assert_eq!(next_sym, "second");

        // 3. JSON Pretty + Tree sync + search in Pretty + indent switch preserves tree expansion + large Object pagination
        let mut obj = String::from("{");
        for i in 0..260 {
            if i > 0 {
                obj.push(',');
            }
            use std::fmt::Write;
            let _ = write!(&mut obj, "\"k{i}\":{i}");
        }
        obj.push('}');
        let jsnap = Arc::new(SourceSnapshot::from_utf8(
            DocumentId::next(),
            scope(),
            Revision::INITIAL,
            obj.clone(),
        ));
        let janal = Arc::new(engine.analyze(&jsnap, LanguageId::Json, budget, &cancel));
        let mut jsurf = CodeSurfaceState::new(
            snaildock_document::ViewId::next(),
            PresentationMode::Standalone,
            jsnap,
            LanguageId::Json,
            janal,
        );
        jsurf.json_tab = JsonViewTab::Pretty;
        let target_byte = obj.find("\"k250\"").unwrap() + 7;
        jsurf.reveal_source_byte(target_byte);
        // Large Object pagination MUST auto-expand so `k250` is visible in Tree!
        let sel_node = jsurf.json_tree_state.selected_node.unwrap();
        assert!(jsurf
            .json_tree_state
            .row_index_for_node(&jsurf.json_tree_rows, sel_node)
            .is_some());
        // Switching indent preserves tree expansion & pagination!
        let expanded_before = jsurf.json_tree_state.expanded.clone();
        jsurf.json_indent = snaildock_code::IndentStyle::Spaces(4);
        jsurf.recompute_json_state(&budget);
        assert_eq!(jsurf.json_tree_state.expanded, expanded_before);
        // Search highlight works in Pretty mode too!
        jsurf.search_query = "250".into();
        jsurf.run_search();
        let pretty_dm = jsurf.active_display_map();
        let has_pretty_hit = pretty_dm
            .rows()
            .iter()
            .any(|r| !jsurf.build_row_overlay(r).search_matches_disp.is_empty());
        assert!(
            has_pretty_hit,
            "search highlights must appear in JSON Pretty mode"
        );
        // Cmd+A + copy in Pretty copies Pretty formatted text!
        jsurf.select_all_source();
        assert!(jsurf.selected_active_text().unwrap().contains('\n'));
    }
}
