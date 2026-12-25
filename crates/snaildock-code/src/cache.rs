use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use snaildock_document::{CacheBudgetTracker, DocumentId, Revision};
use parking_lot::Mutex;

use crate::language::LanguageId;
use crate::model::AnalysisSnapshot;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AnalysisCacheKey {
    pub doc_id: DocumentId,
    pub revision: Revision,
    pub language: LanguageId,
    pub grammar_epoch: u64,
}

struct CacheEntry {
    snapshot: Arc<AnalysisSnapshot>,
    approx_bytes: usize,
}

/// Bounded LRU cache for derived syntax snapshots accounting into the unified `CacheBudgetTracker`.
pub struct AnalysisCache {
    tracker: Arc<CacheBudgetTracker>,
    max_entries: usize,
    inner: Mutex<CacheInner>,
}

#[derive(Default)]
struct CacheInner {
    map: HashMap<AnalysisCacheKey, CacheEntry>,
    order: VecDeque<AnalysisCacheKey>,
}

impl AnalysisCache {
    pub fn new(tracker: Arc<CacheBudgetTracker>, max_entries: usize) -> Self {
        Self {
            tracker,
            max_entries: max_entries.max(8),
            inner: Mutex::new(CacheInner::default()),
        }
    }

    pub fn get(&self, key: &AnalysisCacheKey) -> Option<Arc<AnalysisSnapshot>> {
        let mut guard = self.inner.lock();
        let hit = guard.map.get(key).map(|e| Arc::clone(&e.snapshot))?;
        guard.order.retain(|k| k != key);
        guard.order.push_back(key.clone());
        Some(hit)
    }

    pub fn insert(&self, key: AnalysisCacheKey, snapshot: Arc<AnalysisSnapshot>) {
        let approx_bytes = snapshot.approx_bytes();
        let mut guard = self.inner.lock();
        if let Some(prev) = guard.map.remove(&key) {
            self.tracker.record_free(prev.approx_bytes, false);
            guard.order.retain(|k| k != &key);
        }
        guard.map.insert(
            key.clone(),
            CacheEntry {
                snapshot,
                approx_bytes,
            },
        );
        guard.order.push_back(key);
        self.tracker.record_alloc(approx_bytes, false);

        while guard.map.len() > self.max_entries || self.tracker.exceeds_total() {
            let Some(oldest) = guard.order.pop_front() else {
                break;
            };
            if let Some(evicted) = guard.map.remove(&oldest) {
                self.tracker.record_free(evicted.approx_bytes, false);
            }
            if guard.map.len() <= 1 {
                break;
            }
        }
    }

    pub fn invalidate_document(&self, doc_id: DocumentId) {
        let mut guard = self.inner.lock();
        let keys: Vec<AnalysisCacheKey> = guard
            .map
            .keys()
            .filter(|k| k.doc_id == doc_id)
            .cloned()
            .collect();
        for k in keys {
            if let Some(evicted) = guard.map.remove(&k) {
                self.tracker.record_free(evicted.approx_bytes, false);
            }
            guard.order.retain(|x| x != &k);
        }
    }

    pub fn len(&self) -> usize {
        self.inner.lock().map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}
