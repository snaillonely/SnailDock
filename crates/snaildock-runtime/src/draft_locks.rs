use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use parking_lot::Mutex;

pub fn canonical_draft_key(path: &Path) -> PathBuf {
    if let Ok(c) = std::fs::canonicalize(path) {
        return c;
    }
    let (mut tail, mut cur) = (Vec::new(), path);
    while let Some(p) = cur.parent() {
        tail.extend(cur.file_name().map(|n| n.to_os_string()));
        if let Ok(mut base) = std::fs::canonicalize(p) {
            tail.into_iter().rev().for_each(|c| base.push(c));
            return base;
        }
        cur = p;
    }
    path.to_path_buf()
}

#[derive(Debug, Default)]
pub struct DraftLockTable {
    owners: HashMap<PathBuf, u64>,
}

impl DraftLockTable {
    pub fn try_acquire(&mut self, window_uid: u64, path: &Path) -> Result<(), u64> {
        let k = canonical_draft_key(path);
        if let Some(&o) = self.owners.get(&k).filter(|&&o| o != window_uid) {
            return Err(o);
        }
        self.owners.insert(k, window_uid);
        Ok(())
    }
    pub fn release(&mut self, window_uid: u64, path: &Path) {
        let k = canonical_draft_key(path);
        if self.owners.get(&k) == Some(&window_uid) {
            self.owners.remove(&k);
        }
    }
    pub fn release_all_for_window(&mut self, window_uid: u64) {
        self.owners.retain(|_, o| *o != window_uid);
    }
    pub fn owner_of(&self, path: &Path) -> Option<u64> {
        self.owners.get(&canonical_draft_key(path)).copied()
    }
    pub fn is_locked_by_other(&self, window_uid: u64, path: &Path) -> bool {
        self.owner_of(path).is_some_and(|o| o != window_uid)
    }
}

fn reg() -> &'static Mutex<DraftLockTable> {
    static REG: OnceLock<Mutex<DraftLockTable>> = OnceLock::new();
    REG.get_or_init(Default::default)
}

pub fn try_acquire_draft_lock(w: u64, p: &Path) -> Result<(), u64> {
    reg().lock().try_acquire(w, p)
}
pub fn release_draft_lock(w: u64, p: &Path) {
    reg().lock().release(w, p);
}
pub fn release_all_draft_locks_for_window(w: u64) {
    reg().lock().release_all_for_window(w);
}
pub fn is_draft_locked_by_other(w: u64, p: &Path) -> bool {
    reg().lock().is_locked_by_other(w, p)
}
pub fn has_any_draft_lock_under(t: &Path) -> bool {
    !list_draft_locks_under(t).is_empty()
}
pub fn list_draft_locks_under(target: &Path) -> Vec<String> {
    let c = canonical_draft_key(target);
    let g = reg().lock();
    let it = g.owners.keys().filter(|p| *p == &c || p.starts_with(&c));
    let mut out: Vec<_> = it.map(|p| p.to_string_lossy().into_owned()).collect();
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draft_lock_table_canonical_keys_and_shared_registry() {
        let tmp = std::env::temp_dir().join(format!("snaildock-dl-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let n = tmp.join("sub/deep/draft.md");
        let exp = std::fs::canonicalize(&tmp)
            .unwrap()
            .join("sub/deep/draft.md");
        assert_eq!(canonical_draft_key(&n), exp);
        let rel = Path::new("rel_xyz/a.md");
        assert_eq!(canonical_draft_key(rel), PathBuf::from(rel));

        let mut t = DraftLockTable::default();
        let r = (
            t.try_acquire(10, &n),
            t.try_acquire(10, &n),
            t.try_acquire(20, &n),
        );
        assert_eq!(r, (Ok(()), Ok(()), Err(10)));
        assert!(!t.is_locked_by_other(10, &n) && t.is_locked_by_other(20, &n));
        t.release(20, &n);
        assert_eq!(t.owner_of(&n), Some(10));
        t.release(10, &n);
        assert_eq!(t.owner_of(&n), None);

        assert_eq!(try_acquire_draft_lock(901, &n), Ok(()));
        let locked = is_draft_locked_by_other(902, &n) && has_any_draft_lock_under(&tmp);
        assert!(locked && list_draft_locks_under(&tmp).len() == 1);
        release_draft_lock(902, &n);
        assert!(has_any_draft_lock_under(&tmp));
        release_all_draft_locks_for_window(901);
        assert!(!has_any_draft_lock_under(&tmp));
        release_draft_lock(901, &n);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
