//! Bridge hooks connecting `snaildock-ui` (GPUI views) to Tier 2 `snaildock-ui-worker` and
//! Tier 1 `SnailDockShell` without breaking `--direct` single-process diagnostic mode.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use parking_lot::{Mutex, RwLock};
use snaildock_domain::{
    DeckDraftSnapshot, DocumentWorkbenchHandoffV2, HandoffEnvelope, OpAckRecord, OpCommitStatus,
    ReleaseSummaryDto, TerminalScrollSnapshot, UpdatePhase, UpdateSnapshotDto,
    WindowLayoutSnapshot, WorkerActivityReport, WorkerUpdateAction, SECTION_DECK_DRAFTS,
    SECTION_DOCUMENT_WORKBENCH_V2, SECTION_TERMINAL_SCROLLS, SECTION_WINDOWS_LAYOUT,
};

/// Callbacks implemented by `apps/snaildock-ui-worker` to forward OS-chrome and unified update
/// intents over `HostSurfaceProtocol` to Tier 1 `SnailDockShell`.
///
/// Notice: GPUI NEVER downloads, verifies, stages, or writes update files! It only sends
/// `WorkerUpdateAction` intents and observes read-only `UpdateSnapshotDto` pushed by Shell.
pub trait RemoteUiHostCallbacks: Send + Sync + 'static {
    #[allow(clippy::too_many_arguments)]
    fn sync_webview(
        &self,
        window_id: u64,
        visible: bool,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        url: Option<&str>,
        dark: bool,
    );
    fn send_update_action(&self, _action: WorkerUpdateAction) -> bool {
        false
    }
    fn any_remote_window_active(&self) -> bool {
        true
    }
    fn haptic_feedback(&self);
    fn is_shadow_role(&self) -> bool;
    fn shell_version(&self) -> Option<String> {
        None
    }
    fn request_quit(&self) {}
    /// Push live safe-point activity state changes (modal, dirty draft, in-flight save, IME) to
    /// Tier 1 Shell immediately so deferred updates can re-evaluate without polling (R06).
    fn on_activity_state_changed(&self, _report: WorkerActivityReport) {}
}

/// User-visible notice emitted when restoring a dirty draft detects external on-disk modification
/// and preserves a `0600` conflict copy without overwriting the source file (R06).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConflictRecoveryNotice {
    pub source_path: String,
    pub conflict_copy_path: String,
    pub conflict_kind: String,
    pub message: String,
}

#[derive(Default)]
struct HandoffMirrorState {
    windows: HashMap<u64, WindowLayoutSnapshot>,
    deck_drafts: HashMap<u64, DeckDraftSnapshot>,
    workbench_v2: HashMap<u64, DocumentWorkbenchHandoffV2>,
    terminal_scrolls: HashMap<String, usize>,
    pending_apply: Option<Arc<HandoffEnvelope>>,
    pending_apply_revision: u64,
    pending_applied_windows: HashSet<u64>,
    consumed_revision_by_window: HashMap<u64, u64>,
    active_modal_windows: HashSet<u64>,
    ime_marked_windows: HashSet<u64>,
    legacy_dirty_windows: HashSet<u64>,
    known_windows: HashSet<u64>,
    activity_revision: u64,
    last_pushed_activity: Option<(bool, bool, bool, bool)>,
    conflict_notices: VecDeque<ConflictRecoveryNotice>,
}

#[derive(Default)]
struct ActiveInputOpState {
    current: Option<(String, u64, u64)>,
    current_outcomes: Vec<OpAckRecord>,
    recent_acks: VecDeque<OpAckRecord>,
}

static REMOTE_CB: OnceLock<RwLock<Option<Arc<dyn RemoteUiHostCallbacks>>>> = OnceLock::new();
static HANDOFF_MIRROR: OnceLock<Mutex<HandoffMirrorState>> = OnceLock::new();
static ACTIVE_INPUT_OP: OnceLock<Mutex<ActiveInputOpState>> = OnceLock::new();
static UPDATE_SNAPSHOT: OnceLock<Mutex<UpdateSnapshotDto>> = OnceLock::new();
static UPDATE_SNAPSHOT_SEQ: AtomicU64 = AtomicU64::new(0);
static STANDBY_RESTORED_FLAG: AtomicBool = AtomicBool::new(false);

fn active_input_op_slot() -> &'static Mutex<ActiveInputOpState> {
    ACTIVE_INPUT_OP.get_or_init(|| Mutex::new(ActiveInputOpState::default()))
}

/// Bind the currently executing sequenced input event's stable `event_id` on GPUI's main thread
/// so PTY writes, cored RPCs, and atomic saves correlate with the exact triggering input (R04).
pub fn begin_active_input_op(event_id: String, input_seq: u64, window_id: u64) {
    let mut g = active_input_op_slot().lock();
    g.current = (!event_id.is_empty()).then_some((event_id, input_seq, window_id));
    g.current_outcomes.clear();
}

/// Read the active input event's `(op_id, input_seq, window_id)` if currently inside a sequenced input.
pub fn current_active_input_op() -> Option<(String, u64, u64)> {
    active_input_op_slot().lock().current.clone()
}

/// Record a business-operation commit outcome for the current or explicit `op_id` (R04).
pub fn record_active_input_op_outcome(
    op_id: String,
    status: OpCommitStatus,
    detail: Option<String>,
) {
    let mut g = active_input_op_slot().lock();
    let (input_seq, window_id) = g
        .current
        .as_ref()
        .map(|(_, seq, wid)| (*seq, *wid))
        .unwrap_or((0, 0));
    let rec = OpAckRecord {
        op_id,
        input_seq,
        window_id,
        status,
        detail,
    };
    g.current_outcomes.push(rec.clone());
    if g.recent_acks.len() >= 512 {
        g.recent_acks.pop_front();
    }
    g.recent_acks.push_back(rec);
}

/// Finalize the active sequenced input scope and return all recorded business-op outcomes (R04).
pub fn finish_active_input_op() -> Vec<OpAckRecord> {
    let mut g = active_input_op_slot().lock();
    g.current = None;
    std::mem::take(&mut g.current_outcomes)
}

/// Snapshot recent committed/known business-op outcomes for `HandoffExported` (R04).
pub fn recent_worker_op_acks() -> Vec<OpAckRecord> {
    active_input_op_slot()
        .lock()
        .recent_acks
        .iter()
        .cloned()
        .collect()
}

/// Store the latest read-only `UpdateSnapshotDto` pushed by Tier 1 Shell (strictly monotonic by `seq`, R10).
/// Out-of-order or stale lower/equal `seq` snapshots NEVER overwrite a newer snapshot!
pub fn push_remote_update_snapshot(snap: UpdateSnapshotDto) {
    let mut g = UPDATE_SNAPSHOT
        .get_or_init(|| Mutex::new(UpdateSnapshotDto::default()))
        .lock();
    let cur_seq = UPDATE_SNAPSHOT_SEQ.load(Ordering::Acquire);
    let accept = if cur_seq == 0 {
        snap.seq > 0 || !g.live_probed
    } else {
        snap.seq > g.seq
    };
    if accept {
        let next_seq = snap.seq.max(cur_seq.saturating_add(1));
        *g = snap;
        UPDATE_SNAPSHOT_SEQ.store(next_seq, Ordering::Release);
    }
}

/// Read the latest authoritative `UpdateSnapshotDto` pushed by Tier 1 Shell.
pub fn latest_remote_update_snapshot() -> UpdateSnapshotDto {
    UPDATE_SNAPSHOT
        .get_or_init(|| Mutex::new(UpdateSnapshotDto::default()))
        .lock()
        .clone()
}

pub fn remote_update_snapshot_seq() -> u64 {
    UPDATE_SNAPSHOT_SEQ.load(Ordering::Acquire)
}

/// Forward a unified update intent from GPUI to Tier 1 Shell.
pub fn send_remote_update_action(action: WorkerUpdateAction) -> bool {
    remote_ui_callbacks().is_some_and(|cb| cb.send_update_action(action))
}

/// Record that Tier 1 Shell rolled back a candidate UI Worker and restored this Standby worker.
pub fn record_standby_restored() {
    STANDBY_RESTORED_FLAG.store(true, Ordering::Release);
}

/// Take and clear the standby-restored rollback notification flag.
pub fn take_standby_restored() -> bool {
    STANDBY_RESTORED_FLAG.swap(false, Ordering::AcqRel)
}

fn cb_slot() -> &'static RwLock<Option<Arc<dyn RemoteUiHostCallbacks>>> {
    REMOTE_CB.get_or_init(|| RwLock::new(None))
}

fn mirror_slot() -> &'static Mutex<HandoffMirrorState> {
    HANDOFF_MIRROR.get_or_init(|| Mutex::new(HandoffMirrorState::default()))
}

/// Register the active Tier 2 UI Worker callback implementation before starting GPUI.
pub fn register_remote_ui_callbacks(cb: Arc<dyn RemoteUiHostCallbacks>) {
    *cb_slot().write() = Some(cb);
}

/// Return the registered Tier 2 UI Worker callbacks, or `None` when running in `--direct` mode.
pub fn remote_ui_callbacks() -> Option<Arc<dyn RemoteUiHostCallbacks>> {
    cb_slot().read().clone()
}

pub fn is_remote_worker_mode() -> bool {
    cb_slot().read().is_some()
}

pub fn remote_shell_version() -> Option<String> {
    remote_ui_callbacks().and_then(|cb| cb.shell_version())
}

pub fn request_remote_shell_quit() -> bool {
    if let Some(cb) = remote_ui_callbacks() {
        cb.request_quit();
        true
    } else {
        false
    }
}

pub fn any_remote_window_active() -> bool {
    remote_ui_callbacks().is_some_and(|cb| cb.any_remote_window_active())
}

/// Route `WKWebView` geometry/URL updates to Tier 1 Shell in 3-tier mode, or directly to AppKit
/// when running in `--direct` diagnostic mode.
#[allow(clippy::too_many_arguments)]
pub fn sync_preview_webview_bridged(
    window_uid: u64,
    visible: bool,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    url: Option<&str>,
    dark: bool,
) {
    if let Some(cb) = remote_ui_callbacks() {
        cb.sync_webview(window_uid, visible, x, y, w, h, url, dark);
    } else {
        snaildock_platform::sync_preview_webview_for_window(window_uid, visible, x, y, w, h, url);
        if visible {
            let bg = if dark { "#12151e" } else { "#f7f8fb" };
            let fg = if dark { "#e6ecf8" } else { "#1a1f2e" };
            snaildock_platform::sync_preview_webview_theme(window_uid, dark, bg, fg);
        }
    }
}

/// Update live ephemeral UI snapshot for a workspace window so `FreezeAndExportHandoff` can export
/// instantaneously with zero cross-thread lock contention.
pub fn update_window_handoff_mirror(
    layout: WindowLayoutSnapshot,
    deck_draft: Option<DeckDraftSnapshot>,
    workbench_v2: Option<DocumentWorkbenchHandoffV2>,
    terminal_scrolls: HashMap<String, usize>,
) {
    let mut g = mirror_slot().lock();
    let wid = layout.window_id;
    g.windows.insert(wid, layout);
    if let Some(d) = deck_draft {
        g.deck_drafts.insert(wid, d);
    } else {
        g.deck_drafts.remove(&wid);
    }
    if let Some(wb) = workbench_v2 {
        g.workbench_v2.insert(wid, wb);
    } else {
        g.workbench_v2.remove(&wid);
    }
    for (sid, offset) in terminal_scrolls {
        g.terminal_scrolls.insert(sid, offset);
    }
}

/// Update live document workbench handoff mirror for standalone document windows.
pub fn update_document_window_handoff_mirror(
    window_id: u64,
    deck_draft: Option<DeckDraftSnapshot>,
    workbench_v2: Option<DocumentWorkbenchHandoffV2>,
) {
    let mut g = mirror_slot().lock();
    if let Some(d) = deck_draft {
        g.deck_drafts.insert(window_id, d);
    } else {
        g.deck_drafts.remove(&window_id);
    }
    if let Some(wb) = workbench_v2 {
        g.workbench_v2.insert(window_id, wb);
    } else {
        g.workbench_v2.remove(&window_id);
    }
}

fn ui_monotonic_ms() -> u64 {
    static START: OnceLock<std::time::Instant> = OnceLock::new();
    START.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64
}

/// Remove a closed window's mirror entries so stale drafts or modals are never exported after close.
pub fn remove_window_handoff_mirror(window_id: u64) {
    let push_report = {
        let mut g = mirror_slot().lock();
        g.windows.remove(&window_id);
        g.deck_drafts.remove(&window_id);
        g.workbench_v2.remove(&window_id);
        g.pending_applied_windows.remove(&window_id);
        g.consumed_revision_by_window.remove(&window_id);
        g.active_modal_windows.remove(&window_id);
        g.ime_marked_windows.remove(&window_id);
        g.legacy_dirty_windows.remove(&window_id);
        g.known_windows.remove(&window_id);
        build_and_maybe_mark_activity_change(&mut g, ui_monotonic_ms(), &[])
    };
    if let Some(report) = push_report {
        if let Some(cb) = remote_ui_callbacks() {
            cb.on_activity_state_changed(report);
        }
    }
}

fn build_activity_report_locked(
    g: &HandoffMirrorState,
    captured_at_mono_ms: u64,
    extra_window_ids: &[u64],
) -> WorkerActivityReport {
    let active_modal = !g.active_modal_windows.is_empty();
    let ime_marked_text = !g.ime_marked_windows.is_empty();
    let in_flight_document_save = has_any_in_flight_document_save();
    let dirty_in_store = crate::document_host::DocumentSessionStore::global().has_any_dirty_draft();
    let dirty_in_mirror = !g.legacy_dirty_windows.is_empty()
        || !g.deck_drafts.is_empty()
        || g.workbench_v2
            .values()
            .any(|wb| wb.sessions.iter().any(|s| s.is_dirty));
    let dirty_unsaved_draft = dirty_in_store || dirty_in_mirror;
    let mut ids: Vec<u64> = g
        .known_windows
        .iter()
        .chain(g.windows.keys())
        .chain(extra_window_ids.iter())
        .copied()
        .collect();
    ids.sort_unstable();
    ids.dedup();
    WorkerActivityReport {
        active_modal,
        dirty_unsaved_draft,
        in_flight_document_save,
        ime_marked_text,
        window_ids: ids,
        report_revision: g.activity_revision.max(1),
        captured_at_mono_ms,
    }
}

fn build_and_maybe_mark_activity_change(
    g: &mut HandoffMirrorState,
    captured_at_mono_ms: u64,
    extra_window_ids: &[u64],
) -> Option<WorkerActivityReport> {
    let rep = build_activity_report_locked(g, captured_at_mono_ms, extra_window_ids);
    let flags = (
        rep.active_modal,
        rep.dirty_unsaved_draft,
        rep.in_flight_document_save,
        rep.ime_marked_text,
    );
    if g.last_pushed_activity != Some(flags) {
        g.activity_revision = g.activity_revision.saturating_add(1);
        g.last_pushed_activity = Some(flags);
        let mut updated = rep;
        updated.report_revision = g.activity_revision;
        Some(updated)
    } else {
        None
    }
}

/// Update live UI safe-point activity state for `window_id` (modal, dirty draft, IME preedit)
/// and proactively push `WorkerActivityReport` to Tier 1 Shell whenever flags change (R06).
pub fn report_window_ui_activity(
    window_id: u64,
    active_modal: bool,
    dirty_unsaved_draft: bool,
    ime_marked_text: bool,
) {
    let push_report = {
        let mut g = mirror_slot().lock();
        g.known_windows.insert(window_id);
        if active_modal {
            g.active_modal_windows.insert(window_id);
        } else {
            g.active_modal_windows.remove(&window_id);
        }
        if dirty_unsaved_draft {
            g.legacy_dirty_windows.insert(window_id);
        } else {
            g.legacy_dirty_windows.remove(&window_id);
        }
        if ime_marked_text {
            g.ime_marked_windows.insert(window_id);
        } else {
            g.ime_marked_windows.remove(&window_id);
        }
        build_and_maybe_mark_activity_change(&mut g, ui_monotonic_ms(), &[])
    };
    if let Some(report) = push_report {
        if let Some(cb) = remote_ui_callbacks() {
            cb.on_activity_state_changed(report);
        }
    }
}

/// Snapshot the live [`WorkerActivityReport`] across all windows and `DocumentSessionStore` (R06).
pub fn current_worker_activity_report(
    captured_at_mono_ms: u64,
    extra_window_ids: &[u64],
) -> WorkerActivityReport {
    let mut g = mirror_slot().lock();
    g.activity_revision = g.activity_revision.saturating_add(1);
    build_activity_report_locked(&g, captured_at_mono_ms, extra_window_ids)
}

/// Return true if any active `DocumentSession` currently has an atomic disk save in flight.
pub fn has_any_in_flight_document_save() -> bool {
    crate::document_host::DocumentSessionStore::global().has_any_in_flight_save()
}

/// Return true if any open document session or mirrored deck draft currently has unsaved changes.
pub fn has_any_dirty_document_draft() -> bool {
    let g = mirror_slot().lock();
    crate::document_host::DocumentSessionStore::global().has_any_dirty_draft()
        || !g.legacy_dirty_windows.is_empty()
        || !g.deck_drafts.is_empty()
        || g.workbench_v2
            .values()
            .any(|wb| wb.sessions.iter().any(|s| s.is_dirty))
}

/// Record a user-visible conflict-copy recovery notice when a restored draft conflicts with disk (R06).
pub fn record_conflict_recovery_notice(notice: ConflictRecoveryNotice) {
    let mut g = mirror_slot().lock();
    if g.conflict_notices.len() >= 64 {
        g.conflict_notices.pop_front();
    }
    g.conflict_notices.push_back(notice);
}

/// Read all recorded conflict recovery notices without clearing them.
pub fn recent_conflict_recovery_notices() -> Vec<ConflictRecoveryNotice> {
    mirror_slot()
        .lock()
        .conflict_notices
        .iter()
        .cloned()
        .collect()
}

/// Take and clear pending conflict recovery notices for display in UI toast/banner.
pub fn take_conflict_recovery_notices() -> Vec<ConflictRecoveryNotice> {
    mirror_slot().lock().conflict_notices.drain(..).collect()
}

/// Export all live ephemeral UI state into a forward-compatible TLV [`HandoffEnvelope`].
pub fn export_live_handoff_envelope(captured_at_mono_ms: u64) -> HandoffEnvelope {
    let g = mirror_slot().lock();
    let mut env = HandoffEnvelope {
        captured_at_mono_ms,
        ..Default::default()
    };
    let windows: Vec<WindowLayoutSnapshot> = g.windows.values().cloned().collect();
    if !windows.is_empty() {
        let _ = env.put_section(SECTION_WINDOWS_LAYOUT, &windows);
    }
    let deck_drafts: Vec<DeckDraftSnapshot> = g.deck_drafts.values().cloned().collect();
    if !deck_drafts.is_empty() {
        let _ = env.put_section(SECTION_DECK_DRAFTS, &deck_drafts);
    }
    if !g.workbench_v2.is_empty() {
        let mut combined = DocumentWorkbenchHandoffV2::default();
        for wb in g.workbench_v2.values() {
            combined.sessions.extend(wb.sessions.iter().cloned());
            combined.views.extend(wb.views.iter().cloned());
        }
        if !combined.sessions.is_empty() || !combined.views.is_empty() {
            let _ = env.put_section(SECTION_DOCUMENT_WORKBENCH_V2, &combined);
        }
    }
    if !g.terminal_scrolls.is_empty() {
        let _ = env.put_section(
            SECTION_TERMINAL_SCROLLS,
            &TerminalScrollSnapshot {
                scrolls_by_session: g.terminal_scrolls.clone(),
            },
        );
    }
    env
}

/// Queue an incoming [`HandoffEnvelope`] received on `PrepareShadowHandoff` / `PromoteToActive`.
pub fn queue_apply_handoff_envelope(env: HandoffEnvelope) {
    queue_apply_handoff_envelope_with_revision(0, env);
}

/// Queue an incoming [`HandoffEnvelope`] tagged with its exact `handoff_revision` so
/// `WorkerBridge::frame_ready` can prove `window_id` actually consumed this revision before
/// emitting [`ReadyToPresentToken`] (R05).
pub fn queue_apply_handoff_envelope_with_revision(revision: u64, env: HandoffEnvelope) {
    let mut g = mirror_slot().lock();
    g.pending_apply = Some(Arc::new(env));
    g.pending_apply_revision = revision;
    g.pending_applied_windows.clear();
}

/// Peek and mark the queued [`HandoffEnvelope`] as consumed for `window_id` only, recording
/// the exact consumed `handoff_revision` for R05 frame-ready proof verification.
pub fn take_pending_handoff_for_window(window_id: u64) -> Option<Arc<HandoffEnvelope>> {
    let mut g = mirror_slot().lock();
    let env = Arc::clone(g.pending_apply.as_ref()?);
    if !g.pending_applied_windows.insert(window_id) {
        return None;
    }
    let rev = g.pending_apply_revision;
    let slot = g.consumed_revision_by_window.entry(window_id).or_insert(0);
    *slot = (*slot).max(rev);
    Some(env)
}

/// Return the highest `handoff_revision` actually consumed via [`take_pending_handoff_for_window`]
/// for `window_id` (R05).
pub fn window_consumed_handoff_revision(window_id: u64) -> u64 {
    mirror_slot()
        .lock()
        .consumed_revision_by_window
        .get(&window_id)
        .copied()
        .unwrap_or(0)
}

/// Return the target release summary ONLY when the snapshot actually represents a pending
/// actionable update (never treating an already-applied or up-to-date `staged_release` as a new
/// update banner/button).
pub fn actionable_update_release(upd: &UpdateSnapshotDto) -> Option<&ReleaseSummaryDto> {
    if upd.phase == UpdatePhase::FullyApplied {
        return None;
    }
    if upd.phase == UpdatePhase::Idle && upd.available_release.is_none() {
        return None;
    }
    upd.staged_release.as_ref().or(upd.available_release.as_ref())
}

/// Format `(badge_text, target_version_label)` for an actionable update without ever emitting
/// redundant `vX.Y.Z → vX.Y.Z` badges when upgrading between builds of the same semver.
pub fn format_update_version_transition(
    cur_ver: &str,
    cur_build: u64,
    target: &ReleaseSummaryDto,
) -> (String, String) {
    if target.version != cur_ver {
        let target_lbl = format!("v{}", target.version);
        (format!("v{cur_ver} → {target_lbl}"), target_lbl)
    } else if target.build > 0 && cur_build > 0 && target.build != cur_build {
        let target_lbl = format!("v{} ({})", target.version, target.build);
        (
            format!("v{cur_ver} ({cur_build}) → {target_lbl}"),
            target_lbl,
        )
    } else if target.build > 0 {
        let target_lbl = format!("v{} ({})", target.version, target.build);
        (target_lbl.clone(), target_lbl)
    } else {
        let target_lbl = format!("v{}", target.version);
        (target_lbl.clone(), target_lbl)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn r10_push_remote_update_snapshot_ignores_out_of_order_and_stale_seq() {
        let base = remote_update_snapshot_seq() + 100;
        let newer = UpdateSnapshotDto {
            seq: base + 10,
            live_probed: true,
            tx_id: Some("tx-new".into()),
            phase: UpdatePhase::FullyApplied,
            result: "ok".into(),
            ..Default::default()
        };
        push_remote_update_snapshot(newer);
        assert_eq!(latest_remote_update_snapshot().tx_id.as_deref(), Some("tx-new"));
        assert_eq!(latest_remote_update_snapshot().seq, base + 10);

        // Out-of-order lower seq MUST be ignored!
        push_remote_update_snapshot(UpdateSnapshotDto {
            seq: base + 5,
            live_probed: true,
            tx_id: Some("tx-stale-lower".into()),
            phase: UpdatePhase::Downloading,
            ..Default::default()
        });
        assert_eq!(latest_remote_update_snapshot().tx_id.as_deref(), Some("tx-new"));
        assert_eq!(latest_remote_update_snapshot().seq, base + 10);

        // Duplicate equal seq MUST NOT overwrite!
        push_remote_update_snapshot(UpdateSnapshotDto {
            seq: base + 10,
            live_probed: true,
            tx_id: Some("tx-stale-equal".into()),
            phase: UpdatePhase::Idle,
            ..Default::default()
        });
        assert_eq!(latest_remote_update_snapshot().tx_id.as_deref(), Some("tx-new"));

        // Strictly higher seq IS accepted!
        push_remote_update_snapshot(UpdateSnapshotDto {
            seq: base + 11,
            live_probed: true,
            tx_id: Some("tx-next".into()),
            phase: UpdatePhase::Ready,
            ..Default::default()
        });
        assert_eq!(latest_remote_update_snapshot().tx_id.as_deref(), Some("tx-next"));
        assert_eq!(latest_remote_update_snapshot().seq, base + 11);
    }

    #[test]
    fn actionable_update_release_ignores_stale_staged_release_when_idle_or_applied() {
        let rel = ReleaseSummaryDto {
            release_id: "r17".into(),
            channel: "stable".into(),
            version: "0.1.7".into(),
            build: 17,
            release_tag: "v0.1.7".into(),
            published_at: None,
            archive_size: None,
        };

        // Idle + already_latest with stale staged_release must NOT look like a pending update.
        let idle_up_to_date = UpdateSnapshotDto {
            phase: UpdatePhase::Idle,
            result: "already_latest".into(),
            available_release: None,
            staged_release: Some(rel.clone()),
            ..Default::default()
        };
        assert!(actionable_update_release(&idle_up_to_date).is_none());

        // FullyApplied with desired/staged metadata must NOT look like a pending update.
        let applied = UpdateSnapshotDto {
            phase: UpdatePhase::FullyApplied,
            result: "ok".into(),
            available_release: Some(rel.clone()),
            staged_release: Some(rel.clone()),
            ..Default::default()
        };
        assert!(actionable_update_release(&applied).is_none());

        // Idle + available_release IS actionable.
        let idle_available = UpdateSnapshotDto {
            phase: UpdatePhase::Idle,
            result: "available".into(),
            available_release: Some(rel.clone()),
            staged_release: None,
            ..Default::default()
        };
        assert_eq!(
            actionable_update_release(&idle_available).map(|r| r.build),
            Some(17)
        );

        // Ready + staged_release IS actionable.
        let ready = UpdateSnapshotDto {
            phase: UpdatePhase::Ready,
            result: "verified".into(),
            available_release: None,
            staged_release: Some(rel),
            ..Default::default()
        };
        assert_eq!(actionable_update_release(&ready).map(|r| r.build), Some(17));
    }

    #[test]
    fn format_update_version_transition_includes_build_for_same_semver() {
        let newer_semver = ReleaseSummaryDto {
            release_id: "r18".into(),
            channel: "stable".into(),
            version: "0.1.8".into(),
            build: 18,
            release_tag: "v0.1.8".into(),
            published_at: None,
            archive_size: None,
        };
        assert_eq!(
            format_update_version_transition("0.1.7", 17, &newer_semver),
            ("v0.1.7 → v0.1.8".into(), "v0.1.8".into())
        );

        let same_semver_newer_build = ReleaseSummaryDto {
            release_id: "r17".into(),
            channel: "stable".into(),
            version: "0.1.7".into(),
            build: 17,
            release_tag: "v0.1.7".into(),
            published_at: None,
            archive_size: None,
        };
        assert_eq!(
            format_update_version_transition("0.1.7", 14, &same_semver_newer_build),
            ("v0.1.7 (14) → v0.1.7 (17)".into(), "v0.1.7 (17)".into())
        );
        // Same semver AND same build never produces `v0.1.7 → v0.1.7`.
        assert_eq!(
            format_update_version_transition("0.1.7", 17, &same_semver_newer_build),
            ("v0.1.7 (17)".into(), "v0.1.7 (17)".into())
        );
    }
}
