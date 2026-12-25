//! Bridge hooks connecting `snaildock-ui` (GPUI views) to Tier 2 `snaildock-ui-worker` and
//! Tier 1 `SnailDockShell` without breaking `--direct` single-process fallback mode.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use snaildock_domain::{
    ComposerDraftSnapshot, DeckDraftSnapshot, DocumentWorkbenchHandoffV2, HandoffEnvelope,
    ReleaseManifestV2, TerminalScrollSnapshot, WindowLayoutSnapshot, SECTION_COMPOSER_DRAFTS,
    SECTION_DECK_DRAFTS, SECTION_DOCUMENT_WORKBENCH_V2, SECTION_TERMINAL_SCROLLS,
    SECTION_WINDOWS_LAYOUT,
};
use parking_lot::{Mutex, RwLock};

/// Callbacks implemented by `apps/snaildock-ui-worker` to forward OS-chrome / hot-upgrade requests
/// over `HostSurfaceProtocol v1` to Tier 1 `SnailDockShell`.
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
    fn request_hot_upgrade(&self, release_dir: String, manifest: ReleaseManifestV2);
    fn request_hot_upgrade_with_tx(
        &self,
        _tx_id: String,
        release_dir: String,
        manifest: ReleaseManifestV2,
        _force_fullscreen: bool,
    ) {
        self.request_hot_upgrade(release_dir, manifest);
    }
    fn request_ui_reload(&self, _tx_id: String) -> bool {
        false
    }
    fn request_app_restart(&self, _tx_id: String, _target_app: Option<String>) -> bool {
        false
    }
    fn request_app_restart_with_mode(
        &self,
        tx_id: String,
        target_app: Option<String>,
        _silent: bool,
    ) -> bool {
        self.request_app_restart(tx_id, target_app)
    }
    fn shell_supports_hot_update_v2(&self) -> bool {
        false
    }
    fn shell_supports_bundle_sync(&self) -> bool {
        false
    }
    fn shell_supports_silent_relaunch(&self) -> bool {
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
}

#[derive(Default)]
struct HandoffMirrorState {
    windows: HashMap<u64, WindowLayoutSnapshot>,
    deck_drafts: HashMap<u64, DeckDraftSnapshot>,
    workbench_v2: HashMap<u64, DocumentWorkbenchHandoffV2>,
    composer_drafts: HashMap<String, ComposerDraftSnapshot>,
    terminal_scrolls: HashMap<String, usize>,
    pending_apply: Option<Arc<HandoffEnvelope>>,
    pending_applied_windows: HashSet<u64>,
}

static REMOTE_CB: OnceLock<RwLock<Option<Arc<dyn RemoteUiHostCallbacks>>>> = OnceLock::new();
static HANDOFF_MIRROR: OnceLock<Mutex<HandoffMirrorState>> = OnceLock::new();
static STANDBY_RESTORED_FLAG: AtomicBool = AtomicBool::new(false);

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

pub fn shell_supports_hot_update_v2() -> bool {
    remote_ui_callbacks().is_some_and(|cb| cb.shell_supports_hot_update_v2())
}

pub fn shell_supports_bundle_sync() -> bool {
    remote_ui_callbacks().is_some_and(|cb| cb.shell_supports_bundle_sync())
}

pub fn shell_supports_silent_relaunch() -> bool {
    remote_ui_callbacks().is_some_and(|cb| cb.shell_supports_silent_relaunch())
}

pub fn any_remote_window_active() -> bool {
    remote_ui_callbacks().is_some_and(|cb| cb.any_remote_window_active())
}

pub fn request_remote_ui_reload(tx_id: String) -> bool {
    remote_ui_callbacks().is_some_and(|cb| cb.request_ui_reload(tx_id))
}

pub fn request_remote_app_restart(tx_id: String, target_app: Option<String>) -> bool {
    remote_ui_callbacks().is_some_and(|cb| cb.request_app_restart(tx_id, target_app))
}

pub fn request_remote_app_restart_with_mode(
    tx_id: String,
    target_app: Option<String>,
    silent: bool,
) -> bool {
    remote_ui_callbacks()
        .is_some_and(|cb| cb.request_app_restart_with_mode(tx_id, target_app, silent))
}

/// Route `WKWebView` geometry/URL updates to Tier 1 Shell in 3-tier mode, or directly to AppKit
/// when running in `--direct` fallback mode.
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

/// Update live document workbench handoff mirror for standalone document windows
/// (`FilesWindowView`, `FilePreviewWindowView`) without overriding main workspace layouts.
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

/// Remove a closed window's mirror entries so stale drafts are never exported after window close.
pub fn remove_window_handoff_mirror(window_id: u64) {
    let mut g = mirror_slot().lock();
    g.windows.remove(&window_id);
    g.deck_drafts.remove(&window_id);
    g.workbench_v2.remove(&window_id);
    g.pending_applied_windows.remove(&window_id);
}

/// Return true if any active `DocumentSession` currently has an atomic disk save in flight.
/// Used by Tier 2 UI Worker `FreezeAndExportHandoff` quiesce barrier (Doc 06 §6 / HOT-001).
pub fn has_any_in_flight_document_save() -> bool {
    crate::document_host::DocumentSessionStore::global().has_any_in_flight_save()
}

/// Update an unsubmitted composer draft entry in the live handoff mirror.
pub fn update_composer_draft_mirror(draft: ComposerDraftSnapshot) {
    let mut g = mirror_slot().lock();
    if draft.text.is_empty() {
        g.composer_drafts.remove(&draft.session_id);
    } else {
        g.composer_drafts.insert(draft.session_id.clone(), draft);
    }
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
    let drafts: Vec<ComposerDraftSnapshot> = g.composer_drafts.values().cloned().collect();
    if !drafts.is_empty() {
        let _ = env.put_section(SECTION_COMPOSER_DRAFTS, &drafts);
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

/// Queue an incoming [`HandoffEnvelope`] received on `PromoteToActive` so every GPUI window
/// (`Workspace`, `FilesWindow`, `FilePreviewWindow`) applies its own slice once without stealing
/// other windows' handoff entries.
pub fn queue_apply_handoff_envelope(env: HandoffEnvelope) {
    let mut g = mirror_slot().lock();
    g.pending_apply = Some(Arc::new(env));
    g.pending_applied_windows.clear();
}

/// Peek and mark the queued [`HandoffEnvelope`] as consumed for `window_id` only.
pub fn take_pending_handoff_for_window(window_id: u64) -> Option<Arc<HandoffEnvelope>> {
    let mut g = mirror_slot().lock();
    let env = Arc::clone(g.pending_apply.as_ref()?);
    if !g.pending_applied_windows.insert(window_id) {
        return None;
    }
    Some(env)
}

/// Take and clear the queued [`HandoffEnvelope`] (legacy single-window helper).
pub fn take_pending_handoff_envelope() -> Option<HandoffEnvelope> {
    let mut g = mirror_slot().lock();
    g.pending_applied_windows.clear();
    g.pending_apply.take().map(|a| (*a).clone())
}
