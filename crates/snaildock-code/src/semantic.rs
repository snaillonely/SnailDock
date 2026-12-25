//! Headless LSP 3.17 JSON-RPC protocol client and structural syntax-candidate navigation fallback.
//!
//! Process spawning, workspace trust checks, and file I/O authorization live in `document_host/lsp_broker`.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};

use snaildock_document::{
    DocumentId, LineCol, PositionEncoding, Revision, SourceSnapshot, SourceSpan, WorktreeId,
};
use lsp_types::{
    ClientCapabilities, DidChangeTextDocumentParams, DidCloseTextDocumentParams,
    DidOpenTextDocumentParams, DidSaveTextDocumentParams, GotoDefinitionParams,
    GotoDefinitionResponse, InitializeParams, InitializeResult, InitializedParams,
    PositionEncodingKind, TextDocumentContentChangeEvent, TextDocumentIdentifier, TextDocumentItem,
    TextDocumentPositionParams, TextDocumentSyncCapability, TextDocumentSyncKind, Uri,
    VersionedTextDocumentIdentifier, WorkspaceFolder,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use thiserror::Error;
use url::Url;

use crate::language::LanguageId;
use crate::model::AnalysisSnapshot;

/// Maximum inbound JSON-RPC Content-Length frame (16 MiB) guarding against untrusted server output.
pub const MAX_LSP_FRAME_BYTES: usize = 16 * 1024 * 1024;
/// Maximum single header line length (8 KiB) guarding against newline-less hostile stdout.
pub const MAX_LSP_HEADER_LINE_BYTES: usize = 8 * 1024;
/// Maximum file size automatically pushed over `textDocument/didOpen`/`didChange` (2 MiB, Doc 05 §9).
pub const MAX_LSP_SYNC_BYTES: usize = 2 * 1024 * 1024;

/// Isolation key guaranteeing different Worktrees or toolchains never share a language server.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ServerKey {
    pub canonical_root: PathBuf,
    pub worktree: Option<WorktreeId>,
    pub language: LanguageId,
    pub server_binary: PathBuf,
    pub env_fingerprint: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SemanticStatus {
    Disabled,
    UntrustedWorkspace,
    NotConfigured,
    Starting,
    Ready { server_name: String },
    Failed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NavigationConfidence {
    /// Confirmed by an active LSP server.
    SemanticLsp,
    /// Structural CST / symbol candidate (explicitly labeled non-semantic).
    SyntaxCandidate,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NavigationTarget {
    pub path: PathBuf,
    pub span: SourceSpan,
    pub line: usize,
    pub col: usize,
    pub confidence: NavigationConfidence,
    pub label: Option<String>,
}

#[derive(Debug, Error)]
pub enum LspError {
    #[error("LSP I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("malformed LSP header or JSON-RPC payload: {0}")]
    Protocol(String),
    #[error("inbound LSP frame too large ({size} > {limit} bytes)")]
    FrameTooLarge { size: usize, limit: usize },
    #[error("LSP server error ({code}): {message}")]
    ServerError { code: i64, message: String },
    #[error("LSP request timed out or EOF reached before response")]
    Eof,
    #[error("rejected unsafe or unauthorized URI: {0}")]
    UnsafeUri(String),
}

/// Write a Content-Length framed JSON-RPC message.
pub fn write_lsp_message<W: Write>(writer: &mut W, payload: &Value) -> Result<(), LspError> {
    let body = serde_json::to_vec(payload).map_err(|e| LspError::Protocol(e.to_string()))?;
    write!(writer, "Content-Length: {}\r\n\r\n", body.len())?;
    writer.write_all(&body)?;
    writer.flush()?;
    Ok(())
}

fn read_bounded_header_line<R: BufRead>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<Option<String>, LspError> {
    let mut raw = Vec::with_capacity(64);
    loop {
        let buf = reader.fill_buf()?;
        if buf.is_empty() {
            if raw.is_empty() {
                return Ok(None);
            }
            break;
        }
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if raw.len() + take > max_bytes {
                return Err(LspError::Protocol(format!(
                    "LSP header line exceeds {} byte limit",
                    max_bytes
                )));
            }
            raw.extend_from_slice(&buf[..take]);
            reader.consume(take);
            break;
        }
        let len = buf.len();
        if raw.len() + len > max_bytes {
            return Err(LspError::Protocol(format!(
                "LSP header line exceeds {} byte limit",
                max_bytes
            )));
        }
        raw.extend_from_slice(buf);
        reader.consume(len);
    }
    String::from_utf8(raw)
        .map(Some)
        .map_err(|e| LspError::Protocol(format!("non-UTF8 LSP header: {e}")))
}

/// Read a Content-Length framed JSON-RPC message with strict frame size enforcement.
pub fn read_lsp_message<R: BufRead>(reader: &mut R) -> Result<Value, LspError> {
    let mut content_length: Option<usize> = None;
    let mut header_lines = 0usize;
    loop {
        let Some(line) = read_bounded_header_line(reader, MAX_LSP_HEADER_LINE_BYTES)? else {
            return Err(LspError::Eof);
        };
        header_lines += 1;
        if header_lines > 64 {
            return Err(LspError::Protocol("too many LSP header lines".into()));
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                let parsed: usize = v
                    .trim()
                    .parse()
                    .map_err(|_| LspError::Protocol(format!("invalid Content-Length: {v}")))?;
                if parsed > MAX_LSP_FRAME_BYTES {
                    return Err(LspError::FrameTooLarge {
                        size: parsed,
                        limit: MAX_LSP_FRAME_BYTES,
                    });
                }
                content_length = Some(parsed);
            }
        }
    }
    let len =
        content_length.ok_or_else(|| LspError::Protocol("missing Content-Length header".into()))?;
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body)?;
    serde_json::from_slice(&body).map_err(|e| LspError::Protocol(e.to_string()))
}

pub fn path_to_lsp_uri(path: &Path) -> Result<Uri, LspError> {
    let url = Url::from_file_path(path)
        .map_err(|_| LspError::UnsafeUri(format!("non-absolute path: {}", path.display())))?;
    url.as_str()
        .parse::<Uri>()
        .map_err(|e| LspError::UnsafeUri(e.to_string()))
}

pub fn lsp_uri_to_path(uri: &Uri) -> Result<PathBuf, LspError> {
    let raw = uri.as_str();
    let url = Url::parse(raw).map_err(|e| LspError::UnsafeUri(e.to_string()))?;
    if url.scheme() != "file" {
        return Err(LspError::UnsafeUri(format!(
            "rejected non-file URI scheme `{}`",
            url.scheme()
        )));
    }
    url.to_file_path()
        .map_err(|_| LspError::UnsafeUri(format!("cannot convert file URI to path: {raw}")))
}

#[derive(Debug, Clone)]
struct OpenDocState {
    uri: Uri,
    lsp_version: i32,
    revision: Revision,
    ref_count: usize,
}

/// Synchronous, deterministic LSP 3.17 protocol session over stdio streams (mock or real server).
pub struct LspClient<R: Read, W: Write> {
    reader: BufReader<R>,
    writer: W,
    next_id: AtomicI64,
    pub position_encoding: PositionEncoding,
    pub sync_kind: TextDocumentSyncKind,
    pub supports_definition: bool,
    pub server_name: String,
    open_docs: HashMap<DocumentId, OpenDocState>,
    refused_server_requests: HashSet<String>,
}

impl<R: Read, W: Write> LspClient<R, W> {
    pub fn new(reader: R, writer: W) -> Self {
        Self {
            reader: BufReader::new(reader),
            writer,
            next_id: AtomicI64::new(1),
            position_encoding: PositionEncoding::Utf16,
            sync_kind: TextDocumentSyncKind::FULL,
            supports_definition: false,
            server_name: String::new(),
            open_docs: HashMap::new(),
            refused_server_requests: HashSet::new(),
        }
    }

    pub fn refused_server_requests(&self) -> &HashSet<String> {
        &self.refused_server_requests
    }

    fn alloc_id(&self) -> i64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    pub fn initialize(&mut self, root_path: &Path) -> Result<InitializeResult, LspError> {
        let root_uri = path_to_lsp_uri(root_path)?;
        let folder_name = root_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "workspace".into());

        let mut caps = ClientCapabilities::default();
        caps.general = Some(lsp_types::GeneralClientCapabilities {
            position_encodings: Some(vec![
                PositionEncodingKind::UTF8,
                PositionEncodingKind::UTF16,
            ]),
            ..Default::default()
        });

        #[allow(deprecated)]
        let params = InitializeParams {
            process_id: Some(std::process::id()),
            workspace_folders: Some(vec![WorkspaceFolder {
                uri: root_uri.clone(),
                name: folder_name,
            }]),
            root_uri: Some(root_uri),
            capabilities: caps,
            ..Default::default()
        };

        let result_val = self.send_request("initialize", serde_json::to_value(params).unwrap())?;
        let init: InitializeResult =
            serde_json::from_value(result_val).map_err(|e| LspError::Protocol(e.to_string()))?;

        // Negotiate position encoding (default UTF-16 per LSP 3.17).
        if let Some(ref enc) = init.capabilities.position_encoding {
            if *enc == PositionEncodingKind::UTF8 {
                self.position_encoding = PositionEncoding::Utf8;
            } else if *enc == PositionEncodingKind::UTF32 {
                self.position_encoding = PositionEncoding::Utf32;
            } else {
                self.position_encoding = PositionEncoding::Utf16;
            }
        }
        self.sync_kind = match &init.capabilities.text_document_sync {
            Some(TextDocumentSyncCapability::Kind(k)) => *k,
            Some(TextDocumentSyncCapability::Options(opts)) => {
                opts.change.unwrap_or(TextDocumentSyncKind::FULL)
            }
            None => TextDocumentSyncKind::FULL,
        };
        self.supports_definition = init.capabilities.definition_provider.is_some();
        self.server_name = init
            .server_info
            .as_ref()
            .map(|i| i.name.clone())
            .unwrap_or_else(|| "lsp".into());

        self.send_notification(
            "initialized",
            serde_json::to_value(InitializedParams {}).unwrap(),
        )?;
        Ok(init)
    }

    pub fn sync_document(
        &mut self,
        snapshot: &SourceSnapshot,
        path: &Path,
        language: &LanguageId,
    ) -> Result<(), LspError> {
        if snapshot.byte_len() > MAX_LSP_SYNC_BYTES {
            return Err(LspError::Protocol(format!(
                "document size ({} bytes) exceeds LSP sync limit ({MAX_LSP_SYNC_BYTES} bytes)",
                snapshot.byte_len()
            )));
        }
        let uri = path_to_lsp_uri(path)?;
        if let Some(st) = self.open_docs.get_mut(&snapshot.id) {
            if st.revision == snapshot.revision {
                return Ok(());
            }
            st.lsp_version += 1;
            st.revision = snapshot.revision;
            let params = DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier {
                    uri: st.uri.clone(),
                    version: st.lsp_version,
                },
                content_changes: vec![TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: snapshot.text.to_owned_string(),
                }],
            };
            self.send_notification(
                "textDocument/didChange",
                serde_json::to_value(params).unwrap(),
            )?;
            return Ok(());
        }

        let params = DidOpenTextDocumentParams {
            text_document: TextDocumentItem {
                uri: uri.clone(),
                language_id: language.lsp_language_id().to_string(),
                version: 1,
                text: snapshot.text.to_owned_string(),
            },
        };
        self.send_notification(
            "textDocument/didOpen",
            serde_json::to_value(params).unwrap(),
        )?;
        self.open_docs.insert(
            snapshot.id,
            OpenDocState {
                uri,
                lsp_version: 1,
                revision: snapshot.revision,
                ref_count: 1,
            },
        );
        Ok(())
    }

    pub fn retain_view(&mut self, doc_id: DocumentId) {
        if let Some(st) = self.open_docs.get_mut(&doc_id) {
            st.ref_count += 1;
        }
    }

    pub fn release_view(&mut self, doc_id: DocumentId) -> Result<(), LspError> {
        let should_close = if let Some(st) = self.open_docs.get_mut(&doc_id) {
            st.ref_count = st.ref_count.saturating_sub(1);
            st.ref_count == 0
        } else {
            false
        };
        if should_close {
            if let Some(st) = self.open_docs.remove(&doc_id) {
                let params = DidCloseTextDocumentParams {
                    text_document: TextDocumentIdentifier { uri: st.uri },
                };
                self.send_notification(
                    "textDocument/didClose",
                    serde_json::to_value(params).unwrap(),
                )?;
            }
        }
        Ok(())
    }

    pub fn notify_saved(&mut self, doc_id: DocumentId) -> Result<(), LspError> {
        if let Some(st) = self.open_docs.get(&doc_id) {
            let params = DidSaveTextDocumentParams {
                text_document: TextDocumentIdentifier {
                    uri: st.uri.clone(),
                },
                text: None,
            };
            self.send_notification(
                "textDocument/didSave",
                serde_json::to_value(params).unwrap(),
            )?;
        }
        Ok(())
    }

    pub fn goto_definition(
        &mut self,
        snapshot: &SourceSnapshot,
        path: &Path,
        language: &LanguageId,
        byte_offset: usize,
    ) -> Result<Vec<NavigationTarget>, LspError> {
        self.sync_document(snapshot, path, language)?;
        let uri = path_to_lsp_uri(path)?;
        let pos =
            snapshot
                .lines
                .byte_to_line_col(byte_offset, &snapshot.text, self.position_encoding);

        let params = GotoDefinitionParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri },
                position: lsp_types::Position::new(pos.line as u32, pos.col as u32),
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        };

        let val = self.send_request(
            "textDocument/definition",
            serde_json::to_value(params).unwrap(),
        )?;
        if val.is_null() {
            return Ok(Vec::new());
        }
        let resp: GotoDefinitionResponse =
            serde_json::from_value(val).map_err(|e| LspError::Protocol(e.to_string()))?;

        let mut targets = Vec::new();
        match resp {
            GotoDefinitionResponse::Scalar(loc) => {
                if let Ok(t) = convert_location(&loc.uri, loc.range) {
                    targets.push(t);
                }
            }
            GotoDefinitionResponse::Array(locs) => {
                for loc in locs {
                    if let Ok(t) = convert_location(&loc.uri, loc.range) {
                        targets.push(t);
                    }
                }
            }
            GotoDefinitionResponse::Link(links) => {
                for link in links {
                    if let Ok(t) = convert_location(&link.target_uri, link.target_selection_range) {
                        targets.push(t);
                    }
                }
            }
        }
        Ok(targets)
    }

    pub fn cancel_request(&mut self, request_id: i64) -> Result<(), LspError> {
        self.send_notification("$/cancelRequest", json!({ "id": request_id }))
    }

    pub fn shutdown(&mut self) -> Result<(), LspError> {
        let _ = self.send_request("shutdown", Value::Null);
        let _ = self.send_notification("exit", Value::Null);
        Ok(())
    }

    fn send_notification(&mut self, method: &str, params: Value) -> Result<(), LspError> {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        write_lsp_message(&mut self.writer, &msg)
    }

    /// Send request and pump inbound messages until matching response ID arrives.
    /// Rejects dangerous server-initiated requests (`workspace/applyEdit`, `workspace/executeCommand`).
    fn send_request(&mut self, method: &str, params: Value) -> Result<Value, LspError> {
        let id = self.alloc_id();
        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        write_lsp_message(&mut self.writer, &req)?;

        // Bound message pump count so noisy servers cannot stall forever.
        for _ in 0..4096 {
            let msg = read_lsp_message(&mut self.reader)?;
            // Server-initiated request (has both `id` and `method`)
            if let (Some(srv_id), Some(srv_method)) =
                (msg.get("id"), msg.get("method").and_then(Value::as_str))
            {
                self.handle_server_request(srv_id.clone(), srv_method)?;
                continue;
            }
            // Response matching our request ID (ignore out-of-order stale responses from earlier IDs)
            if msg.get("id").and_then(Value::as_i64) == Some(id) {
                if let Some(err) = msg.get("error") {
                    let code = err.get("code").and_then(Value::as_i64).unwrap_or(-32000);
                    let message = err
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown LSP error")
                        .to_string();
                    return Err(LspError::ServerError { code, message });
                }
                return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
            }
        }
        Err(LspError::Protocol(
            "exceeded inbound message pump limit waiting for LSP response".into(),
        ))
    }

    fn handle_server_request(&mut self, srv_id: Value, method: &str) -> Result<(), LspError> {
        // Security guardrail (Doc 05 §6.1): NEVER allow automatic workspace edits or command execution!
        let reply = match method {
            "workspace/applyEdit" | "workspace/executeCommand" => {
                self.refused_server_requests.insert(method.to_string());
                json!({
                    "jsonrpc": "2.0",
                    "id": srv_id,
                    "error": {
                        "code": -32601,
                        "message": "read-only preview client refuses mutating server requests"
                    }
                })
            }
            "workspace/configuration" => {
                json!({
                    "jsonrpc": "2.0",
                    "id": srv_id,
                    "result": [{}]
                })
            }
            "client/registerCapability" | "window/workDoneProgress/create" => {
                json!({
                    "jsonrpc": "2.0",
                    "id": srv_id,
                    "result": null
                })
            }
            _ => {
                json!({
                    "jsonrpc": "2.0",
                    "id": srv_id,
                    "error": {
                        "code": -32601,
                        "message": format!("unsupported server request: {method}")
                    }
                })
            }
        };
        write_lsp_message(&mut self.writer, &reply)
    }
}

fn convert_location(uri: &Uri, range: lsp_types::Range) -> Result<NavigationTarget, LspError> {
    let path = lsp_uri_to_path(uri)?;
    Ok(NavigationTarget {
        path,
        span: SourceSpan::point(0),
        line: range.start.line as usize,
        col: range.start.character as usize,
        confidence: NavigationConfidence::SemanticLsp,
        label: None,
    })
}

/// Resolve an LSP `(line, col)` returned in `encoding` into a validated UTF-8 span in a loaded target snapshot.
pub fn resolve_target_span(
    target: &mut NavigationTarget,
    snapshot: &SourceSnapshot,
    encoding: PositionEncoding,
) {
    let byte = snapshot.lines.line_col_to_byte(
        LineCol::new(target.line, target.col),
        &snapshot.text,
        encoding,
    );
    target.span = SourceSpan::point(byte);
}

/// Structural CST/symbol candidate fallback when LSP is unavailable or unconfigured.
/// Explicitly tagged `NavigationConfidence::SyntaxCandidate` — never masquerades as semantic resolution.
pub fn find_syntax_candidates(
    snapshot: &SourceSnapshot,
    analysis: &AnalysisSnapshot,
    path: &Path,
    byte_offset: usize,
) -> Vec<NavigationTarget> {
    let text = snapshot.text.as_str();
    let Some(ident) = identifier_at_byte(&text, byte_offset) else {
        return Vec::new();
    };
    analysis
        .symbols
        .symbols()
        .iter()
        .filter(|sym| sym.name == ident)
        .map(|sym| {
            let lc = snapshot.lines.byte_to_line_col_utf8(sym.selection.start);
            NavigationTarget {
                path: path.to_path_buf(),
                span: sym.selection,
                line: lc.line,
                col: lc.col,
                confidence: NavigationConfidence::SyntaxCandidate,
                label: Some(format!(
                    "{} {} (syntax candidate)",
                    sym.kind.badge(),
                    sym.name
                )),
            }
        })
        .collect()
}

pub fn identifier_at_byte(text: &str, byte_offset: usize) -> Option<&str> {
    if text.is_empty() {
        return None;
    }
    let bytes = text.as_bytes();
    let mut pos = byte_offset.min(bytes.len().saturating_sub(1));
    let is_ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    if !is_ident(bytes[pos]) {
        if pos > 0 && is_ident(bytes[pos - 1]) {
            pos -= 1;
        } else {
            return None;
        }
    }
    let mut start = pos;
    while start > 0 && is_ident(bytes[start - 1]) {
        start -= 1;
    }
    let mut end = pos + 1;
    while end < bytes.len() && is_ident(bytes[end]) {
        end += 1;
    }
    (start < end).then(|| &text[start..end])
}
