use std::path::Path;

use serde::{Deserialize, Serialize};

/// Canonical language identifier shared by standalone code files, JSON, and Markdown fences.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(tag = "kind", content = "name", rename_all = "snake_case")]
pub enum LanguageId {
    Rust,
    Python,
    C,
    Cpp,
    Go,
    JavaScript,
    Jsx,
    TypeScript,
    Tsx,
    Html,
    Css,
    Json,
    Toml,
    Yaml,
    Bash,
    Markdown,
    /// Fallback highlighting via syntect (explicitly HighlighterOnly — no structural folds/outline).
    SyntectFallback(String),
    #[default]
    PlainText,
}

impl LanguageId {
    pub fn display_name(&self) -> &str {
        match self {
            Self::Rust => "Rust",
            Self::Python => "Python",
            Self::C => "C",
            Self::Cpp => "C++",
            Self::Go => "Go",
            Self::JavaScript => "JavaScript",
            Self::Jsx => "JSX",
            Self::TypeScript => "TypeScript",
            Self::Tsx => "TSX",
            Self::Html => "HTML",
            Self::Css => "CSS",
            Self::Json => "JSON",
            Self::Toml => "TOML",
            Self::Yaml => "YAML",
            Self::Bash => "Shell",
            Self::Markdown => "Markdown",
            Self::SyntectFallback(name) => name.as_str(),
            Self::PlainText => "Plain Text",
        }
    }

    pub fn lsp_language_id(&self) -> &str {
        match self {
            Self::Rust => "rust",
            Self::Python => "python",
            Self::C => "c",
            Self::Cpp => "cpp",
            Self::Go => "go",
            Self::JavaScript => "javascript",
            Self::Jsx => "javascriptreact",
            Self::TypeScript => "typescript",
            Self::Tsx => "typescriptreact",
            Self::Html => "html",
            Self::Css => "css",
            Self::Json => "json",
            Self::Toml => "toml",
            Self::Yaml => "yaml",
            Self::Bash => "shellscript",
            Self::Markdown => "markdown",
            Self::SyntectFallback(s) => s.as_str(),
            Self::PlainText => "plaintext",
        }
    }

    pub fn is_tree_sitter(&self) -> bool {
        !matches!(self, Self::SyntectFallback(_) | Self::PlainText)
    }

    pub fn is_json(&self) -> bool {
        matches!(self, Self::Json)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LanguageCapabilities {
    pub highlights: bool,
    pub folds: bool,
    pub outline: bool,
    pub injections: bool,
    pub structured_json: bool,
    pub highlighter_only: bool,
    pub semantic_profile: Option<&'static str>,
}

impl LanguageCapabilities {
    pub const PLAIN: Self = Self {
        highlights: false,
        folds: false,
        outline: false,
        injections: false,
        structured_json: false,
        highlighter_only: false,
        semantic_profile: None,
    };

    pub const HIGHLIGHTER_ONLY: Self = Self {
        highlights: true,
        folds: false,
        outline: false,
        injections: false,
        structured_json: false,
        highlighter_only: true,
        semantic_profile: None,
    };
}

#[derive(Debug, Clone)]
pub struct LanguagePack {
    pub id: LanguageId,
    pub aliases: &'static [&'static str],
    pub extensions: &'static [&'static str],
    pub exact_names: &'static [&'static str],
    pub grammar_revision: &'static str,
    pub capabilities: LanguageCapabilities,
}

/// Built-in compile-time language pack table. No untrusted runtime dynamic libraries.
pub struct LanguageRegistry {
    packs: Vec<LanguagePack>,
}

impl Default for LanguageRegistry {
    fn default() -> Self {
        Self::builtin()
    }
}

impl LanguageRegistry {
    pub fn builtin() -> Self {
        let packs = vec![
            LanguagePack {
                id: LanguageId::Rust,
                aliases: &["rust", "rs"],
                extensions: &["rs"],
                exact_names: &[],
                grammar_revision: "tree-sitter-rust@0.24.2",
                capabilities: LanguageCapabilities {
                    highlights: true,
                    folds: true,
                    outline: true,
                    injections: false,
                    structured_json: false,
                    highlighter_only: false,
                    semantic_profile: Some("rust-analyzer"),
                },
            },
            LanguagePack {
                id: LanguageId::Python,
                aliases: &["python", "py", "py3", "python3"],
                extensions: &["py", "pyi", "pyw"],
                exact_names: &["SConstruct", "SConscript"],
                grammar_revision: "tree-sitter-python@0.25.0",
                capabilities: LanguageCapabilities {
                    highlights: true,
                    folds: true,
                    outline: true,
                    injections: false,
                    structured_json: false,
                    highlighter_only: false,
                    semantic_profile: Some("pyright"),
                },
            },
            LanguagePack {
                id: LanguageId::C,
                aliases: &["c"],
                extensions: &["c", "h"],
                exact_names: &[],
                grammar_revision: "tree-sitter-c@0.24.2",
                capabilities: LanguageCapabilities {
                    highlights: true,
                    folds: true,
                    outline: true,
                    injections: false,
                    structured_json: false,
                    highlighter_only: false,
                    semantic_profile: Some("clangd"),
                },
            },
            LanguagePack {
                id: LanguageId::Cpp,
                aliases: &["cpp", "c++", "cc", "cxx", "hpp", "hxx"],
                extensions: &["cpp", "cc", "cxx", "hpp", "hh", "hxx", "ipp", "tpp"],
                exact_names: &[],
                grammar_revision: "tree-sitter-cpp@0.23.4",
                capabilities: LanguageCapabilities {
                    highlights: true,
                    folds: true,
                    outline: true,
                    injections: false,
                    structured_json: false,
                    highlighter_only: false,
                    semantic_profile: Some("clangd"),
                },
            },
            LanguagePack {
                id: LanguageId::Go,
                aliases: &["go", "golang"],
                extensions: &["go"],
                exact_names: &[],
                grammar_revision: "tree-sitter-go@0.25.0",
                capabilities: LanguageCapabilities {
                    highlights: true,
                    folds: true,
                    outline: true,
                    injections: false,
                    structured_json: false,
                    highlighter_only: false,
                    semantic_profile: Some("gopls"),
                },
            },
            LanguagePack {
                id: LanguageId::JavaScript,
                aliases: &["javascript", "js", "mjs", "cjs", "node"],
                extensions: &["js", "mjs", "cjs"],
                exact_names: &[],
                grammar_revision: "tree-sitter-javascript@0.25.0",
                capabilities: LanguageCapabilities {
                    highlights: true,
                    folds: true,
                    outline: true,
                    injections: false,
                    structured_json: false,
                    highlighter_only: false,
                    semantic_profile: Some("typescript-language-server"),
                },
            },
            LanguagePack {
                id: LanguageId::Jsx,
                aliases: &["jsx", "javascriptreact"],
                extensions: &["jsx"],
                exact_names: &[],
                grammar_revision: "tree-sitter-javascript@0.25.0#jsx",
                capabilities: LanguageCapabilities {
                    highlights: true,
                    folds: true,
                    outline: true,
                    injections: false,
                    structured_json: false,
                    highlighter_only: false,
                    semantic_profile: Some("typescript-language-server"),
                },
            },
            LanguagePack {
                id: LanguageId::TypeScript,
                aliases: &["typescript", "ts", "mts", "cts"],
                extensions: &["ts", "mts", "cts"],
                exact_names: &[],
                grammar_revision: "tree-sitter-typescript@0.23.2",
                capabilities: LanguageCapabilities {
                    highlights: true,
                    folds: true,
                    outline: true,
                    injections: false,
                    structured_json: false,
                    highlighter_only: false,
                    semantic_profile: Some("typescript-language-server"),
                },
            },
            LanguagePack {
                id: LanguageId::Tsx,
                aliases: &["tsx"],
                extensions: &["tsx"],
                exact_names: &[],
                grammar_revision: "tree-sitter-typescript@0.23.2#tsx",
                capabilities: LanguageCapabilities {
                    highlights: true,
                    folds: true,
                    outline: true,
                    injections: false,
                    structured_json: false,
                    highlighter_only: false,
                    semantic_profile: Some("typescript-language-server"),
                },
            },
            LanguagePack {
                id: LanguageId::Html,
                aliases: &["html", "htm", "xhtml"],
                extensions: &["html", "htm", "xhtml"],
                exact_names: &[],
                grammar_revision: "tree-sitter-html@0.23.2",
                capabilities: LanguageCapabilities {
                    highlights: true,
                    folds: true,
                    outline: true,
                    injections: true,
                    structured_json: false,
                    highlighter_only: false,
                    semantic_profile: None,
                },
            },
            LanguagePack {
                id: LanguageId::Css,
                aliases: &["css"],
                extensions: &["css"],
                exact_names: &[],
                grammar_revision: "tree-sitter-css@0.25.0",
                capabilities: LanguageCapabilities {
                    highlights: true,
                    folds: true,
                    outline: true,
                    injections: false,
                    structured_json: false,
                    highlighter_only: false,
                    semantic_profile: None,
                },
            },
            LanguagePack {
                id: LanguageId::Json,
                aliases: &["json"],
                extensions: &["json", "webmanifest"],
                exact_names: &[".prettierrc", ".eslintrc", ".babelrc", "composer.lock"],
                grammar_revision: "tree-sitter-json@0.24.8+rfc8259",
                capabilities: LanguageCapabilities {
                    highlights: true,
                    folds: true,
                    outline: true,
                    injections: false,
                    structured_json: true,
                    highlighter_only: false,
                    semantic_profile: None,
                },
            },
            LanguagePack {
                id: LanguageId::Toml,
                aliases: &["toml"],
                extensions: &["toml"],
                exact_names: &["Cargo.lock", "Cargo.toml", "Pipfile", "poetry.lock"],
                grammar_revision: "tree-sitter-toml-ng@0.7.0",
                capabilities: LanguageCapabilities {
                    highlights: true,
                    folds: true,
                    outline: true,
                    injections: false,
                    structured_json: false,
                    highlighter_only: false,
                    semantic_profile: None,
                },
            },
            LanguagePack {
                id: LanguageId::Yaml,
                aliases: &["yaml", "yml"],
                extensions: &["yaml", "yml"],
                exact_names: &[".clang-format", ".prettierrc.yml", ".clang-tidy"],
                grammar_revision: "tree-sitter-yaml@0.7.2",
                capabilities: LanguageCapabilities {
                    highlights: true,
                    folds: true,
                    outline: true,
                    injections: false,
                    structured_json: false,
                    highlighter_only: false,
                    semantic_profile: None,
                },
            },
            LanguagePack {
                id: LanguageId::Bash,
                aliases: &["bash", "sh", "zsh", "shell", "shellscript", "console"],
                extensions: &["sh", "bash", "zsh", "ksh", "env"],
                exact_names: &[
                    ".bashrc",
                    ".zshrc",
                    ".profile",
                    ".bash_profile",
                    ".zprofile",
                    "PKGBUILD",
                ],
                grammar_revision: "tree-sitter-bash@0.25.1",
                capabilities: LanguageCapabilities {
                    highlights: true,
                    folds: true,
                    outline: true,
                    injections: false,
                    structured_json: false,
                    highlighter_only: false,
                    semantic_profile: None,
                },
            },
            LanguagePack {
                id: LanguageId::Markdown,
                aliases: &["markdown", "md", "mkd"],
                extensions: &["md", "markdown", "mdx"],
                exact_names: &[],
                grammar_revision: "tree-sitter-md@0.5.4",
                capabilities: LanguageCapabilities {
                    highlights: true,
                    folds: true,
                    outline: true,
                    injections: false,
                    structured_json: false,
                    highlighter_only: false,
                    semantic_profile: None,
                },
            },
        ];
        Self { packs }
    }

    pub fn packs(&self) -> &[LanguagePack] {
        &self.packs
    }

    pub fn capabilities_for(&self, id: &LanguageId) -> LanguageCapabilities {
        if let Some(pack) = self.packs.iter().find(|p| &p.id == id) {
            return pack.capabilities;
        }
        match id {
            LanguageId::SyntectFallback(_) => LanguageCapabilities::HIGHLIGHTER_ONLY,
            _ => LanguageCapabilities::PLAIN,
        }
    }

    /// Priority: explicit override > exact filename > extension (with `.h` C++ hint) > shebang > syntect fallback > PlainText.
    pub fn detect(
        &self,
        explicit_override: Option<&LanguageId>,
        path: Option<&Path>,
        first_chunk: Option<&str>,
    ) -> LanguageId {
        if let Some(ov) = explicit_override {
            return ov.clone();
        }

        if let Some(path) = path {
            if let Some(fname) = path.file_name().and_then(|n| n.to_str()) {
                for pack in &self.packs {
                    if pack.exact_names.iter().any(|&exact| exact == fname) {
                        return pack.id.clone();
                    }
                }
                // Well-known config files handled by syntect fallback (explicitly HighlighterOnly).
                let lower_name = fname.to_ascii_lowercase();
                if lower_name == "makefile"
                    || lower_name == "gnumakefile"
                    || lower_name.ends_with(".mk")
                {
                    return LanguageId::SyntectFallback("Makefile".into());
                }
                if lower_name == "dockerfile"
                    || lower_name.starts_with("dockerfile.")
                    || lower_name == "containerfile"
                {
                    return LanguageId::SyntectFallback("Dockerfile".into());
                }
                if lower_name.starts_with(".env") {
                    return LanguageId::Bash;
                }
            }

            if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
                let lower = ext.to_ascii_lowercase();
                // Disambiguate `.h` safely: check bounded content hints for C++ constructs, else C.
                if lower == "h" {
                    if let Some(chunk) = first_chunk {
                        if looks_like_cpp_header(chunk) {
                            return LanguageId::Cpp;
                        }
                    }
                    return LanguageId::C;
                }
                // Never blind-guess ambiguous `.m` (Objective-C vs MATLAB).
                if lower == "m" {
                    return LanguageId::PlainText;
                }
                for pack in &self.packs {
                    if pack.extensions.iter().any(|&e| e == lower) {
                        return pack.id.clone();
                    }
                }
                if let Some(syn_name) = syntect_extension_name(&lower) {
                    return LanguageId::SyntectFallback(syn_name.to_string());
                }
            }
        }

        if let Some(chunk) = first_chunk {
            if let Some(lang) = detect_from_shebang(chunk) {
                return lang;
            }
        }

        LanguageId::PlainText
    }

    /// Safely resolve a Markdown code fence info string using only its first whitespace-delimited token.
    pub fn detect_fence(&self, info_string: &str) -> LanguageId {
        let token = info_string
            .split(|c: char| c.is_whitespace() || c == ',' || c == '{')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if token.is_empty() {
            return LanguageId::PlainText;
        }
        for pack in &self.packs {
            if pack.aliases.iter().any(|&a| a == token) {
                return pack.id.clone();
            }
        }
        if let Some(syn_name) = syntect_alias_name(&token) {
            return LanguageId::SyntectFallback(syn_name.to_string());
        }
        LanguageId::PlainText
    }

    /// Selectable languages for manual language switcher UI.
    pub fn selectable_languages(&self) -> Vec<LanguageId> {
        let mut out: Vec<LanguageId> = self.packs.iter().map(|p| p.id.clone()).collect();
        out.extend([
            LanguageId::SyntectFallback("SQL".into()),
            LanguageId::SyntectFallback("Dockerfile".into()),
            LanguageId::SyntectFallback("Makefile".into()),
            LanguageId::SyntectFallback("Java".into()),
            LanguageId::SyntectFallback("Swift".into()),
            LanguageId::SyntectFallback("Ruby".into()),
            LanguageId::SyntectFallback("PHP".into()),
            LanguageId::SyntectFallback("XML".into()),
            LanguageId::PlainText,
        ]);
        out
    }
}

fn looks_like_cpp_header(chunk: &str) -> bool {
    let head = &chunk[..chunk.len().min(4096)];
    head.contains("namespace ")
        || head.contains("template<")
        || head.contains("template <")
        || head.contains("class ")
        || head.contains("std::")
        || head.contains("constexpr ")
        || head.contains("nullptr")
}

fn detect_from_shebang(chunk: &str) -> Option<LanguageId> {
    let first_line = chunk.lines().next()?.trim();
    let rest = first_line.strip_prefix("#!")?.trim();
    let lower = rest.to_ascii_lowercase();
    if lower.contains("python") {
        Some(LanguageId::Python)
    } else if lower.contains("bash") || lower.contains("/sh") || lower.contains("zsh") {
        Some(LanguageId::Bash)
    } else if lower.contains("node") || lower.contains("deno") || lower.contains("bun") {
        Some(LanguageId::JavaScript)
    } else if lower.contains("ruby") {
        Some(LanguageId::SyntectFallback("Ruby".into()))
    } else if lower.contains("perl") {
        Some(LanguageId::SyntectFallback("Perl".into()))
    } else {
        None
    }
}

fn syntect_extension_name(ext: &str) -> Option<&'static str> {
    match ext {
        "sql" => Some("SQL"),
        "mk" => Some("Makefile"),
        "java" => Some("Java"),
        "cs" => Some("C#"),
        "rb" => Some("Ruby"),
        "php" => Some("PHP"),
        "lua" => Some("Lua"),
        "xml" | "plist" | "svg" => Some("XML"),
        "diff" | "patch" => Some("Diff"),
        "swift" => Some("Swift"),
        "kt" | "kts" => Some("Kotlin"),
        "scss" | "sass" => Some("CSS"),
        "ini" | "cfg" | "conf" => Some("INI"),
        "graphql" | "gql" => Some("GraphQL"),
        "tex" | "latex" => Some("LaTeX"),
        _ => None,
    }
}

fn syntect_alias_name(alias: &str) -> Option<&'static str> {
    match alias {
        "sql" | "postgres" | "postgresql" | "mysql" | "sqlite" => Some("SQL"),
        "dockerfile" | "docker" => Some("Dockerfile"),
        "makefile" | "make" => Some("Makefile"),
        "java" => Some("Java"),
        "csharp" | "cs" | "c#" => Some("C#"),
        "ruby" | "rb" => Some("Ruby"),
        "php" => Some("PHP"),
        "lua" => Some("Lua"),
        "xml" | "svg" => Some("XML"),
        "diff" | "patch" => Some("Diff"),
        "swift" => Some("Swift"),
        "kotlin" | "kt" => Some("Kotlin"),
        "scss" => Some("CSS"),
        "ini" | "conf" => Some("INI"),
        "latex" | "tex" => Some("LaTeX"),
        _ => None,
    }
}
