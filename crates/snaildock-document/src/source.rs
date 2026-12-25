use std::borrow::Cow;
use std::fmt;
use std::ops::Range;
use std::sync::Arc;

use ropey::Rope;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use unicode_segmentation::UnicodeSegmentation;

use crate::navigation::Affinity;
use crate::session::{DocumentId, DocumentScope, Revision};

/// Half-open UTF-8 byte offset span `[start, end)` in logical document text.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct SourceSpan {
    pub start: usize,
    pub end: usize,
}

impl SourceSpan {
    pub const fn new(start: usize, end: usize) -> Self {
        if start <= end {
            Self { start, end }
        } else {
            Self {
                start: end,
                end: start,
            }
        }
    }

    pub const fn point(offset: usize) -> Self {
        Self {
            start: offset,
            end: offset,
        }
    }

    pub const fn len(self) -> usize {
        self.end.saturating_sub(self.start)
    }

    pub const fn is_empty(self) -> bool {
        self.start >= self.end
    }

    pub const fn contains(self, offset: usize) -> bool {
        offset >= self.start && offset < self.end
    }

    pub const fn contains_inclusive(self, offset: usize) -> bool {
        offset >= self.start && offset <= self.end
    }

    pub const fn overlaps(self, other: Self) -> bool {
        self.start < other.end && other.start < self.end
    }

    pub fn intersect(self, other: Self) -> Option<Self> {
        let start = self.start.max(other.start);
        let end = self.end.min(other.end);
        (start <= end).then_some(Self { start, end })
    }

    pub fn clamp(self, max_len: usize) -> Self {
        Self::new(self.start.min(max_len), self.end.min(max_len))
    }

    pub const fn as_range(self) -> Range<usize> {
        self.start..self.end
    }
}

impl From<Range<usize>> for SourceSpan {
    fn from(r: Range<usize>) -> Self {
        Self::new(r.start, r.end)
    }
}

/// 0-based UTF-8 byte position in logical document text.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct SourcePosition {
    pub byte: usize,
}

impl SourcePosition {
    pub const fn new(byte: usize) -> Self {
        Self { byte }
    }
}

/// 0-based internal line and column coordinates.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct LineCol {
    pub line: usize,
    pub col: usize,
}

impl LineCol {
    pub const fn new(line: usize, col: usize) -> Self {
        Self { line, col }
    }

    /// 1-based user-facing line number.
    pub const fn display_line(self) -> usize {
        self.line + 1
    }

    /// 1-based user-facing column number.
    pub const fn display_col(self) -> usize {
        self.col + 1
    }
}

/// Negotiated position encoding (e.g. LSP UTF-16 default vs UTF-8/UTF-32).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PositionEncoding {
    Utf8,
    #[default]
    Utf16,
    Utf32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NewlineStyle {
    #[default]
    Lf,
    Crlf,
    Cr,
    Mixed,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceEncoding {
    #[default]
    Utf8,
    Utf8Bom,
    Utf16Le,
    Utf16Be,
    InvalidUtf8,
    Binary,
}

impl SourceEncoding {
    pub const fn is_losslessly_editable(self) -> bool {
        matches!(self, Self::Utf8 | Self::Utf8Bom)
    }

    pub const fn bom_byte_len(self) -> usize {
        match self {
            Self::Utf8Bom => 3,
            Self::Utf16Le | Self::Utf16Be => 2,
            _ => 0,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Utf8 => "UTF-8",
            Self::Utf8Bom => "UTF-8 BOM",
            Self::Utf16Le => "UTF-16 LE",
            Self::Utf16Be => "UTF-16 BE",
            Self::InvalidUtf8 => "Non-UTF-8",
            Self::Binary => "Binary",
        }
    }
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum EncodingError {
    #[error("refusing to overwrite file from truncated preview buffer")]
    TruncatedSource,
    #[error("encoding {0:?} is read-only and cannot be saved without explicit transcoding")]
    UnsupportedWriteEncoding(SourceEncoding),
}

/// Preserved disk encoding and EOL metadata so reading/editing never silently corrupts bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct EncodingMetadata {
    pub encoding: SourceEncoding,
    pub newline: NewlineStyle,
    pub has_trailing_newline: bool,
    pub raw_byte_len: usize,
    pub truncated: bool,
}

impl EncodingMetadata {
    pub fn detect_from_bytes(raw: &[u8], truncated: bool) -> (Self, String) {
        let raw_byte_len = raw.len();
        let probe = &raw[..raw.len().min(8192)];

        if raw.starts_with(&[0xFF, 0xFE]) {
            let decoded = decode_utf16(&raw[2..], true);
            let nl = detect_newline_style(&decoded);
            let meta = Self {
                encoding: SourceEncoding::Utf16Le,
                newline: nl,
                has_trailing_newline: decoded.ends_with('\n') || decoded.ends_with('\r'),
                raw_byte_len,
                truncated,
            };
            return (meta, normalize_logical_newlines(&decoded));
        }
        if raw.starts_with(&[0xFE, 0xFF]) {
            let decoded = decode_utf16(&raw[2..], false);
            let nl = detect_newline_style(&decoded);
            let meta = Self {
                encoding: SourceEncoding::Utf16Be,
                newline: nl,
                has_trailing_newline: decoded.ends_with('\n') || decoded.ends_with('\r'),
                raw_byte_len,
                truncated,
            };
            return (meta, normalize_logical_newlines(&decoded));
        }

        if probe.contains(&0) {
            return (
                Self {
                    encoding: SourceEncoding::Binary,
                    newline: NewlineStyle::None,
                    has_trailing_newline: false,
                    raw_byte_len,
                    truncated,
                },
                String::new(),
            );
        }

        let (has_bom, body) = if raw.starts_with(&[0xEF, 0xBB, 0xBF]) {
            (true, &raw[3..])
        } else {
            (false, raw)
        };

        match std::str::from_utf8(body) {
            Ok(valid) => {
                let newline = detect_newline_style(valid);
                let has_trailing_newline = valid.ends_with('\n') || valid.ends_with('\r');
                let logical = normalize_logical_newlines(valid);
                (
                    Self {
                        encoding: if has_bom {
                            SourceEncoding::Utf8Bom
                        } else {
                            SourceEncoding::Utf8
                        },
                        newline,
                        has_trailing_newline,
                        raw_byte_len,
                        truncated,
                    },
                    logical,
                )
            }
            Err(_) => {
                let lossy = String::from_utf8_lossy(body);
                let newline = detect_newline_style(&lossy);
                let has_trailing_newline = lossy.ends_with('\n') || lossy.ends_with('\r');
                let logical = normalize_logical_newlines(&lossy);
                (
                    Self {
                        encoding: SourceEncoding::InvalidUtf8,
                        newline,
                        has_trailing_newline,
                        raw_byte_len,
                        truncated,
                    },
                    logical,
                )
            }
        }
    }

    pub fn utf8_for_text(text: &str) -> Self {
        Self {
            encoding: SourceEncoding::Utf8,
            newline: detect_newline_style(text),
            has_trailing_newline: text.ends_with('\n') || text.ends_with('\r'),
            raw_byte_len: text.len(),
            truncated: false,
        }
    }

    pub const fn is_losslessly_editable(&self) -> bool {
        !self.truncated && self.encoding.is_losslessly_editable()
    }

    /// Encode logical LF-normalized UTF-8 text back to exact disk bytes preserving BOM and EOL.
    pub fn encode_for_disk(&self, logical_utf8: &str) -> Result<Vec<u8>, EncodingError> {
        if self.truncated {
            return Err(EncodingError::TruncatedSource);
        }
        if !self.encoding.is_losslessly_editable() {
            return Err(EncodingError::UnsupportedWriteEncoding(self.encoding));
        }
        let bom_len = self.encoding.bom_byte_len();
        let extra = match self.newline {
            NewlineStyle::Crlf => logical_utf8.bytes().filter(|&b| b == b'\n').count(),
            _ => 0,
        };
        let mut out = Vec::with_capacity(bom_len + logical_utf8.len() + extra);
        if self.encoding == SourceEncoding::Utf8Bom {
            out.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
        }
        match self.newline {
            NewlineStyle::Crlf => {
                let bytes = logical_utf8.as_bytes();
                let mut i = 0;
                while i < bytes.len() {
                    if bytes[i] == b'\n' {
                        if i == 0 || bytes[i - 1] != b'\r' {
                            out.push(b'\r');
                        }
                        out.push(b'\n');
                    } else {
                        out.push(bytes[i]);
                    }
                    i += 1;
                }
            }
            NewlineStyle::Cr => {
                for b in logical_utf8.bytes() {
                    out.push(if b == b'\n' { b'\r' } else { b });
                }
            }
            NewlineStyle::Lf | NewlineStyle::Mixed | NewlineStyle::None => {
                out.extend_from_slice(logical_utf8.as_bytes());
            }
        }
        Ok(out)
    }

    pub const fn newline_label(&self) -> &'static str {
        match self.newline {
            NewlineStyle::Lf | NewlineStyle::None => "LF",
            NewlineStyle::Crlf => "CRLF",
            NewlineStyle::Cr => "CR",
            NewlineStyle::Mixed => "Mixed",
        }
    }
}

fn decode_utf16(bytes: &[u8], little_endian: bool) -> String {
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|pair| {
            if little_endian {
                u16::from_le_bytes([pair[0], pair[1]])
            } else {
                u16::from_be_bytes([pair[0], pair[1]])
            }
        })
        .collect();
    String::from_utf16_lossy(&units)
}

pub fn utf8_floor_char_boundary(bytes: &[u8], max_bytes: usize) -> usize {
    let mut end = bytes.len().min(max_bytes);
    while end > 0 && std::str::from_utf8(&bytes[..end]).is_err() {
        end -= 1;
        if max_bytes.saturating_sub(end) >= 4 {
            break;
        }
    }
    end
}

pub fn detect_newline_style(text: &str) -> NewlineStyle {
    let bytes = text.as_bytes();
    let (mut lf, mut crlf, mut cr) = (0usize, 0usize, 0usize);
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\r' => {
                if bytes.get(i + 1) == Some(&b'\n') {
                    crlf += 1;
                    i += 2;
                    continue;
                }
                cr += 1;
            }
            b'\n' => lf += 1,
            _ => {}
        }
        i += 1;
    }
    match (lf > 0, crlf > 0, cr > 0) {
        (false, false, false) => NewlineStyle::None,
        (true, false, false) => NewlineStyle::Lf,
        (false, true, false) => NewlineStyle::Crlf,
        (false, false, true) => NewlineStyle::Cr,
        _ => NewlineStyle::Mixed,
    }
}

/// Normalize CRLF/CR to LF for logical buffer while preserving exact source bytes when already LF.
fn normalize_logical_newlines(text: &str) -> String {
    if !text.as_bytes().contains(&b'\r') {
        return text.to_string();
    }
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\r' {
            out.push(b'\n');
            if bytes.get(i + 1) == Some(&b'\n') {
                i += 2;
            } else {
                i += 1;
            }
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| text.replace("\r\n", "\n").replace('\r', "\n"))
}

/// SHA-256 content digest for fast dirty/conflict checks without comparing full documents per frame.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct ContentDigest(pub [u8; 32]);

impl ContentDigest {
    pub fn from_bytes(bytes: &[u8]) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        let out = hasher.finalize();
        let mut arr = [0u8; 32];
        arr.copy_from_slice(&out);
        Self(arr)
    }

    pub fn from_rope(rope: &Rope) -> Self {
        let mut hasher = Sha256::new();
        for chunk in rope.chunks() {
            hasher.update(chunk.as_bytes());
        }
        let out = hasher.finalize();
        let mut arr = [0u8; 32];
        arr.copy_from_slice(&out);
        Self(arr)
    }

    pub fn hex(&self) -> String {
        let mut s = String::with_capacity(64);
        for b in self.0 {
            use std::fmt::Write;
            let _ = write!(&mut s, "{b:02x}");
        }
        s
    }
}

impl fmt::Debug for ContentDigest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ContentDigest({}..)", &self.hex()[..12])
    }
}

/// Immutable text storage backed by `Arc<Rope>` plus optional contiguous `Arc<str>` for small files.
#[derive(Clone)]
pub struct ImmutableText {
    rope: Arc<Rope>,
    flat: Option<Arc<str>>,
}

/// Threshold below which we retain a contiguous `Arc<str>` alongside `Rope` for zero-copy slices.
const FLAT_CACHE_LIMIT_BYTES: usize = 2 * 1024 * 1024;

impl ImmutableText {
    pub fn new(text: impl Into<String>) -> Self {
        let s = text.into();
        let rope = Arc::new(Rope::from_str(&s));
        let flat = (s.len() <= FLAT_CACHE_LIMIT_BYTES).then(|| Arc::<str>::from(s));
        Self { rope, flat }
    }

    pub fn from_rope(rope: Rope) -> Self {
        let flat = if rope.len_bytes() <= FLAT_CACHE_LIMIT_BYTES {
            Some(Arc::<str>::from(rope.to_string()))
        } else {
            None
        };
        Self {
            rope: Arc::new(rope),
            flat,
        }
    }

    pub fn rope(&self) -> &Rope {
        &self.rope
    }

    pub fn len_bytes(&self) -> usize {
        self.rope.len_bytes()
    }

    pub fn len_chars(&self) -> usize {
        self.rope.len_chars()
    }

    pub fn is_empty(&self) -> bool {
        self.rope.len_bytes() == 0
    }

    pub fn as_str(&self) -> Cow<'_, str> {
        if let Some(ref flat) = self.flat {
            return Cow::Borrowed(flat);
        }
        if let Some(s) = self.rope.slice(..).as_str() {
            return Cow::Borrowed(s);
        }
        Cow::Owned(self.rope.to_string())
    }

    pub fn slice_bytes(&self, span: SourceSpan) -> Cow<'_, str> {
        let clamped = span.clamp(self.len_bytes());
        if clamped.is_empty() {
            return Cow::Borrowed("");
        }
        if let Some(ref flat) = self.flat {
            if flat.is_char_boundary(clamped.start) && flat.is_char_boundary(clamped.end) {
                return Cow::Borrowed(&flat[clamped.start..clamped.end]);
            }
        }
        let s = self.snap_byte_floor(clamped.start);
        let e = self.snap_byte_ceil(clamped.end).max(s);
        let slice = self.rope.byte_slice(s..e);
        match slice.as_str() {
            Some(borrowed) => Cow::Borrowed(borrowed),
            None => Cow::Owned(slice.to_string()),
        }
    }

    pub fn is_char_boundary(&self, byte: usize) -> bool {
        let len = self.len_bytes();
        if byte == 0 || byte == len {
            return true;
        }
        if byte > len {
            return false;
        }
        (self.rope.byte(byte) & 0xC0) != 0x80
    }

    pub fn snap_byte_floor(&self, byte: usize) -> usize {
        let len = self.len_bytes();
        let mut b = byte.min(len);
        while b > 0 && !self.is_char_boundary(b) {
            b -= 1;
        }
        b
    }

    pub fn snap_byte_ceil(&self, byte: usize) -> usize {
        let len = self.len_bytes();
        let mut b = byte.min(len);
        while b < len && !self.is_char_boundary(b) {
            b += 1;
        }
        b
    }

    pub fn to_owned_string(&self) -> String {
        match &self.flat {
            Some(s) => s.to_string(),
            None => self.rope.to_string(),
        }
    }
}

impl fmt::Debug for ImmutableText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ImmutableText")
            .field("len_bytes", &self.len_bytes())
            .finish()
    }
}

impl PartialEq for ImmutableText {
    fn eq(&self, other: &Self) -> bool {
        self.rope == other.rope
    }
}

impl Eq for ImmutableText {}

/// Fast precomputed line index mapping between UTF-8 bytes, Tree-sitter Points, LSP encodings,
/// grapheme clusters, and disk byte offsets (accounting for BOM and CRLF).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineIndex {
    line_starts: Vec<usize>,
    total_bytes: usize,
}

impl LineIndex {
    pub fn build_from_str(text: &str) -> Self {
        let bytes = text.as_bytes();
        let mut line_starts = Vec::with_capacity(bytes.len() / 48 + 1);
        line_starts.push(0);
        for (idx, &b) in bytes.iter().enumerate() {
            if b == b'\n' {
                line_starts.push(idx + 1);
            }
        }
        Self {
            line_starts,
            total_bytes: bytes.len(),
        }
    }

    pub fn build_from_rope(rope: &Rope) -> Self {
        let mut line_starts = Vec::with_capacity(rope.len_lines().max(1));
        line_starts.push(0);
        let mut offset = 0usize;
        for chunk in rope.chunks() {
            for (idx, &b) in chunk.as_bytes().iter().enumerate() {
                if b == b'\n' {
                    line_starts.push(offset + idx + 1);
                }
            }
            offset += chunk.len();
        }
        Self {
            line_starts,
            total_bytes: rope.len_bytes(),
        }
    }

    pub fn line_count(&self) -> usize {
        self.line_starts.len().max(1)
    }

    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    pub fn line_start_byte(&self, line: usize) -> usize {
        self.line_starts
            .get(line)
            .copied()
            .unwrap_or(self.total_bytes)
    }

    /// Full line byte span including its trailing `\n` (if any).
    pub fn line_full_span(&self, line: usize) -> SourceSpan {
        if line >= self.line_starts.len() {
            return SourceSpan::point(self.total_bytes);
        }
        let start = self.line_starts[line];
        let end = self
            .line_starts
            .get(line + 1)
            .copied()
            .unwrap_or(self.total_bytes);
        SourceSpan::new(start, end)
    }

    /// Content span of a line excluding its trailing `\n` / `\r\n`.
    pub fn line_content_span(&self, line: usize, text: &ImmutableText) -> SourceSpan {
        let full = self.line_full_span(line);
        if full.is_empty() {
            return full;
        }
        let mut end = full.end;
        if end > full.start && text.rope().byte(end - 1) == b'\n' {
            end -= 1;
            if end > full.start && text.rope().byte(end - 1) == b'\r' {
                end -= 1;
            }
        }
        SourceSpan::new(full.start, end)
    }

    /// Convert a 0-based UTF-8 byte offset to 0-based `(line, byte_col)` (matches Tree-sitter Point).
    pub fn byte_to_line_col_utf8(&self, byte: usize) -> LineCol {
        let clamped = byte.min(self.total_bytes);
        let line = match self.line_starts.binary_search(&clamped) {
            Ok(i) => i,
            Err(i) => i.saturating_sub(1),
        };
        let col = clamped.saturating_sub(self.line_starts[line]);
        LineCol::new(line, col)
    }

    /// Convert 0-based `(line, byte_col)` to UTF-8 byte offset, clamped to line content end.
    pub fn line_col_utf8_to_byte(&self, pos: LineCol, text: &ImmutableText) -> usize {
        let line = pos.line.min(self.line_count().saturating_sub(1));
        let span = self.line_content_span(line, text);
        let raw = span.start.saturating_add(pos.col).min(span.end);
        text.snap_byte_floor(raw)
    }

    /// Convert UTF-8 byte offset to 0-based `(line, col)` in the requested position encoding.
    pub fn byte_to_line_col(
        &self,
        byte: usize,
        text: &ImmutableText,
        encoding: PositionEncoding,
    ) -> LineCol {
        let utf8 = self.byte_to_line_col_utf8(byte);
        if encoding == PositionEncoding::Utf8 {
            return utf8;
        }
        let start = self.line_start_byte(utf8.line);
        let end = text.snap_byte_floor(byte.min(self.total_bytes)).max(start);
        let prefix = text.slice_bytes(SourceSpan::new(start, end));
        let col = match encoding {
            PositionEncoding::Utf8 => utf8.col,
            PositionEncoding::Utf16 => prefix.encode_utf16().count(),
            PositionEncoding::Utf32 => prefix.chars().count(),
        };
        LineCol::new(utf8.line, col)
    }

    /// Convert 0-based `(line, col)` in `encoding` back to a valid UTF-8 byte offset.
    pub fn line_col_to_byte(
        &self,
        pos: LineCol,
        text: &ImmutableText,
        encoding: PositionEncoding,
    ) -> usize {
        let line = pos.line.min(self.line_count().saturating_sub(1));
        let span = self.line_content_span(line, text);
        if encoding == PositionEncoding::Utf8 {
            return text.snap_byte_floor(span.start.saturating_add(pos.col).min(span.end));
        }
        let slice = text.slice_bytes(span);
        let mut units = 0usize;
        for (byte_idx, ch) in slice.char_indices() {
            if units >= pos.col {
                return span.start + byte_idx;
            }
            units += match encoding {
                PositionEncoding::Utf8 => ch.len_utf8(),
                PositionEncoding::Utf16 => ch.len_utf16(),
                PositionEncoding::Utf32 => 1,
            };
        }
        span.end
    }

    /// Snap an arbitrary byte offset to a valid Unicode grapheme cluster boundary so UI selection
    /// never splits multi-codepoint emoji or combining marks.
    pub fn snap_to_grapheme_boundary(
        &self,
        byte: usize,
        text: &ImmutableText,
        affinity: Affinity,
    ) -> usize {
        let clamped = byte.min(self.total_bytes);
        let lc = self.byte_to_line_col_utf8(clamped);
        let span = self.line_full_span(lc.line);
        let rel = clamped.saturating_sub(span.start);
        let line = text.slice_bytes(span);
        if rel == 0 || rel >= line.len() {
            return clamped;
        }
        let mut prev = 0usize;
        for (idx, g) in line.grapheme_indices(true) {
            let end = idx + g.len();
            if rel == idx {
                return span.start + idx;
            }
            if rel > idx && rel < end {
                return match affinity {
                    Affinity::Upstream => span.start + idx,
                    Affinity::Downstream => span.start + end,
                };
            }
            prev = end;
        }
        span.start + prev
    }

    /// Convert a logical LF-normalized UTF-8 byte offset into raw disk byte offset (BOM + CRLF).
    pub fn logical_to_disk_byte(&self, logical_byte: usize, meta: &EncodingMetadata) -> usize {
        let clamped = logical_byte.min(self.total_bytes);
        let bom = meta.encoding.bom_byte_len();
        let extra_cr = match meta.newline {
            NewlineStyle::Crlf => self.byte_to_line_col_utf8(clamped).line,
            _ => 0,
        };
        bom + clamped + extra_cr
    }

    /// Convert a raw disk byte offset (for UTF-8 / UTF-8-BOM) into logical UTF-8 byte offset.
    pub fn disk_to_logical_byte(&self, disk_byte: usize, meta: &EncodingMetadata) -> usize {
        let after_bom = disk_byte.saturating_sub(meta.encoding.bom_byte_len());
        match meta.newline {
            NewlineStyle::Crlf => {
                // Binary search the line whose disk start <= after_bom
                let mut lo = 0usize;
                let mut hi = self.line_starts.len();
                while lo + 1 < hi {
                    let mid = lo + (hi - lo) / 2;
                    let mid_disk = self.line_starts[mid] + mid;
                    if mid_disk <= after_bom {
                        lo = mid;
                    } else {
                        hi = mid;
                    }
                }
                let line_disk_start = self.line_starts[lo] + lo;
                let offset_in_line = after_bom.saturating_sub(line_disk_start);
                let line_end = self
                    .line_starts
                    .get(lo + 1)
                    .copied()
                    .unwrap_or(self.total_bytes);
                let line_logical_len = line_end.saturating_sub(self.line_starts[lo]);
                (self.line_starts[lo] + offset_in_line.min(line_logical_len)).min(self.total_bytes)
            }
            _ => after_bom.min(self.total_bytes),
        }
    }
}

/// Ordered delta describing a single text edit applied to a previous snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditDelta {
    pub old_range: SourceSpan,
    pub new_len: usize,
}

impl EditDelta {
    pub fn signed_delta(self) -> isize {
        self.new_len as isize - self.old_range.len() as isize
    }
}

/// Maps byte offsets and spans across a single transaction's ordered edits.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditMap {
    /// Non-overlapping edits sorted by `old_range.start` ascending.
    pub deltas: Vec<EditDelta>,
}

impl EditMap {
    pub fn new(mut deltas: Vec<EditDelta>) -> Self {
        deltas.sort_by_key(|d| (d.old_range.start, d.old_range.end));
        Self { deltas }
    }

    pub fn is_empty(&self) -> bool {
        self.deltas.is_empty()
    }

    /// Project a byte offset from the pre-edit snapshot to the post-edit snapshot.
    pub fn map_offset(&self, offset: usize, affinity: Affinity) -> usize {
        let mut shift: isize = 0;
        for d in &self.deltas {
            if offset < d.old_range.start {
                break;
            }
            if offset >= d.old_range.end {
                shift += d.signed_delta();
            } else {
                // Inside deleted/replaced span
                let mapped_start = (d.old_range.start as isize + shift).max(0) as usize;
                return match affinity {
                    Affinity::Upstream => mapped_start,
                    Affinity::Downstream => mapped_start + d.new_len,
                };
            }
        }
        (offset as isize + shift).max(0) as usize
    }

    /// Project a span from pre-edit coordinates to post-edit coordinates.
    pub fn map_span(&self, span: SourceSpan) -> SourceSpan {
        let start = self.map_offset(span.start, Affinity::Upstream);
        let end = self.map_offset(span.end, Affinity::Downstream);
        SourceSpan::new(start, end.max(start))
    }

    /// Returns whether the edit touches or overlaps the given pre-edit span.
    pub fn intersects(&self, span: SourceSpan) -> bool {
        self.deltas.iter().any(|d| {
            d.old_range.overlaps(span)
                || (d.old_range.is_empty() && span.contains_inclusive(d.old_range.start))
        })
    }
}

/// Immutable, shareable snapshot of document text at a monotonic `Revision`.
#[derive(Debug, Clone)]
pub struct SourceSnapshot {
    pub id: DocumentId,
    pub scope: DocumentScope,
    pub revision: Revision,
    pub text: ImmutableText,
    pub digest: ContentDigest,
    pub encoding: EncodingMetadata,
    pub lines: Arc<LineIndex>,
}

impl SourceSnapshot {
    pub fn from_bytes(
        id: DocumentId,
        scope: DocumentScope,
        revision: Revision,
        raw: &[u8],
        truncated: bool,
    ) -> Self {
        let (encoding, logical) = EncodingMetadata::detect_from_bytes(raw, truncated);
        let text = ImmutableText::new(logical);
        let digest = ContentDigest::from_rope(text.rope());
        let lines = Arc::new(LineIndex::build_from_rope(text.rope()));
        Self {
            id,
            scope,
            revision,
            text,
            digest,
            encoding,
            lines,
        }
    }

    pub fn from_utf8(
        id: DocumentId,
        scope: DocumentScope,
        revision: Revision,
        logical: impl Into<String>,
    ) -> Self {
        let raw_str = logical.into();
        let encoding = EncodingMetadata::utf8_for_text(&raw_str);
        let normalized = normalize_logical_newlines(&raw_str);
        let text = ImmutableText::new(normalized);
        let digest = ContentDigest::from_rope(text.rope());
        let lines = Arc::new(LineIndex::build_from_rope(text.rope()));
        Self {
            id,
            scope,
            revision,
            text,
            digest,
            encoding,
            lines,
        }
    }

    pub fn line_count(&self) -> usize {
        self.lines.line_count()
    }

    pub fn byte_len(&self) -> usize {
        self.text.len_bytes()
    }

    pub fn line_content(&self, line: usize) -> Cow<'_, str> {
        let span = self.lines.line_content_span(line, &self.text);
        self.text.slice_bytes(span)
    }

    pub fn encode_for_disk(&self) -> Result<Vec<u8>, EncodingError> {
        let logical = self.text.as_str();
        self.encoding.encode_for_disk(&logical)
    }
}
