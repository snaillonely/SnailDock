use serde::{Deserialize, Serialize};

use crate::session::{DocumentScope, DocumentSource, Revision};
use crate::source::{EditMap, SourceSpan};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Affinity {
    #[default]
    Upstream,
    Downstream,
}

/// Logical document selection in UTF-8 byte offsets independent of viewport or folding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SourceSelection {
    pub anchor: usize,
    pub focus: usize,
}

impl SourceSelection {
    pub const fn caret(offset: usize) -> Self {
        Self {
            anchor: offset,
            focus: offset,
        }
    }

    pub const fn new(anchor: usize, focus: usize) -> Self {
        Self { anchor, focus }
    }

    pub const fn range(self) -> SourceSpan {
        SourceSpan::new(self.anchor, self.focus)
    }

    pub const fn is_empty(self) -> bool {
        self.anchor == self.focus
    }

    pub fn clamp(self, max_bytes: usize) -> Self {
        Self {
            anchor: self.anchor.min(max_bytes),
            focus: self.focus.min(max_bytes),
        }
    }

    pub fn map_through(self, edit_map: &EditMap) -> Self {
        Self {
            anchor: edit_map.map_offset(self.anchor, Affinity::Upstream),
            focus: edit_map.map_offset(self.focus, Affinity::Downstream),
        }
    }
}

/// Source-anchored scroll position resilient to resize, font zoom, folding, and async image loading.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct ScrollAnchor {
    pub byte: usize,
    pub affinity: Affinity,
    pub node: Option<u64>,
    pub intra_line_px: f32,
}

impl ScrollAnchor {
    pub const fn at_byte(byte: usize) -> Self {
        Self {
            byte,
            affinity: Affinity::Upstream,
            node: None,
            intra_line_px: 0.0,
        }
    }

    pub fn map_through(self, edit_map: &EditMap) -> Self {
        Self {
            byte: edit_map.map_offset(self.byte, self.affinity),
            affinity: self.affinity,
            node: self.node,
            intra_line_px: self.intra_line_px,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeLocation {
    pub scope: DocumentScope,
    pub source: DocumentSource,
    pub span: SourceSpan,
    pub revision_hint: Option<Revision>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NavigationEntry {
    pub location: CodeLocation,
    pub anchor: ScrollAnchor,
    pub label: Option<String>,
}

/// Bounded back/forward navigation stack storing document identity + concise anchors (no ASTs).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NavigationHistory {
    entries: Vec<NavigationEntry>,
    cursor: Option<usize>,
    max_entries: usize,
}

impl NavigationHistory {
    pub fn new(max_entries: usize) -> Self {
        Self {
            entries: Vec::new(),
            cursor: None,
            max_entries: max_entries.max(2),
        }
    }

    pub fn push(&mut self, entry: NavigationEntry) {
        if let Some(cur) = self.cursor {
            if self
                .entries
                .get(cur)
                .is_some_and(|e| e.location == entry.location)
            {
                return;
            }
            self.entries.truncate(cur + 1);
        }
        self.entries.push(entry);
        if self.entries.len() > self.max_entries {
            let overflow = self.entries.len() - self.max_entries;
            self.entries.drain(0..overflow);
        }
        self.cursor = Some(self.entries.len() - 1);
    }

    pub fn can_go_back(&self) -> bool {
        self.cursor.is_some_and(|c| c > 0)
    }

    pub fn can_go_forward(&self) -> bool {
        self.cursor.is_some_and(|c| c + 1 < self.entries.len())
    }

    pub fn go_back(&mut self) -> Option<&NavigationEntry> {
        let c = self.cursor?;
        if c == 0 {
            return None;
        }
        self.cursor = Some(c - 1);
        self.entries.get(c - 1)
    }

    pub fn go_forward(&mut self) -> Option<&NavigationEntry> {
        let c = self.cursor?;
        if c + 1 >= self.entries.len() {
            return None;
        }
        self.cursor = Some(c + 1);
        self.entries.get(c + 1)
    }

    pub fn current(&self) -> Option<&NavigationEntry> {
        self.cursor.and_then(|c| self.entries.get(c))
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}
