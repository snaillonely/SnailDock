use serde::{Deserialize, Serialize};

use crate::source::SourceSpan;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticSeverity {
    Error,
    Warning,
    Info,
    Hint,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diagnostic {
    pub span: Option<SourceSpan>,
    pub severity: DiagnosticSeverity,
    pub code: Option<String>,
    pub message: String,
    pub source: String,
}

impl Diagnostic {
    pub fn error(
        source: impl Into<String>,
        message: impl Into<String>,
        span: Option<SourceSpan>,
    ) -> Self {
        Self {
            span,
            severity: DiagnosticSeverity::Error,
            code: None,
            message: message.into(),
            source: source.into(),
        }
    }

    pub fn warning(
        source: impl Into<String>,
        message: impl Into<String>,
        span: Option<SourceSpan>,
    ) -> Self {
        Self {
            span,
            severity: DiagnosticSeverity::Warning,
            code: None,
            message: message.into(),
            source: source.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum LinkTarget {
    Anchor(String),
    RelativeFile {
        path: String,
        fragment: Option<String>,
        line: Option<usize>,
        col: Option<usize>,
    },
    ExternalUrl(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceRef {
    pub raw_url: String,
    pub alt: String,
    pub title: Option<String>,
    pub span: SourceSpan,
}
