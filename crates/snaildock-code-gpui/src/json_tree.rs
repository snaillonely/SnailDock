//! Virtualized JSON Tree projection with lazy range pagination for huge arrays,
//! duplicate-key `#occ` indicators, and bidirectional node reveal.

use std::collections::{HashMap, HashSet};

use snaildock_code::{JsonDocument, JsonKind, JsonNodeId, JsonScalarKind};
use snaildock_document::SourceSpan;

pub const DEFAULT_JSON_ARRAY_PAGE_SIZE: usize = 100;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsonTreeRow {
    pub node_id: JsonNodeId,
    pub depth: usize,
    pub key_label: String,
    pub duplicate_occurrence: Option<u32>,
    pub type_badge: String,
    pub value_preview: String,
    pub is_expandable: bool,
    pub is_expanded: bool,
    pub source_span: SourceSpan,
    /// When `Some((array_node, next_limit))`, this row is a "Load more…" pagination button.
    pub load_more_for: Option<(JsonNodeId, usize)>,
}

/// Interactive tree expansion and pagination state for a single `ViewId`.
#[derive(Debug, Clone)]
pub struct JsonTreeState {
    pub expanded: HashSet<JsonNodeId>,
    pub array_limits: HashMap<JsonNodeId, usize>,
    pub selected_node: Option<JsonNodeId>,
    pub page_size: usize,
}

impl Default for JsonTreeState {
    fn default() -> Self {
        let mut expanded = HashSet::new();
        expanded.insert(JsonNodeId(0));
        Self {
            expanded,
            array_limits: HashMap::new(),
            selected_node: Some(JsonNodeId(0)),
            page_size: DEFAULT_JSON_ARRAY_PAGE_SIZE,
        }
    }
}

impl JsonTreeState {
    pub fn reset_for_document(&mut self, doc: &JsonDocument) {
        self.expanded.clear();
        self.array_limits.clear();
        self.expanded.insert(doc.root);
        self.selected_node = Some(doc.root);
    }

    pub fn toggle_expand(&mut self, id: JsonNodeId) {
        if !self.expanded.remove(&id) {
            self.expanded.insert(id);
        }
    }

    pub fn load_more_array_items(&mut self, array_id: JsonNodeId, next_limit: usize) {
        self.array_limits.insert(array_id, next_limit);
    }

    /// Expand all ancestor containers so `target` becomes visible in the tree.
    pub fn reveal_node(&mut self, doc: &JsonDocument, target: JsonNodeId) {
        self.selected_node = Some(target);
        let mut cur = target;
        while let Some(parent) = doc.node(cur).parent {
            self.expanded.insert(parent);
            // If parent is a paginated array or large object and target is past the current page limit, bump limit.
            match &doc.node(parent).kind {
                JsonKind::Array(items) => {
                    if let Some(pos) = items.iter().position(|&id| id == cur) {
                        let cur_lim = self
                            .array_limits
                            .get(&parent)
                            .copied()
                            .unwrap_or(self.page_size);
                        if pos >= cur_lim {
                            let new_lim = ((pos / self.page_size) + 1) * self.page_size;
                            self.array_limits.insert(parent, new_lim);
                        }
                    }
                }
                JsonKind::Object(members) => {
                    if let Some(pos) = members.iter().position(|m| m.value == cur) {
                        let default_obj_lim = self.page_size * 2;
                        let cur_lim = self
                            .array_limits
                            .get(&parent)
                            .copied()
                            .unwrap_or(default_obj_lim);
                        if pos >= cur_lim {
                            let new_lim = ((pos / self.page_size) + 1) * self.page_size;
                            self.array_limits.insert(parent, new_lim);
                        }
                    }
                }
                JsonKind::Scalar { .. } => {}
            }
            cur = parent;
        }
    }

    /// Flatten visible nodes iteratively (no recursion overflow) respecting array page budgets.
    pub fn flatten(&self, doc: &JsonDocument, source: &str) -> Vec<JsonTreeRow> {
        let mut rows = Vec::new();
        enum StackItem {
            Node {
                id: JsonNodeId,
                depth: usize,
                key_label: String,
                dup_occ: Option<u32>,
            },
            LoadMore {
                array_id: JsonNodeId,
                depth: usize,
                shown: usize,
                total: usize,
                span: SourceSpan,
            },
        }

        let mut stack = vec![StackItem::Node {
            id: doc.root,
            depth: 0,
            key_label: "root".into(),
            dup_occ: None,
        }];

        while let Some(item) = stack.pop() {
            match item {
                StackItem::LoadMore {
                    array_id,
                    depth,
                    shown,
                    total,
                    span,
                } => {
                    let next_limit = (shown + self.page_size).min(total);
                    let remaining = total.saturating_sub(shown);
                    rows.push(JsonTreeRow {
                        node_id: array_id,
                        depth,
                        key_label: format!("… Load more ({remaining} remaining)"),
                        duplicate_occurrence: None,
                        type_badge: format!("{shown}/{total}"),
                        value_preview: String::new(),
                        is_expandable: false,
                        is_expanded: false,
                        source_span: span,
                        load_more_for: Some((array_id, next_limit)),
                    });
                }
                StackItem::Node {
                    id,
                    depth,
                    key_label,
                    dup_occ,
                } => {
                    let node = doc.node(id);
                    let is_expanded = self.expanded.contains(&id);
                    match &node.kind {
                        JsonKind::Object(members) => {
                            let is_expandable = !members.is_empty();
                            rows.push(JsonTreeRow {
                                node_id: id,
                                depth,
                                key_label,
                                duplicate_occurrence: dup_occ,
                                type_badge: format!("{{{}}}", members.len()),
                                value_preview: if is_expandable {
                                    format!("{} keys", members.len())
                                } else {
                                    "{}".into()
                                },
                                is_expandable,
                                is_expanded,
                                source_span: node.span,
                                load_more_for: None,
                            });
                            if is_expandable && is_expanded {
                                let lim = self
                                    .array_limits
                                    .get(&id)
                                    .copied()
                                    .unwrap_or(self.page_size * 2);
                                let shown = members.len().min(lim);
                                if members.len() > shown {
                                    stack.push(StackItem::LoadMore {
                                        array_id: id,
                                        depth: depth + 1,
                                        shown,
                                        total: members.len(),
                                        span: node.span,
                                    });
                                }
                                for m in members[..shown].iter().rev() {
                                    let k = m.key_decoded.clone().unwrap_or_else(|| {
                                        source[m.key_lexeme.as_range()].to_string()
                                    });
                                    stack.push(StackItem::Node {
                                        id: m.value,
                                        depth: depth + 1,
                                        key_label: k,
                                        dup_occ: m.is_duplicate.then_some(m.occurrence),
                                    });
                                }
                            }
                        }
                        JsonKind::Array(items) => {
                            let is_expandable = !items.is_empty();
                            rows.push(JsonTreeRow {
                                node_id: id,
                                depth,
                                key_label,
                                duplicate_occurrence: dup_occ,
                                type_badge: format!("[{}]", items.len()),
                                value_preview: if is_expandable {
                                    format!("{} items", items.len())
                                } else {
                                    "[]".into()
                                },
                                is_expandable,
                                is_expanded,
                                source_span: node.span,
                                load_more_for: None,
                            });
                            if is_expandable && is_expanded {
                                let lim = self
                                    .array_limits
                                    .get(&id)
                                    .copied()
                                    .unwrap_or(self.page_size);
                                let shown = items.len().min(lim);
                                if items.len() > shown {
                                    stack.push(StackItem::LoadMore {
                                        array_id: id,
                                        depth: depth + 1,
                                        shown,
                                        total: items.len(),
                                        span: node.span,
                                    });
                                }
                                for (idx, &child_id) in items[..shown].iter().enumerate().rev() {
                                    stack.push(StackItem::Node {
                                        id: child_id,
                                        depth: depth + 1,
                                        key_label: format!("[{idx}]"),
                                        dup_occ: None,
                                    });
                                }
                            }
                        }
                        JsonKind::Scalar { kind, raw } => {
                            // Always display raw lexeme for numbers (never round through f64!).
                            let raw_text = source.get(raw.as_range()).unwrap_or("");
                            let preview: String = if raw_text.chars().count() > 96 {
                                format!("{}…", raw_text.chars().take(96).collect::<String>())
                            } else {
                                raw_text.to_string()
                            };
                            let badge = match kind {
                                JsonScalarKind::String => "str",
                                JsonScalarKind::Number => "num",
                                JsonScalarKind::Bool => "bool",
                                JsonScalarKind::Null => "null",
                            };
                            rows.push(JsonTreeRow {
                                node_id: id,
                                depth,
                                key_label,
                                duplicate_occurrence: dup_occ,
                                type_badge: badge.into(),
                                value_preview: preview,
                                is_expandable: false,
                                is_expanded: false,
                                source_span: *raw,
                                load_more_for: None,
                            });
                        }
                    }
                }
            }
        }
        rows
    }

    pub fn row_index_for_node(&self, rows: &[JsonTreeRow], target: JsonNodeId) -> Option<usize> {
        rows.iter()
            .position(|r| r.node_id == target && r.load_more_for.is_none())
    }
}
