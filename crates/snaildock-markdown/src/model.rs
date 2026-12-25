use std::sync::Arc;

use snaildock_code::LanguageId;
use snaildock_document::{
    ContentDigest, Diagnostic, DocumentId, LinkTarget, ReadOnlyCapabilities, ResourceRef, Revision,
    SnippetId, SourceSnapshot, SourceSpan,
};
use serde::{Deserialize, Serialize};

use crate::index::{FootnoteIndex, OutlineIndex, TextProjection};

/// Stable logical identity for a Markdown AST block.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct NodeId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AlertKind {
    Note,
    Tip,
    Important,
    Warning,
    Caution,
}

impl AlertKind {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Note => "Note",
            Self::Tip => "Tip",
            Self::Important => "Important",
            Self::Warning => "Warning",
            Self::Caution => "Caution",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TableAlign {
    #[default]
    None,
    Left,
    Center,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MappingKind {
    Direct,
    PrefixStripped,
    EscapedProjection,
}

/// Piecewise mapping segment connecting extracted snippet bytes to parent Markdown bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceMapSegment {
    pub local: SourceSpan,
    pub parent: SourceSpan,
    pub mapping: MappingKind,
}

/// Exact piecewise source map for fenced/indented code blocks (handles nested quotes/lists/CRLF).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnippetSourceMap {
    pub segments: Vec<SourceMapSegment>,
    #[serde(default)]
    pub line_spans: Vec<SourceSpan>,
}

impl SnippetSourceMap {
    pub fn local_to_parent(&self, local_byte: usize) -> Option<usize> {
        let seg = self
            .segments
            .iter()
            .find(|s| s.local.contains_inclusive(local_byte))?;
        let offset = local_byte.saturating_sub(seg.local.start);
        match seg.mapping {
            MappingKind::Direct | MappingKind::PrefixStripped => {
                Some((seg.parent.start + offset).min(seg.parent.end))
            }
            MappingKind::EscapedProjection => Some(seg.parent.start),
        }
    }

    pub fn local_span_to_parent(&self, local: SourceSpan) -> Option<SourceSpan> {
        let start = self.local_to_parent(local.start)?;
        let end = if local.end > local.start {
            self.local_to_parent(local.end.saturating_sub(1))
                .map(|p| p + 1)
                .or_else(|| self.local_to_parent(local.end))
                .unwrap_or(start)
        } else {
            start
        };
        Some(SourceSpan::new(start, end.max(start)))
    }

    pub fn local_line_to_parent_span(&self, local_line: usize) -> Option<SourceSpan> {
        if let Some(sp) = self.line_spans.get(local_line) {
            return Some(*sp);
        }
        self.segments.get(local_line).map(|s| s.parent)
    }

    pub fn parent_to_local(&self, parent_byte: usize) -> Option<usize> {
        let seg = self
            .segments
            .iter()
            .find(|s| s.parent.contains_inclusive(parent_byte))?;
        let offset = parent_byte.saturating_sub(seg.parent.start);
        Some((seg.local.start + offset).min(seg.local.end))
    }
}

/// Shared contract for embedded code blocks inside Markdown (consumed by `snaildock-code` & `snaildock-code-gpui`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeSnippet {
    pub id: SnippetId,
    pub parent: DocumentId,
    pub node: NodeId,
    pub revision: Revision,
    pub info_string: String,
    pub language: LanguageId,
    pub text: String,
    pub content_digest: ContentDigest,
    pub line_count: usize,
    pub map: SnippetSourceMap,
    pub capabilities: ReadOnlyCapabilities,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MathSource {
    pub raw_span: SourceSpan,
    pub content_span: SourceSpan,
    pub latex: String,
    pub display_mode: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagramSource {
    pub raw_span: SourceSpan,
    pub content_span: SourceSpan,
    pub engine_hint: String,
    pub source: String,
    #[serde(default)]
    pub title: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableCell {
    pub span: SourceSpan,
    pub inlines: Vec<Inline>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableRow {
    pub span: SourceSpan,
    pub cells: Vec<TableCell>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableBlock {
    pub span: SourceSpan,
    pub alignments: Vec<TableAlign>,
    pub header: Vec<TableCell>,
    pub rows: Vec<TableRow>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListItem {
    pub span: SourceSpan,
    pub task: Option<bool>,
    pub children: Vec<Block>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Inline {
    pub span: SourceSpan,
    pub kind: InlineKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InlineKind {
    Text(String),
    SoftBreak,
    HardBreak,
    Code(String),
    Strong(Vec<Inline>),
    Emphasis(Vec<Inline>),
    Strike(Vec<Inline>),
    Link {
        target: LinkTarget,
        title: Option<String>,
        children: Vec<Inline>,
    },
    Image(ResourceRef),
    Math(MathSource),
    FootnoteRef(String),
    Superscript(Vec<Inline>),
    Subscript(Vec<Inline>),
    Unsupported(SourceSpan),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    pub id: NodeId,
    pub span: SourceSpan,
    pub kind: BlockKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlockKind {
    Paragraph(Vec<Inline>),
    Heading {
        level: u8,
        children: Vec<Inline>,
        anchor: String,
    },
    Quote(Vec<Block>),
    List {
        start: Option<u64>,
        tight: bool,
        items: Vec<ListItem>,
    },
    Code(CodeSnippet),
    Table(TableBlock),
    Equation(MathSource),
    Diagram(DiagramSource),
    FootnoteDefinition {
        label: String,
        children: Vec<Block>,
    },
    Alert {
        kind: AlertKind,
        children: Vec<Block>,
    },
    Details {
        summary: Option<String>,
        children: Vec<Block>,
        raw_span: SourceSpan,
    },
    Rule,
    Unsupported {
        raw_span: SourceSpan,
        reason: String,
    },
}

/// Immutable, thread-safe parsed Markdown document snapshot for a specific `Revision`.
#[derive(Debug, Clone)]
pub struct MarkdownDocumentSnapshot {
    pub doc_id: DocumentId,
    pub revision: Revision,
    pub source: Arc<SourceSnapshot>,
    pub blocks: Vec<Block>,
    pub outline: OutlineIndex,
    pub footnotes: FootnoteIndex,
    pub text_projection: TextProjection,
    pub diagnostics: Vec<Diagnostic>,
    pub word_count: usize,
    pub read_minutes: usize,
}

/// Extract plain readable text from recursive inline nodes (used for TOC titles, search projection, and copy).
pub fn inlines_plain_text(inlines: &[Inline]) -> String {
    let mut out = String::new();
    append_inlines_plain(inlines, &mut out);
    out
}

pub fn append_inlines_plain(inlines: &[Inline], out: &mut String) {
    for inl in inlines {
        match &inl.kind {
            InlineKind::Text(s) | InlineKind::Code(s) => out.push_str(s),
            InlineKind::SoftBreak => out.push(' '),
            InlineKind::HardBreak => out.push('\n'),
            InlineKind::Strong(ch)
            | InlineKind::Emphasis(ch)
            | InlineKind::Strike(ch)
            | InlineKind::Superscript(ch)
            | InlineKind::Subscript(ch)
            | InlineKind::Link { children: ch, .. } => append_inlines_plain(ch, out),
            InlineKind::Image(r) => {
                if !r.alt.is_empty() {
                    out.push_str(&r.alt);
                }
            }
            InlineKind::Math(m) => out.push_str(&m.latex),
            InlineKind::FootnoteRef(label) => {
                out.push('[');
                out.push('^');
                out.push_str(label);
                out.push(']');
            }
            InlineKind::Unsupported(_) => {}
        }
    }
}
