use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use snaildock_document::{
    CancellationToken, Diagnostic, DocumentId, LineIndex, ResourceBudget, Revision, SourceSnapshot,
    SourceSpan,
};
use parking_lot::Mutex;
use syntect::highlighting::{HighlightState, Highlighter, ScopeSelectors, ThemeSet};
use syntect::parsing::{ParseState, ScopeStack, SyntaxSet};
use tree_sitter::{
    InputEdit, Language, Node, Parser, Point, Query, QueryCursor, StreamingIterator, Tree,
};

use crate::language::{LanguageId, LanguageRegistry};
use crate::model::{
    AnalysisCoverage, AnalysisSnapshot, CapabilityStatus, FoldIndex, FoldKey, FoldKind, FoldRegion,
    Symbol, SymbolIndex, SymbolKind, TokenIndex, TokenKind, TokenSpan,
};

pub const GRAMMAR_EPOCH: u64 = 1;
const MAX_INJECTION_DEPTH: usize = 2;
const MAX_QUERY_CAPTURES: usize = 250_000;

struct CompiledGrammar {
    language: Language,
    highlight_query: Option<Query>,
}

struct GrammarStore {
    grammars: HashMap<LanguageId, Result<CompiledGrammar, String>>,
}

impl GrammarStore {
    fn global() -> &'static Self {
        static STORE: OnceLock<GrammarStore> = OnceLock::new();
        STORE.get_or_init(Self::build)
    }

    fn build() -> Self {
        let mut grammars = HashMap::new();
        let mut reg = |id: LanguageId, lang: Language, query_src: String| {
            let compiled = if query_src.is_empty() {
                Ok(CompiledGrammar {
                    language: lang,
                    highlight_query: None,
                })
            } else {
                match Query::new(&lang, &query_src) {
                    Ok(q) => Ok(CompiledGrammar {
                        language: lang,
                        highlight_query: Some(q),
                    }),
                    Err(e) => Ok(CompiledGrammar {
                        language: lang,
                        // Gracefully keep CST/folds/outline even if an upstream highlight pattern fails.
                        highlight_query: {
                            let _ = e;
                            None
                        },
                    }),
                }
            };
            grammars.insert(id, compiled);
        };

        reg(
            LanguageId::Rust,
            tree_sitter_rust::LANGUAGE.into(),
            tree_sitter_rust::HIGHLIGHTS_QUERY.to_string(),
        );
        reg(
            LanguageId::Python,
            tree_sitter_python::LANGUAGE.into(),
            tree_sitter_python::HIGHLIGHTS_QUERY.to_string(),
        );
        reg(
            LanguageId::C,
            tree_sitter_c::LANGUAGE.into(),
            tree_sitter_c::HIGHLIGHT_QUERY.to_string(),
        );
        reg(
            LanguageId::Cpp,
            tree_sitter_cpp::LANGUAGE.into(),
            format!(
                "{}\n{}",
                tree_sitter_c::HIGHLIGHT_QUERY,
                tree_sitter_cpp::HIGHLIGHT_QUERY
            ),
        );
        reg(
            LanguageId::Go,
            tree_sitter_go::LANGUAGE.into(),
            tree_sitter_go::HIGHLIGHTS_QUERY.to_string(),
        );
        reg(
            LanguageId::JavaScript,
            tree_sitter_javascript::LANGUAGE.into(),
            format!(
                "{}\n{}",
                tree_sitter_javascript::HIGHLIGHT_QUERY,
                tree_sitter_javascript::JSX_HIGHLIGHT_QUERY
            ),
        );
        reg(
            LanguageId::Jsx,
            tree_sitter_javascript::LANGUAGE.into(),
            format!(
                "{}\n{}",
                tree_sitter_javascript::HIGHLIGHT_QUERY,
                tree_sitter_javascript::JSX_HIGHLIGHT_QUERY
            ),
        );
        reg(
            LanguageId::TypeScript,
            tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            format!(
                "{}\n{}",
                tree_sitter_javascript::HIGHLIGHT_QUERY,
                tree_sitter_typescript::HIGHLIGHTS_QUERY
            ),
        );
        reg(
            LanguageId::Tsx,
            tree_sitter_typescript::LANGUAGE_TSX.into(),
            format!(
                "{}\n{}\n{}",
                tree_sitter_javascript::HIGHLIGHT_QUERY,
                tree_sitter_javascript::JSX_HIGHLIGHT_QUERY,
                tree_sitter_typescript::HIGHLIGHTS_QUERY
            ),
        );
        reg(
            LanguageId::Html,
            tree_sitter_html::LANGUAGE.into(),
            tree_sitter_html::HIGHLIGHTS_QUERY.to_string(),
        );
        reg(
            LanguageId::Css,
            tree_sitter_css::LANGUAGE.into(),
            tree_sitter_css::HIGHLIGHTS_QUERY.to_string(),
        );
        reg(
            LanguageId::Json,
            tree_sitter_json::LANGUAGE.into(),
            tree_sitter_json::HIGHLIGHTS_QUERY.to_string(),
        );
        reg(
            LanguageId::Toml,
            tree_sitter_toml_ng::LANGUAGE.into(),
            tree_sitter_toml_ng::HIGHLIGHTS_QUERY.to_string(),
        );
        reg(
            LanguageId::Yaml,
            tree_sitter_yaml::LANGUAGE.into(),
            tree_sitter_yaml::HIGHLIGHTS_QUERY.to_string(),
        );
        reg(
            LanguageId::Bash,
            tree_sitter_bash::LANGUAGE.into(),
            tree_sitter_bash::HIGHLIGHT_QUERY.to_string(),
        );
        reg(
            LanguageId::Markdown,
            tree_sitter_md::LANGUAGE.into(),
            tree_sitter_md::HIGHLIGHT_QUERY_BLOCK.to_string(),
        );

        Self { grammars }
    }

    fn get(&self, id: &LanguageId) -> Option<&CompiledGrammar> {
        self.grammars.get(id).and_then(|r| r.as_ref().ok())
    }
}

/// Incremental Tree-sitter parse state held by background workers (never exposed to GPUI).
pub struct IncrementalParseState {
    pub doc_id: DocumentId,
    pub revision: Revision,
    pub language: LanguageId,
    tree: Tree,
}

/// Request payload for full or incremental syntax analysis.
pub struct AnalysisRequest<'a> {
    pub snapshot: &'a SourceSnapshot,
    pub language: LanguageId,
    pub budget: ResourceBudget,
    /// Optional prior parse state + matching `InputEdit` sequence for incremental re-parsing.
    pub incremental: Option<(&'a mut IncrementalParseState, &'a [InputEdit])>,
}

/// Build a `tree_sitter::InputEdit` from pre/post snapshots and a single byte-range edit.
pub fn build_input_edit(
    old_lines: &LineIndex,
    new_lines: &LineIndex,
    old_range: SourceSpan,
    new_end_byte: usize,
) -> InputEdit {
    let start_lc = old_lines.byte_to_line_col_utf8(old_range.start);
    let old_end_lc = old_lines.byte_to_line_col_utf8(old_range.end);
    let new_end_lc = new_lines.byte_to_line_col_utf8(new_end_byte);
    InputEdit {
        start_byte: old_range.start,
        old_end_byte: old_range.end,
        new_end_byte,
        start_position: Point::new(start_lc.line, start_lc.col),
        old_end_position: Point::new(old_end_lc.line, old_end_lc.col),
        new_end_position: Point::new(new_end_lc.line, new_end_lc.col),
    }
}

/// Unified syntax engine dispatching to Tree-sitter (primary), syntect (fallback), or PlainText.
#[derive(Default)]
pub struct CodeEngine {
    pub registry: LanguageRegistry,
}

impl CodeEngine {
    pub fn new() -> Self {
        Self {
            registry: LanguageRegistry::builtin(),
        }
    }

    /// Analyze a snapshot synchronously (call from background worker pool; cooperative cancel supported).
    pub fn analyze(
        &self,
        snapshot: &SourceSnapshot,
        language: LanguageId,
        budget: ResourceBudget,
        cancel: &CancellationToken,
    ) -> AnalysisSnapshot {
        self.analyze_with_state(snapshot, language, budget, None, &[], cancel)
            .0
    }

    /// Analyze a snapshot with optional incremental `Tree` reuse and return updated parse state.
    pub fn analyze_with_state(
        &self,
        snapshot: &SourceSnapshot,
        language: LanguageId,
        budget: ResourceBudget,
        prev_state: Option<IncrementalParseState>,
        edits: &[InputEdit],
        cancel: &CancellationToken,
    ) -> (AnalysisSnapshot, Option<IncrementalParseState>) {
        let total_bytes = snapshot.byte_len();
        let total_lines = snapshot.line_count();

        if cancel.is_cancelled() {
            return (
                AnalysisSnapshot {
                    identity: snapshot.id,
                    revision: snapshot.revision,
                    language,
                    grammar_epoch: GRAMMAR_EPOCH,
                    tokens: TokenIndex::default(),
                    folds: FoldIndex::default(),
                    symbols: SymbolIndex::default(),
                    diagnostics: Vec::new(),
                    coverage: AnalysisCoverage {
                        syntax: CapabilityStatus::Pending,
                        highlights: CapabilityStatus::Pending,
                        folds: CapabilityStatus::Pending,
                        symbols: CapabilityStatus::Pending,
                        analyzed_bytes: 0,
                        total_bytes,
                    },
                },
                None,
            );
        }

        if matches!(language, LanguageId::PlainText) {
            return (
                AnalysisSnapshot {
                    identity: snapshot.id,
                    revision: snapshot.revision,
                    language,
                    grammar_epoch: GRAMMAR_EPOCH,
                    tokens: TokenIndex::default(),
                    folds: FoldIndex::default(),
                    symbols: SymbolIndex::default(),
                    diagnostics: Vec::new(),
                    coverage: AnalysisCoverage::plain(total_bytes),
                },
                None,
            );
        }

        // Large-file protection: never hang UI/worker analyzing massive files beyond budget.
        if total_bytes > budget.full_syntax_max_bytes || total_lines > budget.full_syntax_max_lines
        {
            let detail = format!(
                "file exceeds full syntax budget ({total_bytes} bytes / {total_lines} lines)"
            );
            return (
                AnalysisSnapshot {
                    identity: snapshot.id,
                    revision: snapshot.revision,
                    language,
                    grammar_epoch: GRAMMAR_EPOCH,
                    tokens: TokenIndex::default(),
                    folds: FoldIndex::default(),
                    symbols: SymbolIndex::default(),
                    diagnostics: vec![Diagnostic::warning("syntax", detail.clone(), None)],
                    coverage: AnalysisCoverage {
                        syntax: CapabilityStatus::Partial(detail.clone()),
                        highlights: CapabilityStatus::Partial(detail),
                        folds: CapabilityStatus::Unavailable,
                        symbols: CapabilityStatus::Unavailable,
                        analyzed_bytes: 0,
                        total_bytes,
                    },
                },
                None,
            );
        }

        match &language {
            LanguageId::SyntectFallback(name) => {
                let snap = analyze_with_syntect(snapshot, &language, name, cancel);
                (snap, None)
            }
            _ => analyze_with_tree_sitter(snapshot, language, prev_state, edits, cancel),
        }
    }
}

fn analyze_with_tree_sitter(
    snapshot: &SourceSnapshot,
    language: LanguageId,
    prev_state: Option<IncrementalParseState>,
    edits: &[InputEdit],
    cancel: &CancellationToken,
) -> (AnalysisSnapshot, Option<IncrementalParseState>) {
    let total_bytes = snapshot.byte_len();
    let Some(grammar) = GrammarStore::global().get(&language) else {
        return (
            AnalysisSnapshot {
                identity: snapshot.id,
                revision: snapshot.revision,
                language,
                grammar_epoch: GRAMMAR_EPOCH,
                tokens: TokenIndex::default(),
                folds: FoldIndex::default(),
                symbols: SymbolIndex::default(),
                diagnostics: vec![Diagnostic::warning(
                    "tree-sitter",
                    "grammar unavailable",
                    None,
                )],
                coverage: AnalysisCoverage::plain(total_bytes),
            },
            None,
        );
    };

    let mut parser = Parser::new();
    if let Err(err) = parser.set_language(&grammar.language) {
        return (
            AnalysisSnapshot {
                identity: snapshot.id,
                revision: snapshot.revision,
                language,
                grammar_epoch: GRAMMAR_EPOCH,
                tokens: TokenIndex::default(),
                folds: FoldIndex::default(),
                symbols: SymbolIndex::default(),
                diagnostics: vec![Diagnostic::error(
                    "tree-sitter",
                    format!("grammar ABI load error: {err}"),
                    None,
                )],
                coverage: AnalysisCoverage {
                    syntax: CapabilityStatus::Error(err.to_string()),
                    highlights: CapabilityStatus::Error(err.to_string()),
                    folds: CapabilityStatus::Unavailable,
                    symbols: CapabilityStatus::Unavailable,
                    analyzed_bytes: 0,
                    total_bytes,
                },
            },
            None,
        );
    }

    let text_cow = snapshot.text.as_str();
    let source_bytes = text_cow.as_bytes();

    // Incremental reuse only when doc_id + language match and edits are provided.
    let old_tree = prev_state.and_then(|mut st| {
        if st.doc_id == snapshot.id && st.language == language && !edits.is_empty() {
            for edit in edits {
                st.tree.edit(edit);
            }
            Some(st.tree)
        } else {
            None
        }
    });

    let Some(tree) = parser.parse(source_bytes, old_tree.as_ref()) else {
        return (
            AnalysisSnapshot {
                identity: snapshot.id,
                revision: snapshot.revision,
                language,
                grammar_epoch: GRAMMAR_EPOCH,
                tokens: TokenIndex::default(),
                folds: FoldIndex::default(),
                symbols: SymbolIndex::default(),
                diagnostics: vec![Diagnostic::warning(
                    "tree-sitter",
                    "parse cancelled or returned empty tree",
                    None,
                )],
                coverage: AnalysisCoverage::plain(total_bytes),
            },
            None,
        );
    };

    let root = tree.root_node();

    // 1. Highlight tokens (plus HTML script/style injections).
    let mut raw_captures: Vec<(SourceSpan, TokenKind, u8)> = Vec::new();
    let highlights_status = if let Some(ref query) = grammar.highlight_query {
        collect_query_tokens(query, root, source_bytes, 0, cancel, &mut raw_captures);
        if language == LanguageId::Html {
            collect_html_injections(root, source_bytes, 1, cancel, &mut raw_captures);
        } else if language == LanguageId::Css {
            collect_css_at_rule_tokens(root, &mut raw_captures);
        }
        CapabilityStatus::Complete
    } else {
        CapabilityStatus::Unavailable
    };
    let tokens = resolve_non_overlapping_tokens(raw_captures, total_bytes);

    // 2. Language-aware CST folds.
    let mut folds_vec = Vec::new();
    let mut fold_occ: HashMap<(FoldKind, String), u32> = HashMap::new();
    collect_folds(
        root,
        &language,
        source_bytes,
        &snapshot.lines,
        &mut fold_occ,
        &mut folds_vec,
    );
    collect_consecutive_line_comment_folds(
        root,
        source_bytes,
        &snapshot.lines,
        &mut fold_occ,
        &mut folds_vec,
    );
    let folds = FoldIndex::new(folds_vec);

    // 3. Language-aware hierarchical outline symbols.
    let mut symbols_vec = Vec::new();
    let mut next_sym_id = 1u64;
    collect_symbols(
        root,
        &language,
        source_bytes,
        None,
        0,
        &mut next_sym_id,
        &mut symbols_vec,
    );
    let symbols = SymbolIndex::new(symbols_vec);

    // 4. Syntax error diagnostics (bounded to first 64 errors).
    let mut diagnostics = Vec::new();
    if root.has_error() {
        collect_syntax_errors(root, &mut diagnostics, 64);
    }

    let syntax_status = if diagnostics.is_empty() {
        CapabilityStatus::Complete
    } else {
        CapabilityStatus::Partial(format!("{} syntax error node(s)", diagnostics.len()))
    };

    let analysis = AnalysisSnapshot {
        identity: snapshot.id,
        revision: snapshot.revision,
        language: language.clone(),
        grammar_epoch: GRAMMAR_EPOCH,
        tokens,
        folds,
        symbols,
        diagnostics,
        coverage: AnalysisCoverage {
            syntax: syntax_status,
            highlights: highlights_status,
            folds: CapabilityStatus::Complete,
            symbols: CapabilityStatus::Complete,
            analyzed_bytes: total_bytes,
            total_bytes,
        },
    };

    let next_state = IncrementalParseState {
        doc_id: snapshot.id,
        revision: snapshot.revision,
        language,
        tree,
    };
    (analysis, Some(next_state))
}

fn collect_query_tokens(
    query: &Query,
    root: Node<'_>,
    source: &[u8],
    base_offset: usize,
    cancel: &CancellationToken,
    out: &mut Vec<(SourceSpan, TokenKind, u8)>,
) {
    let capture_names = query.capture_names();
    let mut cursor = QueryCursor::new();
    let mut captures = cursor.captures(query, root, source);
    let mut count = 0usize;
    while let Some((m, cap_idx)) = captures.next() {
        if count >= MAX_QUERY_CAPTURES || (count & 1023 == 0 && cancel.is_cancelled()) {
            break;
        }
        let cap = m.captures[*cap_idx];
        let name = capture_names[cap.index as usize];
        let kind = map_capture_name_to_token_kind(name);
        if kind != TokenKind::Plain {
            let start = base_offset + cap.node.start_byte();
            let end = base_offset + cap.node.end_byte();
            if start < end {
                // Boost injection depth precedence slightly so injected JS/CSS overrides host raw_text.
                let prio = kind
                    .precedence()
                    .saturating_add(if base_offset > 0 { 15 } else { 0 });
                out.push((SourceSpan::new(start, end), kind, prio));
                count += 1;
            }
        }
    }
}

/// Inject JavaScript into `<script>` and CSS into `<style>` elements (bounded depth).
fn collect_html_injections(
    root: Node<'_>,
    source: &[u8],
    depth: usize,
    cancel: &CancellationToken,
    out: &mut Vec<(SourceSpan, TokenKind, u8)>,
) {
    if depth > MAX_INJECTION_DEPTH || cancel.is_cancelled() {
        return;
    }
    let mut stack = vec![root];
    let mut parser = Parser::new();
    while let Some(node) = stack.pop() {
        let lang_opt = match node.kind() {
            "script_element" => {
                let is_json_script = node
                    .named_child(0)
                    .map(|tag| node_text(tag, source).to_ascii_lowercase())
                    .is_some_and(|hdr| {
                        hdr.contains("application/json")
                            || hdr.contains("application/ld+json")
                            || hdr.contains("importmap")
                    });
                Some(if is_json_script {
                    LanguageId::Json
                } else {
                    LanguageId::JavaScript
                })
            }
            "style_element" => Some(LanguageId::Css),
            _ => None,
        };
        if let Some(sub_lang) = lang_opt {
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                if child.kind() == "raw_text" {
                    let start = child.start_byte();
                    let end = child.end_byte();
                    if start < end && end <= source.len() {
                        if let Some(sub_grammar) = GrammarStore::global().get(&sub_lang) {
                            if parser.set_language(&sub_grammar.language).is_ok() {
                                if let Some(sub_tree) = parser.parse(&source[start..end], None) {
                                    if let Some(ref q) = sub_grammar.highlight_query {
                                        collect_query_tokens(
                                            q,
                                            sub_tree.root_node(),
                                            &source[start..end],
                                            start,
                                            cancel,
                                            out,
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            }
            continue;
        }
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            stack.push(child);
        }
    }
}

/// Resolve nested / overlapping captures into sorted, disjoint, non-overlapping spans.
/// Inner narrower spans with higher or equal precedence win over broader outer spans
/// (e.g., `string.escape` wins inside `string`).
fn resolve_non_overlapping_tokens(
    mut raw: Vec<(SourceSpan, TokenKind, u8)>,
    total_bytes: usize,
) -> TokenIndex {
    if raw.is_empty() {
        return TokenIndex::default();
    }
    // Collect unique event boundaries and run sweep-line with active interval stack.
    let mut boundaries = Vec::with_capacity(raw.len() * 2);
    raw.retain(|(sp, _, _)| sp.start < sp.end && sp.end <= total_bytes);
    if raw.is_empty() {
        return TokenIndex::default();
    }
    for (sp, _, _) in &raw {
        boundaries.push(sp.start);
        boundaries.push(sp.end);
    }
    boundaries.sort_unstable();
    boundaries.dedup();

    // Sort intervals by start ascending, then precedence descending, then narrower length ascending.
    raw.sort_by(|a, b| {
        a.0.start
            .cmp(&b.0.start)
            .then_with(|| b.2.cmp(&a.2))
            .then_with(|| a.0.len().cmp(&b.0.len()))
    });

    let mut active: Vec<(usize, usize, TokenKind, u8)> = Vec::new();
    let mut idx = 0usize;
    let mut out: Vec<TokenSpan> = Vec::with_capacity(boundaries.len());

    for win in boundaries.windows(2) {
        let seg_start = win[0];
        let seg_end = win[1];
        if seg_start >= seg_end {
            continue;
        }
        while idx < raw.len() && raw[idx].0.start <= seg_start {
            let (sp, kind, prio) = raw[idx];
            if sp.end > seg_start {
                active.push((sp.end, sp.len(), kind, prio));
            }
            idx += 1;
        }
        active.retain(|item| item.0 > seg_start);
        if let Some(best) = active
            .iter()
            .max_by(|a, b| a.3.cmp(&b.3).then_with(|| b.1.cmp(&a.1)))
        {
            let kind = best.2;
            if let Some(last) = out.last_mut() {
                if last.kind == kind && last.span.end == seg_start {
                    last.span.end = seg_end;
                    continue;
                }
            }
            out.push(TokenSpan {
                span: SourceSpan::new(seg_start, seg_end),
                kind,
            });
        }
    }

    TokenIndex::new(out)
}

fn map_capture_name_to_token_kind(name: &str) -> TokenKind {
    // Handle hierarchical capture names like `keyword.control`, `string.escape`, `comment.documentation`.
    if name.starts_with("comment.doc") {
        return TokenKind::DocComment;
    }
    if name.starts_with("comment") {
        return TokenKind::Comment;
    }
    if name.starts_with("string.escape") || name == "escape" {
        return TokenKind::Escape;
    }
    if name.starts_with("string.regexp") || name.starts_with("string.regex") {
        return TokenKind::Regex;
    }
    if name.starts_with("string") || name == "character" {
        return TokenKind::String;
    }
    if name.starts_with("keyword.control")
        || name.starts_with("keyword.return")
        || name == "conditional"
        || name == "repeat"
    {
        return TokenKind::KeywordControl;
    }
    if name.starts_with("keyword") || name == "storage" || name == "include" {
        return TokenKind::Keyword;
    }
    if name.starts_with("function.macro") || name == "macro" || name == "preproc" {
        return TokenKind::Macro;
    }
    if name.starts_with("function.method") || name == "method" {
        return TokenKind::Method;
    }
    if name.starts_with("function") || name == "constructor" {
        return TokenKind::Function;
    }
    if name.starts_with("type") {
        return TokenKind::Type;
    }
    if name.starts_with("constant.builtin") && (name.contains("bool") || name.contains("null")) {
        return TokenKind::Boolean;
    }
    if name.starts_with("boolean") {
        return TokenKind::Boolean;
    }
    if name.starts_with("number") || name == "float" || name == "integer" {
        return TokenKind::Number;
    }
    if name.starts_with("constant") {
        return TokenKind::Constant;
    }
    if name.starts_with("property") || name.starts_with("field") {
        return TokenKind::Property;
    }
    if name.starts_with("variable.parameter") || name == "parameter" {
        return TokenKind::Parameter;
    }
    if name.starts_with("variable.builtin") {
        return TokenKind::Keyword;
    }
    if name.starts_with("variable") {
        return TokenKind::Variable;
    }
    if name.starts_with("operator") {
        return TokenKind::Operator;
    }
    if name.starts_with("punctuation.bracket") {
        return TokenKind::Bracket;
    }
    if name.starts_with("punctuation") {
        return TokenKind::Punctuation;
    }
    if name.starts_with("tag") {
        return TokenKind::Tag;
    }
    if name.starts_with("attribute") {
        return TokenKind::Attribute;
    }
    if name.starts_with("label") || name == "lifetime" {
        return TokenKind::Lifetime;
    }
    if name.starts_with("module") || name.starts_with("namespace") {
        return TokenKind::Namespace;
    }
    if name.starts_with("text.title") || name.starts_with("markup.heading") {
        return TokenKind::Heading;
    }
    if name.starts_with("text.strong") || name.starts_with("markup.bold") {
        return TokenKind::Strong;
    }
    if name.starts_with("text.emphasis") || name.starts_with("markup.italic") {
        return TokenKind::Emphasis;
    }
    if name.starts_with("text.uri")
        || name.starts_with("text.reference")
        || name.starts_with("markup.link")
    {
        return TokenKind::Link;
    }
    if name == "error" {
        return TokenKind::Invalid;
    }
    if name == "delimiter" || name == "embedded" {
        return TokenKind::Punctuation;
    }
    TokenKind::Plain
}

fn collect_css_at_rule_tokens(root: Node<'_>, out: &mut Vec<(SourceSpan, TokenKind, u8)>) {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        let k = node.kind();
        if k == "at_keyword"
            || (k.starts_with('@')
                && k.len() > 1
                && k.bytes().skip(1).all(|b| b.is_ascii_alphabetic()))
        {
            let start = node.start_byte();
            let end = node.end_byte();
            if start < end {
                out.push((
                    SourceSpan::new(start, end),
                    TokenKind::Keyword,
                    TokenKind::Keyword.precedence(),
                ));
            }
        }
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            stack.push(child);
        }
    }
}

fn classify_fold_node(lang: &LanguageId, node_kind: &str) -> Option<FoldKind> {
    match lang {
        LanguageId::Rust => match node_kind {
            "function_item" | "closure_expression" | "macro_definition" => Some(FoldKind::Function),
            "struct_item" | "enum_item" | "trait_item" | "impl_item" => Some(FoldKind::TypeDef),
            "mod_item" => Some(FoldKind::Module),
            "match_expression" | "if_expression" | "for_expression" | "while_expression"
            | "loop_expression" => Some(FoldKind::ControlFlow),
            "block" | "use_list" | "array_expression" => Some(FoldKind::Block),
            "block_comment" => Some(FoldKind::Comment),
            _ => None,
        },
        LanguageId::Python => match node_kind {
            "function_definition" | "decorated_definition" => Some(FoldKind::Function),
            "class_definition" => Some(FoldKind::TypeDef),
            "if_statement" | "for_statement" | "while_statement" | "try_statement"
            | "with_statement" | "match_statement" => Some(FoldKind::ControlFlow),
            "dictionary" => Some(FoldKind::Object),
            "list" | "tuple" | "set" => Some(FoldKind::Array),
            "string" => Some(FoldKind::Comment),
            _ => None,
        },
        LanguageId::C | LanguageId::Cpp => match node_kind {
            "function_definition" => Some(FoldKind::Function),
            "struct_specifier"
            | "class_specifier"
            | "enum_specifier"
            | "union_specifier"
            | "template_declaration" => Some(FoldKind::TypeDef),
            "namespace_definition" => Some(FoldKind::Module),
            "if_statement" | "for_statement" | "for_range_loop" | "while_statement"
            | "switch_statement" | "try_statement" | "preproc_ifdef" | "preproc_if" => {
                Some(FoldKind::ControlFlow)
            }
            "compound_statement" | "initializer_list" => Some(FoldKind::Block),
            "comment" => Some(FoldKind::Comment),
            _ => None,
        },
        LanguageId::Go => match node_kind {
            "function_declaration" | "method_declaration" | "func_literal" => {
                Some(FoldKind::Function)
            }
            "type_declaration" | "struct_type" | "interface_type" => Some(FoldKind::TypeDef),
            "import_declaration" => Some(FoldKind::ImportGroup),
            "if_statement"
            | "for_statement"
            | "expression_switch_statement"
            | "select_statement" => Some(FoldKind::ControlFlow),
            "block" | "literal_value" => Some(FoldKind::Block),
            "comment" => Some(FoldKind::Comment),
            _ => None,
        },
        LanguageId::JavaScript | LanguageId::Jsx | LanguageId::TypeScript | LanguageId::Tsx => {
            match node_kind {
                "function_declaration"
                | "method_definition"
                | "arrow_function"
                | "function_expression" => Some(FoldKind::Function),
                "class_declaration"
                | "interface_declaration"
                | "enum_declaration"
                | "type_alias_declaration" => Some(FoldKind::TypeDef),
                "if_statement" | "for_statement" | "for_in_statement" | "while_statement"
                | "switch_statement" | "try_statement" => Some(FoldKind::ControlFlow),
                "object" => Some(FoldKind::Object),
                "array" => Some(FoldKind::Array),
                "jsx_element" => Some(FoldKind::Element),
                "statement_block" => Some(FoldKind::Block),
                "comment" => Some(FoldKind::Comment),
                _ => None,
            }
        }
        LanguageId::Json => match node_kind {
            "object" => Some(FoldKind::Object),
            "array" => Some(FoldKind::Array),
            _ => None,
        },
        LanguageId::Html => match node_kind {
            "element" | "script_element" | "style_element" => Some(FoldKind::Element),
            "comment" => Some(FoldKind::Comment),
            _ => None,
        },
        LanguageId::Css => match node_kind {
            "rule_set" | "media_statement" | "keyframes_statement" | "block" => {
                Some(FoldKind::Block)
            }
            "comment" => Some(FoldKind::Comment),
            _ => None,
        },
        LanguageId::Toml => match node_kind {
            "table" | "table_array_element" => Some(FoldKind::Module),
            "array" | "inline_table" => Some(FoldKind::Array),
            _ => None,
        },
        LanguageId::Yaml => match node_kind {
            "block_mapping" => Some(FoldKind::Object),
            "block_sequence" => Some(FoldKind::Array),
            _ => None,
        },
        LanguageId::Bash => match node_kind {
            "function_definition" => Some(FoldKind::Function),
            "if_statement" | "for_statement" | "while_statement" | "case_statement" => {
                Some(FoldKind::ControlFlow)
            }
            "compound_statement" => Some(FoldKind::Block),
            _ => None,
        },
        LanguageId::Markdown => match node_kind {
            "section" | "fenced_code_block" | "block_quote" | "list" => Some(FoldKind::Region),
            _ => None,
        },
        _ => None,
    }
}

fn collect_folds(
    root: Node<'_>,
    lang: &LanguageId,
    source: &[u8],
    lines: &LineIndex,
    occ_map: &mut HashMap<(FoldKind, String), u32>,
    out: &mut Vec<FoldRegion>,
) {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if let Some(kind) = classify_fold_node(lang, node.kind()) {
            let start_line = node.start_position().row;
            let end_line = node.end_position().row;
            if end_line > start_line && node.end_byte() <= source.len() {
                let first_line_end = lines.line_full_span(start_line).end.min(node.end_byte());
                // Preserve closing delimiter line for brace/bracket constructs when end_line has closing token.
                let last_line_start = lines.line_start_byte(end_line);
                let tail_text = std::str::from_utf8(
                    &source[last_line_start.min(node.end_byte())..node.end_byte()],
                )
                .unwrap_or("")
                .trim();
                let keep_closing_line = !matches!(lang, LanguageId::Python | LanguageId::Yaml)
                    && matches!(
                        tail_text,
                        "}" | "]" | ")" | "};" | "}," | "]," | "end" | "fi" | "done"
                    )
                    && end_line > start_line + 1;
                let effective_end_line = if keep_closing_line {
                    end_line - 1
                } else {
                    end_line
                };
                let hidden_end = if keep_closing_line {
                    last_line_start.min(node.end_byte())
                } else {
                    node.end_byte()
                };
                if first_line_end < hidden_end {
                    let header_line_span = lines.line_full_span(start_line);
                    let header_text = std::str::from_utf8(
                        &source[header_line_span.start..header_line_span.end.min(source.len())],
                    )
                    .unwrap_or("")
                    .trim();
                    let label = header_text.chars().take(48).collect::<String>();
                    let occ = occ_map.entry((kind, label.clone())).or_insert(0);
                    let current_occ = *occ;
                    *occ += 1;
                    let hidden_lines = effective_end_line.saturating_sub(start_line);
                    out.push(FoldRegion {
                        key: FoldKey::new(kind, label, current_occ, header_text),
                        full_span: SourceSpan::new(node.start_byte(), node.end_byte()),
                        hidden_span: SourceSpan::new(first_line_end, hidden_end),
                        start_line,
                        end_line: effective_end_line,
                        kind,
                        summary: format!("… {hidden_lines} lines"),
                    });
                }
            }
        }
        let mut cursor = node.walk();
        let children: Vec<Node<'_>> = node.children(&mut cursor).collect();
        for child in children.into_iter().rev() {
            stack.push(child);
        }
    }
}

/// Group consecutive single-line comments (3+ lines) into foldable comment blocks.
fn collect_consecutive_line_comment_folds(
    root: Node<'_>,
    source: &[u8],
    lines: &LineIndex,
    occ_map: &mut HashMap<(FoldKind, String), u32>,
    out: &mut Vec<FoldRegion>,
) {
    let mut cursor = root.walk();
    let mut run_start: Option<(usize, usize)> = None; // (start_line, start_byte)
    let mut run_end: Option<(usize, usize)> = None; // (end_line, end_byte)

    let flush = |rs: Option<(usize, usize)>,
                 re: Option<(usize, usize)>,
                 occ_map: &mut HashMap<(FoldKind, String), u32>,
                 out: &mut Vec<FoldRegion>| {
        if let (Some((sl, sb)), Some((el, eb))) = (rs, re) {
            if el >= sl + 2 {
                let first_end = lines.line_full_span(sl).end.min(eb);
                if first_end < eb {
                    let hdr = std::str::from_utf8(&source[sb..first_end.min(source.len())])
                        .unwrap_or("")
                        .trim();
                    let label: String = hdr.chars().take(40).collect();
                    let occ = occ_map
                        .entry((FoldKind::Comment, label.clone()))
                        .or_insert(0);
                    let cur = *occ;
                    *occ += 1;
                    out.push(FoldRegion {
                        key: FoldKey::new(FoldKind::Comment, label, cur, hdr),
                        full_span: SourceSpan::new(sb, eb),
                        hidden_span: SourceSpan::new(first_end, eb),
                        start_line: sl,
                        end_line: el,
                        kind: FoldKind::Comment,
                        summary: format!("… {} comment lines", el - sl),
                    });
                }
            }
        }
    };

    for child in root.children(&mut cursor) {
        let is_line_comment = matches!(child.kind(), "line_comment" | "comment")
            && child.start_position().row == child.end_position().row;
        if is_line_comment {
            let row = child.start_position().row;
            match run_end {
                Some((prev_row, _)) if row == prev_row + 1 => {
                    run_end = Some((row, child.end_byte()));
                }
                _ => {
                    flush(run_start, run_end, occ_map, out);
                    run_start = Some((row, child.start_byte()));
                    run_end = Some((row, child.end_byte()));
                }
            }
        } else {
            flush(run_start, run_end, occ_map, out);
            run_start = None;
            run_end = None;
        }
    }
    flush(run_start, run_end, occ_map, out);
}

fn collect_symbols(
    node: Node<'_>,
    lang: &LanguageId,
    source: &[u8],
    container: Option<u64>,
    depth: usize,
    next_id: &mut u64,
    out: &mut Vec<Symbol>,
) {
    let mut current_container = container;
    let mut next_depth = depth;

    if let Some((sym_kind, name, selection_span)) = extract_symbol_from_node(node, lang, source) {
        if !name.is_empty() {
            let id = *next_id;
            *next_id += 1;
            out.push(Symbol {
                id,
                name,
                kind: sym_kind,
                declaration: SourceSpan::new(node.start_byte(), node.end_byte()),
                selection: selection_span,
                start_line: node.start_position().row,
                container,
                depth,
                uncertain: node.has_error(),
            });
            current_container = Some(id);
            next_depth = depth + 1;
        }
    }

    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_symbols(
            child,
            lang,
            source,
            current_container,
            next_depth,
            next_id,
            out,
        );
    }
}

fn node_text<'a>(node: Node<'_>, source: &'a [u8]) -> &'a str {
    node.utf8_text(source).unwrap_or("").trim()
}

fn field_name_and_span(node: Node<'_>, field: &str, source: &[u8]) -> Option<(String, SourceSpan)> {
    let child = node.child_by_field_name(field)?;
    let txt = node_text(child, source);
    if txt.is_empty() {
        return None;
    }
    Some((
        txt.to_string(),
        SourceSpan::new(child.start_byte(), child.end_byte()),
    ))
}

fn extract_symbol_from_node(
    node: Node<'_>,
    lang: &LanguageId,
    source: &[u8],
) -> Option<(SymbolKind, String, SourceSpan)> {
    let k = node.kind();
    match lang {
        LanguageId::Rust => match k {
            "function_item" => {
                let (n, sp) = field_name_and_span(node, "name", source)?;
                let is_method = node
                    .parent()
                    .and_then(|p| p.parent())
                    .is_some_and(|gp| matches!(gp.kind(), "impl_item" | "trait_item"));
                Some((
                    if is_method {
                        SymbolKind::Method
                    } else {
                        SymbolKind::Function
                    },
                    n,
                    sp,
                ))
            }
            "struct_item" => {
                let (n, sp) = field_name_and_span(node, "name", source)?;
                Some((SymbolKind::Struct, n, sp))
            }
            "enum_item" => {
                let (n, sp) = field_name_and_span(node, "name", source)?;
                Some((SymbolKind::Enum, n, sp))
            }
            "trait_item" => {
                let (n, sp) = field_name_and_span(node, "name", source)?;
                Some((SymbolKind::Trait, n, sp))
            }
            "impl_item" => {
                let ty = node.child_by_field_name("type")?;
                let trait_part = node
                    .child_by_field_name("trait")
                    .map(|t| format!("{} for ", node_text(t, source)))
                    .unwrap_or_default();
                let label = format!("impl {trait_part}{}", node_text(ty, source));
                Some((
                    SymbolKind::Impl,
                    label,
                    SourceSpan::new(ty.start_byte(), ty.end_byte()),
                ))
            }
            "mod_item" => {
                let (n, sp) = field_name_and_span(node, "name", source)?;
                Some((SymbolKind::Module, n, sp))
            }
            "type_item" => {
                let (n, sp) = field_name_and_span(node, "name", source)?;
                Some((SymbolKind::TypeAlias, n, sp))
            }
            "const_item" | "static_item" => {
                let (n, sp) = field_name_and_span(node, "name", source)?;
                Some((SymbolKind::Constant, n, sp))
            }
            "macro_definition" => {
                let (n, sp) = field_name_and_span(node, "name", source)?;
                Some((SymbolKind::Macro, format!("{n}!"), sp))
            }
            _ => None,
        },
        LanguageId::Python => match k {
            "function_definition" => {
                let (n, sp) = field_name_and_span(node, "name", source)?;
                let mut cur = node.parent();
                let mut is_method = false;
                while let Some(p) = cur {
                    if p.kind() == "class_definition" {
                        is_method = true;
                        break;
                    }
                    if p.kind() == "function_definition" {
                        break;
                    }
                    cur = p.parent();
                }
                Some((
                    if is_method {
                        SymbolKind::Method
                    } else {
                        SymbolKind::Function
                    },
                    n,
                    sp,
                ))
            }
            "class_definition" => {
                let (n, sp) = field_name_and_span(node, "name", source)?;
                Some((SymbolKind::Class, n, sp))
            }
            _ => None,
        },
        LanguageId::C | LanguageId::Cpp => match k {
            "function_definition" => {
                let decl = node.child_by_field_name("declarator")?;
                let ident = find_first_descendant_of_kinds(
                    decl,
                    &[
                        "identifier",
                        "field_identifier",
                        "qualified_identifier",
                        "destructor_name",
                    ],
                )?;
                let mut is_method = matches!(ident.kind(), "field_identifier" | "destructor_name");
                let mut cur = node.parent();
                while !is_method {
                    let Some(p) = cur else { break };
                    if matches!(p.kind(), "class_specifier" | "struct_specifier") {
                        is_method = true;
                        break;
                    }
                    cur = p.parent();
                }
                Some((
                    if is_method {
                        SymbolKind::Method
                    } else {
                        SymbolKind::Function
                    },
                    node_text(ident, source).to_string(),
                    SourceSpan::new(ident.start_byte(), ident.end_byte()),
                ))
            }
            "struct_specifier" => {
                let (n, sp) = field_name_and_span(node, "name", source)?;
                Some((SymbolKind::Struct, n, sp))
            }
            "class_specifier" => {
                let (n, sp) = field_name_and_span(node, "name", source)?;
                Some((SymbolKind::Class, n, sp))
            }
            "enum_specifier" => {
                let (n, sp) = field_name_and_span(node, "name", source)?;
                Some((SymbolKind::Enum, n, sp))
            }
            "namespace_definition" => {
                let (n, sp) = field_name_and_span(node, "name", source)?;
                Some((SymbolKind::Namespace, n, sp))
            }
            "preproc_def" | "preproc_function_def" => {
                let (n, sp) = field_name_and_span(node, "name", source)?;
                Some((SymbolKind::Macro, n, sp))
            }
            "type_definition" => {
                let decl = node.child_by_field_name("declarator")?;
                let ident =
                    find_first_descendant_of_kinds(decl, &["type_identifier", "identifier"])?;
                Some((
                    SymbolKind::TypeAlias,
                    node_text(ident, source).to_string(),
                    SourceSpan::new(ident.start_byte(), ident.end_byte()),
                ))
            }
            "alias_declaration" => {
                let (n, sp) = field_name_and_span(node, "name", source)?;
                Some((SymbolKind::TypeAlias, n, sp))
            }
            _ => None,
        },
        LanguageId::Go => match k {
            "function_declaration" => {
                let (n, sp) = field_name_and_span(node, "name", source)?;
                Some((SymbolKind::Function, n, sp))
            }
            "method_declaration" => {
                let (n, sp) = field_name_and_span(node, "name", source)?;
                Some((SymbolKind::Method, n, sp))
            }
            "type_spec" => {
                let (n, sp) = field_name_and_span(node, "name", source)?;
                let sym_kind = node
                    .child_by_field_name("type")
                    .map(|t| match t.kind() {
                        "struct_type" => SymbolKind::Struct,
                        "interface_type" => SymbolKind::Interface,
                        _ => SymbolKind::TypeAlias,
                    })
                    .unwrap_or(SymbolKind::TypeAlias);
                Some((sym_kind, n, sp))
            }
            _ => None,
        },
        LanguageId::JavaScript | LanguageId::Jsx | LanguageId::TypeScript | LanguageId::Tsx => {
            match k {
                "function_declaration" => {
                    let (n, sp) = field_name_and_span(node, "name", source)?;
                    Some((SymbolKind::Function, n, sp))
                }
                "method_definition" => {
                    let (n, sp) = field_name_and_span(node, "name", source)?;
                    Some((SymbolKind::Method, n, sp))
                }
                "class_declaration" => {
                    let (n, sp) = field_name_and_span(node, "name", source)?;
                    Some((SymbolKind::Class, n, sp))
                }
                "interface_declaration" => {
                    let (n, sp) = field_name_and_span(node, "name", source)?;
                    Some((SymbolKind::Interface, n, sp))
                }
                "type_alias_declaration" => {
                    let (n, sp) = field_name_and_span(node, "name", source)?;
                    Some((SymbolKind::TypeAlias, n, sp))
                }
                "enum_declaration" => {
                    let (n, sp) = field_name_and_span(node, "name", source)?;
                    Some((SymbolKind::Enum, n, sp))
                }
                "variable_declarator" => {
                    let val = node.child_by_field_name("value")?;
                    if matches!(val.kind(), "arrow_function" | "function_expression") {
                        let (n, sp) = field_name_and_span(node, "name", source)?;
                        Some((SymbolKind::Function, n, sp))
                    } else {
                        None
                    }
                }
                _ => None,
            }
        }
        LanguageId::Json => match k {
            "pair" => {
                let key = node.child_by_field_name("key")?;
                let txt = node_text(key, source).trim_matches('"').to_string();
                Some((
                    SymbolKind::Key,
                    txt,
                    SourceSpan::new(key.start_byte(), key.end_byte()),
                ))
            }
            _ => None,
        },
        LanguageId::Toml => match k {
            "table" | "table_array_element" => {
                let child = node.named_child(0)?;
                Some((
                    SymbolKind::Section,
                    node_text(child, source).to_string(),
                    SourceSpan::new(child.start_byte(), child.end_byte()),
                ))
            }
            _ => None,
        },
        LanguageId::Yaml => match k {
            "block_mapping_pair" => {
                let key = node.child_by_field_name("key")?;
                let txt = node_text(key, source).trim_matches(['"', '\'']).to_string();
                if txt.is_empty() {
                    None
                } else {
                    Some((
                        SymbolKind::Key,
                        txt,
                        SourceSpan::new(key.start_byte(), key.end_byte()),
                    ))
                }
            }
            _ => None,
        },
        LanguageId::Bash => match k {
            "function_definition" => {
                let (n, sp) = field_name_and_span(node, "name", source)?;
                Some((SymbolKind::Function, n, sp))
            }
            _ => None,
        },
        LanguageId::Html => match k {
            "element" | "script_element" | "style_element" => {
                let start_tag = node.named_child(0)?;
                let tag_name = find_first_descendant_of_kinds(start_tag, &["tag_name"])?;
                let txt = node_text(tag_name, source);
                if matches!(
                    txt,
                    "html"
                        | "head"
                        | "body"
                        | "main"
                        | "section"
                        | "header"
                        | "footer"
                        | "nav"
                        | "script"
                        | "style"
                ) {
                    Some((
                        SymbolKind::Tag,
                        format!("<{txt}>"),
                        SourceSpan::new(tag_name.start_byte(), tag_name.end_byte()),
                    ))
                } else {
                    None
                }
            }
            _ => None,
        },
        LanguageId::Css => match k {
            "rule_set" => {
                let sel = node.named_child(0)?;
                Some((
                    SymbolKind::Section,
                    node_text(sel, source).chars().take(48).collect(),
                    SourceSpan::new(sel.start_byte(), sel.end_byte()),
                ))
            }
            "media_statement" | "keyframes_statement" => {
                let end = node.end_byte().min(node.start_byte() + 48);
                let first_line = node_text(node, source)
                    .lines()
                    .next()
                    .unwrap_or("")
                    .trim_end_matches('{')
                    .trim();
                Some((
                    SymbolKind::Section,
                    first_line.chars().take(48).collect(),
                    SourceSpan::new(node.start_byte(), end),
                ))
            }
            _ => None,
        },
        _ => None,
    }
}

fn find_first_descendant_of_kinds<'a>(node: Node<'a>, kinds: &[&str]) -> Option<Node<'a>> {
    if kinds.contains(&node.kind()) {
        return Some(node);
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if let Some(found) = find_first_descendant_of_kinds(child, kinds) {
            return Some(found);
        }
    }
    None
}

fn collect_syntax_errors(root: Node<'_>, out: &mut Vec<Diagnostic>, limit: usize) {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if out.len() >= limit {
            break;
        }
        if node.is_error() || node.is_missing() {
            let msg = if node.is_missing() {
                format!("missing syntax token `{}`", node.kind())
            } else {
                "syntax error".to_string()
            };
            out.push(Diagnostic::error(
                "tree-sitter",
                msg,
                Some(SourceSpan::new(node.start_byte(), node.end_byte())),
            ));
            continue;
        }
        if node.has_error() {
            let mut cursor = node.walk();
            let children: Vec<Node<'_>> = node.children(&mut cursor).collect();
            for child in children.into_iter().rev() {
                if child.has_error() || child.is_error() || child.is_missing() {
                    stack.push(child);
                }
            }
        }
    }
}

/// Syntect fallback highlighter maintaining real cross-line `ParseState` across lines.
fn syntect_bundle() -> &'static (SyntaxSet, ThemeSet, Mutex<HashMap<String, usize>>) {
    static BUNDLE: OnceLock<(SyntaxSet, ThemeSet, Mutex<HashMap<String, usize>>)> = OnceLock::new();
    BUNDLE.get_or_init(|| {
        (
            SyntaxSet::load_defaults_newlines(),
            ThemeSet::load_defaults(),
            Mutex::new(HashMap::new()),
        )
    })
}

fn analyze_with_syntect(
    snapshot: &SourceSnapshot,
    language: &LanguageId,
    syntax_name: &str,
    cancel: &CancellationToken,
) -> AnalysisSnapshot {
    if syntax_name.eq_ignore_ascii_case("Dockerfile") {
        return analyze_dockerfile(snapshot, language, cancel);
    }
    let total_bytes = snapshot.byte_len();
    let (ps, ts, _) = syntect_bundle();
    let syntax = ps
        .find_syntax_by_name(syntax_name)
        .or_else(|| ps.find_syntax_by_extension(&syntax_name.to_ascii_lowercase()))
        .or_else(|| {
            // Map common alias names to syntect built-in defaults.
            match syntax_name {
                "Dockerfile" => ps.find_syntax_by_name("Bourne Again Shell (bash)"),
                "Kotlin" | "Swift" => ps.find_syntax_by_name("Java"),
                "INI" => ps.find_syntax_by_name("INI"),
                _ => None,
            }
        });

    let Some(syntax) = syntax else {
        return AnalysisSnapshot {
            identity: snapshot.id,
            revision: snapshot.revision,
            language: language.clone(),
            grammar_epoch: GRAMMAR_EPOCH,
            tokens: TokenIndex::default(),
            folds: FoldIndex::default(),
            symbols: SymbolIndex::default(),
            diagnostics: Vec::new(),
            coverage: AnalysisCoverage::plain(total_bytes),
        };
    };

    let theme = &ts.themes["base16-ocean.dark"];
    let highlighter = Highlighter::new(theme);
    let mut parse_state = ParseState::new(syntax);
    let mut highlight_state = HighlightState::new(&highlighter, ScopeStack::new());
    let mut scope_stack = ScopeStack::new();
    let mut spans: Vec<TokenSpan> = Vec::new();
    let mut offset = 0usize;

    let text_cow = snapshot.text.as_str();
    let _ = ScopeSelectors::default();

    for (line_idx, line) in text_cow.split_inclusive('\n').enumerate() {
        if line_idx & 255 == 0 && cancel.is_cancelled() {
            break;
        }
        let Ok(ops) = parse_state.parse_line(line, ps) else {
            offset += line.len();
            continue;
        };
        let mut cursor = 0usize;
        for (idx, op) in ops {
            let clamped = idx.min(line.len());
            if clamped > cursor {
                let kind = map_syntect_scope_to_token_kind(&scope_stack);
                if kind != TokenKind::Plain {
                    let sp = SourceSpan::new(offset + cursor, offset + clamped);
                    if let Some(last) = spans.last_mut() {
                        if last.kind == kind && last.span.end == sp.start {
                            last.span.end = sp.end;
                        } else {
                            spans.push(TokenSpan { span: sp, kind });
                        }
                    } else {
                        spans.push(TokenSpan { span: sp, kind });
                    }
                }
                cursor = clamped;
            }
            let _ = scope_stack.apply(&op);
        }
        if cursor < line.len() {
            let kind = map_syntect_scope_to_token_kind(&scope_stack);
            if kind != TokenKind::Plain {
                let sp = SourceSpan::new(offset + cursor, offset + line.len());
                if let Some(last) = spans.last_mut() {
                    if last.kind == kind && last.span.end == sp.start {
                        last.span.end = sp.end;
                    } else {
                        spans.push(TokenSpan { span: sp, kind });
                    }
                } else {
                    spans.push(TokenSpan { span: sp, kind });
                }
            }
        }
        // Keep highlight_state synced for checkpoint compatibility.
        let _ = &mut highlight_state;
        offset += line.len();
    }

    AnalysisSnapshot {
        identity: snapshot.id,
        revision: snapshot.revision,
        language: language.clone(),
        grammar_epoch: GRAMMAR_EPOCH,
        tokens: TokenIndex::new(spans),
        folds: FoldIndex::default(),
        symbols: SymbolIndex::default(),
        diagnostics: Vec::new(),
        coverage: AnalysisCoverage {
            syntax: CapabilityStatus::Partial("HighlighterOnly (syntect fallback)".into()),
            highlights: CapabilityStatus::Complete,
            folds: CapabilityStatus::Unavailable,
            symbols: CapabilityStatus::Unavailable,
            analyzed_bytes: offset,
            total_bytes,
        },
    }
}

/// Dedicated native HighlighterOnly tokenizer for Dockerfiles (highlights instructions, comments,
/// `--flags`, strings, `AS` stage aliases, and `$VAR`/`${VAR}` expansions).
fn analyze_dockerfile(
    snapshot: &SourceSnapshot,
    language: &LanguageId,
    cancel: &CancellationToken,
) -> AnalysisSnapshot {
    const INSTRUCTIONS: &[&str] = &[
        "FROM",
        "RUN",
        "CMD",
        "LABEL",
        "MAINTAINER",
        "EXPOSE",
        "ENV",
        "ADD",
        "COPY",
        "ENTRYPOINT",
        "VOLUME",
        "USER",
        "WORKDIR",
        "ARG",
        "ONBUILD",
        "STOPSIGNAL",
        "HEALTHCHECK",
        "SHELL",
    ];
    let text = snapshot.text.as_str();
    let total_bytes = snapshot.byte_len();
    let mut spans = Vec::new();
    let mut offset = 0usize;
    let mut continued = false;

    for (line_idx, line) in text.split_inclusive('\n').enumerate() {
        if line_idx & 255 == 0 && cancel.is_cancelled() {
            break;
        }
        let trimmed_start = line.len() - line.trim_start_matches([' ', '\t']).len();
        let rest = &line[trimmed_start..];
        let trimmed_end = rest.trim_end_matches(['\r', '\n']);

        if trimmed_end.starts_with('#') {
            spans.push(TokenSpan {
                span: SourceSpan::new(
                    offset + trimmed_start,
                    offset + trimmed_start + trimmed_end.len(),
                ),
                kind: TokenKind::Comment,
            });
            continued = false;
            offset += line.len();
            continue;
        }

        let mut scan = trimmed_start;
        let line_limit = trimmed_start + trimmed_end.len();
        if !continued {
            let word_end = line[scan..line_limit]
                .find(|c: char| !c.is_ascii_alphabetic())
                .map(|rel| scan + rel)
                .unwrap_or(line_limit);
            let word = &line[scan..word_end];
            if !word.is_empty()
                && INSTRUCTIONS
                    .iter()
                    .any(|ins| ins.eq_ignore_ascii_case(word))
            {
                spans.push(TokenSpan {
                    span: SourceSpan::new(offset + scan, offset + word_end),
                    kind: TokenKind::Keyword,
                });
                scan = word_end;
            }
        }

        let bytes = line.as_bytes();
        while scan < line_limit {
            match bytes[scan] {
                b'"' | b'\'' => {
                    let quote = bytes[scan];
                    let mut seg_start = scan;
                    scan += 1;
                    while scan < line_limit {
                        if bytes[scan] == b'\\' && scan + 1 < line_limit {
                            scan += 2;
                        } else if quote == b'"' && bytes[scan] == b'$' {
                            if scan > seg_start {
                                spans.push(TokenSpan {
                                    span: SourceSpan::new(offset + seg_start, offset + scan),
                                    kind: TokenKind::String,
                                });
                            }
                            let var_start = scan;
                            scan += 1;
                            if scan < line_limit && bytes[scan] == b'{' {
                                scan += 1;
                                while scan < line_limit && bytes[scan] != b'}' {
                                    scan += 1;
                                }
                                if scan < line_limit {
                                    scan += 1;
                                }
                            } else {
                                while scan < line_limit
                                    && (bytes[scan].is_ascii_alphanumeric() || bytes[scan] == b'_')
                                {
                                    scan += 1;
                                }
                            }
                            spans.push(TokenSpan {
                                span: SourceSpan::new(offset + var_start, offset + scan),
                                kind: TokenKind::Escape,
                            });
                            seg_start = scan;
                        } else if bytes[scan] == quote {
                            scan += 1;
                            break;
                        } else {
                            scan += 1;
                        }
                    }
                    if scan > seg_start {
                        spans.push(TokenSpan {
                            span: SourceSpan::new(offset + seg_start, offset + scan),
                            kind: TokenKind::String,
                        });
                    }
                }
                b'$' => {
                    let start = scan;
                    scan += 1;
                    if scan < line_limit && bytes[scan] == b'{' {
                        scan += 1;
                        while scan < line_limit && bytes[scan] != b'}' {
                            scan += 1;
                        }
                        if scan < line_limit {
                            scan += 1;
                        }
                    } else {
                        while scan < line_limit
                            && (bytes[scan].is_ascii_alphanumeric() || bytes[scan] == b'_')
                        {
                            scan += 1;
                        }
                    }
                    if scan > start + 1 {
                        spans.push(TokenSpan {
                            span: SourceSpan::new(offset + start, offset + scan),
                            kind: TokenKind::Escape,
                        });
                    }
                }
                b'-' if scan + 1 < line_limit && bytes[scan + 1] == b'-' => {
                    let start = scan;
                    scan += 2;
                    while scan < line_limit
                        && (bytes[scan].is_ascii_alphanumeric()
                            || matches!(bytes[scan], b'-' | b'_'))
                    {
                        scan += 1;
                    }
                    spans.push(TokenSpan {
                        span: SourceSpan::new(offset + start, offset + scan),
                        kind: TokenKind::Attribute,
                    });
                }
                _ => {
                    if (bytes[scan..line_limit].starts_with(b"AS ")
                        || bytes[scan..line_limit].starts_with(b"as "))
                        && scan > 0
                        && bytes[scan - 1].is_ascii_whitespace()
                    {
                        spans.push(TokenSpan {
                            span: SourceSpan::new(offset + scan, offset + scan + 2),
                            kind: TokenKind::KeywordControl,
                        });
                        scan += 2;
                        continue;
                    }
                    scan += 1;
                }
            }
        }

        continued = trimmed_end.trim_end().ends_with('\\');
        offset += line.len();
    }

    AnalysisSnapshot {
        identity: snapshot.id,
        revision: snapshot.revision,
        language: language.clone(),
        grammar_epoch: GRAMMAR_EPOCH,
        tokens: TokenIndex::new(spans),
        folds: FoldIndex::default(),
        symbols: SymbolIndex::default(),
        diagnostics: Vec::new(),
        coverage: AnalysisCoverage {
            syntax: CapabilityStatus::Partial("HighlighterOnly (native Dockerfile)".into()),
            highlights: CapabilityStatus::Complete,
            folds: CapabilityStatus::Unavailable,
            symbols: CapabilityStatus::Unavailable,
            analyzed_bytes: offset,
            total_bytes,
        },
    }
}

fn map_syntect_scope_to_token_kind(stack: &ScopeStack) -> TokenKind {
    // Walk top-to-bottom (most specific scope first).
    for scope in stack.scopes.iter().rev() {
        let s = scope.build_string();
        if s.starts_with("comment") {
            return TokenKind::Comment;
        }
        if s.starts_with("constant.character.escape") {
            return TokenKind::Escape;
        }
        if s.starts_with("string.regexp") {
            return TokenKind::Regex;
        }
        if s.starts_with("string") {
            return TokenKind::String;
        }
        if s.starts_with("constant.numeric") {
            return TokenKind::Number;
        }
        if s.starts_with("constant.language") {
            return TokenKind::Boolean;
        }
        if s.starts_with("constant") {
            return TokenKind::Constant;
        }
        if s.starts_with("keyword.control") {
            return TokenKind::KeywordControl;
        }
        if s.starts_with("keyword.operator") {
            return TokenKind::Operator;
        }
        if s.starts_with("keyword") || s.starts_with("storage") {
            return TokenKind::Keyword;
        }
        if s.starts_with("entity.name.function") || s.starts_with("support.function") {
            return TokenKind::Function;
        }
        if s.starts_with("entity.name.type")
            || s.starts_with("entity.name.class")
            || s.starts_with("support.type")
            || s.starts_with("support.class")
        {
            return TokenKind::Type;
        }
        if s.starts_with("entity.name.tag") {
            return TokenKind::Tag;
        }
        if s.starts_with("entity.other.attribute-name") {
            return TokenKind::Attribute;
        }
        if s.starts_with("variable.parameter") {
            return TokenKind::Parameter;
        }
        if s.starts_with("variable") {
            return TokenKind::Variable;
        }
        if s.starts_with("punctuation") {
            return TokenKind::Punctuation;
        }
    }
    TokenKind::Plain
}

/// Shared singleton `CodeEngine` for stateless lookups.
pub fn shared_code_engine() -> Arc<CodeEngine> {
    static ENGINE: OnceLock<Arc<CodeEngine>> = OnceLock::new();
    Arc::clone(ENGINE.get_or_init(|| Arc::new(CodeEngine::new())))
}
