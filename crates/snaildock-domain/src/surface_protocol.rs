use std::collections::HashMap;

use serde::{Deserialize, Serialize};

pub const HOST_SURFACE_PROTOCOL_VERSION: u32 = 1;
pub const SHELL_ABI_VERSION: u32 = 1;
pub const HANDOFF_ENVELOPE_SCHEMA_VERSION: u32 = 1;

pub const SHELL_CAP_MENUS_V1: &str = "menus_v1";
pub const SHELL_CAP_HOT_UPDATE_V2: &str = "hot_update_v2";
pub const SHELL_CAP_BUNDLE_SYNC_V1: &str = "shell_bundle_sync_v1";
pub const SHELL_CAP_SILENT_RELAUNCH_V1: &str = "silent_relaunch_v1";
pub const SHELL_DEFAULT_CAPS: &str =
    "menus_v1,hot_update_v2,shell_bundle_sync_v1,silent_relaunch_v1";

pub const SECTION_WINDOWS_LAYOUT: u16 = 1;
pub const SECTION_COMPOSER_DRAFTS: u16 = 2;
pub const SECTION_TERMINAL_SCROLLS: u16 = 3;
pub const SECTION_MATRIX_STATE: u16 = 4;
pub const SECTION_DECK_DRAFTS: u16 = 5;
pub const SECTION_MODALS_SEARCH: u16 = 6;
pub const SECTION_WEBVIEW_SLOTS: u16 = 7;
pub const SECTION_DOCUMENT_WORKBENCH_V2: u16 = 8;

/// Align physical surface dimensions up to 128px buckets to avoid reallocating GPU IOSurfaces
/// and transferring Mach ports on every pixel of a 120Hz live window drag-resize.
pub fn bucket_surface_dimension(logical_px: f32, scale_factor: f32) -> u32 {
    let scale = if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor
    } else {
        1.0
    };
    let phys = (logical_px.max(1.0) * scale).ceil() as u32;
    let bucketed = (phys.saturating_add(127)) & !127;
    bucketed.clamp(128, 16_384)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerRole {
    Shadow,
    Active,
    Standby,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum UpdateTier {
    #[default]
    WorkerAndDaemon,
    ShellRequired,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum UpgradeOperation {
    #[default]
    UpgradeVersion,
    ReloadUi,
    RestartShell,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum UpgradeTxState {
    #[default]
    Pending,
    Verified,
    UpgradingDaemons,
    WarmingShadow,
    Quiescing,
    Promoting,
    Probation,
    Committing,
    Committed,
    CommittedBundleSyncPending,
    DeferredShellRequired,
    RolledBack,
    Failed,
    RecoveryRequired,
}

impl UpgradeTxState {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Committed
                | Self::CommittedBundleSyncPending
                | Self::DeferredShellRequired
                | Self::RolledBack
                | Self::Failed
                | Self::RecoveryRequired
        )
    }

    pub fn is_success(self) -> bool {
        matches!(self, Self::Committed | Self::CommittedBundleSyncPending)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ComponentUpgradeStatus {
    pub name: String,
    pub attempted: bool,
    pub upgraded: bool,
    pub skipped_reason: Option<String>,
    pub old_pid: Option<u32>,
    pub new_pid: Option<u32>,
    pub old_version: Option<String>,
    pub new_version: Option<String>,
    pub protocol_version: Option<u32>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct UpgradeTransactionRecord {
    pub tx_id: String,
    pub operation: UpgradeOperation,
    pub state: UpgradeTxState,
    pub shell_pid: u32,
    pub shell_version: String,
    pub from_version: String,
    pub to_version: String,
    pub source_slot: Option<String>,
    pub target_slot: Option<String>,
    pub old_worker_pid: Option<u32>,
    pub new_worker_pid: Option<u32>,
    pub generation_id: Option<u64>,
    pub cutover_ms: Option<u64>,
    pub rollback_ms: Option<u64>,
    pub replayed_inputs: usize,
    pub withheld_side_effect_inputs: usize,
    pub shell_bundle_updated: bool,
    pub shell_relaunch_recommended: bool,
    pub bundle_sync_error: Option<String>,
    pub components: Vec<ComponentUpgradeStatus>,
    pub error: Option<String>,
    pub updated_at_epoch: i64,
    pub updated_at_mono_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ShellControlRequest {
    Status,
    SubmitUpgrade {
        #[serde(default)]
        tx_id: Option<String>,
        slot_dir: String,
        #[serde(default)]
        force_fullscreen: bool,
    },
    ReloadUi {
        #[serde(default)]
        tx_id: Option<String>,
    },
    RestartShell {
        #[serde(default)]
        tx_id: Option<String>,
        #[serde(default)]
        target_app: Option<String>,
    },
    QueryTransaction {
        tx_id: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ShellControlResponse {
    Status {
        shell_pid: u32,
        shell_version: String,
        shell_abi_version: u32,
        protocol_version: u32,
        active_worker_id: Option<u64>,
        active_worker_pid: Option<u32>,
        active_worker_version: Option<String>,
        deferred_shell_version: Option<String>,
        latest_tx: Option<UpgradeTransactionRecord>,
    },
    TransactionResult {
        tx: UpgradeTransactionRecord,
    },
    Error {
        code: String,
        message: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ReleaseArtifactRef {
    pub url: String,
    pub sha256: String,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ReleaseArtifactsV2 {
    pub ui_worker: Option<ReleaseArtifactRef>,
    pub cored: Option<ReleaseArtifactRef>,
    pub muxd: Option<ReleaseArtifactRef>,
    pub shell_app: Option<ReleaseArtifactRef>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReleaseManifestV2 {
    pub schema_version: u32,
    pub version: String,
    pub shell_abi_version: u32,
    pub min_shell_version: String,
    pub min_muxd_protocol: u32,
    pub update_tier: UpdateTier,
    pub arch: String,
    pub commit_sha: Option<String>,
    pub published_at: Option<String>,
    pub notes: Option<String>,
    pub artifacts: ReleaseArtifactsV2,
}

impl Default for ReleaseManifestV2 {
    fn default() -> Self {
        Self {
            schema_version: 2,
            version: String::new(),
            shell_abi_version: SHELL_ABI_VERSION,
            min_shell_version: "0.1.0".into(),
            min_muxd_protocol: 1,
            update_tier: UpdateTier::WorkerAndDaemon,
            arch: if cfg!(target_arch = "aarch64") {
                "arm64".into()
            } else {
                "x86_64".into()
            },
            commit_sha: None,
            published_at: None,
            notes: None,
            artifacts: ReleaseArtifactsV2::default(),
        }
    }
}

impl ReleaseManifestV2 {
    /// Determine effective update tier against the currently running Tier 1 Shell.
    pub fn effective_tier_for_shell(&self, host_shell_version: &str, host_abi: u32) -> UpdateTier {
        if self.update_tier == UpdateTier::ShellRequired
            || self.shell_abi_version != host_abi
            || compare_semver_simple(host_shell_version, &self.min_shell_version).is_lt()
        {
            UpdateTier::ShellRequired
        } else {
            UpdateTier::WorkerAndDaemon
        }
    }
}

fn compare_semver_simple(a: &str, b: &str) -> std::cmp::Ordering {
    let parse = |s: &str| -> Vec<u64> {
        s.trim()
            .trim_start_matches(['v', 'V'])
            .split(['-', '+'])
            .next()
            .unwrap_or("")
            .split('.')
            .map(|p| p.trim().parse().unwrap_or(0))
            .collect()
    };
    let (va, vb) = (parse(a), parse(b));
    let n = va.len().max(vb.len());
    for i in 0..n {
        let ord = va
            .get(i)
            .copied()
            .unwrap_or(0)
            .cmp(&vb.get(i).copied().unwrap_or(0));
        if ord != std::cmp::Ordering::Equal {
            return ord;
        }
    }
    std::cmp::Ordering::Equal
}

/// Forward-compatible TLV envelope for transferring ephemeral UI state between UI Worker v1 and v2.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffSection {
    pub tag: u16,
    pub payload: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffEnvelope {
    pub schema_version: u32,
    pub captured_at_mono_ms: u64,
    pub sections: Vec<HandoffSection>,
}

impl Default for HandoffEnvelope {
    fn default() -> Self {
        Self {
            schema_version: HANDOFF_ENVELOPE_SCHEMA_VERSION,
            captured_at_mono_ms: 0,
            sections: Vec::new(),
        }
    }
}

impl HandoffEnvelope {
    pub fn put_section<T: Serialize>(&mut self, tag: u16, value: &T) -> Result<(), String> {
        let payload = serde_json::to_vec(value).map_err(|e| e.to_string())?;
        if let Some(existing) = self.sections.iter_mut().find(|s| s.tag == tag) {
            existing.payload = payload;
        } else {
            self.sections.push(HandoffSection { tag, payload });
        }
        Ok(())
    }

    pub fn get_section<T: for<'de> Deserialize<'de>>(&self, tag: u16) -> Option<T> {
        let sec = self.sections.iter().find(|s| s.tag == tag)?;
        serde_json::from_slice(&sec.payload).ok()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ComposerDraftSnapshot {
    pub session_id: String,
    pub text: String,
    pub cursor_byte: usize,
    pub selection_start: Option<usize>,
    pub history_index: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct DeckDraftSnapshot {
    pub window_id: u64,
    pub file_path: String,
    pub unsaved_content: String,
    pub cursor_offset: usize,
    pub scroll_y: f32,
}

/// Versioned Document Workbench session handoff payload (Doc 06 §6).
/// Emitted alongside legacy `SECTION_DECK_DRAFTS` for seamless Old→New and New→Old rollback.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DocumentWorkbenchHandoffV2 {
    pub schema_version: u32,
    pub sessions: Vec<DocumentSessionHandoff>,
    pub views: Vec<DocumentViewHandoff>,
}

impl Default for DocumentWorkbenchHandoffV2 {
    fn default() -> Self {
        Self {
            schema_version: 2,
            sessions: Vec::new(),
            views: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct DiagramCameraHandoff {
    pub node_id: u64,
    pub digest_hex: String,
    pub zoom: f32,
    pub show_source: bool,
    pub fit_mode: bool,
    pub pan_x: f32,
    pub pan_y: f32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct DocumentSessionHandoff {
    pub window_id: u64,
    pub scope_root: Option<String>,
    pub canonical_path: String,
    pub revision: u64,
    pub base_disk_mtime_ns: i64,
    pub base_disk_size: u64,
    pub base_disk_digest_hex: String,
    pub draft_digest_hex: String,
    pub encoding_newline: String,
    pub has_bom: bool,
    pub has_trailing_newline: bool,
    pub unsaved_content: Option<String>,
    pub is_dirty: bool,
    pub has_conflict: bool,
    pub conflict_kind: Option<String>,
    pub in_flight_save: bool,
    pub last_confirmed_save_op: Option<u64>,
    pub undo_snapshot_stack: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct DocumentViewHandoff {
    pub window_id: u64,
    pub canonical_path: String,
    pub view_mode: String,
    pub cursor_byte: usize,
    pub selection_anchor_byte: Option<usize>,
    pub scroll_anchor_byte: usize,
    pub scroll_y: f32,
    pub wrap: bool,
    pub show_outline: bool,
    pub show_toc: bool,
    pub json_tab: Option<String>,
    pub language_override: Option<String>,
    pub folded_lines: Vec<usize>,
    pub folded_keys: Vec<String>,
    pub diagram_cameras: Vec<DiagramCameraHandoff>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct WindowLayoutSnapshot {
    pub window_id: u64,
    pub route: String,
    pub active_project_path: Option<String>,
    pub active_session_id: Option<String>,
    pub matrix_scope: String,
    pub matrix_active_slot: usize,
    pub sidebar_collapsed: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct TerminalScrollSnapshot {
    pub scrolls_by_session: HashMap<String, usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct RemoteModifiers {
    pub control: bool,
    pub alt: bool,
    pub shift: bool,
    pub platform: bool,
    pub function: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RemoteMouseButton {
    Left,
    Right,
    Middle,
    NavigateBack,
    NavigateForward,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum RemoteCursorStyle {
    #[default]
    Arrow,
    IBeam,
    PointingHand,
    ClosedHand,
    OpenHand,
    ResizeLeftRight,
    ResizeUpDown,
    ResizeColumn,
    ResizeRow,
    OperationNotAllowed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum SurfaceBackingKind {
    #[default]
    IoSurfaceMachPort,
    ShmFd,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RemoteDisplayInfo {
    pub display_id: u32,
    pub uuid: String,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub scale_factor: f32,
    pub is_primary: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RemoteWindowDescriptor {
    pub window_id: u64,
    pub kind: String,
    pub title: String,
    pub x: f32,
    pub y: f32,
    pub logical_width: f32,
    pub logical_height: f32,
    pub scale_factor: f32,
    pub is_fullscreen: bool,
    pub is_borderless_fullscreen: bool,
    pub is_active: bool,
    pub is_minimized: bool,
    pub is_dark_mode: bool,
    pub display_id: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum RemoteImeEvent {
    SetMarkedText {
        text: String,
        selected_start: usize,
        selected_end: usize,
    },
    InsertText {
        text: String,
    },
    UnmarkText,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum RemoteInputEvent {
    MouseDown {
        button: RemoteMouseButton,
        x: f32,
        y: f32,
        click_count: usize,
        modifiers: RemoteModifiers,
    },
    MouseUp {
        button: RemoteMouseButton,
        x: f32,
        y: f32,
        click_count: usize,
        modifiers: RemoteModifiers,
    },
    MouseMove {
        x: f32,
        y: f32,
        pressed_button: Option<RemoteMouseButton>,
        modifiers: RemoteModifiers,
    },
    MouseExited {
        x: f32,
        y: f32,
        modifiers: RemoteModifiers,
    },
    ScrollWheel {
        x: f32,
        y: f32,
        delta_x: f32,
        delta_y: f32,
        precise: bool,
        modifiers: RemoteModifiers,
    },
    KeyDown {
        key: String,
        key_char: Option<String>,
        is_held: bool,
        modifiers: RemoteModifiers,
    },
    KeyUp {
        key: String,
        modifiers: RemoteModifiers,
    },
    ModifiersChanged {
        modifiers: RemoteModifiers,
        caps_lock: bool,
    },
    Ime(RemoteImeEvent),
    FocusChanged {
        active: bool,
    },
    HoverChanged {
        hovered: bool,
    },
    AppearanceChanged {
        dark: bool,
    },
    FullscreenChanged {
        fullscreen: bool,
        borderless: bool,
    },
    WindowMoved {
        x: f32,
        y: f32,
        display_id: u32,
    },
    CloseRequested,
    MenuAction {
        action_id: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SequencedInputEvent {
    pub input_seq: u64,
    pub window_id: u64,
    pub event: RemoteInputEvent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RemoteWindowAction {
    Activate,
    Minimize,
    Zoom,
    ToggleFullscreen,
    ToggleBorderlessFullscreen,
    StartMove,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SurfaceSlotMeta {
    pub slot_index: u8,
    pub mach_tag: u32,
    pub bucket_width: u32,
    pub bucket_height: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteMenu {
    pub name: String,
    pub items: Vec<RemoteMenuItem>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RemoteMenuItem {
    Separator,
    Action {
        name: String,
        action_id: u32,
        key_equivalent: Option<String>,
        modifiers: RemoteModifiers,
    },
    Submenu(RemoteMenu),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ShellToWorker {
    HelloAck {
        protocol_version: u32,
        shell_version: String,
        shell_abi_version: u32,
        worker_role: WorkerRole,
        generation_id: u64,
        backing_kind: SurfaceBackingKind,
        displays: Vec<RemoteDisplayInfo>,
        windows: Vec<RemoteWindowDescriptor>,
    },
    SurfaceAllocated {
        window_id: u64,
        logical_width: f32,
        logical_height: f32,
        scale_factor: f32,
        resize_token: u64,
        slots: Vec<SurfaceSlotMeta>,
    },
    Input(SequencedInputEvent),
    Resize {
        window_id: u64,
        logical_width: f32,
        logical_height: f32,
        scale_factor: f32,
        bucket_width: u32,
        bucket_height: u32,
        resize_token: u64,
        is_live_resize: bool,
    },
    RequestFrame {
        window_id: u64,
        vsync_ns: u64,
    },
    WindowOpened {
        request_id: u64,
        descriptor: RemoteWindowDescriptor,
    },
    WindowClosed {
        window_id: u64,
    },
    FreezeAndExportHandoff {
        last_input_seq: u64,
    },
    PromoteToActive {
        generation_id: u64,
        handoff: Option<HandoffEnvelope>,
        replay_inputs: Vec<SequencedInputEvent>,
    },
    EnterStandby,
    RestoreFromStandby {
        generation_id: u64,
        replay_inputs: Vec<SequencedInputEvent>,
    },
    Shutdown,
    InvokeMenuAction {
        action_id: u32,
    },
    /// Active main-thread liveness probe sent during probation (requires `hot_update_v2`).
    ProbeMainThread {
        probe_id: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum WorkerToShell {
    Hello {
        worker_version: String,
        build_id: String,
        protocol_version: u32,
        worker_pid: u32,
    },
    FrameReady {
        window_id: u64,
        slot_index: u8,
        frame_seq: u64,
        resize_token: u64,
        logical_width: f32,
        logical_height: f32,
        is_first_frame: bool,
    },
    UpdateImeAnchor {
        window_id: u64,
        focused: bool,
        caret_x: f32,
        caret_y: f32,
        caret_w: f32,
        caret_h: f32,
        has_marked_text: bool,
    },
    SetCursor {
        style: RemoteCursorStyle,
    },
    SetWindowTitle {
        window_id: u64,
        title: String,
    },
    OpenWindow {
        request_id: u64,
        kind: String,
        title: String,
        width: f32,
        height: f32,
        fullscreen: bool,
        borderless_fullscreen: bool,
    },
    CloseWindow {
        window_id: u64,
    },
    WindowAction {
        window_id: u64,
        action: RemoteWindowAction,
    },
    SyncWebView {
        window_id: u64,
        visible: bool,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        url: Option<String>,
        dark: bool,
    },
    ClipboardWrite {
        text: String,
    },
    HapticFeedback,
    OpenExternalUrl {
        url: String,
    },
    RevealInFinder {
        path: String,
    },
    HandoffExported {
        last_input_seq: u64,
        envelope: HandoffEnvelope,
    },
    Heartbeat {
        mono_ms: u64,
        frame_count: u64,
        generation_id: u64,
    },
    RequestHotUpgrade {
        release_dir: String,
        manifest: ReleaseManifestV2,
    },
    RequestQuit,
    SetMenus {
        menus: Vec<RemoteMenu>,
    },
    /// Submit a verified slot upgrade with an explicit transaction ID (requires `hot_update_v2`).
    RequestHotUpgradeWithTx {
        tx_id: String,
        release_dir: String,
        manifest: ReleaseManifestV2,
        force_fullscreen: bool,
    },
    /// Request a same-version Tier 2 UI Worker reload (Shell PID & NSWindow unchanged; requires `hot_update_v2`).
    RequestUiReload {
        tx_id: String,
    },
    /// Request an explicit Tier 1 Shell restart preserving PTYs & cored (requires `hot_update_v2`).
    RequestAppRestart {
        tx_id: String,
        target_app: Option<String>,
        /// When true, relaunch in background (`open -g`) without activating or stealing focus.
        #[serde(default)]
        silent: bool,
    },
    /// Confirm inputs applied on GPUI's main thread plus executed side-effect op IDs (requires `hot_update_v2`).
    InputApplied {
        last_applied_seq: u64,
        op_acks: Vec<String>,
    },
    /// Reply to [`ShellToWorker::ProbeMainThread`] from the GPUI main thread (requires `hot_update_v2`).
    MainThreadPong {
        probe_id: u64,
        frame_count: u64,
        last_applied_input_seq: u64,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bucketed_resize_and_handoff_tlv_and_manifest_grading() {
        assert_eq!(bucket_surface_dimension(1200.0, 2.0), 2432);
        assert_eq!(bucket_surface_dimension(1210.0, 2.0), 2432);
        assert_eq!(bucket_surface_dimension(1.0, 1.0), 128);

        let mut env = HandoffEnvelope::default();
        let draft = ComposerDraftSnapshot {
            session_id: "s1".into(),
            text: "未发送的中文草稿".into(),
            cursor_byte: 9,
            selection_start: Some(3),
            history_index: None,
        };
        env.put_section(SECTION_COMPOSER_DRAFTS, &vec![draft.clone()])
            .unwrap();
        // Unknown future section tag must survive roundtrip without breaking older/newer readers.
        env.sections.push(HandoffSection {
            tag: 9999,
            payload: b"{\"future\":true}".to_vec(),
        });
        let raw = serde_json::to_vec(&env).unwrap();
        let dec: HandoffEnvelope = serde_json::from_slice(&raw).unwrap();
        let got: Vec<ComposerDraftSnapshot> = dec.get_section(SECTION_COMPOSER_DRAFTS).unwrap();
        assert_eq!(got, vec![draft]);
        assert!(dec.get_section::<ComposerDraftSnapshot>(8888).is_none());
        assert_eq!(dec.sections.len(), 2);

        let m = ReleaseManifestV2 {
            version: "0.2.5".into(),
            shell_abi_version: SHELL_ABI_VERSION,
            min_shell_version: "0.2.0".into(),
            update_tier: UpdateTier::WorkerAndDaemon,
            ..Default::default()
        };
        assert_eq!(
            m.effective_tier_for_shell("0.2.0", SHELL_ABI_VERSION),
            UpdateTier::WorkerAndDaemon
        );
        assert_eq!(
            m.effective_tier_for_shell("0.1.0", SHELL_ABI_VERSION),
            UpdateTier::ShellRequired
        );
        assert_eq!(
            m.effective_tier_for_shell("0.2.5", SHELL_ABI_VERSION + 1),
            UpdateTier::ShellRequired
        );
    }

    #[test]
    fn document_workbench_v2_handoff_roundtrip_and_legacy_compat() {
        let mut env = HandoffEnvelope::default();
        let legacy = DeckDraftSnapshot {
            window_id: 7,
            file_path: "/tmp/demo/README.md".into(),
            unsaved_content: "你好世界\n# 标题".into(),
            cursor_offset: 3, // legacy char index -> byte offset 9
            scroll_y: 42.5,
        };
        let v2 = DocumentWorkbenchHandoffV2 {
            schema_version: 2,
            sessions: vec![DocumentSessionHandoff {
                window_id: 7,
                scope_root: Some("/tmp/demo".into()),
                canonical_path: "/tmp/demo/README.md".into(),
                revision: 5,
                base_disk_mtime_ns: 1_700_000_000,
                base_disk_size: 16,
                base_disk_digest_hex: "abc123".into(),
                draft_digest_hex: "def456".into(),
                encoding_newline: "lf".into(),
                has_bom: false,
                has_trailing_newline: true,
                unsaved_content: Some("你好世界\n# 标题".into()),
                is_dirty: true,
                has_conflict: false,
                conflict_kind: None,
                in_flight_save: false,
                last_confirmed_save_op: Some(42),
                undo_snapshot_stack: vec!["prev".into()],
            }],
            views: vec![DocumentViewHandoff {
                window_id: 7,
                canonical_path: "/tmp/demo/README.md".into(),
                view_mode: "split".into(),
                cursor_byte: 9,
                selection_anchor_byte: Some(3),
                scroll_anchor_byte: 9,
                scroll_y: 42.5,
                wrap: true,
                show_outline: false,
                show_toc: true,
                json_tab: None,
                language_override: Some("Markdown".into()),
                folded_lines: vec![10, 24],
                folded_keys: vec!["CodeBlock:0:1234".into()],
                diagram_cameras: vec![DiagramCameraHandoff {
                    node_id: 9,
                    digest_hex: "aa".repeat(32),
                    zoom: 1.5,
                    show_source: false,
                    fit_mode: false,
                    pan_x: 12.0,
                    pan_y: -4.0,
                }],
            }],
        };

        env.put_section(SECTION_DECK_DRAFTS, &vec![legacy.clone()])
            .unwrap();
        env.put_section(SECTION_DOCUMENT_WORKBENCH_V2, &v2).unwrap();

        let bytes = serde_json::to_vec(&env).unwrap();
        let decoded: HandoffEnvelope = serde_json::from_slice(&bytes).unwrap();
        let got_legacy: Vec<DeckDraftSnapshot> = decoded.get_section(SECTION_DECK_DRAFTS).unwrap();
        let got_v2: DocumentWorkbenchHandoffV2 =
            decoded.get_section(SECTION_DOCUMENT_WORKBENCH_V2).unwrap();
        assert_eq!(got_legacy, vec![legacy]);
        assert_eq!(got_v2, v2);

        // Verify backwards compatibility when older V2 payload omits new optional fields.
        let older_v2_json = r#"{
            "schema_version": 2,
            "sessions": [{
                "window_id": 7,
                "scope_root": "/tmp/demo",
                "canonical_path": "/tmp/demo/README.md",
                "revision": 5,
                "base_disk_mtime_ns": 1700000000,
                "base_disk_size": 16,
                "base_disk_digest_hex": "abc123",
                "encoding_newline": "lf",
                "has_bom": false,
                "has_trailing_newline": true,
                "unsaved_content": "old",
                "is_dirty": true,
                "has_conflict": false,
                "in_flight_save": false
            }],
            "views": [{
                "window_id": 7,
                "canonical_path": "/tmp/demo/README.md",
                "view_mode": "split",
                "cursor_byte": 3,
                "selection_anchor_byte": null,
                "scroll_anchor_byte": 3,
                "scroll_y": 10.0,
                "wrap": true,
                "show_outline": false,
                "show_toc": true,
                "json_tab": null,
                "folded_lines": [1]
            }]
        }"#;
        let parsed_older: DocumentWorkbenchHandoffV2 =
            serde_json::from_str(older_v2_json).unwrap();
        assert_eq!(parsed_older.sessions[0].last_confirmed_save_op, None);
        assert!(parsed_older.views[0].diagram_cameras.is_empty());

        // Verify RequestAppRestart serde backward compatibility when older callers omit `silent`.
        let legacy_restart: WorkerToShell = serde_json::from_str(
            r#"{"RequestAppRestart":{"tx_id":"tx-1","target_app":"/Applications/SnailDock.app"}}"#,
        )
        .unwrap();
        match legacy_restart {
            WorkerToShell::RequestAppRestart {
                tx_id,
                target_app,
                silent,
            } => {
                assert_eq!(tx_id, "tx-1");
                assert_eq!(target_app.as_deref(), Some("/Applications/SnailDock.app"));
                assert!(!silent);
            }
            other => panic!("unexpected variant: {other:?}"),
        }
        assert!(SHELL_DEFAULT_CAPS.contains(SHELL_CAP_SILENT_RELAUNCH_V1));
    }
}
