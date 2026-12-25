//! Strict RFC 8259 JSON parser, arena tree model, RFC 6901 JSON Pointer, and
//! token-preserving whitespace-only lossless formatter (NO `serde_json::Value` round-trip).

use std::collections::HashMap;

use snaildock_document::{
    CancellationToken, Diagnostic, DiagnosticSeverity, NewlineStyle, ResourceBudget, Revision,
    SourceSpan,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct JsonNodeId(pub usize);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JsonTokenKind {
    LBrace,
    RBrace,
    LBracket,
    RBracket,
    Colon,
    Comma,
    String,
    Number,
    True,
    False,
    Null,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct JsonToken {
    pub kind: JsonTokenKind,
    pub span: SourceSpan,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JsonScalarKind {
    String,
    Number,
    Bool,
    Null,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JsonMember {
    pub key_lexeme: SourceSpan,
    pub key_decoded: Option<String>,
    /// 0-based duplicate key occurrence within the enclosing object.
    pub occurrence: u32,
    pub is_duplicate: bool,
    pub value: JsonNodeId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum JsonKind {
    Object(Vec<JsonMember>),
    Array(Vec<JsonNodeId>),
    Scalar {
        kind: JsonScalarKind,
        raw: SourceSpan,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JsonNode {
    pub id: JsonNodeId,
    pub parent: Option<JsonNodeId>,
    pub span: SourceSpan,
    pub kind: JsonKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JsonPointerInfo {
    /// Standard RFC 6901 JSON Pointer (`~` escaped as `~0`, `/` as `~1`).
    pub rfc6901: String,
    /// True when any ancestor or target object member is a duplicate key making standard Pointer ambiguous.
    pub ambiguous_duplicate: bool,
    /// Unambiguous internal locator path (includes `#occ` suffix for duplicate keys).
    pub internal_locator: String,
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum JsonParseError {
    #[error("JSON input exceeds budget ({actual_bytes} > {limit_bytes} bytes)")]
    InputBudgetExceeded {
        actual_bytes: usize,
        limit_bytes: usize,
    },
    #[error("JSON nesting depth exceeds budget ({limit}) at byte {offset}")]
    DepthExceeded { limit: usize, offset: usize },
    #[error("JSON node count exceeds budget ({limit}) at byte {offset}")]
    NodeBudgetExceeded { limit: usize, offset: usize },
    #[error("cancelled")]
    Cancelled,
    #[error("invalid JSON at line {line}, col {col} (byte {offset}): {message}")]
    Syntax {
        offset: usize,
        line: usize,
        col: usize,
        span: SourceSpan,
        message: String,
    },
}

/// Arena-backed strict RFC 8259 JSON document preserving exact member order, duplicate keys,
/// and original number/string lexemes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsonDocument {
    pub nodes: Vec<JsonNode>,
    pub root: JsonNodeId,
    pub tokens: Vec<JsonToken>,
    pub warnings: Vec<Diagnostic>,
}

impl JsonDocument {
    pub fn node(&self, id: JsonNodeId) -> &JsonNode {
        &self.nodes[id.0]
    }

    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    /// Deepest JSON node containing `byte_offset` in raw source coordinates.
    pub fn node_at_byte(&self, byte_offset: usize) -> Option<JsonNodeId> {
        let mut cur = self.root;
        if !self.node(cur).span.contains_inclusive(byte_offset) {
            return None;
        }
        loop {
            let next = match &self.node(cur).kind {
                JsonKind::Object(members) => members.iter().find_map(|m| {
                    let val_span = self.node(m.value).span;
                    if m.key_lexeme.contains_inclusive(byte_offset)
                        || val_span.contains_inclusive(byte_offset)
                    {
                        Some(m.value)
                    } else {
                        None
                    }
                }),
                JsonKind::Array(items) => items
                    .iter()
                    .copied()
                    .find(|&id| self.node(id).span.contains_inclusive(byte_offset)),
                JsonKind::Scalar { .. } => None,
            };
            match next {
                Some(child) if child != cur => cur = child,
                _ => return Some(cur),
            }
        }
    }

    /// Compute standard RFC 6901 JSON Pointer plus explicit duplicate-key disambiguation info.
    pub fn pointer_for_node(&self, target: JsonNodeId, source: &str) -> JsonPointerInfo {
        let mut rfc_segs: Vec<String> = Vec::new();
        let mut int_segs: Vec<String> = Vec::new();
        let mut ambiguous = false;
        let mut cur = target;
        while let Some(parent_id) = self.node(cur).parent {
            match &self.node(parent_id).kind {
                JsonKind::Object(members) => {
                    if let Some(m) = members.iter().find(|m| m.value == cur) {
                        let key = m
                            .key_decoded
                            .as_deref()
                            .unwrap_or_else(|| &source[m.key_lexeme.as_range()]);
                        let esc = escape_json_pointer_token(key);
                        rfc_segs.push(esc.clone());
                        if m.is_duplicate {
                            ambiguous = true;
                            int_segs.push(format!("{esc}#{}", m.occurrence));
                        } else {
                            int_segs.push(esc);
                        }
                    }
                }
                JsonKind::Array(items) => {
                    if let Some(idx) = items.iter().position(|&id| id == cur) {
                        rfc_segs.push(idx.to_string());
                        int_segs.push(idx.to_string());
                    }
                }
                JsonKind::Scalar { .. } => {}
            }
            cur = parent_id;
        }
        rfc_segs.reverse();
        int_segs.reverse();
        let rfc6901 = if rfc_segs.is_empty() {
            String::new()
        } else {
            format!("/{}", rfc_segs.join("/"))
        };
        let internal_locator = if int_segs.is_empty() {
            "/".to_string()
        } else {
            format!("/{}", int_segs.join("/"))
        };
        JsonPointerInfo {
            rfc6901,
            ambiguous_duplicate: ambiguous,
            internal_locator,
        }
    }
}

pub fn escape_json_pointer_token(token: &str) -> String {
    token.replace('~', "~0").replace('/', "~1")
}

/// Strictly tokenize RFC 8259 JSON without recursion, recording exact byte spans and interop warnings.
pub fn tokenize_strict_json(
    source: &str,
    budget: &ResourceBudget,
    cancel: &CancellationToken,
) -> Result<(Vec<JsonToken>, Vec<Diagnostic>), JsonParseError> {
    if source.len() > budget.json_max_input_bytes {
        return Err(JsonParseError::InputBudgetExceeded {
            actual_bytes: source.len(),
            limit_bytes: budget.json_max_input_bytes,
        });
    }

    let bytes = source.as_bytes();
    let mut tokens = Vec::with_capacity((bytes.len() / 6).max(8));
    let mut warnings = Vec::new();
    let mut i = 0usize;
    let mut line = 1usize;
    let mut line_start = 0usize;

    let make_err =
        |offset: usize, line: usize, line_start: usize, msg: String| JsonParseError::Syntax {
            offset,
            line,
            col: offset.saturating_sub(line_start) + 1,
            span: SourceSpan::new(offset, (offset + 1).min(bytes.len())),
            message: msg,
        };

    while i < bytes.len() {
        if (tokens.len() & 4095) == 0 && cancel.is_cancelled() {
            return Err(JsonParseError::Cancelled);
        }
        match bytes[i] {
            b' ' | b'\t' | b'\r' => {
                i += 1;
            }
            b'\n' => {
                i += 1;
                line += 1;
                line_start = i;
            }
            b'{' => {
                tokens.push(JsonToken {
                    kind: JsonTokenKind::LBrace,
                    span: SourceSpan::new(i, i + 1),
                });
                i += 1;
            }
            b'}' => {
                tokens.push(JsonToken {
                    kind: JsonTokenKind::RBrace,
                    span: SourceSpan::new(i, i + 1),
                });
                i += 1;
            }
            b'[' => {
                tokens.push(JsonToken {
                    kind: JsonTokenKind::LBracket,
                    span: SourceSpan::new(i, i + 1),
                });
                i += 1;
            }
            b']' => {
                tokens.push(JsonToken {
                    kind: JsonTokenKind::RBracket,
                    span: SourceSpan::new(i, i + 1),
                });
                i += 1;
            }
            b':' => {
                tokens.push(JsonToken {
                    kind: JsonTokenKind::Colon,
                    span: SourceSpan::new(i, i + 1),
                });
                i += 1;
            }
            b',' => {
                tokens.push(JsonToken {
                    kind: JsonTokenKind::Comma,
                    span: SourceSpan::new(i, i + 1),
                });
                i += 1;
            }
            b'"' => {
                let start = i;
                i += 1;
                let mut closed = false;
                let mut prev_high_surrogate = false;
                while i < bytes.len() {
                    let b = bytes[i];
                    if b == b'"' {
                        if prev_high_surrogate {
                            warnings.push(Diagnostic::warning(
                                "json",
                                "unpaired UTF-16 high surrogate escape preserved verbatim",
                                Some(SourceSpan::new(start, i + 1)),
                            ));
                        }
                        i += 1;
                        closed = true;
                        break;
                    }
                    if b < 0x20 {
                        return Err(make_err(
                            i,
                            line,
                            line_start,
                            format!("unescaped control character 0x{b:02X} in string"),
                        ));
                    }
                    if b == b'\\' {
                        i += 1;
                        if i >= bytes.len() {
                            return Err(make_err(
                                start,
                                line,
                                line_start,
                                "unterminated escape sequence in string".into(),
                            ));
                        }
                        match bytes[i] {
                            b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => {
                                if prev_high_surrogate {
                                    warnings.push(Diagnostic::warning(
                                        "json",
                                        "unpaired UTF-16 high surrogate escape preserved verbatim",
                                        Some(SourceSpan::new(start, i + 1)),
                                    ));
                                    prev_high_surrogate = false;
                                }
                                i += 1;
                            }
                            b'u' => {
                                if i + 4 >= bytes.len() {
                                    return Err(make_err(
                                        i,
                                        line,
                                        line_start,
                                        "incomplete \\uXXXX escape".into(),
                                    ));
                                }
                                let hex = &bytes[i + 1..i + 5];
                                if !hex.iter().all(u8::is_ascii_hexdigit) {
                                    return Err(make_err(
                                        i,
                                        line,
                                        line_start,
                                        "invalid hex digit in \\uXXXX escape".into(),
                                    ));
                                }
                                let code = u16::from_str_radix(
                                    std::str::from_utf8(hex).unwrap_or("0"),
                                    16,
                                )
                                .unwrap_or(0);
                                let is_high = (0xD800..=0xDBFF).contains(&code);
                                let is_low = (0xDC00..=0xDFFF).contains(&code);
                                if prev_high_surrogate && !is_low {
                                    warnings.push(Diagnostic::warning(
                                        "json",
                                        "unpaired UTF-16 high surrogate escape preserved verbatim",
                                        Some(SourceSpan::new(start, i + 5)),
                                    ));
                                    prev_high_surrogate = is_high;
                                } else if !prev_high_surrogate && is_low {
                                    warnings.push(Diagnostic::warning(
                                        "json",
                                        "unpaired UTF-16 low surrogate escape preserved verbatim",
                                        Some(SourceSpan::new(start, i + 5)),
                                    ));
                                } else if is_high {
                                    prev_high_surrogate = true;
                                } else {
                                    prev_high_surrogate = false;
                                }
                                i += 5;
                            }
                            other => {
                                return Err(make_err(
                                    i,
                                    line,
                                    line_start,
                                    format!("invalid string escape `\\{}`", other as char),
                                ));
                            }
                        }
                    } else {
                        if prev_high_surrogate {
                            warnings.push(Diagnostic::warning(
                                "json",
                                "unpaired UTF-16 high surrogate escape preserved verbatim",
                                Some(SourceSpan::new(start, i + 1)),
                            ));
                            prev_high_surrogate = false;
                        }
                        i += 1;
                    }
                }
                if !closed {
                    return Err(make_err(
                        start,
                        line,
                        line_start,
                        "unterminated string literal".into(),
                    ));
                }
                tokens.push(JsonToken {
                    kind: JsonTokenKind::String,
                    span: SourceSpan::new(start, i),
                });
            }
            b'-' | b'0'..=b'9' => {
                let start = i;
                if bytes[i] == b'-' {
                    i += 1;
                    if i >= bytes.len() || !bytes[i].is_ascii_digit() {
                        return Err(make_err(
                            start,
                            line,
                            line_start,
                            "expected digit after '-'".into(),
                        ));
                    }
                }
                if bytes[i] == b'0' {
                    i += 1;
                    if i < bytes.len() && bytes[i].is_ascii_digit() {
                        return Err(make_err(
                            i,
                            line,
                            line_start,
                            "leading zeros are not allowed in RFC 8259 JSON".into(),
                        ));
                    }
                } else {
                    while i < bytes.len() && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                }
                if i < bytes.len() && bytes[i] == b'.' {
                    i += 1;
                    if i >= bytes.len() || !bytes[i].is_ascii_digit() {
                        return Err(make_err(
                            i,
                            line,
                            line_start,
                            "expected fractional digit after '.'".into(),
                        ));
                    }
                    while i < bytes.len() && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                }
                if i < bytes.len() && matches!(bytes[i], b'e' | b'E') {
                    i += 1;
                    if i < bytes.len() && matches!(bytes[i], b'+' | b'-') {
                        i += 1;
                    }
                    if i >= bytes.len() || !bytes[i].is_ascii_digit() {
                        return Err(make_err(
                            i,
                            line,
                            line_start,
                            "expected exponent digit".into(),
                        ));
                    }
                    while i < bytes.len() && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                }
                tokens.push(JsonToken {
                    kind: JsonTokenKind::Number,
                    span: SourceSpan::new(start, i),
                });
            }
            b't' if bytes[i..].starts_with(b"true") => {
                tokens.push(JsonToken {
                    kind: JsonTokenKind::True,
                    span: SourceSpan::new(i, i + 4),
                });
                i += 4;
            }
            b'f' if bytes[i..].starts_with(b"false") => {
                tokens.push(JsonToken {
                    kind: JsonTokenKind::False,
                    span: SourceSpan::new(i, i + 5),
                });
                i += 5;
            }
            b'n' if bytes[i..].starts_with(b"null") => {
                tokens.push(JsonToken {
                    kind: JsonTokenKind::Null,
                    span: SourceSpan::new(i, i + 4),
                });
                i += 4;
            }
            b'/' if bytes.get(i + 1) == Some(&b'/') || bytes.get(i + 1) == Some(&b'*') => {
                return Err(make_err(
                    i,
                    line,
                    line_start,
                    "comments are not valid in strict RFC 8259 JSON".into(),
                ));
            }
            other => {
                return Err(make_err(
                    i,
                    line,
                    line_start,
                    format!("unexpected character `{}`", other as char),
                ));
            }
        }
    }

    Ok((tokens, warnings))
}

/// Strictly parse RFC 8259 JSON iteratively (no stack overflow on deep nesting).
pub fn parse_strict_json(
    source: &str,
    budget: &ResourceBudget,
    cancel: &CancellationToken,
) -> Result<JsonDocument, JsonParseError> {
    let (tokens, mut warnings) = tokenize_strict_json(source, budget, cancel)?;
    if tokens.is_empty() {
        return Err(JsonParseError::Syntax {
            offset: 0,
            line: 1,
            col: 1,
            span: SourceSpan::point(0),
            message: "empty JSON document".into(),
        });
    }

    enum Frame {
        Object {
            node_id: JsonNodeId,
            start_byte: usize,
            members: Vec<JsonMember>,
            seen_keys: HashMap<String, u32>,
            pending_key: Option<(SourceSpan, Option<String>)>,
            expect: ObjExpect,
        },
        Array {
            node_id: JsonNodeId,
            start_byte: usize,
            items: Vec<JsonNodeId>,
            expect: ArrExpect,
        },
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum ObjExpect {
        KeyOrClose,
        KeyOnly,
        Colon,
        Value,
        CommaOrClose,
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum ArrExpect {
        ValueOrClose,
        ValueOnly,
        CommaOrClose,
    }

    let line_col_at = |offset: usize| -> (usize, usize) {
        let mut line = 1usize;
        let mut col = 1usize;
        for &b in &source.as_bytes()[..offset.min(source.len())] {
            if b == b'\n' {
                line += 1;
                col = 1;
            } else {
                col += 1;
            }
        }
        (line, col)
    };

    let syntax_err = |span: SourceSpan, msg: &str| {
        let (line, col) = line_col_at(span.start);
        JsonParseError::Syntax {
            offset: span.start,
            line,
            col,
            span,
            message: msg.to_string(),
        }
    };

    let mut nodes: Vec<JsonNode> = Vec::new();
    let mut stack: Vec<Frame> = Vec::new();
    let mut root_id: Option<JsonNodeId> = None;

    let attach_value = |stack: &mut Vec<Frame>,
                        nodes: &mut [JsonNode],
                        root_id: &mut Option<JsonNodeId>,
                        val_id: JsonNodeId,
                        warnings: &mut Vec<Diagnostic>,
                        span: SourceSpan|
     -> Result<(), JsonParseError> {
        match stack.last_mut() {
            None => {
                if root_id.is_some() {
                    return Err(syntax_err(span, "unexpected trailing JSON value"));
                }
                *root_id = Some(val_id);
                Ok(())
            }
            Some(Frame::Object {
                node_id,
                members,
                seen_keys,
                pending_key,
                expect,
                ..
            }) => {
                if *expect != ObjExpect::Value {
                    return Err(syntax_err(span, "unexpected value inside object"));
                }
                let (key_lexeme, key_decoded) = pending_key
                    .take()
                    .ok_or_else(|| syntax_err(span, "missing object key"))?;
                let key_for_dup = key_decoded
                    .clone()
                    .unwrap_or_else(|| source[key_lexeme.as_range()].to_string());
                let occ_entry = seen_keys.entry(key_for_dup.clone()).or_insert(0);
                let occurrence = *occ_entry;
                *occ_entry += 1;
                let is_duplicate = occurrence > 0;
                if is_duplicate {
                    // Mark first member with same key as duplicate too so pointer ambiguity is clear.
                    if let Some(first) = members.iter_mut().find(|m| {
                        m.key_decoded
                            .as_deref()
                            .unwrap_or_else(|| &source[m.key_lexeme.as_range()])
                            == key_for_dup
                    }) {
                        first.is_duplicate = true;
                    }
                    warnings.push(Diagnostic {
                        span: Some(key_lexeme),
                        severity: DiagnosticSeverity::Warning,
                        code: Some("duplicate_key".into()),
                        message: format!(
                            "duplicate object key `{key_for_dup}` (occurrence #{})",
                            occurrence + 1
                        ),
                        source: "json".into(),
                    });
                }
                nodes[val_id.0].parent = Some(*node_id);
                members.push(JsonMember {
                    key_lexeme,
                    key_decoded,
                    occurrence,
                    is_duplicate,
                    value: val_id,
                });
                *expect = ObjExpect::CommaOrClose;
                Ok(())
            }
            Some(Frame::Array {
                node_id,
                items,
                expect,
                ..
            }) => {
                if !matches!(*expect, ArrExpect::ValueOrClose | ArrExpect::ValueOnly) {
                    return Err(syntax_err(span, "expected ',' or ']' in array"));
                }
                nodes[val_id.0].parent = Some(*node_id);
                items.push(val_id);
                *expect = ArrExpect::CommaOrClose;
                Ok(())
            }
        }
    };

    for (tok_idx, &tok) in tokens.iter().enumerate() {
        if (tok_idx & 4095) == 0 && cancel.is_cancelled() {
            return Err(JsonParseError::Cancelled);
        }
        if root_id.is_some() && stack.is_empty() {
            return Err(syntax_err(
                tok.span,
                "unexpected trailing token after JSON root",
            ));
        }

        // Handle structural punctuation expected by top frame first.
        match stack.last_mut() {
            Some(Frame::Object {
                expect,
                pending_key,
                ..
            }) => match (*expect, tok.kind) {
                (ObjExpect::KeyOrClose, JsonTokenKind::RBrace)
                | (ObjExpect::CommaOrClose, JsonTokenKind::RBrace) => {
                    let Some(Frame::Object {
                        node_id,
                        start_byte,
                        members,
                        ..
                    }) = stack.pop()
                    else {
                        unreachable!()
                    };
                    nodes[node_id.0].span = SourceSpan::new(start_byte, tok.span.end);
                    nodes[node_id.0].kind = JsonKind::Object(members);
                    continue;
                }
                (ObjExpect::KeyOnly, JsonTokenKind::RBrace) => {
                    return Err(syntax_err(
                        tok.span,
                        "trailing comma is not valid in strict RFC 8259 JSON",
                    ));
                }
                (ObjExpect::KeyOrClose | ObjExpect::KeyOnly, JsonTokenKind::String) => {
                    let decoded = decode_json_string(&source[tok.span.as_range()]).ok();
                    *pending_key = Some((tok.span, decoded));
                    *expect = ObjExpect::Colon;
                    continue;
                }
                (ObjExpect::Colon, JsonTokenKind::Colon) => {
                    *expect = ObjExpect::Value;
                    continue;
                }
                (ObjExpect::CommaOrClose, JsonTokenKind::Comma) => {
                    *expect = ObjExpect::KeyOnly;
                    continue;
                }
                (ObjExpect::Value, _) => {
                    // Fall through to parse value
                }
                _ => {
                    return Err(syntax_err(tok.span, "unexpected token in JSON object"));
                }
            },
            Some(Frame::Array { expect, .. }) => match (*expect, tok.kind) {
                (ArrExpect::ValueOrClose | ArrExpect::CommaOrClose, JsonTokenKind::RBracket) => {
                    let Some(Frame::Array {
                        node_id,
                        start_byte,
                        items,
                        ..
                    }) = stack.pop()
                    else {
                        unreachable!()
                    };
                    nodes[node_id.0].span = SourceSpan::new(start_byte, tok.span.end);
                    nodes[node_id.0].kind = JsonKind::Array(items);
                    continue;
                }
                (ArrExpect::ValueOnly, JsonTokenKind::RBracket) => {
                    return Err(syntax_err(
                        tok.span,
                        "trailing comma is not valid in strict RFC 8259 JSON",
                    ));
                }
                (ArrExpect::CommaOrClose, JsonTokenKind::Comma) => {
                    *expect = ArrExpect::ValueOnly;
                    continue;
                }
                (ArrExpect::ValueOrClose | ArrExpect::ValueOnly, _) => {
                    // Fall through to parse value
                }
                _ => {
                    return Err(syntax_err(tok.span, "unexpected token in JSON array"));
                }
            },
            None => {}
        }

        // Parse a value token.
        if nodes.len() >= budget.json_max_nodes {
            return Err(JsonParseError::NodeBudgetExceeded {
                limit: budget.json_max_nodes,
                offset: tok.span.start,
            });
        }

        match tok.kind {
            JsonTokenKind::LBrace => {
                if stack.len() + 1 > budget.json_max_depth {
                    return Err(JsonParseError::DepthExceeded {
                        limit: budget.json_max_depth,
                        offset: tok.span.start,
                    });
                }
                let id = JsonNodeId(nodes.len());
                nodes.push(JsonNode {
                    id,
                    parent: None,
                    span: tok.span,
                    kind: JsonKind::Object(Vec::new()),
                });
                attach_value(
                    &mut stack,
                    &mut nodes,
                    &mut root_id,
                    id,
                    &mut warnings,
                    tok.span,
                )?;
                stack.push(Frame::Object {
                    node_id: id,
                    start_byte: tok.span.start,
                    members: Vec::new(),
                    seen_keys: HashMap::new(),
                    pending_key: None,
                    expect: ObjExpect::KeyOrClose,
                });
            }
            JsonTokenKind::LBracket => {
                if stack.len() + 1 > budget.json_max_depth {
                    return Err(JsonParseError::DepthExceeded {
                        limit: budget.json_max_depth,
                        offset: tok.span.start,
                    });
                }
                let id = JsonNodeId(nodes.len());
                nodes.push(JsonNode {
                    id,
                    parent: None,
                    span: tok.span,
                    kind: JsonKind::Array(Vec::new()),
                });
                attach_value(
                    &mut stack,
                    &mut nodes,
                    &mut root_id,
                    id,
                    &mut warnings,
                    tok.span,
                )?;
                stack.push(Frame::Array {
                    node_id: id,
                    start_byte: tok.span.start,
                    items: Vec::new(),
                    expect: ArrExpect::ValueOrClose,
                });
            }
            JsonTokenKind::String
            | JsonTokenKind::Number
            | JsonTokenKind::True
            | JsonTokenKind::False
            | JsonTokenKind::Null => {
                let kind = match tok.kind {
                    JsonTokenKind::String => JsonScalarKind::String,
                    JsonTokenKind::Number => JsonScalarKind::Number,
                    JsonTokenKind::True | JsonTokenKind::False => JsonScalarKind::Bool,
                    JsonTokenKind::Null => JsonScalarKind::Null,
                    _ => unreachable!(),
                };
                let id = JsonNodeId(nodes.len());
                nodes.push(JsonNode {
                    id,
                    parent: None,
                    span: tok.span,
                    kind: JsonKind::Scalar {
                        kind,
                        raw: tok.span,
                    },
                });
                attach_value(
                    &mut stack,
                    &mut nodes,
                    &mut root_id,
                    id,
                    &mut warnings,
                    tok.span,
                )?;
            }
            _ => {
                return Err(syntax_err(tok.span, "expected JSON value"));
            }
        }
    }

    if !stack.is_empty() {
        let eof = source.len();
        return Err(syntax_err(
            SourceSpan::point(eof),
            "unexpected end of JSON input (unclosed object or array)",
        ));
    }

    let root =
        root_id.ok_or_else(|| syntax_err(SourceSpan::point(0), "missing JSON root value"))?;
    Ok(JsonDocument {
        nodes,
        root,
        tokens,
        warnings,
    })
}

/// Decode a valid RFC 8259 JSON string lexeme (including surrounding quotes) for "Copy Decoded Text".
pub fn decode_json_string(raw_lexeme: &str) -> Result<String, String> {
    serde_json::from_str::<String>(raw_lexeme).map_err(|e| e.to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum IndentStyle {
    Spaces(usize),
    Tab,
}

impl Default for IndentStyle {
    fn default() -> Self {
        Self::Spaces(2)
    }
}

impl IndentStyle {
    fn push_indent(self, out: &mut String, depth: usize) {
        match self {
            Self::Spaces(n) => {
                for _ in 0..(n * depth) {
                    out.push(' ');
                }
            }
            Self::Tab => {
                for _ in 0..depth {
                    out.push('\t');
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PrettyTokenPair {
    pub raw: SourceSpan,
    pub pretty: SourceSpan,
}

/// Exact bidirectional token-level coordinate map between Raw JSON and Pretty JSON.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PrettySourceMapping {
    pairs: Vec<PrettyTokenPair>,
}

impl PrettySourceMapping {
    pub fn pretty_to_raw(&self, pretty_byte: usize) -> Option<SourceSpan> {
        if self.pairs.is_empty() {
            return None;
        }
        let idx = self.pairs.partition_point(|p| p.pretty.end <= pretty_byte);
        self.pairs
            .get(idx)
            .or_else(|| self.pairs.last())
            .map(|p| p.raw)
    }

    pub fn raw_to_pretty(&self, raw_byte: usize) -> Option<SourceSpan> {
        if self.pairs.is_empty() {
            return None;
        }
        let idx = self.pairs.partition_point(|p| p.raw.end <= raw_byte);
        self.pairs
            .get(idx)
            .or_else(|| self.pairs.last())
            .map(|p| p.pretty)
    }

    pub fn pairs(&self) -> &[PrettyTokenPair] {
        &self.pairs
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormatProposal {
    pub base_revision: Revision,
    pub formatted_text: String,
    pub is_noop: bool,
    /// Separate apply capacity check (Doc 06 §5.3): preview can succeed while apply is disabled.
    pub can_apply_to_draft: bool,
    pub apply_disabled_reason: Option<String>,
    pub mapping: PrettySourceMapping,
    pub warnings: Vec<Diagnostic>,
    pub token_verified: bool,
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum JsonFormatError {
    #[error(transparent)]
    Parse(#[from] JsonParseError),
    #[error("formatted output exceeds preview budget ({actual_bytes} > {limit_bytes} bytes)")]
    OutputBudgetExceeded {
        actual_bytes: usize,
        limit_bytes: usize,
    },
    #[error("internal invariant failed: formatted token stream diverged from original source")]
    TokenVerificationFailed,
}

/// Whitespace-only lossless JSON formatter. Never deserializes numbers, never sorts/drops keys,
/// never rewrites string escapes, and verifies token-by-token byte equality before returning.
pub fn format_json_strict(
    source: &str,
    base_revision: Revision,
    indent: IndentStyle,
    newline: NewlineStyle,
    preserve_trailing_newline: bool,
    budget: &ResourceBudget,
    cancel: &CancellationToken,
) -> Result<(JsonDocument, FormatProposal), JsonFormatError> {
    let doc = parse_strict_json(source, budget, cancel)?;
    let eol = match newline {
        NewlineStyle::Crlf => "\r\n",
        _ => "\n",
    };

    let mut out =
        String::with_capacity((source.len() * 3 / 2).min(budget.json_preview_max_output_bytes));
    let mut pairs = Vec::with_capacity(doc.tokens.len());
    let mut depth = 0usize;
    let tokens = &doc.tokens;

    for (idx, &tok) in tokens.iter().enumerate() {
        if (idx & 4095) == 0 && cancel.is_cancelled() {
            return Err(JsonFormatError::Parse(JsonParseError::Cancelled));
        }
        let next_kind = tokens.get(idx + 1).map(|t| t.kind);
        let raw_slice = &source[tok.span.as_range()];

        match tok.kind {
            JsonTokenKind::LBrace | JsonTokenKind::LBracket => {
                let p_start = out.len();
                out.push_str(raw_slice);
                pairs.push(PrettyTokenPair {
                    raw: tok.span,
                    pretty: SourceSpan::new(p_start, out.len()),
                });
                let empty_container = matches!(
                    (tok.kind, next_kind),
                    (JsonTokenKind::LBrace, Some(JsonTokenKind::RBrace))
                        | (JsonTokenKind::LBracket, Some(JsonTokenKind::RBracket))
                );
                if !empty_container {
                    depth += 1;
                    out.push_str(eol);
                    indent.push_indent(&mut out, depth);
                }
            }
            JsonTokenKind::RBrace | JsonTokenKind::RBracket => {
                let prev_kind = idx
                    .checked_sub(1)
                    .and_then(|p| tokens.get(p))
                    .map(|t| t.kind);
                let empty_container = matches!(
                    (prev_kind, tok.kind),
                    (Some(JsonTokenKind::LBrace), JsonTokenKind::RBrace)
                        | (Some(JsonTokenKind::LBracket), JsonTokenKind::RBracket)
                );
                if !empty_container {
                    depth = depth.saturating_sub(1);
                    out.push_str(eol);
                    indent.push_indent(&mut out, depth);
                }
                let p_start = out.len();
                out.push_str(raw_slice);
                pairs.push(PrettyTokenPair {
                    raw: tok.span,
                    pretty: SourceSpan::new(p_start, out.len()),
                });
            }
            JsonTokenKind::Colon => {
                let p_start = out.len();
                out.push_str(raw_slice);
                pairs.push(PrettyTokenPair {
                    raw: tok.span,
                    pretty: SourceSpan::new(p_start, out.len()),
                });
                out.push(' ');
            }
            JsonTokenKind::Comma => {
                let p_start = out.len();
                out.push_str(raw_slice);
                pairs.push(PrettyTokenPair {
                    raw: tok.span,
                    pretty: SourceSpan::new(p_start, out.len()),
                });
                out.push_str(eol);
                indent.push_indent(&mut out, depth);
            }
            JsonTokenKind::String
            | JsonTokenKind::Number
            | JsonTokenKind::True
            | JsonTokenKind::False
            | JsonTokenKind::Null => {
                let p_start = out.len();
                out.push_str(raw_slice);
                pairs.push(PrettyTokenPair {
                    raw: tok.span,
                    pretty: SourceSpan::new(p_start, out.len()),
                });
            }
        }

        if out.len() > budget.json_preview_max_output_bytes {
            return Err(JsonFormatError::OutputBudgetExceeded {
                actual_bytes: out.len(),
                limit_bytes: budget.json_preview_max_output_bytes,
            });
        }
    }

    if preserve_trailing_newline && source.ends_with('\n') && !out.ends_with('\n') {
        out.push_str(eol);
    }

    // Strict post-format invariant: verify every non-whitespace token kind + raw bytes match 100%!
    let mut verify_budget = *budget;
    verify_budget.json_max_input_bytes = budget.json_preview_max_output_bytes;
    let (pretty_tokens, _) = tokenize_strict_json(&out, &verify_budget, cancel)?;
    if pretty_tokens.len() != tokens.len() {
        return Err(JsonFormatError::TokenVerificationFailed);
    }
    for (orig, fmt) in tokens.iter().zip(pretty_tokens.iter()) {
        if orig.kind != fmt.kind || source[orig.span.as_range()] != out[fmt.span.as_range()] {
            return Err(JsonFormatError::TokenVerificationFailed);
        }
    }

    let is_noop = out == source;
    let (can_apply_to_draft, apply_disabled_reason) =
        if out.len() > budget.json_apply_max_output_bytes {
            (
                false,
                Some(format!(
                "formatted JSON ({} bytes) exceeds draft/recovery capacity ({} bytes); use Save As",
                out.len(),
                budget.json_apply_max_output_bytes
            )),
            )
        } else {
            (true, None)
        };

    let proposal = FormatProposal {
        base_revision,
        formatted_text: out,
        is_noop,
        can_apply_to_draft,
        apply_disabled_reason,
        mapping: PrettySourceMapping { pairs },
        warnings: doc.warnings.clone(),
        token_verified: true,
    };

    Ok((doc, proposal))
}
