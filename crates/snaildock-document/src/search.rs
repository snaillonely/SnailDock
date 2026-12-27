use regex::RegexBuilder;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::session::{DocumentId, Revision};
use crate::source::{ImmutableText, LineIndex, SourceSpan};

/// Hard caps protecting UI worker from pathological regular expressions.
const REGEX_SIZE_LIMIT_BYTES: usize = 2 * 1024 * 1024;
const REGEX_DFA_LIMIT_BYTES: usize = 2 * 1024 * 1024;
pub const DEFAULT_MAX_SEARCH_MATCHES: usize = 20_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchOptions {
    pub case_sensitive: bool,
    pub whole_word: bool,
    pub regex: bool,
    pub max_matches: usize,
}

impl Default for SearchOptions {
    fn default() -> Self {
        Self {
            case_sensitive: false,
            whole_word: false,
            regex: false,
            max_matches: DEFAULT_MAX_SEARCH_MATCHES,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchMatch {
    pub span: SourceSpan,
    pub line: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchResult {
    pub doc_id: DocumentId,
    pub revision: Revision,
    pub query: String,
    pub matches: Vec<SearchMatch>,
    pub truncated: bool,
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum SearchError {
    #[error("invalid or overly complex regex: {0}")]
    InvalidRegex(String),
}

pub fn search_text(
    doc_id: DocumentId,
    revision: Revision,
    text: &ImmutableText,
    lines: &LineIndex,
    query: &str,
    options: &SearchOptions,
) -> Result<SearchResult, SearchError> {
    if query.is_empty() {
        return Ok(SearchResult {
            doc_id,
            revision,
            query: String::new(),
            matches: Vec::new(),
            truncated: false,
        });
    }

    let max_matches = options.max_matches.max(1);
    let content = text.as_str();

    let pattern = if options.regex {
        if options.whole_word {
            format!(r"\b(?:{query})\b")
        } else {
            query.to_string()
        }
    } else {
        let escaped = regex::escape(query);
        if options.whole_word {
            format!(r"\b{escaped}\b")
        } else {
            escaped
        }
    };

    let re = RegexBuilder::new(&pattern)
        .case_insensitive(!options.case_sensitive)
        .multi_line(true)
        .size_limit(REGEX_SIZE_LIMIT_BYTES)
        .dfa_size_limit(REGEX_DFA_LIMIT_BYTES)
        .build()
        .map_err(|e| SearchError::InvalidRegex(e.to_string()))?;

    let mut matches = Vec::new();
    let mut truncated = false;
    for m in re.find_iter(&content) {
        if matches.len() >= max_matches {
            truncated = true;
            break;
        }
        // Guard zero-length regex matches to avoid degenerate flooding.
        if m.start() == m.end()
            && matches
                .last()
                .is_some_and(|prev: &SearchMatch| prev.span.start == m.start())
        {
            continue;
        }
        let line = lines.byte_to_line_col_utf8(m.start()).line;
        matches.push(SearchMatch {
            span: SourceSpan::new(m.start(), m.end()),
            line,
        });
    }

    Ok(SearchResult {
        doc_id,
        revision,
        query: query.to_string(),
        matches,
        truncated,
    })
}
