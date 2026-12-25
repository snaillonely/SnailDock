//! Headless Markdown semantic AST, piecewise code-snippet mapping, RaTeX math engine,
//! Merman Mermaid engine, safe SVG rasterizer, and document indices (no GPUI).

pub mod engine;
pub mod index;
pub mod model;
pub mod parser;

pub use engine::{
    is_private_or_loopback_ip, rasterize_validated_svg, resolve_safe_local_resource,
    shared_artifact_cache, validate_passive_svg, validate_remote_image_url, ArtifactCache,
    ArtifactCacheKey, DiagramRenderOutput, FenceExtension, InlineMetrics, MathEngine,
    MathRenderOutput, MermaidEngine, MermaidSemantics, RasterData, RenderArtifact, RenderBackend,
    RenderError, ResourceSecurityError, ValidatedSvg,
};
pub use index::{
    build_document_indices, slugify_heading, FootnoteDefTarget, FootnoteIndex, FootnoteRefOrigin,
    OutlineEntry, OutlineIndex, ProjectedSegment, SlugGenerator, TextProjection,
};
pub use model::{
    append_inlines_plain, inlines_plain_text, AlertKind, Block, BlockKind, CodeSnippet,
    DiagramSource, Inline, InlineKind, ListItem, MappingKind, MarkdownDocumentSnapshot, MathSource,
    NodeId, SnippetSourceMap, SourceMapSegment, TableAlign, TableBlock, TableCell, TableRow,
};
pub use parser::{dialect_options, parse_markdown_snapshot};

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use snaildock_code::LanguageId;
    use snaildock_document::{
        CancellationToken, DocumentId, DocumentScope, ResourceBudget, Revision, SourceSnapshot,
        TrustScope,
    };

    use super::*;

    fn parse_doc(md: &str) -> MarkdownDocumentSnapshot {
        let snap = Arc::new(SourceSnapshot::from_utf8(
            DocumentId::next(),
            DocumentScope::standalone(None, TrustScope::Untrusted),
            Revision::INITIAL,
            md,
        ));
        parse_markdown_snapshot(snap, &ResourceBudget::default())
    }

    #[test]
    fn doc05_12_3_all_known_baseline_regressions_fixed() {
        // 1. Nested blockquote: outer, inner, after must ALL be preserved in recursive hierarchy!
        // (CommonMark lazy continuation attaches `> after` inside inner quote unless separated by `>`;
        // verify BOTH forms preserve `outer`, `inner`, and `after` with zero dropped text!)
        let bq_lazy = parse_doc("> outer\n> > inner\n> after\n");
        assert!(bq_lazy.text_projection.text.contains("outer"));
        assert!(bq_lazy.text_projection.text.contains("inner"));
        assert!(bq_lazy.text_projection.text.contains("after"));
        assert_eq!(bq_lazy.blocks.len(), 1);
        match &bq_lazy.blocks[0].kind {
            BlockKind::Quote(children) => {
                assert_eq!(children.len(), 2);
                assert!(
                    matches!(&children[0].kind, BlockKind::Paragraph(v) if inlines_plain_text(v) == "outer")
                );
                assert!(matches!(&children[1].kind, BlockKind::Quote(_)));
            }
            other => panic!("expected quote, got {other:?}"),
        }
        let bq_sep = parse_doc("> outer\n> > inner\n>\n> after\n");
        match &bq_sep.blocks[0].kind {
            BlockKind::Quote(children) => {
                assert_eq!(children.len(), 3, "outer + nested quote + after");
                assert!(
                    matches!(&children[0].kind, BlockKind::Paragraph(v) if inlines_plain_text(v) == "outer")
                );
                match &children[1].kind {
                    BlockKind::Quote(inner) => {
                        assert!(
                            matches!(&inner[0].kind, BlockKind::Paragraph(v) if inlines_plain_text(v) == "inner")
                        );
                    }
                    other => panic!("expected nested quote, got {other:?}"),
                }
                assert!(
                    matches!(&children[2].kind, BlockKind::Paragraph(v) if inlines_plain_text(v) == "after")
                );
            }
            other => panic!("expected quote, got {other:?}"),
        }

        // 2. Ordered list continuation paragraph stays inside item 1, so item 2 stays #2!
        let list_doc = parse_doc("1. one\n   - inner\n\n   after\n2. two\n");
        assert_eq!(list_doc.blocks.len(), 1);
        match &list_doc.blocks[0].kind {
            BlockKind::List { start, items, .. } => {
                assert_eq!(*start, Some(1));
                assert_eq!(items.len(), 2, "must have exactly 2 items, not 3");
                assert_eq!(
                    items[0].children.len(),
                    3,
                    "one + inner list + after continuation"
                );
                assert!(
                    matches!(&items[0].children[2].kind, BlockKind::Paragraph(v) if inlines_plain_text(v) == "after")
                );
                assert!(
                    matches!(&items[1].children[0].kind, BlockKind::Paragraph(v) if inlines_plain_text(v) == "two")
                );
            }
            other => panic!("expected list, got {other:?}"),
        }

        // 3. Hard break (two trailing spaces + LF) is preserved as InlineKind::HardBreak!
        let hb_doc = parse_doc("line one  \nline two\n");
        match &hb_doc.blocks[0].kind {
            BlockKind::Paragraph(inlines) => {
                assert!(inlines
                    .iter()
                    .any(|i| matches!(i.kind, InlineKind::HardBreak)));
            }
            other => panic!("expected paragraph, got {other:?}"),
        }

        // 4. HTML `<details>` block produces Details node instead of empty document!
        let details_doc =
            parse_doc("<details>\n<summary>Click me</summary>\n\nInside details.\n</details>\n");
        assert!(!details_doc.blocks.is_empty());
        assert!(
            matches!(&details_doc.blocks[0].kind, BlockKind::Details { summary: Some(s), .. } if s == "Click me")
        );

        // 5. Inline math `$E=mc^2$` and `\(...\)` preserved as Math nodes while currency `$5` stays text!
        let math_doc = parse_doc("Einstein wrote $E=mc^2$ and \\(a^2+b^2=c^2\\) costing $5.\n");
        match &math_doc.blocks[0].kind {
            BlockKind::Paragraph(inlines) => {
                let math_nodes: Vec<&MathSource> = inlines
                    .iter()
                    .filter_map(|i| match &i.kind {
                        InlineKind::Math(m) => Some(m),
                        _ => None,
                    })
                    .collect();
                assert_eq!(math_nodes.len(), 2);
                assert_eq!(math_nodes[0].latex, "E=mc^2");
                assert_eq!(math_nodes[1].latex, "a^2+b^2=c^2");
                assert!(inlines_plain_text(inlines).contains("$5."));
            }
            other => panic!("expected paragraph, got {other:?}"),
        }

        // 6. 120-line fenced code block maps line 90 to actual line 90 (NOT fence header line 3)!
        let mut md_code = String::from("# Title\n\n```rust\n");
        for i in 1..=120 {
            md_code.push_str(&format!("let line_{i} = {i};\n"));
        }
        md_code.push_str("```\n");
        let code_doc = parse_doc(&md_code);
        let snippet = match &code_doc.blocks[1].kind {
            BlockKind::Code(s) => s,
            other => panic!("expected code block, got {other:?}"),
        };
        assert_eq!(snippet.language, LanguageId::Rust);
        assert_eq!(snippet.line_count, 120);
        // Local line 89 (0-based, i.e., 90th line of code) maps to parent line 92 (1-based line 93: # Title, blank, ```rust, + 89).
        let parent_span_90 = snippet.map.local_line_to_parent_span(89).unwrap();
        let parent_lc = code_doc
            .source
            .lines
            .byte_to_line_col_utf8(parent_span_90.start);
        assert_eq!(parent_lc.display_line(), 93);
        let parent_slice = code_doc.source.text.slice_bytes(parent_span_90);
        assert!(parent_slice.contains("let line_90 = 90;"));
    }

    #[test]
    fn spike04_ratex_math_2d_fractions_matrices_aligned_and_baseline_metrics() {
        let budget = ResourceBudget::default();
        let cancel = CancellationToken::new();

        for (latex, display) in [
            (r"E = mc^2", false),
            (r"\frac{1}{2} + \sqrt{x^2 + y^2}", false),
            (r"\int_0^\infty e^{-x^2}\,dx = \frac{\sqrt{\pi}}{2}", true),
            (r"\begin{pmatrix} a & b \\ c & d \end{pmatrix}", true),
            (
                r"\begin{aligned} f(x) &= x^2 + 1 \\ g(x) &= \frac{1}{x} \end{aligned}",
                true,
            ),
        ] {
            let out = MathEngine::render(latex, display, 16.0, 0xE6ECF8, 2.0, &budget, &cancel)
                .unwrap_or_else(|e| panic!("RaTeX failed on `{latex}`: {e}"));
            assert!(out.metrics.advance > 1.0);
            assert!(out.metrics.ascent > 1.0);
            assert!(out.raster.width_px > 4 && out.raster.height_px > 4);
            assert_eq!(
                out.raster.bgra_pixels.len(),
                (out.raster.width_px * out.raster.height_px * 4) as usize
            );
            assert!(out.svg.svg.contains("<svg"));
        }

        // Invalid LaTeX returns explicit error instead of fake Unicode fallback.
        assert!(
            MathEngine::render(r"\frac{1}", true, 16.0, 0xFFFFFF, 1.0, &budget, &cancel).is_err()
        );
    }

    #[test]
    fn spike05_merman_all_six_p0_diagram_families_semantic_and_cjk_raster() {
        let budget = ResourceBudget::default();
        let cancel = CancellationToken::new();

        // 1. Flowchart LR chained edge + isolated node + CJK labels (Doc 05 §12.3!)
        let flow = MermaidEngine::render(
            "flowchart LR\n    A[开始节点] --> B[中间处理] --> C[最终输出]\n    D[孤立节点]\n",
            true,
            2.0,
            Some(900.0),
            &budget,
            &cancel,
        )
        .unwrap();
        assert_eq!(flow.semantics.family, "flowchart");
        assert_eq!(
            flow.semantics.node_count, 4,
            "A, B, C, plus isolated node D"
        );
        assert_eq!(flow.semantics.edge_count, 2, "A->B and B->C");
        assert!(flow.raster.width_px > 20 && flow.raster.height_px > 20);

        // 2. Sequence diagram with CJK
        let seq = MermaidEngine::render(
            "sequenceDiagram\n    participant A as 客户端\n    participant B as 服务端\n    A->>B: 发送请求\n    B-->>A: 返回响应\n",
            true,
            2.0,
            Some(900.0),
            &budget,
            &cancel,
        )
        .unwrap();
        assert_eq!(seq.semantics.family, "sequence");
        assert_eq!(seq.semantics.participant_count, 2);
        assert!(seq.raster.width_px > 20);

        // 3. Class diagram
        let cls = MermaidEngine::render(
            "classDiagram\n    class DocumentSession {\n        +Revision rev\n        +save()\n    }\n    class ViewState\n    DocumentSession --> ViewState\n",
            false,
            1.0,
            Some(900.0),
            &budget,
            &cancel,
        )
        .unwrap();
        assert_eq!(cls.semantics.family, "class");
        assert!(cls.semantics.node_count >= 2);
        assert!(cls.semantics.edge_count >= 1);

        // 4. State diagram
        let st = MermaidEngine::render(
            "stateDiagram-v2\n    [*] --> Clean\n    Clean --> Dirty: 编辑\n    Dirty --> Saving: 保存\n    Saving --> Clean: 确认\n",
            true,
            1.0,
            Some(900.0),
            &budget,
            &cancel,
        )
        .unwrap();
        assert_eq!(st.semantics.family, "state");
        assert!(st.semantics.edge_count >= 3);

        // 5. ER diagram
        let er = MermaidEngine::render(
            "erDiagram\n    DOCUMENT ||--o{ VIEW : renders\n    DOCUMENT ||--|| SESSION : owns\n",
            true,
            1.0,
            Some(900.0),
            &budget,
            &cancel,
        )
        .unwrap();
        assert_eq!(er.semantics.family, "er");
        assert_eq!(er.semantics.node_count, 3);
        assert_eq!(er.semantics.edge_count, 2);

        // 6. Basic Gantt chart
        let gantt = MermaidEngine::render(
            "gantt\n    title 重构计划\n    dateFormat YYYY-MM-DD\n    section 核心\n    内核开发 :a1, 2026-12-01, 5d\n    视图集成 :after a1, 4d\n",
            false,
            1.0,
            Some(900.0),
            &budget,
            &cancel,
        )
        .unwrap();
        assert_eq!(gantt.semantics.family, "gantt");
        assert_eq!(gantt.semantics.task_count, 2);
    }

    #[test]
    fn security_svg_sanitizer_and_ssrf_and_path_traversal_guards() {
        assert!(validate_passive_svg("<svg><script>alert(1)</script></svg>").is_err());
        assert!(
            validate_passive_svg("<svg><foreignObject><div>x</div></foreignObject></svg>").is_err()
        );
        assert!(validate_remote_image_url("http://127.0.0.1/secret.png").is_err());
        assert!(validate_remote_image_url("http://169.254.169.254/latest/meta-data").is_err());
        assert!(validate_remote_image_url("http://localhost:8080/a.png").is_err());
        assert!(validate_remote_image_url("file:///etc/passwd").is_err());
        assert!(validate_remote_image_url("https://example.com/diagram.png").is_ok());

        // Path traversal escape guard
        let tmp = std::env::temp_dir().join(format!("snaildock-md-sec-traversal-{}", std::process::id()));
        let root = tmp.join("root");
        let outside = tmp.join("secret.txt");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(&outside, "secret").unwrap();
        let md_file = root.join("doc.md");
        std::fs::write(&md_file, "# hi").unwrap();
        let res = resolve_safe_local_resource("../secret.txt", Some(&md_file), Some(&root));
        assert!(matches!(
            res,
            Err(ResourceSecurityError::EscapesAuthorizedRoot(_))
        ));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn safe_html_unclosed_tags_diagnostics_stable_ids_and_security_hardening() {
        let md = "\
First <sup>unclosed

Second **\\(a+b\\)** and <strong>bold</strong> <em>ital</em>.

<script>alert(1)</script>

```mermaid title=\"部署拓扑\"
flowchart LR
    A --> B
```
";
        let doc = parse_doc(md);
        assert!(
            doc.blocks.len() >= 4,
            "unclosed <sup> must not swallow later paragraphs"
        );
        let p2_text = match &doc.blocks[1].kind {
            BlockKind::Paragraph(inlines) => {
                let has_bold_math = inlines.iter().any(|i| {
                    matches!(&i.kind, InlineKind::Strong(ch) if ch.iter().any(|c| matches!(c.kind, InlineKind::Math(_))))
                });
                assert!(has_bold_math, "expected \\(a+b\\) parsed inside **...**");
                let has_html_strong = inlines.iter().any(|i| {
                    matches!(&i.kind, InlineKind::Strong(ch) if inlines_plain_text(ch) == "bold")
                });
                assert!(
                    has_html_strong,
                    "expected <strong> converted to InlineKind::Strong"
                );
                inlines_plain_text(inlines)
            }
            other => panic!("expected paragraph, got {other:?}"),
        };
        assert!(p2_text.contains("bold") && p2_text.contains("ital"));
        assert!(
            !doc.diagnostics.is_empty(),
            "blocked <script> HTML block must record a diagnostic"
        );
        let diag_block = doc
            .blocks
            .iter()
            .find(|b| matches!(b.kind, BlockKind::Diagram(_)))
            .expect("diagram block");
        if let BlockKind::Diagram(ref d) = diag_block.kind {
            assert_eq!(d.title.as_deref(), Some("部署拓扑"));
        }

        // Stable NodeId across edits above unchanged diagram.
        let doc_edited = parse_doc(&format!("Inserted intro paragraph.\n\n{md}"));
        let diag_edited = doc_edited
            .blocks
            .iter()
            .find(|b| matches!(b.kind, BlockKind::Diagram(_)))
            .expect("diagram block after edit");
        assert_eq!(
            diag_block.id, diag_edited.id,
            "unchanged diagram NodeId must remain stable across edits above it"
        );

        // Hardened passive SVG validation.
        assert!(validate_passive_svg("<!DOCTYPE svg [<!ENTITY x \"y\">]><svg/>").is_err());
        assert!(validate_passive_svg("<svg onmouseover = \"evil()\"></svg>").is_err());
        assert!(validate_passive_svg("<svg><image href='file:///etc/passwd'/></svg>").is_err());
        assert!(validate_passive_svg(
            "<svg><style>@import url(https://evil.test/a.css);</style></svg>"
        )
        .is_err());
        assert!(validate_passive_svg(
            "<svg xmlns=\"http://www.w3.org/2000/svg\"><rect width=\"10\" height=\"10\"/></svg>"
        )
        .is_ok());

        // Fail-closed local resource resolution when authorized_root is None.
        let tmp = std::env::temp_dir().join(format!("snaildock-md-sec-{}", std::process::id()));
        let sub = tmp.join("sub");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&sub).unwrap();
        let outside = tmp.join("secret.txt");
        let inside = sub.join("ok.png");
        let md_path = sub.join("doc.md");
        std::fs::write(&outside, b"top-secret").unwrap();
        std::fs::write(&inside, b"png").unwrap();
        std::fs::write(&md_path, b"# hi").unwrap();
        assert!(resolve_safe_local_resource("ok.png", Some(&md_path), None).is_ok());
        assert!(matches!(
            resolve_safe_local_resource("../secret.txt", Some(&md_path), None),
            Err(ResourceSecurityError::EscapesAuthorizedRoot(_))
        ));
        assert!(matches!(
            resolve_safe_local_resource("HTTP://example.com/a.png", Some(&md_path), Some(&sub)),
            Err(ResourceSecurityError::ForbiddenScheme(_))
        ));
        let _ = std::fs::remove_dir_all(&tmp);

        // Search options, folded code skip & atomic diagram copy.
        let search_doc = parse_doc("Foo foo foobar\n\n```rust\nfn secret_code() {}\n```\n\n```mermaid\nflowchart LR\n  A --> B\n```\n");
        let code_id = search_doc
            .blocks
            .iter()
            .find_map(|b| match b.kind {
                BlockKind::Code(_) => Some(b.id),
                _ => None,
            })
            .unwrap();
        let whole_hits = search_doc
            .text_projection
            .find_matches_with_options(
                "foo",
                &snaildock_document::SearchOptions {
                    case_sensitive: true,
                    whole_word: true,
                    regex: false,
                    max_matches: 100,
                },
            )
            .unwrap();
        assert_eq!(whole_hits.len(), 1);
        let mut folded = std::collections::HashSet::new();
        folded.insert(code_id);
        let full_span = snaildock_document::SourceSpan::new(0, search_doc.source.byte_len());
        let visible = search_doc
            .text_projection
            .visible_text_for_source_span_filtered(full_span, &folded);
        assert!(!visible.contains("secret_code"));
        assert!(visible.contains("[Mermaid Diagram]"));
        assert!(!visible.contains("A --> B"));

        // RaTeX cases + Greek + ArtifactCache hit.
        let budget = ResourceBudget::default();
        let cancel = CancellationToken::new();
        let cases_out = MathEngine::render_cached(
            r"f(x) = \begin{cases} \alpha x & x \ge 0 \\ -\beta x & x < 0 \end{cases}",
            true,
            16.0,
            0xE6ECF8,
            2.0,
            &budget,
            &cancel,
        )
        .unwrap();
        let cases_hit = MathEngine::render_cached(
            r"f(x) = \begin{cases} \alpha x & x \ge 0 \\ -\beta x & x < 0 \end{cases}",
            true,
            16.0,
            0xE6ECF8,
            2.0,
            &budget,
            &cancel,
        )
        .unwrap();
        assert!(Arc::ptr_eq(&cases_out, &cases_hit));

        // CRLF SnippetSourceMap line mapping.
        let crlf_md = "Title\r\n\r\n```rust\r\nlet a = 1;\r\nlet b = 2;\r\n```\r\n";
        let crlf_snap = Arc::new(SourceSnapshot::from_bytes(
            DocumentId::next(),
            DocumentScope::standalone(None, TrustScope::Untrusted),
            Revision::INITIAL,
            crlf_md.as_bytes(),
            false,
        ));
        let crlf_doc = parse_markdown_snapshot(crlf_snap, &budget);
        let snippet = crlf_doc
            .blocks
            .iter()
            .find_map(|b| match &b.kind {
                BlockKind::Code(s) => Some(s),
                _ => None,
            })
            .unwrap();
        let line1_parent = snippet.map.local_line_to_parent_span(1).unwrap();
        let raw_line1 = crlf_doc.source.text.slice_bytes(line1_parent);
        assert!(raw_line1.contains("let b = 2;"), "got `{raw_line1}`");
    }

    #[test]
    #[ignore = "release performance benchmark (run with --release -- --ignored --nocapture)"]
    fn perf_benchmark_doc05_12_1() {
        use std::time::Instant;

        use snaildock_code::{format_json_strict, shared_code_engine, IndentStyle};
        use snaildock_document::NewlineStyle;

        fn measure<F: FnMut()>(name: &str, iters: usize, mut f: F) {
            let mut times_ms = Vec::with_capacity(iters);
            for _ in 0..iters {
                let t0 = Instant::now();
                f();
                times_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
            }
            times_ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let p50 = times_ms[times_ms.len() / 2];
            let p95 = times_ms[((times_ms.len() as f64) * 0.95).ceil() as usize - 1];
            let max = *times_ms.last().unwrap();
            println!("[BENCH] {name}: p50={p50:.2}ms p95={p95:.2}ms max={max:.2}ms (n={iters})");
        }

        let budget = ResourceBudget::default();
        let cancel = CancellationToken::new();
        let engine = shared_code_engine();

        // 100 KiB & 1 MiB Rust files
        let rust_unit = "pub struct Item { pub id: u64, pub name: String }\nimpl Item { pub fn score(&self, x: i64) -> i64 { if x > 0 { x * 2 + self.id as i64 } else { 0 } } }\n";
        let rust_100k = rust_unit.repeat(100 * 1024 / rust_unit.len() + 1);
        let rust_1m = rust_unit.repeat(1024 * 1024 / rust_unit.len() + 1);
        let snap_r100 = Arc::new(SourceSnapshot::from_utf8(
            DocumentId::next(),
            DocumentScope::standalone(None, TrustScope::Untrusted),
            Revision::INITIAL,
            rust_100k,
        ));
        let snap_r1m = Arc::new(SourceSnapshot::from_utf8(
            DocumentId::next(),
            DocumentScope::standalone(None, TrustScope::Untrusted),
            Revision::INITIAL,
            rust_1m,
        ));
        measure("code_100kib_treesitter_parse", 7, || {
            let a = engine.analyze(&snap_r100, LanguageId::Rust, budget, &cancel);
            assert!(!a.tokens.spans().is_empty());
        });
        measure("code_1mib_treesitter_parse", 5, || {
            let a = engine.analyze(&snap_r1m, LanguageId::Rust, budget, &cancel);
            assert!(!a.tokens.spans().is_empty());
        });

        // 1 MiB strict lossless JSON parse + format
        let mut json_1m = String::from("{\"items\":[");
        let mut idx = 0usize;
        while json_1m.len() < 1024 * 1024 {
            if idx > 0 {
                json_1m.push(',');
            }
            json_1m.push_str(&format!(
                "{{\"id\":{idx},\"big\":9007199254740993,\"neg\":-0,\"label\":\"条目_{idx}\",\"flags\":[true,false,null]}}"
            ));
            idx += 1;
        }
        json_1m.push_str("]}");
        measure("json_1mib_strict_parse_and_pretty", 5, || {
            let (_doc, prop) = format_json_strict(
                &json_1m,
                Revision::INITIAL,
                IndentStyle::Spaces(2),
                NewlineStyle::Lf,
                true,
                &budget,
                &cancel,
            )
            .unwrap();
            assert!(!prop.formatted_text.is_empty());
        });

        // 100 KiB & 1 MiB Markdown parse + index build
        let md_unit = "## Section Heading\n\nParagraph with **bold**, `inline_code`, $E=mc^2$, and [link](https://example.com).\n\n> Nested quote\n> > Inner quote\n\n| Col A | Col B | Col C |\n| --- | ---: | :---: |\n| 1 | 2 | 3 |\n\n```rust\nfn demo() { println!(\"hello\"); }\n```\n\n";
        let md_100k = md_unit.repeat(100 * 1024 / md_unit.len() + 1);
        let md_1m = md_unit.repeat(1024 * 1024 / md_unit.len() + 1);
        let snap_m100 = Arc::new(SourceSnapshot::from_utf8(
            DocumentId::next(),
            DocumentScope::standalone(None, TrustScope::Untrusted),
            Revision::INITIAL,
            md_100k,
        ));
        let snap_m1m = Arc::new(SourceSnapshot::from_utf8(
            DocumentId::next(),
            DocumentScope::standalone(None, TrustScope::Untrusted),
            Revision::INITIAL,
            md_1m,
        ));
        measure("markdown_100kib_ast_and_index", 7, || {
            let d = parse_markdown_snapshot(Arc::clone(&snap_m100), &budget);
            assert!(!d.blocks.is_empty());
        });
        measure("markdown_1mib_ast_and_index", 5, || {
            let d = parse_markdown_snapshot(Arc::clone(&snap_m1m), &budget);
            assert!(!d.blocks.is_empty());
        });

        // RaTeX complex 2D math + resvg raster
        measure("ratex_complex_math_svg_and_raster", 7, || {
            let out = MathEngine::render(
                r"\begin{aligned} \int_0^\infty e^{-x^2}\,dx &= \frac{\sqrt{\pi}}{2} \\ A &= \begin{pmatrix} a & b \\ c & d \end{pmatrix} \end{aligned}",
                true,
                16.0,
                0xE6ECF8,
                2.0,
                &budget,
                &cancel,
            )
            .unwrap();
            assert!(out.raster.width_px > 10);
        });

        // Merman 100-node Flowchart diagram + resvg raster
        let mut flow_100 = String::from("flowchart LR\n");
        for i in 0..100 {
            flow_100.push_str(&format!(
                "    N{i}[节点{i}] --> N{}[节点{}]\n",
                i + 1,
                i + 1
            ));
        }
        measure("merman_100node_flowchart_svg_and_raster", 5, || {
            let out = MermaidEngine::render(&flow_100, true, 1.5, Some(1600.0), &budget, &cancel)
                .unwrap();
            assert!(out.semantics.node_count >= 100);
            assert!(out.raster.width_px > 50);
        });
    }
}
