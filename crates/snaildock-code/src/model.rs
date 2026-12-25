use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use snaildock_document::{Diagnostic, DocumentId, Revision, SourceSpan};
use serde::{Deserialize, Serialize};

use crate::language::LanguageId;

/// Stable semantic token classes independent of any UI framework or palette.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenKind {
    #[default]
    Plain,
    Keyword,
    KeywordControl,
    Type,
    Function,
    Method,
    Variable,
    Parameter,
    Property,
    Constant,
    String,
    Escape,
    Regex,
    Number,
    Boolean,
    Comment,
    DocComment,
    Operator,
    Punctuation,
    Bracket,
    Tag,
    Attribute,
    Macro,
    Lifetime,
    Namespace,
    Label,
    Heading,
    Strong,
    Emphasis,
    Link,
    Invalid,
}

impl TokenKind {
    /// Higher priority wins when nested syntax captures overlap (e.g. escape inside string).
    pub const fn precedence(self) -> u8 {
        match self {
            Self::Plain => 0,
            Self::Punctuation | Self::Bracket => 10,
            Self::Variable | Self::Parameter => 20,
            Self::Operator | Self::Property => 30,
            Self::String | Self::Comment | Self::DocComment => 40,
            Self::Type | Self::Namespace | Self::Tag | Self::Attribute => 50,
            Self::Function | Self::Method | Self::Constant | Self::Number | Self::Boolean => 60,
            Self::Keyword | Self::KeywordControl | Self::Macro | Self::Lifetime | Self::Label => 70,
            Self::Heading | Self::Strong | Self::Emphasis | Self::Link => 75,
            Self::Escape | Self::Regex => 90,
            Self::Invalid => 100,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenSpan {
    pub span: SourceSpan,
    pub kind: TokenKind,
}

/// Sorted, non-overlapping token table supporting O(log N) viewport range slices.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenIndex {
    spans: Vec<TokenSpan>,
}

impl TokenIndex {
    pub fn new(spans: Vec<TokenSpan>) -> Self {
        Self { spans }
    }

    pub fn spans(&self) -> &[TokenSpan] {
        &self.spans
    }

    pub fn is_empty(&self) -> bool {
        self.spans.is_empty()
    }

    pub fn len(&self) -> usize {
        self.spans.len()
    }

    /// Return all tokens overlapping `range` in O(log N + K).
    pub fn tokens_in_range(&self, range: SourceSpan) -> &[TokenSpan] {
        if self.spans.is_empty() || range.is_empty() {
            return &[];
        }
        // First span with end > range.start
        let start_idx = self.spans.partition_point(|t| t.span.end <= range.start);
        // First span with start >= range.end
        let end_idx =
            self.spans[start_idx..].partition_point(|t| t.span.start < range.end) + start_idx;
        &self.spans[start_idx..end_idx]
    }

    pub fn token_at(&self, byte: usize) -> Option<TokenKind> {
        let idx = self.spans.partition_point(|t| t.span.end <= byte);
        self.spans
            .get(idx)
            .filter(|t| t.span.contains(byte))
            .map(|t| t.kind)
    }

    pub fn approx_bytes(&self) -> usize {
        self.spans.len() * std::mem::size_of::<TokenSpan>()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FoldKind {
    Function,
    TypeDef,
    Module,
    Block,
    ControlFlow,
    Comment,
    ImportGroup,
    Object,
    Array,
    Element,
    Region,
}

/// Persistent fold identity surviving edits (never Tree-sitter node pointer or transient line number).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FoldKey {
    pub kind: FoldKind,
    pub label: String,
    pub occurrence: u32,
    pub context_hash: u64,
}

impl FoldKey {
    pub fn new(
        kind: FoldKind,
        label: impl Into<String>,
        occurrence: u32,
        context_snippet: &str,
    ) -> Self {
        let mut h = DefaultHasher::new();
        context_snippet.trim().hash(&mut h);
        Self {
            kind,
            label: label.into(),
            occurrence,
            context_hash: h.finish(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FoldRegion {
    pub key: FoldKey,
    /// Full syntax range of the foldable construct.
    pub full_span: SourceSpan,
    /// Range actually hidden when folded (preserves first line / closing delimiter where appropriate).
    pub hidden_span: SourceSpan,
    /// 0-based first visible header line.
    pub start_line: usize,
    /// 0-based last line included in the fold.
    pub end_line: usize,
    pub kind: FoldKind,
    pub summary: String,
}

impl FoldRegion {
    pub const fn hidden_line_count(&self) -> usize {
        self.end_line.saturating_sub(self.start_line)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FoldIndex {
    regions: Vec<FoldRegion>,
}

impl FoldIndex {
    pub fn new(mut regions: Vec<FoldRegion>) -> Self {
        // Keep only multi-line valid regions; sort by start_line asc, larger span first (outer before inner).
        regions.retain(|r| r.end_line > r.start_line && !r.hidden_span.is_empty());
        regions.sort_by(|a, b| {
            a.start_line
                .cmp(&b.start_line)
                .then_with(|| b.end_line.cmp(&a.end_line))
        });
        // Deduplicate exact same start_line keeping outermost valid fold.
        let mut deduped: Vec<FoldRegion> = Vec::with_capacity(regions.len());
        for region in regions {
            if deduped
                .last()
                .is_some_and(|prev| prev.start_line == region.start_line)
            {
                continue;
            }
            deduped.push(region);
        }
        Self { regions: deduped }
    }

    pub fn regions(&self) -> &[FoldRegion] {
        &self.regions
    }

    pub fn is_empty(&self) -> bool {
        self.regions.is_empty()
    }

    pub fn region_starting_at(&self, line: usize) -> Option<&FoldRegion> {
        self.regions
            .binary_search_by_key(&line, |r| r.start_line)
            .ok()
            .map(|i| &self.regions[i])
    }

    /// Return all regions whose hidden range contains `byte` (useful to auto-unfold search/jump hits).
    pub fn enclosing_hidden_regions(&self, byte: usize) -> Vec<&FoldRegion> {
        self.regions
            .iter()
            .filter(|r| r.hidden_span.contains(byte))
            .collect()
    }

    pub fn approx_bytes(&self) -> usize {
        self.regions.len() * std::mem::size_of::<FoldRegion>() + self.regions.len() * 48
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SymbolKind {
    Module,
    Namespace,
    Struct,
    Enum,
    Trait,
    Impl,
    Class,
    Interface,
    Function,
    Method,
    Constant,
    TypeAlias,
    Macro,
    Variable,
    Field,
    Key,
    Section,
    Tag,
}

impl SymbolKind {
    pub const fn badge(self) -> &'static str {
        match self {
            Self::Module => "mod",
            Self::Namespace => "ns",
            Self::Struct => "struct",
            Self::Enum => "enum",
            Self::Trait => "trait",
            Self::Impl => "impl",
            Self::Class => "class",
            Self::Interface => "iface",
            Self::Function => "fn",
            Self::Method => "method",
            Self::Constant => "const",
            Self::TypeAlias => "type",
            Self::Macro => "macro",
            Self::Variable => "var",
            Self::Field => "field",
            Self::Key => "key",
            Self::Section => "sec",
            Self::Tag => "tag",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Symbol {
    pub id: u64,
    pub name: String,
    pub kind: SymbolKind,
    pub declaration: SourceSpan,
    pub selection: SourceSpan,
    pub start_line: usize,
    pub container: Option<u64>,
    pub depth: usize,
    /// True when the CST subtree contained syntax errors so scope accuracy is reduced.
    pub uncertain: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolIndex {
    symbols: Vec<Symbol>,
}

impl SymbolIndex {
    pub fn new(mut symbols: Vec<Symbol>) -> Self {
        symbols.sort_by_key(|s| (s.declaration.start, std::cmp::Reverse(s.declaration.end)));
        Self { symbols }
    }

    pub fn symbols(&self) -> &[Symbol] {
        &self.symbols
    }

    pub fn is_empty(&self) -> bool {
        self.symbols.is_empty()
    }

    pub fn enclosing_symbol(&self, byte: usize) -> Option<&Symbol> {
        self.symbols
            .iter()
            .filter(|s| s.declaration.contains_inclusive(byte))
            .min_by_key(|s| s.declaration.len())
    }

    pub fn next_symbol(&self, after_byte: usize) -> Option<&Symbol> {
        self.symbols.iter().find(|s| s.selection.start > after_byte)
    }

    pub fn prev_symbol(&self, before_byte: usize) -> Option<&Symbol> {
        self.symbols
            .iter()
            .rev()
            .find(|s| s.selection.start < before_byte)
    }

    pub fn filter(&self, query: &str) -> Vec<&Symbol> {
        let q = query.trim().to_ascii_lowercase();
        if q.is_empty() {
            return self.symbols.iter().collect();
        }
        self.symbols
            .iter()
            .filter(|s| s.name.to_ascii_lowercase().contains(&q))
            .collect()
    }

    pub fn approx_bytes(&self) -> usize {
        self.symbols.len() * (std::mem::size_of::<Symbol>() + 32)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", content = "detail", rename_all = "snake_case")]
pub enum CapabilityStatus {
    Complete,
    Partial(String),
    Pending,
    Unavailable,
    Error(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnalysisCoverage {
    pub syntax: CapabilityStatus,
    pub highlights: CapabilityStatus,
    pub folds: CapabilityStatus,
    pub symbols: CapabilityStatus,
    pub analyzed_bytes: usize,
    pub total_bytes: usize,
}

impl AnalysisCoverage {
    pub fn plain(total_bytes: usize) -> Self {
        Self {
            syntax: CapabilityStatus::Unavailable,
            highlights: CapabilityStatus::Unavailable,
            folds: CapabilityStatus::Unavailable,
            symbols: CapabilityStatus::Unavailable,
            analyzed_bytes: 0,
            total_bytes,
        }
    }
}

/// Derived immutable syntax analysis snapshot. Never exposes `tree_sitter::Node` to UI layers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnalysisSnapshot {
    pub identity: DocumentId,
    pub revision: Revision,
    pub language: LanguageId,
    pub grammar_epoch: u64,
    pub tokens: TokenIndex,
    pub folds: FoldIndex,
    pub symbols: SymbolIndex,
    pub diagnostics: Vec<Diagnostic>,
    pub coverage: AnalysisCoverage,
}

impl AnalysisSnapshot {
    pub fn approx_bytes(&self) -> usize {
        self.tokens.approx_bytes()
            + self.folds.approx_bytes()
            + self.symbols.approx_bytes()
            + self.diagnostics.len() * 96
            + 256
    }
}

/// Find matching `()`, `[]`, or `{}` bracket pair around `byte_offset`, skipping strings/comments
/// when token information is available.
pub fn find_matching_bracket(
    text: &str,
    byte_offset: usize,
    tokens: Option<&TokenIndex>,
) -> Option<(usize, usize)> {
    let bytes = text.as_bytes();
    if bytes.is_empty() {
        return None;
    }

    let is_ignorable = |pos: usize| {
        tokens.and_then(|t| t.token_at(pos)).is_some_and(|k| {
            matches!(
                k,
                TokenKind::String | TokenKind::Comment | TokenKind::DocComment | TokenKind::Regex
            )
        })
    };

    let candidate_pos = [
        byte_offset.min(bytes.len().saturating_sub(1)),
        byte_offset.saturating_sub(1),
    ]
    .into_iter()
    .find(|&p| {
        p < bytes.len()
            && matches!(bytes[p], b'(' | b')' | b'[' | b']' | b'{' | b'}')
            && !is_ignorable(p)
    })?;

    let ch = bytes[candidate_pos];
    let (target, forward) = match ch {
        b'(' => (b')', true),
        b'[' => (b']', true),
        b'{' => (b'}', true),
        b')' => (b'(', false),
        b']' => (b'[', false),
        b'}' => (b'{', false),
        _ => return None,
    };

    let mut depth = 1usize;
    let max_scan = 200_000usize;
    if forward {
        let mut i = candidate_pos + 1;
        let limit = (candidate_pos + max_scan).min(bytes.len());
        while i < limit {
            if !is_ignorable(i) {
                if bytes[i] == ch {
                    depth += 1;
                } else if bytes[i] == target {
                    depth -= 1;
                    if depth == 0 {
                        return Some((candidate_pos, i));
                    }
                }
            }
            i += 1;
        }
    } else {
        let mut i = candidate_pos;
        let min_pos = candidate_pos.saturating_sub(max_scan);
        while i > min_pos {
            i -= 1;
            if !is_ignorable(i) {
                if bytes[i] == ch {
                    depth += 1;
                } else if bytes[i] == target {
                    depth -= 1;
                    if depth == 0 {
                        return Some((i, candidate_pos));
                    }
                }
            }
        }
    }
    None
}
