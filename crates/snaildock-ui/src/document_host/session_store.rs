//! Process-wide `DocumentSessionStore`: single source of truth shared across
//! EmbeddedWorkspace, PersistentFilesWindow, and StandaloneFilePreview (Doc 05 §3.1, Doc 06 §1/§5).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use snaildock_code::AnalysisCache;
use snaildock_document::{
    CacheBudgetTracker, DocumentId, DocumentScope, DocumentSession, FileIdentity, PhysicalAliasKey,
    ResourceBudget, TrustScope, ViewId,
};
use parking_lot::{Mutex, RwLock};

use crate::document_host::file_bridge::{build_session_from_loaded, load_file_for_session};

/// Scope-aware session key: isolates worktrees while allowing multiple windows in the same
/// workspace/worktree to share one `DocumentSession` + undo stack without dual-buffer corruption.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SessionKey {
    pub scope_root: Option<PathBuf>,
    pub canonical_path: PathBuf,
}

impl SessionKey {
    pub fn from_paths(scope_root: Option<&Path>, file_path: &Path) -> Self {
        let canon_root =
            scope_root.map(|r| fs::canonicalize(r).unwrap_or_else(|_| r.to_path_buf()));
        let canon_file = fs::canonicalize(file_path).unwrap_or_else(|_| file_path.to_path_buf());
        Self {
            scope_root: canon_root,
            canonical_path: canon_file,
        }
    }
}

struct StoredSessionEntry {
    session: Arc<Mutex<DocumentSession>>,
    attached_views: Mutex<HashSet<ViewId>>,
}

pub struct AttachedSession {
    pub key: SessionKey,
    pub session: Arc<Mutex<DocumentSession>>,
    pub alias_lock: Arc<Mutex<()>>,
    pub is_binary: bool,
    pub is_truncated: bool,
    pub hardlink_warning: bool,
}

pub struct DocumentSessionStore {
    sessions: RwLock<HashMap<SessionKey, Arc<StoredSessionEntry>>>,
    physical_locks: Mutex<HashMap<PhysicalAliasKey, Arc<Mutex<()>>>>,
    fallback_path_locks: Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>,
    budget: ResourceBudget,
    budget_tracker: Arc<CacheBudgetTracker>,
    analysis_cache: Arc<AnalysisCache>,
}

impl DocumentSessionStore {
    pub fn global() -> &'static Arc<Self> {
        static STORE: OnceLock<Arc<DocumentSessionStore>> = OnceLock::new();
        STORE.get_or_init(|| Arc::new(Self::new(ResourceBudget::default())))
    }

    pub fn new(budget: ResourceBudget) -> Self {
        let budget_tracker = Arc::new(CacheBudgetTracker::new(budget));
        let analysis_cache = Arc::new(AnalysisCache::new(Arc::clone(&budget_tracker), 64));
        Self {
            sessions: RwLock::new(HashMap::new()),
            physical_locks: Mutex::new(HashMap::new()),
            fallback_path_locks: Mutex::new(HashMap::new()),
            budget,
            budget_tracker,
            analysis_cache,
        }
    }

    pub fn budget(&self) -> ResourceBudget {
        self.budget
    }

    pub fn budget_tracker(&self) -> Arc<CacheBudgetTracker> {
        Arc::clone(&self.budget_tracker)
    }

    pub fn analysis_cache(&self) -> Arc<AnalysisCache> {
        Arc::clone(&self.analysis_cache)
    }

    pub fn alias_lock_for_path(&self, path: &Path) -> Arc<Mutex<()>> {
        let ident = FileIdentity::from_path(path.to_path_buf());
        if let Some(key) = ident.physical_alias {
            let mut g = self.physical_locks.lock();
            return Arc::clone(g.entry(key).or_insert_with(|| Arc::new(Mutex::new(()))));
        }
        let mut g = self.fallback_path_locks.lock();
        Arc::clone(
            g.entry(ident.canonical_path)
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }

    /// Open a file or attach a new `ViewId` to an existing live `DocumentSession` in the same scope.
    pub fn open_or_attach(
        &self,
        view_id: ViewId,
        file_path: &Path,
        authorized_root: Option<&Path>,
        trust: TrustScope,
        truncation_note: &str,
    ) -> AttachedSession {
        let key = SessionKey::from_paths(authorized_root, file_path);
        let alias_lock = self.alias_lock_for_path(file_path);

        if let Some(existing) = self.sessions.read().get(&key).cloned() {
            existing.attached_views.lock().insert(view_id);
            let (is_truncated, hardlink_warning) = {
                let sess = existing.session.lock();
                let hl = sess
                    .source
                    .file_identity()
                    .is_some_and(FileIdentity::has_multiple_hardlinks);
                (sess.current.encoding.truncated, hl)
            };
            return AttachedSession {
                key,
                session: Arc::clone(&existing.session),
                alias_lock,
                is_binary: false,
                is_truncated,
                hardlink_warning,
            };
        }

        let scope = match key.scope_root.as_ref() {
            Some(r) => {
                DocumentScope::workspace(r.to_string_lossy().into_owned(), r.clone(), None, trust)
            }
            None => DocumentScope::standalone(None, trust),
        };
        let doc_id = DocumentId::next();
        let loaded =
            load_file_for_session(doc_id, scope, file_path, authorized_root, truncation_note);
        let is_binary = loaded.is_binary;
        let is_truncated = loaded.is_truncated;
        let hardlink_warning = loaded.hardlink_warning;
        let sess = build_session_from_loaded(loaded);

        let entry = Arc::new(StoredSessionEntry {
            session: Arc::new(Mutex::new(sess)),
            attached_views: Mutex::new(HashSet::from([view_id])),
        });

        let mut map = self.sessions.write();
        let chosen = map.entry(key.clone()).or_insert_with(|| Arc::clone(&entry));
        if !Arc::ptr_eq(chosen, &entry) {
            chosen.attached_views.lock().insert(view_id);
        }
        let session = Arc::clone(&chosen.session);
        drop(map);

        AttachedSession {
            key,
            session,
            alias_lock,
            is_binary,
            is_truncated,
            hardlink_warning,
        }
    }

    pub fn attached_view_count(&self, key: &SessionKey) -> usize {
        self.sessions
            .read()
            .get(key)
            .map(|e| e.attached_views.lock().len())
            .unwrap_or(0)
    }

    /// Detach a `ViewId` from a session; evicts clean sessions once no views remain attached.
    pub fn detach_view(&self, key: &SessionKey, view_id: ViewId) {
        let mut remove = false;
        if let Some(entry) = self.sessions.read().get(key).cloned() {
            let remaining = {
                let mut vs = entry.attached_views.lock();
                vs.remove(&view_id);
                vs.len()
            };
            if remaining == 0 {
                let g = entry.session.lock();
                if !g.is_dirty() && !g.is_saving() {
                    remove = true;
                }
            }
        }
        if remove {
            let mut map = self.sessions.write();
            if let Some(entry) = map.get(key) {
                let remaining = entry.attached_views.lock().len();
                let g = entry.session.lock();
                if remaining == 0 && !g.is_dirty() && !g.is_saving() {
                    drop(g);
                    map.remove(key);
                }
            }
        }
    }

    pub fn has_dirty_under(&self, target: &Path) -> bool {
        let canon = fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf());
        self.sessions.read().iter().any(|(k, e)| {
            (k.canonical_path == canon || k.canonical_path.starts_with(&canon))
                && e.session.lock().is_dirty()
        })
    }

    pub fn list_dirty_paths_under(&self, target: &Path) -> Vec<String> {
        let canon = fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf());
        self.sessions
            .read()
            .iter()
            .filter(|(k, e)| {
                (k.canonical_path == canon || k.canonical_path.starts_with(&canon))
                    && e.session.lock().is_dirty()
            })
            .map(|(k, _)| k.canonical_path.to_string_lossy().into_owned())
            .collect()
    }

    pub fn has_any_in_flight_save(&self) -> bool {
        self.sessions
            .read()
            .values()
            .any(|e| e.session.lock().is_saving())
    }

    #[cfg(test)]
    pub fn force_evict_session(&self, key: &SessionKey) {
        self.sessions.write().remove(key);
    }
}
