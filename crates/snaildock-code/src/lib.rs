//! Headless code engine for SnailDock: language registry, Tree-sitter + syntect highlighting,
//! AST folding & outline, strict RFC 8259 JSON parser & lossless formatter, and LSP 3.17 client.

pub mod cache;
pub mod json;
pub mod language;
pub mod model;
pub mod semantic;
pub mod syntax;

/// Structured-data module namespace (Doc 06 §2.2: keeps clear boundary for future YAML/CSV/XML).
pub mod structured_data {
    pub use crate::json;
}

pub use cache::{AnalysisCache, AnalysisCacheKey};
pub use json::{
    decode_json_string, escape_json_pointer_token, format_json_strict, parse_strict_json,
    tokenize_strict_json, FormatProposal, IndentStyle, JsonDocument, JsonFormatError, JsonKind,
    JsonMember, JsonNode, JsonNodeId, JsonParseError, JsonPointerInfo, JsonScalarKind, JsonToken,
    JsonTokenKind, PrettySourceMapping, PrettyTokenPair,
};
pub use language::{LanguageCapabilities, LanguageId, LanguagePack, LanguageRegistry};
pub use model::{
    find_matching_bracket, AnalysisCoverage, AnalysisSnapshot, CapabilityStatus, FoldIndex,
    FoldKey, FoldKind, FoldRegion, Symbol, SymbolIndex, SymbolKind, TokenIndex, TokenKind,
    TokenSpan,
};
pub use semantic::{
    find_syntax_candidates, identifier_at_byte, lsp_uri_to_path, path_to_lsp_uri, read_lsp_message,
    resolve_target_span, write_lsp_message, LspClient, LspError, NavigationConfidence,
    NavigationTarget, SemanticStatus, ServerKey, MAX_LSP_FRAME_BYTES, MAX_LSP_HEADER_LINE_BYTES,
    MAX_LSP_SYNC_BYTES,
};
pub use syntax::{
    build_input_edit, shared_code_engine, AnalysisRequest, CodeEngine, IncrementalParseState,
    GRAMMAR_EPOCH,
};

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use snaildock_document::{
        CacheBudgetTracker, CancellationToken, DocumentId, DocumentScope, EditTransaction,
        NewlineStyle, ResourceBudget, Revision, SourceSnapshot, SourceSpan, TrustScope,
    };

    use super::*;

    fn scope() -> DocumentScope {
        DocumentScope::workspace(
            "demo",
            "/tmp/demo".into(),
            Some("main".into()),
            TrustScope::Trusted,
        )
    }

    fn snap(text: &str) -> SourceSnapshot {
        SourceSnapshot::from_utf8(DocumentId::next(), scope(), Revision::INITIAL, text)
    }

    #[test]
    fn language_registry_priority_ambiguity_and_fence_aliases() {
        let reg = LanguageRegistry::builtin();
        assert_eq!(
            reg.detect(None, Some(Path::new("Cargo.lock")), None),
            LanguageId::Toml
        );
        assert_eq!(
            reg.detect(None, Some(Path::new("Dockerfile")), None),
            LanguageId::SyntectFallback("Dockerfile".into())
        );
        assert_eq!(
            reg.detect(None, Some(Path::new("Makefile")), None),
            LanguageId::SyntectFallback("Makefile".into())
        );
        // `.h` defaults to C, upgrades to C++ with reliable C++ header hints, and supports manual override.
        assert_eq!(
            reg.detect(
                None,
                Some(Path::new("foo.h")),
                Some("int add(int a, int b);")
            ),
            LanguageId::C
        );
        assert_eq!(
            reg.detect(
                None,
                Some(Path::new("foo.h")),
                Some("namespace core { template<class T> class Box {}; }")
            ),
            LanguageId::Cpp
        );
        assert_eq!(
            reg.detect(
                Some(&LanguageId::Cpp),
                Some(Path::new("foo.h")),
                Some("int x;")
            ),
            LanguageId::Cpp
        );
        // `.m` must not be blind-guessed.
        assert_eq!(
            reg.detect(None, Some(Path::new("file.m")), None),
            LanguageId::PlainText
        );
        // Fence info string takes first token only and ignores attributes.
        assert_eq!(reg.detect_fence("rust,no_run title=demo"), LanguageId::Rust);
        assert_eq!(reg.detect_fence("tsx"), LanguageId::Tsx);
        assert_eq!(reg.detect_fence("unknown-xyz"), LanguageId::PlainText);
    }

    #[test]
    fn tree_sitter_core_p0_languages_highlights_folds_symbols_and_error_recovery() {
        let engine = CodeEngine::new();
        let budget = ResourceBudget::default();
        let cancel = CancellationToken::new();

        // 1. Rust: raw strings, lifetimes, macros, trait, impl, nested blocks
        let rust_src = r##"
pub trait Worker<'a> {
    fn run(&'a self) -> &'a str;
}

pub struct Runner {
    name: String,
}

impl<'a> Worker<'a> for Runner {
    fn run(&'a self) -> &'a str {
        let raw = r#"hello\nworld"#;
        println!("{}", raw);
        &self.name
    }
}
"##;
        let rs_analysis = engine.analyze(&snap(rust_src), LanguageId::Rust, budget, &cancel);
        assert_eq!(rs_analysis.coverage.syntax, CapabilityStatus::Complete);
        assert!(!rs_analysis.tokens.is_empty());
        assert!(rs_analysis.folds.regions().len() >= 3);
        let sym_names: Vec<&str> = rs_analysis
            .symbols
            .symbols()
            .iter()
            .map(|s| s.name.as_str())
            .collect();
        assert!(sym_names.contains(&"Worker"));
        assert!(sym_names.contains(&"Runner"));
        assert!(sym_names.contains(&"run"));

        // Verify broken/incomplete Rust recovers without panicking and reports diagnostic.
        let broken_rs = "pub fn incomplete(x: i32 {\n    let y = 1;\n";
        let broken_analysis = engine.analyze(&snap(broken_rs), LanguageId::Rust, budget, &cancel);
        assert!(!broken_analysis.diagnostics.is_empty());
        assert!(!broken_analysis.tokens.is_empty());

        // 2. Python: indentation suites, decorators, triple-quoted strings
        let py_src = r#"
class Service:
    """Multiline
    docstring
    """
    def handle(self, x):
        if x > 0:
            return x * 2
        return 0
"#;
        let py_analysis = engine.analyze(&snap(py_src), LanguageId::Python, budget, &cancel);
        assert_eq!(py_analysis.coverage.syntax, CapabilityStatus::Complete);
        assert!(py_analysis.folds.regions().len() >= 2);
        assert!(py_analysis
            .symbols
            .symbols()
            .iter()
            .any(|s| s.name == "Service"));
        assert!(py_analysis
            .symbols
            .symbols()
            .iter()
            .any(|s| s.name == "handle"));

        // 3. C++: namespace, template, class, method
        let cpp_src = r#"
namespace app {
template <typename T>
class Box {
public:
    T get() const {
        return value_;
    }
private:
    T value_;
};
}
"#;
        let cpp_analysis = engine.analyze(&snap(cpp_src), LanguageId::Cpp, budget, &cancel);
        assert!(!cpp_analysis.tokens.is_empty());
        assert!(cpp_analysis.folds.regions().len() >= 2);
        assert!(cpp_analysis
            .symbols
            .symbols()
            .iter()
            .any(|s| s.name == "app"));
        assert!(cpp_analysis
            .symbols
            .symbols()
            .iter()
            .any(|s| s.name == "Box"));

        // 4. Go
        let go_src = r#"
package main

type Server struct {
    Port int
}

func (s *Server) Start() error {
    return nil
}
"#;
        let go_analysis = engine.analyze(&snap(go_src), LanguageId::Go, budget, &cancel);
        assert_eq!(go_analysis.coverage.syntax, CapabilityStatus::Complete);
        assert!(go_analysis
            .symbols
            .symbols()
            .iter()
            .any(|s| s.name == "Server"));
        assert!(go_analysis
            .symbols
            .symbols()
            .iter()
            .any(|s| s.name == "Start"));

        // 5. TypeScript / TSX
        let tsx_src = r#"
interface Props {
    title: string;
}

export function Card({ title }: Props) {
    return <div className="card">{title}</div>;
}
"#;
        let tsx_analysis = engine.analyze(&snap(tsx_src), LanguageId::Tsx, budget, &cancel);
        assert_eq!(tsx_analysis.coverage.syntax, CapabilityStatus::Complete);
        assert!(tsx_analysis
            .symbols
            .symbols()
            .iter()
            .any(|s| s.name == "Props"));
        assert!(tsx_analysis
            .symbols
            .symbols()
            .iter()
            .any(|s| s.name == "Card"));

        // 6. HTML with `<script>` and `<style>` injections
        let html_src = r#"
<html>
<head>
<style>
body { color: red; }
</style>
</head>
<body>
<script>
function greet(name) {
    return `hi ${name}`;
}
</script>
</body>
</html>
"#;
        let html_analysis = engine.analyze(&snap(html_src), LanguageId::Html, budget, &cancel);
        assert!(html_analysis
            .tokens
            .spans()
            .iter()
            .any(|t| t.kind == TokenKind::Keyword));
        assert!(html_analysis
            .tokens
            .spans()
            .iter()
            .any(|t| t.kind == TokenKind::Tag));

        // 7. TOML / YAML / Bash / Syntect SQL fallback
        let toml_a = engine.analyze(
            &snap("[package]\nname = \"demo\"\n"),
            LanguageId::Toml,
            budget,
            &cancel,
        );
        assert!(!toml_a.tokens.is_empty());
        let yaml_a = engine.analyze(
            &snap("root:\n  child: 42\n"),
            LanguageId::Yaml,
            budget,
            &cancel,
        );
        assert!(!yaml_a.tokens.is_empty());
        let bash_a = engine.analyze(
            &snap("run() {\n  echo hi\n}\n"),
            LanguageId::Bash,
            budget,
            &cancel,
        );
        assert!(bash_a.symbols.symbols().iter().any(|s| s.name == "run"));
        let sql_a = engine.analyze(
            &snap("SELECT id, name FROM users WHERE active = 1;\n"),
            LanguageId::SyntectFallback("SQL".into()),
            budget,
            &cancel,
        );
        assert_eq!(sql_a.coverage.highlights, CapabilityStatus::Complete);
        assert_eq!(sql_a.coverage.folds, CapabilityStatus::Unavailable);
        assert!(!sql_a.tokens.is_empty());
    }

    #[test]
    fn spike01_incremental_tree_sitter_matches_full_parse() {
        let engine = CodeEngine::new();
        let budget = ResourceBudget::default();
        let cancel = CancellationToken::new();

        let doc_id = DocumentId::next();
        let s1 = SourceSnapshot::from_utf8(
            doc_id,
            scope(),
            Revision(1),
            "fn alpha() {\n    let x = 1;\n}\n",
        );
        let (_, state1) =
            engine.analyze_with_state(&s1, LanguageId::Rust, budget, None, &[], &cancel);

        // Apply edit: rename `alpha` -> `beta_long` and add a new function.
        let mut sess = snaildock_document::DocumentSession::new(
            snaildock_document::DocumentSource::InMemory {
                id: snaildock_document::SnippetId::next(),
                label: "inc.rs".into(),
            },
            s1.clone(),
            None,
            snaildock_document::Capabilities::editable(false),
        );
        let edit_range = SourceSpan::new(3, 8);
        let _ = sess
            .apply_transaction(EditTransaction::single(
                Revision(1),
                edit_range,
                "beta_long",
            ))
            .unwrap();
        let s2 = Arc::clone(&sess.current);
        let input_edit = build_input_edit(&s1.lines, &s2.lines, edit_range, 3 + "beta_long".len());

        let (inc_res, _) = engine.analyze_with_state(
            &s2,
            LanguageId::Rust,
            budget,
            state1,
            &[input_edit],
            &cancel,
        );
        let full_res = engine.analyze(&s2, LanguageId::Rust, budget, &cancel);

        assert_eq!(inc_res.tokens, full_res.tokens);
        assert_eq!(inc_res.folds, full_res.folds);
        assert_eq!(inc_res.symbols, full_res.symbols);
        assert_eq!(inc_res.diagnostics, full_res.diagnostics);
    }

    #[test]
    fn spike06_strict_json_preserves_duplicate_keys_bigint_neg_zero_escapes_and_pointers() {
        let budget = ResourceBudget::default();
        let cancel = CancellationToken::new();

        // Exact Doc 05 §7.2 + Doc 06 §5.3 golden fixtures!
        let sample_05 = r#"{"id":9007199254740993123456789,"z":1e+09,"neg":-0,"name":"\u4e2d\u6587","a":1,"a":2,"v":[true,null,"x y"]}"#;
        let sample_06 = r#"{"name":"Alice","name":"Bob","n":123456789012345678901234567890,"v":1.0000,"e":1e+09,"z":-0,"text":"\u4e2d\u6587"}"#;

        for src in [sample_05, sample_06] {
            let (doc, proposal) = format_json_strict(
                src,
                Revision::INITIAL,
                IndentStyle::Spaces(2),
                NewlineStyle::Lf,
                true,
                &budget,
                &cancel,
            )
            .unwrap();
            assert!(proposal.token_verified);
            assert!(proposal.can_apply_to_draft);
            assert!(!proposal.is_noop);
            // Duplicate keys warning must be recorded and BOTH keys must survive!
            assert!(proposal
                .warnings
                .iter()
                .any(|w| w.code.as_deref() == Some("duplicate_key")));
            assert!(proposal.formatted_text.contains(r#""\u4e2d\u6587""#));
            assert!(proposal.formatted_text.contains("-0"));
            assert!(proposal.formatted_text.contains("1e+09"));

            // Idempotency: formatting the formatted output is a no-op!
            let (_, second) = format_json_strict(
                &proposal.formatted_text,
                Revision(2),
                IndentStyle::Spaces(2),
                NewlineStyle::Lf,
                true,
                &budget,
                &cancel,
            )
            .unwrap();
            assert!(second.is_noop);
            assert_eq!(second.formatted_text, proposal.formatted_text);

            // Bidirectional Pretty <-> Raw mapping checks out for every single token!
            for pair in proposal.mapping.pairs() {
                assert_eq!(
                    proposal.mapping.pretty_to_raw(pair.pretty.start),
                    Some(pair.raw)
                );
                assert_eq!(
                    proposal.mapping.raw_to_pretty(pair.raw.start),
                    Some(pair.pretty)
                );
            }

            // Duplicate key JSON Pointer ambiguity detection
            if let JsonKind::Object(ref members) = doc.node(doc.root).kind {
                let dup_count = members.iter().filter(|m| m.is_duplicate).count();
                assert_eq!(dup_count, 2);
                let second_dup = members.iter().find(|m| m.occurrence == 1).unwrap();
                let ptr = doc.pointer_for_node(second_dup.value, src);
                assert!(ptr.ambiguous_duplicate);
                assert!(ptr.internal_locator.contains("#1"));
            } else {
                panic!("expected root object");
            }
        }

        // Strict rejections: trailing comma, comments, trailing garbage, leading zero.
        for invalid in [
            r#"{"a": 1,}"#,
            r#"/* comment */ {"a": 1}"#,
            r#"{"a": 1} trailing"#,
            r#"{"a": 01}"#,
            r#"[1, 2,]"#,
        ] {
            assert!(
                parse_strict_json(invalid, &budget, &cancel).is_err(),
                "should reject: {invalid}"
            );
        }

        // Capacity split (Doc 06 §5.3): preview allowed when <= preview limit, apply disabled when > apply limit.
        let mut tight = ResourceBudget::default();
        tight.json_preview_max_output_bytes = 4096;
        tight.json_apply_max_output_bytes = 32;
        let (_, prop) = format_json_strict(
            sample_06,
            Revision::INITIAL,
            IndentStyle::Spaces(2),
            NewlineStyle::Lf,
            true,
            &tight,
            &cancel,
        )
        .unwrap();
        assert!(!prop.can_apply_to_draft);
        assert!(prop.apply_disabled_reason.is_some());
    }

    #[test]
    fn spike07_lsp_mock_protocol_position_encoding_and_refusal_of_apply_edit() {
        use std::io::Cursor;

        // Build scripted mock LSP server stdout containing:
        // 1. initialize response (with UTF-16 encoding & definitionProvider)
        // 2. malicious server->client workspace/applyEdit request before definition response
        // 3. stale out-of-order response id 999
        // 4. actual definition response for id 2
        let mut server_out = Vec::new();
        let target_uri = path_to_lsp_uri(Path::new("/tmp/project/src/lib.rs")).unwrap();
        write_lsp_message(
            &mut server_out,
            &serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": {
                    "capabilities": {
                        "positionEncoding": "utf-16",
                        "textDocumentSync": 1,
                        "definitionProvider": true
                    },
                    "serverInfo": { "name": "mock-lsp" }
                }
            }),
        )
        .unwrap();
        write_lsp_message(
            &mut server_out,
            &serde_json::json!({
                "jsonrpc": "2.0",
                "id": 77,
                "method": "workspace/applyEdit",
                "params": {}
            }),
        )
        .unwrap();
        write_lsp_message(
            &mut server_out,
            &serde_json::json!({
                "jsonrpc": "2.0",
                "id": 999,
                "result": null
            }),
        )
        .unwrap();
        write_lsp_message(
            &mut server_out,
            &serde_json::json!({
                "jsonrpc": "2.0",
                "id": 2,
                "result": [{
                    "uri": target_uri.as_str(),
                    "range": {
                        "start": { "line": 4, "character": 7 },
                        "end": { "line": 4, "character": 12 }
                    }
                }]
            }),
        )
        .unwrap();

        let mut client_out = Vec::new();
        let mut client = LspClient::new(Cursor::new(server_out), &mut client_out);
        let init = client.initialize(Path::new("/tmp/project")).unwrap();
        assert_eq!(init.server_info.unwrap().name, "mock-lsp");
        assert!(client.supports_definition);

        let src_snap = snap("fn main() {\n    hello();\n}\n");
        let defs = client
            .goto_definition(
                &src_snap,
                Path::new("/tmp/project/src/main.rs"),
                &LanguageId::Rust,
                17,
            )
            .unwrap();
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0].path, Path::new("/tmp/project/src/lib.rs"));
        assert_eq!(defs[0].line, 4);
        assert_eq!(defs[0].col, 7);
        assert_eq!(defs[0].confidence, NavigationConfidence::SemanticLsp);
        assert!(client
            .refused_server_requests()
            .contains("workspace/applyEdit"));

        // Verify cache respects unified budget tracker
        let tracker = Arc::new(CacheBudgetTracker::new(ResourceBudget::default()));
        let cache = AnalysisCache::new(Arc::clone(&tracker), 16);
        let engine = CodeEngine::new();
        let a = Arc::new(engine.analyze(
            &src_snap,
            LanguageId::Rust,
            ResourceBudget::default(),
            &CancellationToken::new(),
        ));
        let key = AnalysisCacheKey {
            doc_id: src_snap.id,
            revision: src_snap.revision,
            language: LanguageId::Rust,
            grammar_epoch: GRAMMAR_EPOCH,
        };
        cache.insert(key.clone(), Arc::clone(&a));
        assert!(cache.get(&key).is_some());
        assert!(tracker.total_bytes() > 0);
        cache.invalidate_document(src_snap.id);
        assert_eq!(tracker.total_bytes(), 0);
    }

    #[test]
    fn p0_complete_language_matrix_brackets_json_edges_and_lsp_hardening() {
        let engine = CodeEngine::new();
        let budget = ResourceBudget::default();
        let cancel = CancellationToken::new();
        let reg = LanguageRegistry::builtin();

        // 1. Rust specific token kinds (raw string, lifetime, macro) + error diagnostics.
        let rust_src = "macro_rules! say { ($x:expr) => { $x }; }\nfn hold<'a>(s: &'a str) -> &'a str { let _r = r#\"raw\"#; say!(s) }\n";
        let rs_a = engine.analyze(&snap(rust_src), LanguageId::Rust, budget, &cancel);
        assert!(rs_a
            .tokens
            .spans()
            .iter()
            .any(|t| t.kind == TokenKind::String));
        assert!(rs_a
            .tokens
            .spans()
            .iter()
            .any(|t| matches!(t.kind, TokenKind::Lifetime | TokenKind::Macro)));
        let broken_rs = engine.analyze(&snap("fn broken( {\n"), LanguageId::Rust, budget, &cancel);
        assert!(!broken_rs.diagnostics.is_empty());

        // 2. Python decorated method inside class + async.
        let py_src = "class Api:\n    @staticmethod\n    async def fetch(x):\n        return x\n";
        let py_a = engine.analyze(&snap(py_src), LanguageId::Python, budget, &cancel);
        assert!(!py_a.tokens.spans().is_empty());
        assert!(py_a
            .symbols
            .symbols()
            .iter()
            .any(|s| s.name == "fetch" && s.kind == SymbolKind::Method));

        // 3. C & C++ (macro, typedef, class method, namespace, using alias).
        let c_src = "#define MAX_N 16\ntypedef struct Node { int v; } Node;\nint add(int a, int b) {\n    return a + b;\n}\n";
        let c_a = engine.analyze(&snap(c_src), LanguageId::C, budget, &cancel);
        assert!(!c_a.tokens.spans().is_empty());
        assert!(!c_a.folds.regions().is_empty());
        assert!(c_a
            .symbols
            .symbols()
            .iter()
            .any(|s| s.name == "MAX_N" && s.kind == SymbolKind::Macro));
        assert!(c_a.symbols.symbols().iter().any(|s| s.name == "add"));

        let cpp_src = "namespace app {\nusing Id = int;\nclass Box {\npublic:\n    int get() const {\n        return 1;\n    }\n};\n}\n";
        let cpp_a = engine.analyze(&snap(cpp_src), LanguageId::Cpp, budget, &cancel);
        assert!(cpp_a
            .symbols
            .symbols()
            .iter()
            .any(|s| s.name == "Id" && s.kind == SymbolKind::TypeAlias));
        assert!(cpp_a
            .symbols
            .symbols()
            .iter()
            .any(|s| s.name == "get" && s.kind == SymbolKind::Method));

        // 4. Go raw string literal, struct, method, folds.
        let go_src = "package main\ntype Srv struct {\n    Addr string\n}\nfunc (s *Srv) Run() string {\n    return `raw\\nliteral`\n}\n";
        let go_a = engine.analyze(&snap(go_src), LanguageId::Go, budget, &cancel);
        assert!(!go_a.tokens.spans().is_empty());
        assert!(!go_a.folds.regions().is_empty());
        assert!(go_a
            .symbols
            .symbols()
            .iter()
            .any(|s| s.name == "Run" && s.kind == SymbolKind::Method));

        // 5. JS, JSX (`javascriptreact`), TS, TSX.
        assert_eq!(
            reg.detect(None, Some(Path::new("App.jsx")), None),
            LanguageId::Jsx
        );
        assert_eq!(LanguageId::Jsx.lsp_language_id(), "javascriptreact");
        let js_a = engine.analyze(
            &snap("export function greet(n) {\n  return `hi ${n}`;\n}\n"),
            LanguageId::JavaScript,
            budget,
            &cancel,
        );
        assert!(
            !js_a.tokens.spans().is_empty()
                && !js_a.folds.regions().is_empty()
                && !js_a.symbols.symbols().is_empty()
        );
        let jsx_a = engine.analyze(
            &snap("export function Card({ title }) {\n  return <section><h1>{title}</h1></section>;\n}\n"),
            LanguageId::Jsx,
            budget,
            &cancel,
        );
        assert!(!jsx_a.tokens.spans().is_empty() && !jsx_a.folds.regions().is_empty());
        let ts_a = engine.analyze(
            &snap("interface User {\n  id: number;\n}\nexport const load = (u: User) => {\n  return u.id;\n};\n"),
            LanguageId::TypeScript,
            budget,
            &cancel,
        );
        assert!(
            !ts_a.tokens.spans().is_empty()
                && !ts_a.folds.regions().is_empty()
                && ts_a.symbols.symbols().len() >= 2
        );

        // 6. HTML with JS + CSS + JSON `<script type="application/json">` injection & `<script>`/`<style>` outline.
        let html_src = "<html><head><style>\n@media screen {\n  body { color: red; }\n}\n</style></head><body>\n<script type=\"application/json\">{\"k\":1}</script>\n<script>\nfunction init() { return 42; }\n</script></body></html>\n";
        let html_a = engine.analyze(&snap(html_src), LanguageId::Html, budget, &cancel);
        assert!(html_a
            .symbols
            .symbols()
            .iter()
            .any(|s| s.name == "<script>"));
        assert!(html_a.symbols.symbols().iter().any(|s| s.name == "<style>"));
        assert!(html_a
            .tokens
            .spans()
            .iter()
            .any(|t| t.kind == TokenKind::Keyword));

        // 7. CSS at-rules + folds + symbols.
        let css_src = "@media (max-width: 600px) {\n  .card {\n    display: flex;\n  }\n}\n";
        let css_a = engine.analyze(&snap(css_src), LanguageId::Css, budget, &cancel);
        assert!(css_a
            .tokens
            .spans()
            .iter()
            .any(|t| t.kind == TokenKind::Keyword));
        assert!(!css_a.folds.regions().is_empty() && !css_a.symbols.symbols().is_empty());

        // 8. YAML outline + Dockerfile native highlighter + Makefile syntect.
        let yaml_src = "server:\n  host: 127.0.0.1\n  port: 8080\n";
        let yaml_a = engine.analyze(&snap(yaml_src), LanguageId::Yaml, budget, &cancel);
        assert!(
            !yaml_a.symbols.symbols().is_empty(),
            "YAML must emit key symbols matching capability"
        );
        assert!(!yaml_a.folds.regions().is_empty());

        let df_src = "# Build stage\nFROM rust:1.85 AS builder\nWORKDIR /app\nCOPY --from=0 . .\nRUN echo \"${HOME}\"\n";
        let df_a = engine.analyze(
            &snap(df_src),
            LanguageId::SyntectFallback("Dockerfile".into()),
            budget,
            &cancel,
        );
        assert!(df_a
            .tokens
            .spans()
            .iter()
            .any(|t| t.kind == TokenKind::Keyword));
        assert!(df_a
            .tokens
            .spans()
            .iter()
            .any(|t| t.kind == TokenKind::Comment));
        assert!(df_a
            .tokens
            .spans()
            .iter()
            .any(|t| t.kind == TokenKind::Attribute));
        assert!(df_a
            .tokens
            .spans()
            .iter()
            .any(|t| t.kind == TokenKind::Escape));

        let mk_src = "all:\n\tcargo build --release\n";
        let mk_a = engine.analyze(
            &snap(mk_src),
            LanguageId::SyntectFallback("Makefile".into()),
            budget,
            &cancel,
        );
        assert!(!mk_a.tokens.spans().is_empty());

        // 9. Bracket matching (ignores strings/comments).
        let br_src = "fn f() { let s = \"}\"; return 1; }";
        let br_a = engine.analyze(&snap(br_src), LanguageId::Rust, budget, &cancel);
        let open_pos = br_src.find('{').unwrap();
        let close_pos = br_src.rfind('}').unwrap();
        assert_eq!(
            find_matching_bracket(br_src, open_pos, Some(&br_a.tokens)),
            Some((open_pos, close_pos))
        );
        assert_eq!(
            find_matching_bracket(br_src, close_pos, Some(&br_a.tokens)),
            Some((open_pos, close_pos))
        );

        // 10. JSON RFC 6901 `~0`/`~1` escaping, empty `[]`/`{}`, scalar, CRLF, Tab indent, budgets, idempotency.
        let ptr_json = "{\"a/b\":{\"c~d\":42}}";
        let (pdoc, _) = format_json_strict(
            ptr_json,
            Revision::INITIAL,
            IndentStyle::Tab,
            snaildock_document::NewlineStyle::Crlf,
            true,
            &budget,
            &cancel,
        )
        .unwrap();
        let leaf_pos = ptr_json.find("42").unwrap();
        let leaf_id = pdoc.node_at_byte(leaf_pos).unwrap();
        let ptr = pdoc.pointer_for_node(leaf_id, ptr_json);
        assert_eq!(ptr.rfc6901, "/a~1b/c~0d");
        for edge in ["[]", "{}", "42", "\"hello\"", "true", "null"] {
            let (_, p1) = format_json_strict(
                edge,
                Revision::INITIAL,
                IndentStyle::Spaces(2),
                snaildock_document::NewlineStyle::Lf,
                false,
                &budget,
                &cancel,
            )
            .unwrap();
            let (_, p2) = format_json_strict(
                &p1.formatted_text,
                Revision::INITIAL,
                IndentStyle::Spaces(2),
                snaildock_document::NewlineStyle::Lf,
                false,
                &budget,
                &cancel,
            )
            .unwrap();
            assert_eq!(
                p1.formatted_text, p2.formatted_text,
                "idempotent for {edge}"
            );
        }
        let mut tight = budget;
        tight.json_max_depth = 2;
        assert!(matches!(
            format_json_strict(
                "[[[]]]",
                Revision::INITIAL,
                IndentStyle::Spaces(2),
                snaildock_document::NewlineStyle::Lf,
                false,
                &tight,
                &cancel
            ),
            Err(JsonFormatError::Parse(JsonParseError::DepthExceeded { .. }))
        ));

        // 11. LSP framing bounds + UTF-8/UTF-16/UTF-32 target resolution.
        let huge_hdr = format!("Content-Length: {}\r\n\r\n", MAX_LSP_FRAME_BYTES + 1);
        assert!(matches!(
            read_lsp_message(&mut std::io::Cursor::new(huge_hdr.into_bytes())),
            Err(LspError::FrameTooLarge { .. })
        ));
        let unbounded_line = vec![b'A'; MAX_LSP_HEADER_LINE_BYTES + 64];
        assert!(matches!(
            read_lsp_message(&mut std::io::Cursor::new(unbounded_line)),
            Err(LspError::Protocol(_))
        ));
        let cjk_snap = snap("let s = \"🚀中文\"; let target = 1;\n");
        let target_byte = cjk_snap.text.as_str().find("target").unwrap();
        for enc in [
            snaildock_document::PositionEncoding::Utf8,
            snaildock_document::PositionEncoding::Utf16,
            snaildock_document::PositionEncoding::Utf32,
        ] {
            let lc = cjk_snap
                .lines
                .byte_to_line_col(target_byte, &cjk_snap.text, enc);
            let mut tgt = NavigationTarget {
                path: std::path::PathBuf::from("/tmp/a.rs"),
                span: SourceSpan::point(0),
                line: lc.line,
                col: lc.col,
                confidence: NavigationConfidence::SemanticLsp,
                label: None,
            };
            resolve_target_span(&mut tgt, &cjk_snap, enc);
            assert_eq!(
                tgt.span.start, target_byte,
                "encoding roundtrip failed for {enc:?}"
            );
        }
    }
}
