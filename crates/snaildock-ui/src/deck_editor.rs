use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use snaildock_runtime::{classify_file_kind, FilePreviewKind};

use crate::text_input::TextInputBuffer;
use crate::ui_kit::pick;
use crate::workspace::{file_mtime_ns, DeckMode, DeckPreviewMode, PendingUnsavedMdAction};

pub const DECK_MAX_EDIT_OPEN_BYTES: usize = 512 * 1024;
pub const DECK_MAX_PREVIEW_BYTES: usize = 1024 * 1024;
pub const DECK_MAX_EDITOR_BUFFER_BYTES: usize = 1024 * 1024;

type K = FilePreviewKind;
type Pm = DeckPreviewMode;
type E = DeckSaveError;
type Act = PendingUnsavedMdAction;
type S = String;

const MAX_ED: usize = DECK_MAX_EDIT_OPEN_BYTES;
const MAX_PV: usize = DECK_MAX_PREVIEW_BYTES;
const MAX_BUF: usize = DECK_MAX_EDITOR_BUFFER_BYTES;
const RO_NR: &str = "deck.editor.roNotRegularFile";
const RO_PM: &str = "deck.editor.roPermissionDenied";
const RO_TR: &str = "deck.editor.roTruncated";
const RO_LG: &str = "deck.editor.roTooLarge";
const ERR_DEL: &str = "deck.editor.fileDeletedOnDisk";

macro_rules! deck_doc_structs {
    ($($f:ident : $t:ty = $d:expr),* $(,)?) => {
        pub struct DeckDocMut<'a> { $(pub $f: &'a mut $t,)* }
        #[cfg(test)] pub struct DeckDocState { $(pub $f: $t,)* }
        #[cfg(test)] impl Default for DeckDocState {
            fn default() -> Self { let mut s = Self { $($f: $d,)* }; s.editor_buf.set_max_bytes(Some(MAX_BUF)); s }
        }
        #[cfg(test)] impl DeckDocState {
            pub fn as_mut(&mut self) -> DeckDocMut<'_> { DeckDocMut { $($f: &mut self.$f,)* } }
        }
    };
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeckSaveError {
    InDiffMode,
    NotMarkdown,
    ReadOnly(S),
    NoActiveDraft,
    TargetMismatch,
    BufferLimitExceeded,
    FileDeleted,
    ExternalConflict,
    Io(S),
}
impl DeckSaveError {
    pub fn i18n_key(&self) -> &'static str {
        match self {
            Self::ReadOnly(_) => "deck.editor.statusReadOnly",
            Self::BufferLimitExceeded => "deck.editor.limitExceeded",
            Self::FileDeleted => ERR_DEL,
            Self::ExternalConflict => "deck.editor.conflictMessage",
            _ => "deck.editor.saveErrorMessage",
        }
    }
}

deck_doc_structs!(
    mode: DeckMode = DeckMode::Files, preview_mode: Pm = Pm::Rendered,
    viewing_diff: bool = false, selected_rel_path: Option<S> = None,
    selected_full_path: Option<PathBuf> = None, selected_kind: K = K::Code,
    file_content: S = S::new(), editor_buf: TextInputBuffer = TextInputBuffer::new_multiline(""),
    selected_lines: Option<(usize, usize)> = None, disk_mtime_ns: i64 = 0,
    disk_snapshot: Option<Vec<u8>> = None, draft_path: Option<PathBuf> = None,
    dirty: bool = false, external_conflict: bool = false, readonly_reason: Option<S> = None,
    save_error: Option<S> = None, pending_unsaved_action: Option<Act> = None,
);

pub fn utf8_floor_char_boundary(bytes: &[u8], limit: usize) -> usize {
    let mut end = limit.min(bytes.len());
    while end > 0 && end < bytes.len() && (bytes[end] & 0xC0) == 0x80 {
        end -= 1;
    }
    if end == 0 {
        return 0;
    }
    let mut i = end - 1;
    while i > 0 && (bytes[i] & 0xC0) == 0x80 {
        i -= 1;
    }
    let n = [2, 2, 2, 2, 3, 3, 4]
        .get((bytes[i] >> 3).wrapping_sub(24) as usize)
        .copied()
        .unwrap_or(1);
    pick(i + n > end, i, end)
}

fn ro_any(xs: &[(bool, &str)]) -> Option<S> {
    xs.iter().find_map(|&(c, k)| c.then(|| k.into()))
}

fn read_preview(p: &Path, len: usize) -> std::io::Result<(Vec<u8>, bool, bool)> {
    let (mut f, mut b) = (fs::File::open(p)?, Vec::with_capacity(len.min(8192)));
    f.by_ref().take(8192).read_to_end(&mut b)?;
    let u16 = b.starts_with(&[0xFF, 0xFE]) || b.starts_with(&[0xFE, 0xFF]);
    if !u16 && b.contains(&0) {
        return Ok((b, true, false));
    }
    let rem = (MAX_PV + 1).saturating_sub(b.len());
    if rem > 0 {
        b.reserve(len.min(MAX_PV + 1).saturating_sub(b.len()));
        f.take(rem as u64).read_to_end(&mut b)?;
    }
    Ok((b, false, u16))
}

impl<'a> DeckDocMut<'a> {
    fn clr_d(&mut self) {
        (*self.dirty, *self.external_conflict, *self.save_error) = (false, false, None);
    }

    fn mark_del(&mut self) -> E {
        (*self.external_conflict, *self.save_error) = (true, Some(ERR_DEL.into()));
        E::FileDeleted
    }

    fn is_md(&self) -> bool {
        !*self.viewing_diff && *self.mode == DeckMode::Files && *self.selected_kind == K::Markdown
    }

    fn mt_chg(&self, p: &Path) -> bool {
        let c = file_mtime_ns(p);
        *self.disk_mtime_ns > 0 && c > 0 && c != *self.disk_mtime_ns
    }

    fn io_err(&mut self, e: std::io::Error) -> E {
        let s = e.to_string();
        *self.save_error = Some(s.clone());
        E::Io(s)
    }

    fn set_doc(&mut self, dk: (bool, K), rel: Option<S>, full: Option<PathBuf>, text: S) {
        (
            *self.viewing_diff,
            *self.selected_kind,
            *self.selected_rel_path,
            *self.selected_full_path,
        ) = (dk.0, dk.1, rel, full);
        (
            *self.file_content,
            *self.selected_lines,
            *self.disk_mtime_ns,
            *self.disk_snapshot,
        ) = (text, None, 0, None);
        (*self.draft_path, *self.readonly_reason) = (None, None);
        self.clr_d();
    }

    pub fn reset_for_project_switch(&mut self) {
        self.set_doc((false, K::Code), None, None, S::new());
        self.editor_buf.clear();
        *self.pending_unsaved_action = None;
    }

    pub fn open_git_diff(&mut self, root: Option<&Path>, rel: &str, diff: S) {
        if let Some(r) = root {
            *self.preview_mode = Pm::Raw;
            self.set_doc((true, K::Code), Some(rel.into()), Some(r.join(rel)), diff);
            self.editor_buf.clear();
        }
    }

    pub fn request_open_file(&mut self, r: Option<&Path>, p: PathBuf, n: &str) -> Option<(S, K)> {
        if !*self.dirty {
            return Some(self.open_file(r, p, n));
        }
        let same = *self.mode == DeckMode::Files
            && !*self.viewing_diff
            && self.selected_full_path.as_ref() == Some(&p)
            && self.draft_path.as_ref() == Some(&p);
        if !same {
            *self.pending_unsaved_action = Some(Act::OpenFile(p));
        }
        None
    }

    pub fn request_open_git_diff(
        &mut self,
        r: Option<&Path>,
        rel_path: S,
        switch_to_changes_tab: bool,
        ld: impl FnOnce(&Path, &str) -> S,
    ) -> bool {
        if *self.dirty {
            *self.pending_unsaved_action = Some(Act::OpenDiff {
                rel_path,
                switch_to_changes_tab,
            });
            return false;
        }
        *self.mode = pick(switch_to_changes_tab, DeckMode::Changes, *self.mode);
        if let Some(r) = r {
            let d = ld(r, &rel_path);
            self.open_git_diff(Some(r), &rel_path, d);
        }
        true
    }

    pub fn handle_cmd_s(&mut self, in_deck: bool) -> Option<Result<(), E>> {
        let ed = matches!(*self.preview_mode, Pm::Raw | Pm::Edit | Pm::Split);
        (in_deck && self.is_md() && ed).then(|| self.save_markdown(false))
    }

    pub fn poll_external_disk_change(&mut self, root: Option<&Path>, note: &str) -> bool {
        let Some(fp) = self.is_md().then(|| self.draft_path.clone()).flatten() else {
            return false;
        };
        if !fp.exists() {
            if !*self.dirty {
                return false;
            }
            let chg = !*self.external_conflict || self.save_error.as_deref() != Some(ERR_DEL);
            let _ = self.mark_del();
            return chg;
        }
        if !self.mt_chg(&fp) {
            return false;
        }
        if *self.dirty {
            let was = std::mem::replace(self.external_conflict, true);
            return !was;
        }
        let (pc, pm) = (self.editor_buf.cursor, *self.preview_mode);
        self.open_file(root, fp, note);
        if self.readonly_reason.is_none() {
            (self.editor_buf.cursor, *self.preview_mode) = (pc.min(self.editor_buf.char_len()), pm);
        }
        true
    }

    pub fn save_markdown(&mut self, force_overwrite: bool) -> Result<(), E> {
        if *self.viewing_diff || *self.mode != DeckMode::Files {
            return Err(E::InDiffMode);
        }
        if *self.selected_kind != K::Markdown {
            return Err(E::NotMarkdown);
        }
        if let Some(r) = self.readonly_reason.clone() {
            return Err(E::ReadOnly(r));
        }
        let (dp, content) = (
            self.draft_path.clone().ok_or(E::NoActiveDraft)?,
            self.editor_buf.as_str().to_string(),
        );
        if self.selected_full_path.as_ref() != Some(&dp) {
            return Err(E::TargetMismatch);
        }
        if content.len() > MAX_BUF {
            return Err(E::BufferLimitExceeded);
        }
        if !force_overwrite {
            match fs::metadata(&dp) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(self.mark_del()),
                Err(e) => return Err(self.io_err(e)),
                Ok(m) if !m.is_file() => {
                    *self.readonly_reason = Some(RO_NR.into());
                    return Err(E::ReadOnly(RO_NR.into()));
                }
                Ok(_) => {}
            }
            let bchg = self.disk_snapshot.as_deref().is_some_and(|s| {
                let mut b = Vec::with_capacity(s.len().min(MAX_ED + 1));
                fs::File::open(&dp)
                    .and_then(|f| f.take(MAX_ED as u64 + 1).read_to_end(&mut b))
                    .is_ok()
                    && (b.len() > MAX_ED || s != b.as_slice())
            });
            if self.mt_chg(&dp) || bchg {
                (*self.external_conflict, *self.save_error) = (true, None);
                return Err(E::ExternalConflict);
            }
        }
        let prev_perms = match fs::metadata(&dp) {
            Ok(m) if m.permissions().readonly() => {
                return Err(self.io_err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "file is read-only",
                )));
            }
            Ok(m) => Some(m.permissions()),
            Err(_) => None,
        };
        snaildock_platform::write_atomic(&dp, content.as_bytes()).map_err(|e| {
            let io_err = e
                .downcast::<std::io::Error>()
                .unwrap_or_else(std::io::Error::other);
            self.io_err(io_err)
        })?;
        if let Some(perms) = prev_perms {
            let _ = fs::set_permissions(&dp, perms);
        }
        (*self.file_content, *self.disk_mtime_ns, *self.disk_snapshot) = (
            content.clone(),
            file_mtime_ns(&dp),
            Some(content.into_bytes()),
        );
        self.clr_d();
        Ok(())
    }

    pub fn resolve_unsaved_action(&mut self, save_first: bool) -> Result<Option<Act>, E> {
        if save_first {
            self.save_markdown(false)?;
        } else {
            self.clr_d();
        }
        Ok(self.pending_unsaved_action.take())
    }
    pub fn open_file(&mut self, root: Option<&Path>, fp: PathBuf, note: &str) -> (S, K) {
        use FilePreviewKind::*;
        let rel = root.and_then(|r| fp.strip_prefix(r).ok()).unwrap_or(&fp);
        let rel = rel.to_string_lossy().into_owned();
        let mut kind = classify_file_kind(&fp);
        let m = fs::metadata(&fp).ok();
        let (len, reg, ro_p) = m.map_or((0, false, false), |m| {
            (m.len() as usize, m.is_file(), m.permissions().readonly())
        });
        let (rc, fc) = (
            root.and_then(|r| fs::canonicalize(r).ok()),
            fs::canonicalize(&fp).ok(),
        );
        let out = rc.zip(fc).is_some_and(|(a, b)| !b.starts_with(a));
        let mt = file_mtime_ns(&fp);
        let mut ro = ro_any(&[
            (!reg, RO_NR),
            (out, "deck.editor.roOutsideRoot"),
            (ro_p, RO_PM),
            (len > MAX_PV, RO_TR),
            (len > MAX_ED, RO_LG),
        ]);
        let (mut snap, dp) = (None, fp.display());
        let text = if !reg {
            format!("(非普通文件，跳过读取: {dp})")
        } else if matches!(kind, Binary | Image | Video | Audio | Pdf) {
            format!("(多媒体/二进制资产: {dp})")
        } else {
            match read_preview(&fp, len) {
                Ok((_, true, _)) => {
                    (kind, ro) = (Binary, None);
                    format!("(二进制文件: {dp})")
                }
                Ok((b, false, u16)) => {
                    let tr = b.len() > MAX_PV;
                    let sl = &b[..pick(tr, utf8_floor_char_boundary(&b, MAX_PV), b.len())];
                    ro = pick(tr, Some(RO_TR.into()), ro);
                    let bad = std::str::from_utf8(sl).is_err();
                    let post = [
                        (b.len() > MAX_ED, RO_LG),
                        (u16, "deck.editor.roUtf16"),
                        (bad, "deck.editor.roInvalidUtf8"),
                    ];
                    ro = ro.or_else(|| ro_any(&post));
                    let s = S::from_utf8_lossy(sl);
                    let out = if tr {
                        format!("{s}\n\n{note}")
                    } else {
                        s.into_owned()
                    };
                    snap = (kind == Markdown && ro.is_none()).then_some(b);
                    out
                }
                Err(e) => {
                    ro.get_or_insert_with(|| RO_PM.into());
                    format!("无法读取文件: {e}")
                }
            }
        };
        let draft = (kind == Markdown && ro.is_none()).then(|| fp.clone());
        let rend = matches!(kind, Markdown | Html | Image | Svg | Video | Audio | Pdf);
        *self.mode = DeckMode::Files;
        self.set_doc((false, kind), Some(rel.clone()), Some(fp), text.clone());
        self.editor_buf.set_max_bytes(Some(MAX_BUF));
        self.editor_buf.set_text(text);
        self.editor_buf.set_cursor_line_col(0, 0, false);
        (*self.disk_mtime_ns, *self.disk_snapshot) = (mt, snap);
        (*self.draft_path, *self.readonly_reason) = (draft, ro);
        *self.preview_mode = pick(rend, Pm::Rendered, Pm::Raw);
        (rel, kind)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn wr(p: &Path, b: impl AsRef<[u8]>) {
        fs::write(p, b).unwrap();
    }

    fn rd(p: &Path) -> S {
        fs::read_to_string(p).unwrap()
    }

    fn tmp(l: &str) -> PathBuf {
        let t = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let d = std::env::temp_dir().join(format!(
            "snaildock_deck_test_{l}_{}_{t}",
            std::process::id()
        ));
        fs::create_dir_all(&d).unwrap();
        d
    }

    impl DeckDocState {
        fn op(&mut self, r: &Path, p: &Path, n: &str) -> (S, K) {
            self.as_mut().open_file(Some(r), p.to_path_buf(), n)
        }

        fn draft(&mut self, r: &Path, p: &Path, s: &str) {
            self.op(r, p, "TRUNCATED");
            (self.preview_mode, self.file_content, self.dirty) = (Pm::Edit, s.into(), true);
            self.editor_buf.set_text(s);
        }

        fn cmd(&mut self) -> Option<Result<(), E>> {
            self.as_mut().handle_cmd_s(true)
        }
    }

    #[test]
    fn deck_editor_draft_diff_conflict_and_save_lifecycle() {
        let (r, tn) = (tmp("lifecycle"), "TRUNCATED");
        let [a, b, notes] = ["A.md", "B.rs", "notes.md"].map(|n| r.join(n));
        wr(&a, "original A");
        wr(&b, "original B");
        wr(&notes, "# Title\n");
        let mut d = DeckDocState::default();
        d.draft(&r, &a, "draft A");
        let ro = d.as_mut().request_open_file(Some(&r), a.clone(), tn);
        assert!(ro.is_none() && d.dirty && d.editor_buf.as_str() == "draft A");
        assert!(d.pending_unsaved_action.is_none());
        let mut dm = d.as_mut();
        let ok = dm.request_open_git_diff(Some(&r), "B.rs".into(), true, |_, _| "diff".into());
        assert!(!ok && matches!(d.pending_unsaved_action, Some(Act::OpenDiff { .. })));
        let diff = "diff --git a/B.rs b/B.rs".into();
        d.as_mut().open_git_diff(Some(&r), "B.rs", diff);
        assert_eq!((d.preview_mode, d.draft_path.is_none()), (Pm::Raw, true));
        assert!(d.cmd().is_none() && d.as_mut().save_markdown(false) == Err(E::InDiffMode));
        assert_eq!((rd(&a), rd(&b)), ("original A".into(), "original B".into()));

        d = DeckDocState::default();
        d.draft(&r, &a, "my draft");
        wr(&a, "external v2");
        d.pending_unsaved_action = Some(Act::OpenFile(notes.clone()));
        let r1 = d.as_mut().resolve_unsaved_action(true);
        assert!(r1 == Err(E::ExternalConflict) && d.dirty && d.external_conflict);
        assert!(d.pending_unsaved_action.is_some());
        let ok = d.as_mut().save_markdown(true).is_ok();
        assert!(ok && !d.dirty && !d.external_conflict && rd(&a) == "my draft");

        d.editor_buf.set_text("unsaved v3");
        (d.dirty, d.pending_unsaved_action) = (true, Some(Act::CloseDeck));
        let ch = |m| fs::set_permissions(&a, fs::Permissions::from_mode(m)).unwrap();
        ch(0o444);
        let r2 = d.as_mut().resolve_unsaved_action(true);
        assert!(matches!(r2, Err(E::Io(_))) && d.dirty && d.save_error.is_some());
        assert_eq!(d.pending_unsaved_action, Some(Act::CloseDeck));
        ch(0o644);

        d = DeckDocState::default();
        d.op(&r, &notes, tn);
        assert!(d.preview_mode == Pm::Rendered && d.cmd().is_none());
        for (mode, body) in [(Pm::Raw, "# Raw\n"), (Pm::Edit, "# Edit\n")] {
            (d.preview_mode, d.dirty) = (mode, true);
            d.editor_buf.set_text(body);
            assert!(d.cmd() == Some(Ok(())) && !d.dirty && rd(&notes) == body);
        }
        let _ = fs::remove_dir_all(&r);
    }

    #[test]
    fn deck_editor_readonly_limits_binary_and_utf8_truncation() {
        let mut buf = TextInputBuffer::new_multiline("");
        buf.set_max_bytes(Some(8));
        assert!(buf.insert_str("01234567") && !buf.take_limit_exceeded());
        assert!(!buf.insert_str("8") && buf.take_limit_exceeded() && buf.as_str() == "01234567");
        let (r, mut d) = (tmp("limits"), DeckDocState::default());
        let cases = [
            ("huge.md", 1_200_000, RO_TR),
            ("medium.md", 600 * 1024, RO_LG),
        ];
        for (name, len, reason) in cases {
            let p = r.join(name);
            wr(&p, vec![b'x'; len]);
            d.op(&r, &p, "[内容已截断]");
            assert!(d.readonly_reason.as_deref() == Some(reason) && d.draft_path.is_none());
            d.preview_mode = Pm::Edit;
            assert!(matches!(d.cmd(), Some(Err(E::ReadOnly(_)))));
            assert_eq!(fs::metadata(&p).unwrap().len(), len as u64);
        }
        let fake = r.join("blob.txt");
        wr(&fake, b"header\0\x01\x02\xff");
        assert_eq!(d.op(&r, &fake, "TRUNC").1, K::Binary);
        let cjk = "中文测试🚀".as_bytes();
        for (i, exp) in [(1, 0), (2, 0), (3, 3), (5, 3), (14, 12), (16, 16)] {
            assert_eq!(utf8_floor_char_boundary(cjk, i), exp);
        }
        assert_eq!(utf8_floor_char_boundary(&cjk[..5], 5), 3);
        let big = r.join("big_cjk.md");
        wr(&big, "中文测试段落行\n".repeat((MAX_PV / 22) + 64));
        d.op(&r, &big, "TRUNCATED");
        assert!(d.file_content.contains("TRUNCATED") && !d.file_content.contains('\u{FFFD}'));
        let sub = r.join("nested_dir");
        fs::create_dir_all(&sub).unwrap();
        d.op(&r, &sub, "TRUNCATED");
        assert_eq!(d.readonly_reason.as_deref(), Some(RO_NR));
        #[cfg(unix)]
        {
            let fifo = r.join("pipe.md");
            let mut mk = std::process::Command::new("/usr/bin/mkfifo");
            if mk.arg(&fifo).status().is_ok_and(|s| s.success()) {
                d.op(&r, &fifo, "TRUNCATED");
                assert_eq!(d.readonly_reason.as_deref(), Some(RO_NR));
            }
        }
        let _ = fs::remove_dir_all(&r);
    }
}
