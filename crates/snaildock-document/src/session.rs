use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::source::{
    ContentDigest, EditDelta, EditMap, ImmutableText, LineIndex, SourceSnapshot, SourceSpan,
};

static NEXT_DOCUMENT_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_VIEW_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_OPERATION_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_REQUEST_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_SNIPPET_ID: AtomicU64 = AtomicU64::new(1);

/// Process/generation-safe runtime document identity (never a path hash).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct DocumentId(pub u64);

impl DocumentId {
    pub fn next() -> Self {
        Self(NEXT_DOCUMENT_ID.fetch_add(1, Ordering::Relaxed))
    }
}

/// Independent view handle attached to a shared `DocumentSession`.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct ViewId(pub u64);

impl ViewId {
    pub fn next() -> Self {
        Self(NEXT_VIEW_ID.fetch_add(1, Ordering::Relaxed))
    }
}

/// Monotonic document content revision. Undo/redo also advances revision.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct Revision(pub u64);

impl Revision {
    pub const INITIAL: Self = Self(1);

    pub const fn next(self) -> Self {
        Self(self.0.saturating_add(1))
    }
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct OperationId(pub u64);

impl OperationId {
    pub fn next() -> Self {
        Self(NEXT_OPERATION_ID.fetch_add(1, Ordering::Relaxed))
    }
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct RequestId(pub u64);

impl RequestId {
    pub fn next() -> Self {
        Self(NEXT_REQUEST_ID.fetch_add(1, Ordering::Relaxed))
    }
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct WorkerGeneration(pub u64);

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct SnippetId(pub u64);

impl SnippetId {
    pub fn next() -> Self {
        Self(NEXT_SNIPPET_ID.fetch_add(1, Ordering::Relaxed))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct ProjectId(pub String);

#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct WorktreeId(pub String);

#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct AuthorizedRoot(pub PathBuf);

/// Trust boundary controlling external tool execution (e.g. LSP). Untrusted workspaces never spawn servers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrustScope {
    #[default]
    Untrusted,
    Trusted,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct DocumentScope {
    pub project: Option<ProjectId>,
    pub root: Option<AuthorizedRoot>,
    pub worktree: Option<WorktreeId>,
    pub trust: TrustScope,
}

impl DocumentScope {
    pub fn standalone(root: Option<PathBuf>, trust: TrustScope) -> Self {
        Self {
            project: None,
            root: root.map(AuthorizedRoot),
            worktree: None,
            trust,
        }
    }

    pub fn workspace(
        project: impl Into<String>,
        root: PathBuf,
        worktree: Option<String>,
        trust: TrustScope,
    ) -> Self {
        Self {
            project: Some(ProjectId(project.into())),
            root: Some(AuthorizedRoot(root)),
            worktree: worktree.map(WorktreeId),
            trust,
        }
    }

    pub fn is_trusted(&self) -> bool {
        self.trust == TrustScope::Trusted
    }

    pub fn root_path(&self) -> Option<&std::path::Path> {
        self.root.as_ref().map(|r| r.0.as_path())
    }
}

/// Physical filesystem alias identity (device + inode) preventing dual-write across symlinks/hardlinks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PhysicalAliasKey {
    pub device: u64,
    pub inode: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FileIdentity {
    pub display_path: PathBuf,
    pub canonical_path: PathBuf,
    pub physical_alias: Option<PhysicalAliasKey>,
    pub link_count: u64,
}

impl FileIdentity {
    pub fn from_path(path: PathBuf) -> Self {
        let canonical = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        let (physical_alias, link_count) = inspect_physical_alias(&canonical);
        Self {
            display_path: path,
            canonical_path: canonical,
            physical_alias,
            link_count,
        }
    }

    pub fn has_multiple_hardlinks(&self) -> bool {
        self.link_count > 1
    }
}

#[cfg(unix)]
fn inspect_physical_alias(path: &std::path::Path) -> (Option<PhysicalAliasKey>, u64) {
    use std::os::unix::fs::MetadataExt;
    match std::fs::metadata(path) {
        Ok(meta) => (
            Some(PhysicalAliasKey {
                device: meta.dev(),
                inode: meta.ino(),
            }),
            meta.nlink(),
        ),
        Err(_) => (None, 1),
    }
}

#[cfg(not(unix))]
fn inspect_physical_alias(_path: &std::path::Path) -> (Option<PhysicalAliasKey>, u64) {
    (None, 1)
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DocumentSource {
    File(FileIdentity),
    InMemory { id: SnippetId, label: String },
    Stream { id: u64, label: String },
    HistoricalBlob { oid: String, label: String },
}

impl DocumentSource {
    pub fn file_identity(&self) -> Option<&FileIdentity> {
        match self {
            Self::File(id) => Some(id),
            _ => None,
        }
    }

    pub fn display_label(&self) -> String {
        match self {
            Self::File(id) => id.display_path.display().to_string(),
            Self::InMemory { label, .. }
            | Self::Stream { label, .. }
            | Self::HistoricalBlob { label, .. } => label.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DiskVersion {
    pub mtime_ns: i64,
    pub byte_len: u64,
    pub digest: ContentDigest,
    pub physical_alias: Option<PhysicalAliasKey>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Capabilities {
    pub can_edit: bool,
    pub can_save: bool,
    pub can_format_apply: bool,
    pub can_lsp: bool,
    pub readonly_reason: Option<String>,
}

impl Capabilities {
    pub fn editable(can_lsp: bool) -> Self {
        Self {
            can_edit: true,
            can_save: true,
            can_format_apply: true,
            can_lsp,
            readonly_reason: None,
        }
    }

    pub fn read_only(reason: impl Into<String>) -> Self {
        Self {
            can_edit: false,
            can_save: false,
            can_format_apply: false,
            can_lsp: false,
            readonly_reason: Some(reason.into()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ReadOnlyCapabilities {
    pub can_copy: bool,
    pub can_reveal_in_parent: bool,
}

impl ReadOnlyCapabilities {
    pub const EMBEDDED_SNIPPET: Self = Self {
        can_copy: true,
        can_reveal_in_parent: true,
    };
}

/// Orthogonal load state (Doc 06 §5.1).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum LoadState {
    #[default]
    Loading,
    Ready,
    Failed {
        reason: String,
    },
}

/// Orthogonal save state (Doc 06 §5.1) so editing rev N+1 while saving rev N is cleanly represented.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum SaveState {
    #[default]
    Idle,
    Saving {
        revision: Revision,
        operation_id: OperationId,
        digest: ContentDigest,
    },
    Failed {
        operation_id: OperationId,
        reason: String,
    },
}

/// Orthogonal external disk conflict state (Doc 06 §5.1).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ConflictState {
    #[default]
    None,
    ExternalModified {
        disk: DiskVersion,
    },
    Deleted,
    Replaced,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessMode {
    #[default]
    ReadOnly,
    Editable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextEdit {
    pub range: SourceSpan,
    pub new_text: String,
}

impl TextEdit {
    pub fn new(range: SourceSpan, new_text: impl Into<String>) -> Self {
        Self {
            range,
            new_text: new_text.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditTransaction {
    pub base_revision: Revision,
    pub operation_id: OperationId,
    pub label: Option<String>,
    pub edits: Vec<TextEdit>,
}

impl EditTransaction {
    pub fn single(base_revision: Revision, range: SourceSpan, new_text: impl Into<String>) -> Self {
        Self {
            base_revision,
            operation_id: OperationId::next(),
            label: None,
            edits: vec![TextEdit::new(range, new_text)],
        }
    }

    pub fn replace_all(
        base_revision: Revision,
        current_len: usize,
        new_text: impl Into<String>,
        label: impl Into<String>,
    ) -> Self {
        Self {
            base_revision,
            operation_id: OperationId::next(),
            label: Some(label.into()),
            edits: vec![TextEdit::new(SourceSpan::new(0, current_len), new_text)],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct HistoryRecord {
    label: Option<String>,
    /// Inverse edits to go backward (undo) from post-state to pre-state.
    undo_edits: Vec<TextEdit>,
    /// Forward edits to replay (redo) from pre-state to post-state.
    redo_edits: Vec<TextEdit>,
    approx_bytes: usize,
}

/// Bounded undo/redo transaction stack shared across all views of a `DocumentSession`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditHistory {
    undo_stack: Vec<HistoryRecord>,
    redo_stack: Vec<HistoryRecord>,
    max_entries: usize,
    max_bytes: usize,
    total_bytes: usize,
}

impl Default for EditHistory {
    fn default() -> Self {
        Self::new(256, 32 * 1024 * 1024)
    }
}

impl EditHistory {
    pub fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            max_entries: max_entries.max(1),
            max_bytes: max_bytes.max(64 * 1024),
            total_bytes: 0,
        }
    }

    pub fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo_stack.is_empty()
    }

    pub fn undo_len(&self) -> usize {
        self.undo_stack.len()
    }

    pub fn redo_len(&self) -> usize {
        self.redo_stack.len()
    }

    pub fn approx_bytes(&self) -> usize {
        self.total_bytes
    }

    pub fn clear(&mut self) {
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.total_bytes = 0;
    }

    fn push(&mut self, rec: HistoryRecord) {
        self.total_bytes = self
            .total_bytes
            .saturating_sub(self.redo_stack.iter().map(|r| r.approx_bytes).sum());
        self.redo_stack.clear();
        self.total_bytes += rec.approx_bytes;
        self.undo_stack.push(rec);
        while self.undo_stack.len() > self.max_entries
            || (self.total_bytes > self.max_bytes && self.undo_stack.len() > 1)
        {
            let evicted = self.undo_stack.remove(0);
            self.total_bytes = self.total_bytes.saturating_sub(evicted.approx_bytes);
        }
    }
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum SessionError {
    #[error("document is read-only: {0}")]
    ReadOnly(String),
    #[error("stale base revision: expected {expected:?}, got {actual:?}")]
    StaleRevision {
        expected: Revision,
        actual: Revision,
    },
    #[error("edit range {range:?} out of bounds or not on UTF-8 char boundary (len={len})")]
    InvalidEditRange { range: SourceSpan, len: usize },
    #[error("overlapping edits in single transaction")]
    OverlappingEdits,
    #[error("buffer limit exceeded ({resulting_bytes} > {max_bytes})")]
    BufferLimitExceeded {
        resulting_bytes: usize,
        max_bytes: usize,
    },
    #[error("save already in flight for revision {revision:?} (op {operation_id:?})")]
    SaveAlreadyInFlight {
        revision: Revision,
        operation_id: OperationId,
    },
    #[error("external conflict prevents unforced save")]
    ExternalConflict,
    #[error("cannot write from read-only or truncated source: {0}")]
    CannotSaveSource(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveConfirmOutcome {
    ConfirmedClean,
    ConfirmedStillDirty,
    ConflictPreserved,
    DuplicateIgnored,
    StaleIgnored,
}

/// Default single-document mutable buffer ceiling (16 MiB) — larger files remain read-only.
pub const DEFAULT_MAX_EDIT_BUFFER_BYTES: usize = 16 * 1024 * 1024;

/// Single source of truth for a logical document shared across multiple `ViewId`s.
#[derive(Debug, Clone)]
pub struct DocumentSession {
    pub id: DocumentId,
    pub scope: DocumentScope,
    pub source: DocumentSource,
    pub current: Arc<SourceSnapshot>,
    pub saved_revision: Revision,
    pub saved_digest: ContentDigest,
    pub disk_base: Option<DiskVersion>,
    pub load: LoadState,
    pub save: SaveState,
    pub conflict: ConflictState,
    pub access: AccessMode,
    pub capabilities: Capabilities,
    pub history: EditHistory,
    pub max_buffer_bytes: usize,
    last_confirmed_save_op: Option<OperationId>,
    /// Set if an independent external disk modification arrived while a save was in flight.
    external_change_during_save: bool,
}

impl DocumentSession {
    pub fn new(
        source: DocumentSource,
        snapshot: SourceSnapshot,
        disk_base: Option<DiskVersion>,
        capabilities: Capabilities,
    ) -> Self {
        let access = if capabilities.can_edit && snapshot.encoding.is_losslessly_editable() {
            AccessMode::Editable
        } else {
            AccessMode::ReadOnly
        };
        let saved_revision = snapshot.revision;
        let saved_digest = snapshot.digest;
        let id = snapshot.id;
        let scope = snapshot.scope.clone();
        Self {
            id,
            scope,
            source,
            current: Arc::new(snapshot),
            saved_revision,
            saved_digest,
            disk_base,
            load: LoadState::Ready,
            save: SaveState::Idle,
            conflict: ConflictState::None,
            access,
            capabilities,
            history: EditHistory::default(),
            max_buffer_bytes: DEFAULT_MAX_EDIT_BUFFER_BYTES,
            last_confirmed_save_op: None,
            external_change_during_save: false,
        }
    }

    pub fn revision(&self) -> Revision {
        self.current.revision
    }

    /// Derived dirty state: undoing back to saved content cleanly resets dirty even as Revision rises.
    pub fn is_dirty(&self) -> bool {
        self.current.digest != self.saved_digest
    }

    pub fn is_saving(&self) -> bool {
        matches!(self.save, SaveState::Saving { .. })
    }

    pub fn has_conflict(&self) -> bool {
        !matches!(self.conflict, ConflictState::None)
    }

    pub fn can_edit(&self) -> bool {
        self.access == AccessMode::Editable
            && self.capabilities.can_edit
            && self.current.encoding.is_losslessly_editable()
    }

    pub fn apply_transaction(
        &mut self,
        tx: EditTransaction,
    ) -> Result<(Revision, EditMap), SessionError> {
        if !self.can_edit() {
            return Err(SessionError::ReadOnly(
                self.capabilities
                    .readonly_reason
                    .clone()
                    .unwrap_or_else(|| "read-only session".into()),
            ));
        }
        if tx.base_revision != self.current.revision {
            return Err(SessionError::StaleRevision {
                expected: self.current.revision,
                actual: tx.base_revision,
            });
        }
        if tx.edits.is_empty() {
            return Ok((self.current.revision, EditMap::default()));
        }

        let (next_snapshot, edit_map, record) =
            apply_edits_to_snapshot(&self.current, &tx.edits, tx.label, self.max_buffer_bytes)?;

        // Check for pure no-op (exact identical content): don't bump revision or pollute undo stack.
        if next_snapshot.digest == self.current.digest {
            return Ok((self.current.revision, EditMap::default()));
        }

        let new_rev = next_snapshot.revision;
        self.current = Arc::new(next_snapshot);
        self.history.push(record);
        Ok((new_rev, edit_map))
    }

    pub fn undo(&mut self) -> Result<Option<(Revision, EditMap)>, SessionError> {
        if !self.can_edit() {
            return Err(SessionError::ReadOnly("read-only session".into()));
        }
        let Some(rec) = self.history.undo_stack.last() else {
            return Ok(None);
        };
        let (next_snapshot, edit_map, _) = apply_edits_to_snapshot(
            &self.current,
            &rec.undo_edits,
            rec.label.clone(),
            self.max_buffer_bytes,
        )?;
        let rec = self.history.undo_stack.pop().expect("peeked undo record");
        let new_rev = next_snapshot.revision;
        self.current = Arc::new(next_snapshot);
        self.history.redo_stack.push(rec);
        Ok(Some((new_rev, edit_map)))
    }

    pub fn redo(&mut self) -> Result<Option<(Revision, EditMap)>, SessionError> {
        if !self.can_edit() {
            return Err(SessionError::ReadOnly("read-only session".into()));
        }
        let Some(rec) = self.history.redo_stack.last() else {
            return Ok(None);
        };
        let (next_snapshot, edit_map, _) = apply_edits_to_snapshot(
            &self.current,
            &rec.redo_edits,
            rec.label.clone(),
            self.max_buffer_bytes,
        )?;
        let rec = self.history.redo_stack.pop().expect("peeked redo record");
        let new_rev = next_snapshot.revision;
        self.current = Arc::new(next_snapshot);
        self.history.undo_stack.push(rec);
        Ok(Some((new_rev, edit_map)))
    }

    /// Begin a tracked save operation bound to the current revision snapshot.
    pub fn begin_save(
        &mut self,
        force_overwrite: bool,
    ) -> Result<(OperationId, Revision, Arc<SourceSnapshot>), SessionError> {
        if !self.capabilities.can_save || !self.can_edit() {
            return Err(SessionError::CannotSaveSource(
                self.capabilities
                    .readonly_reason
                    .clone()
                    .unwrap_or_else(|| "session is read-only".into()),
            ));
        }
        if let SaveState::Saving {
            revision,
            operation_id,
            ..
        } = self.save
        {
            return Err(SessionError::SaveAlreadyInFlight {
                revision,
                operation_id,
            });
        }
        if self.has_conflict() && !force_overwrite {
            return Err(SessionError::ExternalConflict);
        }
        if let Err(err) = self.current.encode_for_disk() {
            return Err(SessionError::CannotSaveSource(err.to_string()));
        }
        let op_id = OperationId::next();
        let snap = Arc::clone(&self.current);
        self.save = SaveState::Saving {
            revision: snap.revision,
            operation_id: op_id,
            digest: snap.digest,
        };
        self.external_change_during_save = false;
        Ok((op_id, snap.revision, snap))
    }

    /// Confirm an asynchronous/host save completion without clobbering newer edits or conflicts.
    pub fn confirm_save(
        &mut self,
        op_id: OperationId,
        new_disk: DiskVersion,
    ) -> SaveConfirmOutcome {
        if self.last_confirmed_save_op == Some(op_id) {
            return SaveConfirmOutcome::DuplicateIgnored;
        }
        let SaveState::Saving {
            revision: saving_rev,
            operation_id: active_op,
            digest: saving_digest,
        } = self.save
        else {
            return SaveConfirmOutcome::StaleIgnored;
        };
        if active_op != op_id {
            return SaveConfirmOutcome::StaleIgnored;
        }

        self.last_confirmed_save_op = Some(op_id);
        self.save = SaveState::Idle;

        if self.external_change_during_save {
            self.external_change_during_save = false;
            return SaveConfirmOutcome::ConflictPreserved;
        }

        self.saved_revision = saving_rev;
        self.saved_digest = saving_digest;
        self.disk_base = Some(new_disk);
        self.conflict = ConflictState::None;

        if self.is_dirty() {
            SaveConfirmOutcome::ConfirmedStillDirty
        } else {
            SaveConfirmOutcome::ConfirmedClean
        }
    }

    pub fn fail_save(&mut self, op_id: OperationId, reason: impl Into<String>) -> bool {
        if let SaveState::Saving { operation_id, .. } = self.save {
            if operation_id == op_id {
                self.save = SaveState::Failed {
                    operation_id: op_id,
                    reason: reason.into(),
                };
                return true;
            }
        }
        false
    }

    pub fn notify_external_modified(&mut self, disk: DiskVersion) {
        if self.is_saving() {
            self.external_change_during_save = true;
        }
        self.conflict = ConflictState::ExternalModified { disk };
    }

    pub fn notify_external_deleted(&mut self) {
        if self.is_saving() {
            self.external_change_during_save = true;
        }
        self.conflict = ConflictState::Deleted;
    }

    pub fn notify_external_replaced(&mut self) {
        if self.is_saving() {
            self.external_change_during_save = true;
        }
        self.conflict = ConflictState::Replaced;
    }

    pub fn last_confirmed_save_op(&self) -> Option<OperationId> {
        self.last_confirmed_save_op
    }

    pub fn set_last_confirmed_save_op(&mut self, op: Option<OperationId>) {
        self.last_confirmed_save_op = op;
    }

    /// Reload clean or user-confirmed content from disk, advancing revision monotonically.
    pub fn reload_from_disk(
        &mut self,
        raw_bytes: &[u8],
        truncated: bool,
        new_disk: DiskVersion,
    ) -> Revision {
        let next_rev = self.current.revision.next();
        let snap =
            SourceSnapshot::from_bytes(self.id, self.scope.clone(), next_rev, raw_bytes, truncated);
        self.saved_revision = snap.revision;
        self.saved_digest = snap.digest;
        self.disk_base = Some(new_disk);
        self.current = Arc::new(snap);
        self.conflict = ConflictState::None;
        self.save = SaveState::Idle;
        self.external_change_during_save = false;
        self.history.clear();
        next_rev
    }

    /// Replace full logical text (used during handoff draft restoration), keeping disk_base intact.
    pub fn restore_unsaved_draft(&mut self, draft_text: String) -> Revision {
        let next_rev = self.current.revision.next();
        let mut snap = SourceSnapshot::from_utf8(self.id, self.scope.clone(), next_rev, draft_text);
        snap.encoding = self.current.encoding;
        self.current = Arc::new(snap);
        next_rev
    }
}

fn apply_edits_to_snapshot(
    current: &SourceSnapshot,
    raw_edits: &[TextEdit],
    label: Option<String>,
    max_buffer_bytes: usize,
) -> Result<(SourceSnapshot, EditMap, HistoryRecord), SessionError> {
    let old_len = current.byte_len();
    let mut edits = raw_edits.to_vec();
    edits.sort_by_key(|e| (e.range.start, e.range.end));

    // Validate bounds, char boundaries, non-overlap, and resulting size limit.
    let mut prev_end = 0usize;
    let mut signed_delta: isize = 0;
    for (idx, edit) in edits.iter().enumerate() {
        if edit.range.end > old_len
            || !current.text.is_char_boundary(edit.range.start)
            || !current.text.is_char_boundary(edit.range.end)
        {
            return Err(SessionError::InvalidEditRange {
                range: edit.range,
                len: old_len,
            });
        }
        if idx > 0 && edit.range.start < prev_end {
            return Err(SessionError::OverlappingEdits);
        }
        prev_end = edit.range.end;
        signed_delta += edit.new_text.len() as isize - edit.range.len() as isize;
    }

    let resulting_bytes = (old_len as isize + signed_delta).max(0) as usize;
    if resulting_bytes > max_buffer_bytes {
        return Err(SessionError::BufferLimitExceeded {
            resulting_bytes,
            max_bytes: max_buffer_bytes,
        });
    }

    let mut deltas = Vec::with_capacity(edits.len());
    let mut undo_edits = Vec::with_capacity(edits.len());
    let mut redo_edits = Vec::with_capacity(edits.len());
    let mut approx_bytes = 64usize;

    // Precompute undo/redo edits in forward coordinates.
    let mut shift: isize = 0;
    for edit in &edits {
        let removed = current.text.slice_bytes(edit.range).into_owned();
        let new_start = (edit.range.start as isize + shift).max(0) as usize;
        let new_end = new_start + edit.new_text.len();
        approx_bytes += removed.len() + edit.new_text.len() + 48;
        deltas.push(EditDelta {
            old_range: edit.range,
            new_len: edit.new_text.len(),
        });
        undo_edits.push(TextEdit {
            range: SourceSpan::new(new_start, new_end),
            new_text: removed,
        });
        redo_edits.push(edit.clone());
        shift += edit.new_text.len() as isize - edit.range.len() as isize;
    }

    // Apply edits from back to front on a cloned Rope so earlier byte offsets remain valid.
    let mut rope = current.text.rope().clone();
    for edit in edits.iter().rev() {
        let cs = rope.byte_to_char(edit.range.start);
        let ce = rope.byte_to_char(edit.range.end);
        if cs < ce {
            rope.remove(cs..ce);
        }
        if !edit.new_text.is_empty() {
            rope.insert(cs, &edit.new_text);
        }
    }

    let text = ImmutableText::from_rope(rope);
    let digest = ContentDigest::from_rope(text.rope());
    let lines = Arc::new(LineIndex::build_from_rope(text.rope()));
    let mut encoding = current.encoding;
    encoding.raw_byte_len = text.len_bytes();
    encoding.has_trailing_newline =
        text.len_bytes() > 0 && text.rope().byte(text.len_bytes() - 1) == b'\n';

    let next_snapshot = SourceSnapshot {
        id: current.id,
        scope: current.scope.clone(),
        revision: current.revision.next(),
        text,
        digest,
        encoding,
        lines,
    };

    Ok((
        next_snapshot,
        EditMap::new(deltas),
        HistoryRecord {
            label,
            undo_edits,
            redo_edits,
            approx_bytes,
        },
    ))
}
