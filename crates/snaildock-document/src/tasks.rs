use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::session::{DocumentId, DocumentScope, RequestId, Revision, ViewId, WorkerGeneration};

/// Cooperative cancellation token passed across background parsing, highlighting, formatting, and rendering.
#[derive(Debug, Clone, Default)]
pub struct CancellationToken {
    cancelled: Arc<AtomicBool>,
}

impl CancellationToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
}

/// Complete task identity used to reject stale, cross-view, cross-worktree, or cross-generation results.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct JobKey {
    pub doc: DocumentId,
    pub revision: Revision,
    pub view: Option<ViewId>,
    pub generation: WorkerGeneration,
    pub config_epoch: u64,
    pub request_id: RequestId,
}

impl JobKey {
    /// Validate that a job result still matches the live document, revision, generation, and config epoch.
    pub fn matches_live(
        &self,
        live_doc: DocumentId,
        live_revision: Revision,
        live_generation: WorkerGeneration,
        live_config_epoch: u64,
    ) -> bool {
        self.doc == live_doc
            && self.revision == live_revision
            && self.generation == live_generation
            && self.config_epoch == live_config_epoch
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestOrigin {
    UserAction,
    ViewportVisible,
    Prefetch,
    BackgroundAnalysis,
    HandoffWarmup,
}

/// Unified host request context (Doc 06 §5.1). Host always re-verifies authorization independently.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestContext {
    pub doc: DocumentId,
    pub view: Option<ViewId>,
    pub scope: DocumentScope,
    pub revision: Revision,
    pub request_id: RequestId,
    pub generation: WorkerGeneration,
    pub origin: RequestOrigin,
}

/// Unified resource and protection budgets shared by Code, JSON, and Markdown (Doc 05 §9.3 & Doc 06 §5.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceBudget {
    /// Unified CPU cache ceiling across syntax, JSON, Markdown artifacts & decoded images (256 MiB).
    pub total_cpu_cache_bytes: usize,
    /// Markdown artifact + decoded image sub-budget inside `total_cpu_cache_bytes` (128 MiB).
    pub markdown_artifact_cache_bytes: usize,
    /// Full syntax analysis threshold (2 MiB / 100k lines).
    pub full_syntax_max_bytes: usize,
    pub full_syntax_max_lines: usize,
    /// Maximum source file size opened in Editable mode (2 MiB, meets Doc 05 §9.3 >= 1 MiB).
    pub max_edit_open_bytes: usize,
    /// Unified editable buffer, atomic save, and JSON Apply ceiling (16 MiB, Doc 06 §5.3).
    pub max_edit_buffer_bytes: usize,
    /// Maximum Save-As output size (32 MiB, matching JSON Pretty output ceiling).
    pub max_save_as_bytes: usize,
    /// Segmented layout threshold for ultra-long lines (16 KiB).
    pub long_line_segment_bytes: usize,
    /// JSON preview budgets vs apply/recovery budget (Doc 06 §5.3).
    pub json_max_input_bytes: usize,
    pub json_max_depth: usize,
    pub json_max_nodes: usize,
    pub json_preview_max_output_bytes: usize,
    pub json_apply_max_output_bytes: usize,
    /// Markdown parser & diagram/math guardrails.
    pub markdown_max_nesting: usize,
    pub math_max_source_bytes: usize,
    pub diagram_max_source_bytes: usize,
    pub diagram_max_nodes: usize,
    pub diagram_max_edges: usize,
    pub max_raster_edge_px: u32,
    pub max_raster_total_pixels: u64,
    /// Background concurrency limits.
    pub max_cpu_workers: usize,
    pub max_heavy_jobs: usize,
}

impl Default for ResourceBudget {
    fn default() -> Self {
        Self {
            total_cpu_cache_bytes: 256 * 1024 * 1024,
            markdown_artifact_cache_bytes: 128 * 1024 * 1024,
            full_syntax_max_bytes: 2 * 1024 * 1024,
            full_syntax_max_lines: 100_000,
            max_edit_open_bytes: 2 * 1024 * 1024,
            max_edit_buffer_bytes: 16 * 1024 * 1024,
            max_save_as_bytes: 32 * 1024 * 1024,
            long_line_segment_bytes: 16 * 1024,
            json_max_input_bytes: 5 * 1024 * 1024,
            json_max_depth: 256,
            json_max_nodes: 250_000,
            json_preview_max_output_bytes: 32 * 1024 * 1024,
            json_apply_max_output_bytes: 16 * 1024 * 1024,
            markdown_max_nesting: 128,
            math_max_source_bytes: 16 * 1024,
            diagram_max_source_bytes: 256 * 1024,
            diagram_max_nodes: 2_000,
            diagram_max_edges: 4_000,
            max_raster_edge_px: 4096,
            max_raster_total_pixels: 16_777_216,
            max_cpu_workers: 4,
            max_heavy_jobs: 2,
        }
    }
}

/// Live atomic byte accounting shared across caches so combined memory never exceeds budget.
#[derive(Debug, Default)]
pub struct CacheBudgetTracker {
    budget: ResourceBudget,
    total_bytes: AtomicUsize,
    markdown_bytes: AtomicUsize,
}

impl CacheBudgetTracker {
    pub fn new(budget: ResourceBudget) -> Self {
        Self {
            budget,
            total_bytes: AtomicUsize::new(0),
            markdown_bytes: AtomicUsize::new(0),
        }
    }

    pub fn budget(&self) -> ResourceBudget {
        self.budget
    }

    pub fn total_bytes(&self) -> usize {
        self.total_bytes.load(Ordering::Relaxed)
    }

    pub fn markdown_bytes(&self) -> usize {
        self.markdown_bytes.load(Ordering::Relaxed)
    }

    pub fn record_alloc(&self, bytes: usize, is_markdown: bool) {
        self.total_bytes.fetch_add(bytes, Ordering::Relaxed);
        if is_markdown {
            self.markdown_bytes.fetch_add(bytes, Ordering::Relaxed);
        }
    }

    pub fn record_free(&self, bytes: usize, is_markdown: bool) {
        let _ = self
            .total_bytes
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
                Some(cur.saturating_sub(bytes))
            });
        if is_markdown {
            let _ = self
                .markdown_bytes
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
                    Some(cur.saturating_sub(bytes))
                });
        }
    }

    pub fn exceeds_total(&self) -> bool {
        self.total_bytes() > self.budget.total_cpu_cache_bytes
    }

    pub fn exceeds_markdown(&self) -> bool {
        self.markdown_bytes() > self.budget.markdown_artifact_cache_bytes || self.exceeds_total()
    }
}
