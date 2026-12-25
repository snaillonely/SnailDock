use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::navigation::{CodeLocation, ScrollAnchor, SourceSelection};
use crate::session::{
    Capabilities, DiskVersion, DocumentScope, DocumentSource, OperationId, Revision,
};
use crate::source::{SourcePosition, SourceSpan};
use crate::tasks::RequestContext;

/// Unified view mode across Markdown, Code, and JSON (Doc 05 §2.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ViewMode {
    #[default]
    MarkdownPreview,
    MarkdownSource,
    MarkdownSplit,
    CodeRead,
    CodeEdit,
    JsonRaw,
    JsonPretty,
    JsonTree,
}

impl ViewMode {
    pub const fn is_markdown(self) -> bool {
        matches!(
            self,
            Self::MarkdownPreview | Self::MarkdownSource | Self::MarkdownSplit
        )
    }

    pub const fn is_json(self) -> bool {
        matches!(self, Self::JsonRaw | Self::JsonPretty | Self::JsonTree)
    }

    pub const fn is_editable_mode(self) -> bool {
        matches!(
            self,
            Self::MarkdownSource | Self::MarkdownSplit | Self::CodeEdit
        )
    }
}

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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardPayload {
    pub text: String,
    pub label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenDocumentRequest {
    pub scope: DocumentScope,
    pub source: DocumentSource,
    pub reveal: Option<SourcePosition>,
    pub mode: ViewMode,
    pub capabilities: Capabilities,
}

/// Pure data intents emitted by document views and handled solely by `document_host`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum HostIntent {
    OpenDocumentLink {
        ctx: RequestContext,
        target: LinkTarget,
    },
    OpenExternalUrl {
        ctx: RequestContext,
        url: String,
    },
    LoadResource {
        ctx: RequestContext,
        resource: ResourceRef,
    },
    ShowImageLightbox {
        ctx: RequestContext,
        path: PathBuf,
        caption: String,
    },
    Copy {
        ctx: RequestContext,
        payload: ClipboardPayload,
    },
    Save {
        ctx: RequestContext,
        force_overwrite: bool,
    },
    SaveAs {
        ctx: RequestContext,
        suggested_content: String,
    },
    RevealLocation {
        ctx: RequestContext,
        location: CodeLocation,
    },
    RevealInFileTree {
        ctx: RequestContext,
        path: PathBuf,
    },
    OpenStandaloneSnippet {
        ctx: RequestContext,
        language: Option<String>,
        content: String,
        title: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SaveResult {
    pub operation_id: OperationId,
    pub revision: Revision,
    pub outcome: Result<DiskVersion, String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum DocumentEvent {
    RevisionChanged(Revision),
    DirtyChanged(bool),
    Conflict(DiskVersion),
    SelectionChanged(SourceSelection),
    AnchorChanged(ScrollAnchor),
    DiagnosticsChanged(Revision),
    SaveCompleted(SaveResult),
}
