use std::ops::Range;
use std::sync::Arc;

use snaildock_code::LanguageRegistry;
use snaildock_document::{
    ContentDigest, Diagnostic, LinkTarget, ReadOnlyCapabilities, ResourceBudget, ResourceRef,
    SnippetId, SourceSnapshot, SourceSpan,
};
use pulldown_cmark::{
    Alignment, BlockQuoteKind, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd,
};

use crate::index::{build_document_indices, SlugGenerator};
use crate::model::{
    inlines_plain_text, AlertKind, Block, BlockKind, CodeSnippet, DiagramSource, Inline,
    InlineKind, ListItem, MappingKind, MarkdownDocumentSnapshot, MathSource, NodeId,
    SnippetSourceMap, SourceMapSegment, TableAlign, TableBlock, TableCell, TableRow,
};

pub fn dialect_options() -> Options {
    Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_GFM
        | Options::ENABLE_MATH
}

/// Parse a `SourceSnapshot` into a recursive, source-mapped `MarkdownDocumentSnapshot`.
pub fn parse_markdown_snapshot(
    source: Arc<SourceSnapshot>,
    budget: &ResourceBudget,
) -> MarkdownDocumentSnapshot {
    let raw_cow = source.text.as_str();
    let raw: &str = raw_cow.as_ref();
    let mut builder = AstBuilder::new(&source, raw, budget.markdown_max_nesting);
    for (event, range) in Parser::new_ext(raw, dialect_options()).into_offset_iter() {
        builder.feed(event, range);
    }
    let (mut blocks, diagnostics) = builder.finish();
    assign_stable_node_ids(&mut blocks);
    let (outline, footnotes, text_projection, word_count, read_minutes) =
        build_document_indices(&blocks, raw);

    MarkdownDocumentSnapshot {
        doc_id: source.id,
        revision: source.revision,
        source,
        blocks,
        outline,
        footnotes,
        text_projection,
        diagnostics,
        word_count,
        read_minutes,
    }
}

enum ContainerFrame {
    Root(Vec<Block>),
    Paragraph {
        start: usize,
        inlines: Vec<Inline>,
    },
    Heading {
        start: usize,
        level: u8,
        inlines: Vec<Inline>,
    },
    Quote {
        start: usize,
        alert: Option<AlertKind>,
        blocks: Vec<Block>,
    },
    List {
        start: usize,
        start_num: Option<u64>,
        items: Vec<ListItem>,
    },
    ListItem {
        start: usize,
        task: Option<bool>,
        blocks: Vec<Block>,
        pending_inlines: Vec<Inline>,
        pending_inline_start: Option<usize>,
    },
    CodeBlock {
        start: usize,
        info: String,
        text: String,
        chunks: Vec<(String, SourceSpan)>,
    },
    Table {
        start: usize,
        alignments: Vec<TableAlign>,
        header: Vec<TableCell>,
        rows: Vec<TableRow>,
        in_head: bool,
    },
    TableRow {
        start: usize,
        cells: Vec<TableCell>,
    },
    TableCell {
        start: usize,
        inlines: Vec<Inline>,
    },
    FootnoteDef {
        start: usize,
        label: String,
        blocks: Vec<Block>,
    },
    HtmlBlock {
        start: usize,
        end: usize,
        raw_html: String,
    },
    DetailsBlock {
        start: usize,
        summary: Option<String>,
        blocks: Vec<Block>,
    },
}

enum InlineFrame {
    Strong {
        start: usize,
        children: Vec<Inline>,
    },
    Emphasis {
        start: usize,
        children: Vec<Inline>,
    },
    Strike {
        start: usize,
        children: Vec<Inline>,
    },
    Link {
        start: usize,
        dest: String,
        title: String,
        children: Vec<Inline>,
    },
    Image {
        start: usize,
        dest: String,
        title: String,
        alt: String,
    },
    Superscript {
        start: usize,
        children: Vec<Inline>,
    },
    Subscript {
        start: usize,
        children: Vec<Inline>,
    },
}

struct AstBuilder<'a> {
    source: &'a SourceSnapshot,
    raw: &'a str,
    registry: LanguageRegistry,
    slugs: SlugGenerator,
    frames: Vec<ContainerFrame>,
    inline_frames: Vec<InlineFrame>,
    next_node_id: u64,
    max_nesting: usize,
    diagnostics: Vec<Diagnostic>,
}

impl<'a> AstBuilder<'a> {
    fn new(source: &'a SourceSnapshot, raw: &'a str, max_nesting: usize) -> Self {
        Self {
            source,
            raw,
            registry: LanguageRegistry::builtin(),
            slugs: SlugGenerator::default(),
            frames: vec![ContainerFrame::Root(Vec::new())],
            inline_frames: Vec::new(),
            next_node_id: 1,
            max_nesting: max_nesting.max(16),
            diagnostics: Vec::new(),
        }
    }

    fn alloc_id(&mut self) -> NodeId {
        let id = NodeId(self.next_node_id);
        self.next_node_id += 1;
        id
    }

    fn drain_unclosed_inline_frames(&mut self, end_byte: usize) {
        while let Some(frame) = self.inline_frames.pop() {
            let inline = match frame {
                InlineFrame::Strong { start, children } => Inline {
                    span: SourceSpan::new(start, end_byte.max(start)),
                    kind: InlineKind::Strong(children),
                },
                InlineFrame::Emphasis { start, children } => Inline {
                    span: SourceSpan::new(start, end_byte.max(start)),
                    kind: InlineKind::Emphasis(children),
                },
                InlineFrame::Strike { start, children } => Inline {
                    span: SourceSpan::new(start, end_byte.max(start)),
                    kind: InlineKind::Strike(children),
                },
                InlineFrame::Superscript { start, children } => Inline {
                    span: SourceSpan::new(start, end_byte.max(start)),
                    kind: InlineKind::Superscript(children),
                },
                InlineFrame::Subscript { start, children } => Inline {
                    span: SourceSpan::new(start, end_byte.max(start)),
                    kind: InlineKind::Subscript(children),
                },
                InlineFrame::Link {
                    start,
                    dest,
                    title,
                    children,
                } => Inline {
                    span: SourceSpan::new(start, end_byte.max(start)),
                    kind: InlineKind::Link {
                        target: classify_link_target(&dest),
                        title: (!title.is_empty()).then_some(title),
                        children,
                    },
                },
                InlineFrame::Image {
                    start,
                    dest,
                    title,
                    alt,
                } => Inline {
                    span: SourceSpan::new(start, end_byte.max(start)),
                    kind: InlineKind::Image(ResourceRef {
                        raw_url: dest,
                        alt,
                        title: (!title.is_empty()).then_some(title),
                        span: SourceSpan::new(start, end_byte.max(start)),
                    }),
                },
            };
            self.push_inline(inline);
        }
    }

    fn flush_list_item_pending_inlines(&mut self, end_byte: usize) {
        self.drain_unclosed_inline_frames(end_byte);
        if let Some(ContainerFrame::ListItem {
            blocks,
            pending_inlines,
            pending_inline_start,
            ..
        }) = self.frames.last_mut()
        {
            if !pending_inlines.is_empty() {
                let inlines =
                    collapse_backslash_math_inlines(std::mem::take(pending_inlines), self.raw);
                let start = pending_inline_start.take().unwrap_or(end_byte);
                let id = NodeId(self.next_node_id);
                self.next_node_id += 1;
                blocks.push(Block {
                    id,
                    span: SourceSpan::new(start, end_byte.max(start)),
                    kind: BlockKind::Paragraph(inlines),
                });
            }
        }
    }

    fn push_block(&mut self, block: Block) {
        self.flush_list_item_pending_inlines(block.span.start);
        match self.frames.last_mut() {
            Some(ContainerFrame::Root(v))
            | Some(ContainerFrame::Quote { blocks: v, .. })
            | Some(ContainerFrame::ListItem { blocks: v, .. })
            | Some(ContainerFrame::FootnoteDef { blocks: v, .. })
            | Some(ContainerFrame::DetailsBlock { blocks: v, .. }) => v.push(block),
            _ => {
                if let Some(ContainerFrame::Root(v)) = self.frames.first_mut() {
                    v.push(block);
                }
            }
        }
    }

    fn push_inline(&mut self, inline: Inline) {
        if let Some(top) = self.inline_frames.last_mut() {
            match top {
                InlineFrame::Strong { children, .. }
                | InlineFrame::Emphasis { children, .. }
                | InlineFrame::Strike { children, .. }
                | InlineFrame::Link { children, .. }
                | InlineFrame::Superscript { children, .. }
                | InlineFrame::Subscript { children, .. } => children.push(inline),
                InlineFrame::Image { alt, .. } => {
                    alt.push_str(&inlines_plain_text(&[inline]));
                }
            }
            return;
        }

        match self.frames.last_mut() {
            Some(ContainerFrame::Paragraph { inlines, .. })
            | Some(ContainerFrame::Heading { inlines, .. })
            | Some(ContainerFrame::TableCell { inlines, .. }) => inlines.push(inline),
            Some(ContainerFrame::ListItem {
                pending_inlines,
                pending_inline_start,
                ..
            }) => {
                if pending_inline_start.is_none() {
                    *pending_inline_start = Some(inline.span.start);
                }
                pending_inlines.push(inline);
            }
            _ => {}
        }
    }

    fn feed(&mut self, event: Event<'_>, range: Range<usize>) {
        let span = SourceSpan::new(range.start, range.end);

        match event {
            Event::Start(tag) => self.handle_start(tag, span),
            Event::End(tag_end) => self.handle_end(tag_end, span),
            Event::Text(text) => {
                if let Some(ContainerFrame::CodeBlock {
                    text: buf, chunks, ..
                }) = self.frames.last_mut()
                {
                    buf.push_str(&text);
                    chunks.push((text.into_string(), span));
                } else {
                    self.push_inline(Inline {
                        span,
                        kind: InlineKind::Text(text.into_string()),
                    });
                }
            }
            Event::Code(code) => {
                self.push_inline(Inline {
                    span,
                    kind: InlineKind::Code(code.into_string()),
                });
            }
            Event::InlineMath(math) => {
                self.push_inline(Inline {
                    span,
                    kind: InlineKind::Math(MathSource {
                        raw_span: span,
                        content_span: span,
                        latex: math.into_string(),
                        display_mode: false,
                    }),
                });
            }
            Event::DisplayMath(math) => {
                self.push_inline(Inline {
                    span,
                    kind: InlineKind::Math(MathSource {
                        raw_span: span,
                        content_span: span,
                        latex: math.into_string(),
                        display_mode: true,
                    }),
                });
            }
            Event::SoftBreak => {
                self.push_inline(Inline {
                    span,
                    kind: InlineKind::SoftBreak,
                });
            }
            Event::HardBreak => {
                self.push_inline(Inline {
                    span,
                    kind: InlineKind::HardBreak,
                });
            }
            Event::Rule => {
                let id = self.alloc_id();
                self.push_block(Block {
                    id,
                    span,
                    kind: BlockKind::Rule,
                });
            }
            Event::TaskListMarker(checked) => {
                if let Some(ContainerFrame::ListItem { task, .. }) = self.frames.last_mut() {
                    *task = Some(checked);
                }
            }
            Event::FootnoteReference(label) => {
                self.push_inline(Inline {
                    span,
                    kind: InlineKind::FootnoteRef(label.into_string()),
                });
            }
            Event::Html(html) => {
                if let Some(ContainerFrame::HtmlBlock { end, raw_html, .. }) =
                    self.frames.last_mut()
                {
                    raw_html.push_str(&html);
                    *end = span.end;
                } else {
                    self.handle_html_fragment(&html, span);
                }
            }
            Event::InlineHtml(html) => {
                self.handle_inline_html(&html, span);
            }
        }
    }

    fn handle_start(&mut self, tag: Tag<'_>, span: SourceSpan) {
        if self.frames.len() >= self.max_nesting {
            self.diagnostics.push(Diagnostic::warning(
                "markdown",
                format!("maximum nesting depth ({}) reached", self.max_nesting),
                Some(span),
            ));
            return;
        }
        match tag {
            Tag::Paragraph => {
                self.flush_list_item_pending_inlines(span.start);
                self.frames.push(ContainerFrame::Paragraph {
                    start: span.start,
                    inlines: Vec::new(),
                });
            }
            Tag::Heading { level, .. } => {
                self.frames.push(ContainerFrame::Heading {
                    start: span.start,
                    level: heading_level_u8(level),
                    inlines: Vec::new(),
                });
            }
            Tag::BlockQuote(kind) => {
                self.flush_list_item_pending_inlines(span.start);
                self.frames.push(ContainerFrame::Quote {
                    start: span.start,
                    alert: kind.map(map_alert_kind),
                    blocks: Vec::new(),
                });
            }
            Tag::List(start_num) => {
                self.flush_list_item_pending_inlines(span.start);
                self.frames.push(ContainerFrame::List {
                    start: span.start,
                    start_num,
                    items: Vec::new(),
                });
            }
            Tag::Item => {
                self.frames.push(ContainerFrame::ListItem {
                    start: span.start,
                    task: None,
                    blocks: Vec::new(),
                    pending_inlines: Vec::new(),
                    pending_inline_start: None,
                });
            }
            Tag::CodeBlock(kind) => {
                self.flush_list_item_pending_inlines(span.start);
                let info = match kind {
                    CodeBlockKind::Fenced(info) => info.into_string(),
                    CodeBlockKind::Indented => String::new(),
                };
                self.frames.push(ContainerFrame::CodeBlock {
                    start: span.start,
                    info,
                    text: String::new(),
                    chunks: Vec::new(),
                });
            }
            Tag::Table(aligns) => {
                self.flush_list_item_pending_inlines(span.start);
                self.frames.push(ContainerFrame::Table {
                    start: span.start,
                    alignments: aligns.into_iter().map(map_align).collect(),
                    header: Vec::new(),
                    rows: Vec::new(),
                    in_head: false,
                });
            }
            Tag::TableHead => {
                if let Some(ContainerFrame::Table { in_head, .. }) = self.frames.last_mut() {
                    *in_head = true;
                }
            }
            Tag::TableRow => {
                self.frames.push(ContainerFrame::TableRow {
                    start: span.start,
                    cells: Vec::new(),
                });
            }
            Tag::TableCell => {
                self.frames.push(ContainerFrame::TableCell {
                    start: span.start,
                    inlines: Vec::new(),
                });
            }
            Tag::FootnoteDefinition(label) => {
                self.frames.push(ContainerFrame::FootnoteDef {
                    start: span.start,
                    label: label.into_string(),
                    blocks: Vec::new(),
                });
            }
            Tag::HtmlBlock => {
                self.frames.push(ContainerFrame::HtmlBlock {
                    start: span.start,
                    end: span.end,
                    raw_html: String::new(),
                });
            }
            Tag::Strong => self.inline_frames.push(InlineFrame::Strong {
                start: span.start,
                children: Vec::new(),
            }),
            Tag::Emphasis => self.inline_frames.push(InlineFrame::Emphasis {
                start: span.start,
                children: Vec::new(),
            }),
            Tag::Strikethrough => self.inline_frames.push(InlineFrame::Strike {
                start: span.start,
                children: Vec::new(),
            }),
            Tag::Link {
                dest_url, title, ..
            } => self.inline_frames.push(InlineFrame::Link {
                start: span.start,
                dest: dest_url.into_string(),
                title: title.into_string(),
                children: Vec::new(),
            }),
            Tag::Image {
                dest_url, title, ..
            } => self.inline_frames.push(InlineFrame::Image {
                start: span.start,
                dest: dest_url.into_string(),
                title: title.into_string(),
                alt: String::new(),
            }),
            Tag::Superscript => self.inline_frames.push(InlineFrame::Superscript {
                start: span.start,
                children: Vec::new(),
            }),
            Tag::Subscript => self.inline_frames.push(InlineFrame::Subscript {
                start: span.start,
                children: Vec::new(),
            }),
            _ => {}
        }
    }

    fn handle_end(&mut self, tag_end: TagEnd, span: SourceSpan) {
        match tag_end {
            TagEnd::Paragraph => {
                self.drain_unclosed_inline_frames(span.end);
                if let Some(ContainerFrame::Paragraph { start, inlines }) = self.frames.pop() {
                    let inlines = collapse_backslash_math_inlines(inlines, self.raw);
                    let full_span = SourceSpan::new(start, span.end);
                    let id = self.alloc_id();
                    // Promote standalone display math paragraph (`$$...$$` or `\[...\]`) to BlockKind::Equation.
                    let only_display_math = inlines.len() == 1
                        && matches!(
                            &inlines[0].kind,
                            InlineKind::Math(m) if m.display_mode
                        );
                    if only_display_math {
                        let first = inlines.into_iter().next().unwrap();
                        if let InlineKind::Math(mut m) = first.kind {
                            m.raw_span = full_span;
                            self.push_block(Block {
                                id,
                                span: full_span,
                                kind: BlockKind::Equation(m),
                            });
                            return;
                        }
                        return;
                    }
                    self.push_block(Block {
                        id,
                        span: full_span,
                        kind: BlockKind::Paragraph(inlines),
                    });
                }
            }
            TagEnd::Heading(_) => {
                self.drain_unclosed_inline_frames(span.end);
                if let Some(ContainerFrame::Heading {
                    start,
                    level,
                    inlines,
                }) = self.frames.pop()
                {
                    let inlines = collapse_backslash_math_inlines(inlines, self.raw);
                    let plain = inlines_plain_text(&inlines);
                    let anchor = self.slugs.generate(&plain);
                    let id = self.alloc_id();
                    self.push_block(Block {
                        id,
                        span: SourceSpan::new(start, span.end),
                        kind: BlockKind::Heading {
                            level,
                            children: inlines,
                            anchor,
                        },
                    });
                }
            }
            TagEnd::BlockQuote(_) => {
                if let Some(ContainerFrame::Quote {
                    start,
                    alert,
                    blocks,
                }) = self.frames.pop()
                {
                    let id = self.alloc_id();
                    let kind = match alert {
                        Some(ak) => BlockKind::Alert {
                            kind: ak,
                            children: blocks,
                        },
                        None => BlockKind::Quote(blocks),
                    };
                    self.push_block(Block {
                        id,
                        span: SourceSpan::new(start, span.end),
                        kind,
                    });
                }
            }
            TagEnd::List(_) => {
                if let Some(ContainerFrame::List {
                    start,
                    start_num,
                    items,
                }) = self.frames.pop()
                {
                    let tight = items.iter().all(|it| it.children.len() <= 1);
                    let id = self.alloc_id();
                    self.push_block(Block {
                        id,
                        span: SourceSpan::new(start, span.end),
                        kind: BlockKind::List {
                            start: start_num,
                            tight,
                            items,
                        },
                    });
                }
            }
            TagEnd::Item => {
                self.flush_list_item_pending_inlines(span.end);
                if let Some(ContainerFrame::ListItem {
                    start,
                    task,
                    blocks,
                    ..
                }) = self.frames.pop()
                {
                    let item = ListItem {
                        span: SourceSpan::new(start, span.end),
                        task,
                        children: blocks,
                    };
                    if let Some(ContainerFrame::List { items, .. }) = self.frames.last_mut() {
                        items.push(item);
                    }
                }
            }
            TagEnd::CodeBlock => {
                if let Some(ContainerFrame::CodeBlock {
                    start,
                    info,
                    text,
                    chunks,
                }) = self.frames.pop()
                {
                    let full_span = SourceSpan::new(start, span.end);
                    let id = self.alloc_id();
                    let first_token = info
                        .split(|c: char| c.is_whitespace() || c == ',' || c == '{')
                        .next()
                        .unwrap_or("")
                        .trim()
                        .to_ascii_lowercase();

                    if matches!(first_token.as_str(), "math" | "latex" | "katex") {
                        let content_span = chunks
                            .first()
                            .zip(chunks.last())
                            .map(|(a, b)| SourceSpan::new(a.1.start, b.1.end))
                            .unwrap_or(full_span);
                        self.push_block(Block {
                            id,
                            span: full_span,
                            kind: BlockKind::Equation(MathSource {
                                raw_span: full_span,
                                content_span,
                                latex: text.trim().to_string(),
                                display_mode: true,
                            }),
                        });
                    } else if first_token == "mermaid" {
                        let content_span = chunks
                            .first()
                            .zip(chunks.last())
                            .map(|(a, b)| SourceSpan::new(a.1.start, b.1.end))
                            .unwrap_or(full_span);
                        let title = extract_fence_title(&info);
                        self.push_block(Block {
                            id,
                            span: full_span,
                            kind: BlockKind::Diagram(DiagramSource {
                                raw_span: full_span,
                                content_span,
                                engine_hint: "mermaid".into(),
                                source: text,
                                title,
                            }),
                        });
                    } else {
                        let language = self.registry.detect_fence(&info);
                        let map = build_snippet_source_map(&text, &chunks, full_span, self.raw);
                        let line_count = text.lines().count().max(1);
                        let digest = ContentDigest::from_bytes(text.as_bytes());
                        self.push_block(Block {
                            id,
                            span: full_span,
                            kind: BlockKind::Code(CodeSnippet {
                                id: SnippetId::next(),
                                parent: self.source.id,
                                node: id,
                                revision: self.source.revision,
                                info_string: info,
                                language,
                                text,
                                content_digest: digest,
                                line_count,
                                map,
                                capabilities: ReadOnlyCapabilities::EMBEDDED_SNIPPET,
                            }),
                        });
                    }
                }
            }
            TagEnd::TableHead => {
                if let Some(ContainerFrame::Table { in_head, .. }) = self.frames.last_mut() {
                    *in_head = false;
                }
            }
            TagEnd::TableRow => {
                if let Some(ContainerFrame::TableRow { start, cells }) = self.frames.pop() {
                    let row = TableRow {
                        span: SourceSpan::new(start, span.end),
                        cells,
                    };
                    if let Some(ContainerFrame::Table { rows, .. }) = self.frames.last_mut() {
                        rows.push(row);
                    }
                }
            }
            TagEnd::TableCell => {
                self.drain_unclosed_inline_frames(span.end);
                if let Some(ContainerFrame::TableCell { start, inlines }) = self.frames.pop() {
                    let inlines = collapse_backslash_math_inlines(inlines, self.raw);
                    let cell = TableCell {
                        span: SourceSpan::new(start, span.end),
                        inlines,
                    };
                    match self.frames.last_mut() {
                        Some(ContainerFrame::TableRow { cells, .. }) => cells.push(cell),
                        Some(ContainerFrame::Table {
                            header, in_head, ..
                        }) if *in_head => header.push(cell),
                        _ => {}
                    }
                }
            }
            TagEnd::Table => {
                if let Some(ContainerFrame::Table {
                    start,
                    alignments,
                    header,
                    rows,
                    ..
                }) = self.frames.pop()
                {
                    let id = self.alloc_id();
                    let full_span = SourceSpan::new(start, span.end);
                    self.push_block(Block {
                        id,
                        span: full_span,
                        kind: BlockKind::Table(TableBlock {
                            span: full_span,
                            alignments,
                            header,
                            rows,
                        }),
                    });
                }
            }
            TagEnd::FootnoteDefinition => {
                if let Some(ContainerFrame::FootnoteDef {
                    start,
                    label,
                    blocks,
                }) = self.frames.pop()
                {
                    let id = self.alloc_id();
                    self.push_block(Block {
                        id,
                        span: SourceSpan::new(start, span.end),
                        kind: BlockKind::FootnoteDefinition {
                            label,
                            children: blocks,
                        },
                    });
                }
            }
            TagEnd::HtmlBlock => {
                if let Some(ContainerFrame::HtmlBlock {
                    start,
                    end,
                    raw_html,
                }) = self.frames.pop()
                {
                    let full_span = SourceSpan::new(start, span.end.max(end));
                    self.handle_html_fragment(&raw_html, full_span);
                }
            }
            TagEnd::Strong => {
                if let Some(InlineFrame::Strong { start, children }) = self.inline_frames.pop() {
                    self.push_inline(Inline {
                        span: SourceSpan::new(start, span.end),
                        kind: InlineKind::Strong(children),
                    });
                }
            }
            TagEnd::Emphasis => {
                if let Some(InlineFrame::Emphasis { start, children }) = self.inline_frames.pop() {
                    self.push_inline(Inline {
                        span: SourceSpan::new(start, span.end),
                        kind: InlineKind::Emphasis(children),
                    });
                }
            }
            TagEnd::Strikethrough => {
                if let Some(InlineFrame::Strike { start, children }) = self.inline_frames.pop() {
                    self.push_inline(Inline {
                        span: SourceSpan::new(start, span.end),
                        kind: InlineKind::Strike(children),
                    });
                }
            }
            TagEnd::Link => {
                if let Some(InlineFrame::Link {
                    start,
                    dest,
                    title,
                    children,
                }) = self.inline_frames.pop()
                {
                    self.push_inline(Inline {
                        span: SourceSpan::new(start, span.end),
                        kind: InlineKind::Link {
                            target: classify_link_target(&dest),
                            title: (!title.is_empty()).then_some(title),
                            children,
                        },
                    });
                }
            }
            TagEnd::Image => {
                if let Some(InlineFrame::Image {
                    start,
                    dest,
                    title,
                    alt,
                }) = self.inline_frames.pop()
                {
                    let full_span = SourceSpan::new(start, span.end);
                    self.push_inline(Inline {
                        span: full_span,
                        kind: InlineKind::Image(ResourceRef {
                            raw_url: dest,
                            alt,
                            title: (!title.is_empty()).then_some(title),
                            span: full_span,
                        }),
                    });
                }
            }
            TagEnd::Superscript => {
                if let Some(InlineFrame::Superscript { start, children }) = self.inline_frames.pop()
                {
                    self.push_inline(Inline {
                        span: SourceSpan::new(start, span.end),
                        kind: InlineKind::Superscript(children),
                    });
                }
            }
            TagEnd::Subscript => {
                if let Some(InlineFrame::Subscript { start, children }) = self.inline_frames.pop() {
                    self.push_inline(Inline {
                        span: SourceSpan::new(start, span.end),
                        kind: InlineKind::Subscript(children),
                    });
                }
            }
            _ => {}
        }
    }

    /// Safe HTML block handling: recognize `<details>` / `<summary>` cleanly, never execute scripts,
    /// and NEVER drop unrecognized HTML silently (preserve raw_span in `BlockKind::Unsupported`).
    fn handle_html_fragment(&mut self, html: &str, span: SourceSpan) {
        let trimmed = html.trim();
        let lower = trimmed.to_ascii_lowercase();

        // Opening `<details>` (possibly with inline `<summary>...</summary>` and body inside one HTML block)
        if lower.starts_with("<details") {
            let summary = extract_summary_tag(trimmed);
            if lower.contains("</details>") {
                // Single-block `<details>...</details>`: parse inner Markdown recursively!
                let inner_body = extract_details_inner_body(trimmed);
                let mut children = Vec::new();
                if !inner_body.trim().is_empty() {
                    let sub_snap = SourceSnapshot::from_utf8(
                        self.source.id,
                        self.source.scope.clone(),
                        self.source.revision,
                        inner_body.trim().to_string(),
                    );
                    let mut sub_builder = AstBuilder::new(
                        &sub_snap,
                        inner_body.trim(),
                        self.max_nesting.saturating_sub(1),
                    );
                    for (ev, rng) in
                        Parser::new_ext(inner_body.trim(), dialect_options()).into_offset_iter()
                    {
                        sub_builder.feed(ev, rng);
                    }
                    let (sub_blocks, _) = sub_builder.finish();
                    children = sub_blocks;
                }
                let id = self.alloc_id();
                self.push_block(Block {
                    id,
                    span,
                    kind: BlockKind::Details {
                        summary,
                        children,
                        raw_span: span,
                    },
                });
                return;
            }
            self.frames.push(ContainerFrame::DetailsBlock {
                start: span.start,
                summary,
                blocks: Vec::new(),
            });
            return;
        }

        if lower.starts_with("</details>") {
            if let Some(ContainerFrame::DetailsBlock {
                start,
                summary,
                blocks,
            }) = self.frames.pop()
            {
                let id = self.alloc_id();
                let full_span = SourceSpan::new(start, span.end);
                self.push_block(Block {
                    id,
                    span: full_span,
                    kind: BlockKind::Details {
                        summary,
                        children: blocks,
                        raw_span: full_span,
                    },
                });
                return;
            }
        }

        if lower.starts_with("<summary") {
            if let Some(ContainerFrame::DetailsBlock { summary, .. }) = self.frames.last_mut() {
                if let Some(s) = extract_summary_tag(trimmed) {
                    *summary = Some(s);
                    return;
                }
            }
        }

        // Security: reject active HTML (`<script>`, `<iframe>`, etc.) with clear diagnostic, preserving raw source.
        let reason = if lower.contains("<script") || lower.contains("<iframe") {
            "active HTML blocked for security (raw source preserved)".to_string()
        } else {
            "raw HTML block (not executed; raw source preserved)".to_string()
        };
        self.diagnostics.push(Diagnostic::warning(
            "markdown-html",
            reason.clone(),
            Some(span),
        ));
        let id = self.alloc_id();
        self.push_block(Block {
            id,
            span,
            kind: BlockKind::Unsupported {
                raw_span: span,
                reason,
            },
        });
    }

    fn handle_inline_html(&mut self, html: &str, span: SourceSpan) {
        let lower = html.trim().to_ascii_lowercase();
        if lower == "<br>" || lower == "<br/>" || lower == "<br />" {
            self.push_inline(Inline {
                span,
                kind: InlineKind::HardBreak,
            });
            return;
        }
        if lower == "<strong>" || lower == "<b>" {
            self.inline_frames.push(InlineFrame::Strong {
                start: span.start,
                children: Vec::new(),
            });
            return;
        }
        if lower == "</strong>" || lower == "</b>" {
            if let Some(InlineFrame::Strong { start, children }) = self.inline_frames.pop() {
                self.push_inline(Inline {
                    span: SourceSpan::new(start, span.end),
                    kind: InlineKind::Strong(children),
                });
                return;
            }
        }
        if lower == "<em>" || lower == "<i>" {
            self.inline_frames.push(InlineFrame::Emphasis {
                start: span.start,
                children: Vec::new(),
            });
            return;
        }
        if lower == "</em>" || lower == "</i>" {
            if let Some(InlineFrame::Emphasis { start, children }) = self.inline_frames.pop() {
                self.push_inline(Inline {
                    span: SourceSpan::new(start, span.end),
                    kind: InlineKind::Emphasis(children),
                });
                return;
            }
        }
        if lower == "<sup>" {
            self.inline_frames.push(InlineFrame::Superscript {
                start: span.start,
                children: Vec::new(),
            });
            return;
        }
        if lower == "</sup>" {
            if let Some(InlineFrame::Superscript { start, children }) = self.inline_frames.pop() {
                self.push_inline(Inline {
                    span: SourceSpan::new(start, span.end),
                    kind: InlineKind::Superscript(children),
                });
                return;
            }
        }
        if lower == "<sub>" {
            self.inline_frames.push(InlineFrame::Subscript {
                start: span.start,
                children: Vec::new(),
            });
            return;
        }
        if lower == "</sub>" {
            if let Some(InlineFrame::Subscript { start, children }) = self.inline_frames.pop() {
                self.push_inline(Inline {
                    span: SourceSpan::new(start, span.end),
                    kind: InlineKind::Subscript(children),
                });
                return;
            }
        }
        if lower.contains("<script")
            || lower.contains("<iframe")
            || lower.contains("javascript:")
            || lower.contains("onerror=")
            || lower.contains("onload=")
        {
            self.diagnostics.push(Diagnostic::warning(
                "markdown-html",
                "active inline HTML blocked for security (literal source preserved)",
                Some(span),
            ));
        }
        // Preserve unrecognized inline HTML visibly without executing.
        let literal = self.raw.get(span.as_range()).unwrap_or(html).to_string();
        self.push_inline(Inline {
            span,
            kind: InlineKind::Text(literal),
        });
    }

    fn finish(mut self) -> (Vec<Block>, Vec<Diagnostic>) {
        self.drain_unclosed_inline_frames(self.raw.len());
        // Close any unclosed `<details>` frames safely without dropping content.
        while self.frames.len() > 1 {
            if let Some(frame) = self.frames.pop() {
                if let ContainerFrame::DetailsBlock {
                    start,
                    summary,
                    blocks,
                } = frame
                {
                    let end = self.raw.len();
                    let id = self.alloc_id();
                    let full_span = SourceSpan::new(start, end);
                    self.push_block(Block {
                        id,
                        span: full_span,
                        kind: BlockKind::Details {
                            summary,
                            children: blocks,
                            raw_span: full_span,
                        },
                    });
                }
            }
        }
        let blocks = match self.frames.pop() {
            Some(ContainerFrame::Root(v)) => v,
            _ => Vec::new(),
        };
        (blocks, self.diagnostics)
    }
}

/// Build an exact per-line piecewise `SnippetSourceMap` from pulldown-cmark's offset chunks so
/// every line in a fenced or quoted/list-nested code block maps to its true parent Markdown byte span,
/// even when pulldown-cmark splits a single line across multiple chunks or uses CRLF.
fn build_snippet_source_map(
    full_text: &str,
    chunks: &[(String, SourceSpan)],
    fallback_span: SourceSpan,
    raw_doc: &str,
) -> SnippetSourceMap {
    let mut segments = Vec::new();
    let mut local_cursor = 0usize;

    for (chunk_text, chunk_parent) in chunks {
        let parent_slice = raw_doc.get(chunk_parent.as_range()).unwrap_or("");
        let mut local_rel = 0usize;
        let mut parent_rel = 0usize;
        for part in chunk_text.split_inclusive('\n') {
            let local_start = local_cursor + local_rel;
            let local_end = local_start + part.len();
            // Advance parent_rel accurately across CRLF vs LF line endings.
            let p_start = (chunk_parent.start + parent_rel).min(chunk_parent.end);
            let mut p_len = part.len();
            if part.ends_with('\n') && !part.ends_with("\r\n") {
                let rem = parent_slice.get(parent_rel..).unwrap_or("");
                let core = &part[..part.len().saturating_sub(1)];
                if rem.starts_with(core) && rem[core.len()..].starts_with("\r\n") {
                    p_len = core.len() + 2;
                }
            }
            let p_end = (p_start + p_len).min(chunk_parent.end);
            let mapping = if part.len() == p_end.saturating_sub(p_start) {
                MappingKind::Direct
            } else {
                MappingKind::PrefixStripped
            };
            segments.push(SourceMapSegment {
                local: SourceSpan::new(local_start, local_end),
                parent: SourceSpan::new(p_start, p_end),
                mapping,
            });
            local_rel += part.len();
            parent_rel = (parent_rel + p_len).min(chunk_parent.len());
        }
        local_cursor += chunk_text.len();
    }

    if segments.is_empty() && !full_text.is_empty() {
        segments.push(SourceMapSegment {
            local: SourceSpan::new(0, full_text.len()),
            parent: fallback_span,
            mapping: MappingKind::PrefixStripped,
        });
    }

    let mut map = SnippetSourceMap {
        segments,
        line_spans: Vec::new(),
    };
    let mut line_off = 0usize;
    for line in full_text.split_inclusive('\n') {
        let local_sp = SourceSpan::new(line_off, line_off + line.len());
        let parent_sp = map.local_span_to_parent(local_sp).unwrap_or(fallback_span);
        map.line_spans.push(parent_sp);
        line_off += line.len();
    }
    if map.line_spans.is_empty() {
        map.line_spans.push(fallback_span);
    }
    map
}

fn extract_fence_title(info: &str) -> Option<String> {
    let idx = info.find("title=")?;
    let rest = info[idx + "title=".len()..].trim_start();
    let val = if let Some(quoted) = rest.strip_prefix('"') {
        quoted.split('"').next().unwrap_or("")
    } else if let Some(quoted) = rest.strip_prefix('\'') {
        quoted.split('\'').next().unwrap_or("")
    } else {
        rest.split(|c: char| c.is_whitespace() || c == ',' || c == '}')
            .next()
            .unwrap_or("")
    };
    let t = val.trim();
    (!t.is_empty()).then(|| t.to_string())
}

/// Assign deterministic content + structural-kind + occurrence-indexed `NodeId`s so edits above
/// an unchanged diagram, code fence, heading, or `<details>` block preserve its `NodeId`.
fn assign_stable_node_ids(blocks: &mut [Block]) {
    let mut occ: std::collections::HashMap<(u8, u64), u32> = std::collections::HashMap::new();
    assign_stable_ids_rec(blocks, 0, &mut occ);
}

fn assign_stable_ids_rec(
    blocks: &mut [Block],
    parent_hash: u64,
    occ: &mut std::collections::HashMap<(u8, u64), u32>,
) {
    use sha2::{Digest, Sha256};

    for blk in blocks.iter_mut() {
        let (kind_tag, fingerprint_str): (u8, String) = match &blk.kind {
            BlockKind::Paragraph(inlines) => (1, inlines_plain_text(inlines)),
            BlockKind::Heading { level, anchor, .. } => (2, format!("h{level}:{anchor}")),
            BlockKind::Quote(_) => (3, "quote".into()),
            BlockKind::Alert { kind, .. } => (4, format!("alert:{}", kind.label())),
            BlockKind::List { start, items, .. } => (5, format!("list:{start:?}:{}", items.len())),
            BlockKind::Code(s) => (
                6,
                format!("{}:{}", s.language.display_name(), s.content_digest.hex()),
            ),
            BlockKind::Table(t) => (
                7,
                format!(
                    "tbl:{}:{}",
                    t.header.len(),
                    t.header
                        .iter()
                        .map(|c| inlines_plain_text(&c.inlines))
                        .collect::<Vec<_>>()
                        .join("|")
                ),
            ),
            BlockKind::Equation(m) => (8, m.latex.clone()),
            BlockKind::Diagram(d) => (9, d.source.clone()),
            BlockKind::FootnoteDefinition { label, .. } => (10, label.clone()),
            BlockKind::Details { summary, .. } => (11, summary.clone().unwrap_or_default()),
            BlockKind::Rule => (12, "rule".into()),
            BlockKind::Unsupported { reason, .. } => (13, reason.clone()),
        };

        let mut h = Sha256::new();
        h.update(parent_hash.to_le_bytes());
        h.update([kind_tag]);
        h.update(fingerprint_str.as_bytes());
        let d = h.finalize();
        let fp64 = u64::from_le_bytes(d[..8].try_into().unwrap());
        let count = occ.entry((kind_tag, fp64)).or_insert(0);
        let cur_occ = *count;
        *count += 1;

        let mut h2 = Sha256::new();
        h2.update(fp64.to_le_bytes());
        h2.update(cur_occ.to_le_bytes());
        let d2 = h2.finalize();
        let stable_raw = u64::from_le_bytes(d2[..8].try_into().unwrap()).max(1);
        blk.id = NodeId(stable_raw);

        match &mut blk.kind {
            BlockKind::Code(ref mut s) => s.node = blk.id,
            BlockKind::Quote(ch)
            | BlockKind::Alert { children: ch, .. }
            | BlockKind::FootnoteDefinition { children: ch, .. }
            | BlockKind::Details { children: ch, .. } => {
                assign_stable_ids_rec(ch, stable_raw, occ);
            }
            BlockKind::List { items, .. } => {
                for it in items.iter_mut() {
                    assign_stable_ids_rec(&mut it.children, stable_raw, occ);
                }
            }
            _ => {}
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MathDelimKind {
    OpenInline,
    CloseInline,
    OpenDisplay,
    CloseDisplay,
}

enum InlineOrDelim {
    Inline(Inline),
    Delim {
        kind: MathDelimKind,
        raw_start: usize,
        raw_end: usize,
        literal: &'static str,
    },
}

fn has_odd_preceding_backslashes(raw: &[u8], pos: usize) -> bool {
    let mut count = 0usize;
    let mut p = pos;
    while p > 0 && raw[p - 1] == b'\\' {
        count += 1;
        p -= 1;
    }
    count % 2 == 1
}

fn expand_inline_for_backslash_math(inl: Inline, raw: &str, out: &mut Vec<InlineOrDelim>) {
    let InlineKind::Text(ref text) = inl.kind else {
        out.push(InlineOrDelim::Inline(inl));
        return;
    };
    let raw_bytes = raw.as_bytes();
    let start = inl.span.start.min(raw_bytes.len());
    let end = inl.span.end.min(raw_bytes.len());
    if start >= end {
        out.push(InlineOrDelim::Inline(inl));
        return;
    }

    // Check if pulldown-cmark stripped a leading `\` right before `span.start` for an escaped paren/bracket.
    let mut cursor_raw = start;
    let mut cursor_txt = 0usize;
    if let Some(&first_b) = raw_bytes.get(start) {
        let leading_delim = match first_b {
            b'(' => Some((MathDelimKind::OpenInline, "(")),
            b')' => Some((MathDelimKind::CloseInline, ")")),
            b'[' => Some((MathDelimKind::OpenDisplay, "[")),
            b']' => Some((MathDelimKind::CloseDisplay, "]")),
            _ => None,
        };
        if let Some((kind, lit)) = leading_delim {
            if has_odd_preceding_backslashes(raw_bytes, start) && text.starts_with(lit) {
                out.push(InlineOrDelim::Delim {
                    kind,
                    raw_start: start - 1,
                    raw_end: start + 1,
                    literal: lit,
                });
                cursor_raw = start + 1;
                cursor_txt = 1;
            }
        }
    }

    // Scan remaining slice in raw for any unstripped `\(` `\)` `\[` `\]` sequences.
    if raw.get(cursor_raw..end) == Some(&text[cursor_txt..]) {
        let mut scan = cursor_raw;
        while scan + 1 < end {
            if raw_bytes[scan] == b'\\' && !has_odd_preceding_backslashes(raw_bytes, scan) {
                let delim = match raw_bytes[scan + 1] {
                    b'(' => Some((MathDelimKind::OpenInline, "(")),
                    b')' => Some((MathDelimKind::CloseInline, ")")),
                    b'[' => Some((MathDelimKind::OpenDisplay, "[")),
                    b']' => Some((MathDelimKind::CloseDisplay, "]")),
                    _ => None,
                };
                if let Some((kind, lit)) = delim {
                    if scan > cursor_raw {
                        let seg = &raw[cursor_raw..scan];
                        out.push(InlineOrDelim::Inline(Inline {
                            span: SourceSpan::new(cursor_raw, scan),
                            kind: InlineKind::Text(seg.to_string()),
                        }));
                    }
                    out.push(InlineOrDelim::Delim {
                        kind,
                        raw_start: scan,
                        raw_end: scan + 2,
                        literal: lit,
                    });
                    scan += 2;
                    cursor_raw = scan;
                    continue;
                }
            }
            scan += 1;
        }
        if cursor_raw < end {
            out.push(InlineOrDelim::Inline(Inline {
                span: SourceSpan::new(cursor_raw, end),
                kind: InlineKind::Text(raw[cursor_raw..end].to_string()),
            }));
        }
    } else if cursor_txt < text.len() {
        out.push(InlineOrDelim::Inline(Inline {
            span: SourceSpan::new(cursor_raw, end),
            kind: InlineKind::Text(text[cursor_txt..].to_string()),
        }));
    }
}

/// Collapse pulldown-cmark escaped `\(`...`\)` and `\[`...`\]` text-token sequences into
/// true `InlineKind::Math` nodes using exact raw source spans (never touches `InlineKind::Code` or links).
fn collapse_backslash_math_inlines(inlines: Vec<Inline>, raw: &str) -> Vec<Inline> {
    let mut tokens = Vec::with_capacity(inlines.len());
    for inl in inlines {
        let rec_inl = match inl.kind {
            InlineKind::Strong(ch) => Inline {
                span: inl.span,
                kind: InlineKind::Strong(collapse_backslash_math_inlines(ch, raw)),
            },
            InlineKind::Emphasis(ch) => Inline {
                span: inl.span,
                kind: InlineKind::Emphasis(collapse_backslash_math_inlines(ch, raw)),
            },
            InlineKind::Strike(ch) => Inline {
                span: inl.span,
                kind: InlineKind::Strike(collapse_backslash_math_inlines(ch, raw)),
            },
            InlineKind::Superscript(ch) => Inline {
                span: inl.span,
                kind: InlineKind::Superscript(collapse_backslash_math_inlines(ch, raw)),
            },
            InlineKind::Subscript(ch) => Inline {
                span: inl.span,
                kind: InlineKind::Subscript(collapse_backslash_math_inlines(ch, raw)),
            },
            InlineKind::Link {
                target,
                title,
                children,
            } => Inline {
                span: inl.span,
                kind: InlineKind::Link {
                    target,
                    title,
                    children: collapse_backslash_math_inlines(children, raw),
                },
            },
            other => Inline {
                span: inl.span,
                kind: other,
            },
        };
        expand_inline_for_backslash_math(rec_inl, raw, &mut tokens);
    }

    let mut out = Vec::with_capacity(tokens.len());
    let mut i = 0usize;
    while i < tokens.len() {
        let open_info = match &tokens[i] {
            InlineOrDelim::Delim {
                kind: MathDelimKind::OpenInline,
                raw_start,
                raw_end,
                ..
            } => Some((MathDelimKind::CloseInline, false, *raw_start, *raw_end)),
            InlineOrDelim::Delim {
                kind: MathDelimKind::OpenDisplay,
                raw_start,
                raw_end,
                ..
            } => Some((MathDelimKind::CloseDisplay, true, *raw_start, *raw_end)),
            _ => None,
        };

        if let Some((expected_close, display_mode, open_raw_start, content_start)) = open_info {
            let mut found_close = None;
            for (j, tok) in tokens.iter().enumerate().skip(i + 1) {
                match tok {
                    InlineOrDelim::Delim {
                        kind,
                        raw_start: close_raw_start,
                        raw_end: close_raw_end,
                        ..
                    } if *kind == expected_close => {
                        found_close = Some((j, *close_raw_start, *close_raw_end));
                        break;
                    }
                    InlineOrDelim::Inline(inl)
                        if matches!(
                            inl.kind,
                            InlineKind::Code(_) | InlineKind::Link { .. } | InlineKind::Image(_)
                        ) =>
                    {
                        break;
                    }
                    _ => {}
                }
            }
            if let Some((close_idx, content_end, close_raw_end)) = found_close {
                if content_start <= content_end {
                    let raw_body = raw.get(content_start..content_end).unwrap_or("").trim();
                    if !raw_body.is_empty() {
                        let raw_span = SourceSpan::new(open_raw_start, close_raw_end);
                        out.push(Inline {
                            span: raw_span,
                            kind: InlineKind::Math(MathSource {
                                raw_span,
                                content_span: SourceSpan::new(content_start, content_end),
                                latex: raw_body.to_string(),
                                display_mode,
                            }),
                        });
                        i = close_idx + 1;
                        continue;
                    }
                }
            }
        }

        let cur = match &tokens[i] {
            InlineOrDelim::Inline(inl) => inl.clone(),
            InlineOrDelim::Delim {
                raw_start,
                raw_end,
                literal,
                ..
            } => Inline {
                span: SourceSpan::new(*raw_start, *raw_end),
                kind: InlineKind::Text((*literal).to_string()),
            },
        };
        // Merge consecutive plain text spans for cleaner shaping.
        if let InlineKind::Text(ref t) = cur.kind {
            if let Some(prev) = out.last_mut() {
                if let InlineKind::Text(ref mut pt) = prev.kind {
                    if prev.span.end == cur.span.start {
                        pt.push_str(t);
                        prev.span.end = cur.span.end;
                        i += 1;
                        continue;
                    }
                }
            }
        }
        out.push(cur);
        i += 1;
    }
    out
}

fn classify_link_target(dest: &str) -> LinkTarget {
    let trimmed = dest.trim();
    if let Some(frag) = trimmed.strip_prefix('#') {
        return LinkTarget::Anchor(frag.to_string());
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("mailto:")
    {
        return LinkTarget::ExternalUrl(trimmed.to_string());
    }
    let (path_part, fragment) = match trimmed.split_once('#') {
        Some((p, f)) => (p, Some(f.to_string())),
        None => (trimmed, None),
    };
    LinkTarget::RelativeFile {
        path: path_part.to_string(),
        fragment,
        line: None,
        col: None,
    }
}

fn extract_summary_tag(html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let start = lower.find("<summary")?;
    let after_open = html[start..].find('>')? + start + 1;
    let end = lower[after_open..].find("</summary>")? + after_open;
    let txt = html[after_open..end].trim();
    (!txt.is_empty()).then(|| txt.to_string())
}

fn extract_details_inner_body(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let body_start = if let Some(sum_end) = lower.find("</summary>") {
        sum_end + "</summary>".len()
    } else if let Some(open_end) = html.find('>') {
        open_end + 1
    } else {
        0
    };
    let body_end = lower.rfind("</details>").unwrap_or(html.len());
    if body_start < body_end {
        html[body_start..body_end].to_string()
    } else {
        String::new()
    }
}

fn heading_level_u8(l: HeadingLevel) -> u8 {
    match l {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

fn map_alert_kind(k: BlockQuoteKind) -> AlertKind {
    match k {
        BlockQuoteKind::Note => AlertKind::Note,
        BlockQuoteKind::Tip => AlertKind::Tip,
        BlockQuoteKind::Important => AlertKind::Important,
        BlockQuoteKind::Warning => AlertKind::Warning,
        BlockQuoteKind::Caution => AlertKind::Caution,
    }
}

fn map_align(a: Alignment) -> TableAlign {
    match a {
        Alignment::None => TableAlign::None,
        Alignment::Left => TableAlign::Left,
        Alignment::Center => TableAlign::Center,
        Alignment::Right => TableAlign::Right,
    }
}
