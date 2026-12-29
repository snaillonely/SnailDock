use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde::{Deserialize, Serialize};

pub const HOST_SURFACE_PROTOCOL_VERSION: u32 = 1;
pub const SHELL_ABI_VERSION: u32 = 1;
pub const SHELL_ACTIVATION_EPOCH: u32 = 1;
pub const HANDOFF_ENVELOPE_SCHEMA_VERSION: u32 = 1;

pub const SHELL_CAP_MENUS_V1: &str = "menus_v1";
pub const SHELL_CAP_UNIFIED_UPDATE_V1: &str = "unified_update_v1";
pub const SHELL_CAP_INPUT_WATERMARK_V2: &str = "input_watermark_v2";
pub const SHELL_CAP_SHADOW_FRAME_GATE_V2: &str = "shadow_frame_gate_v2";
pub const SHELL_CAP_ACTIVITY_REPORT_V1: &str = "activity_report_v1";
pub const SHELL_CAP_UPDATE_SNAPSHOT_V2: &str = "update_snapshot_v2";
pub const SHELL_CAP_FILE_DIALOG_V1: &str = "file_dialog_v1";
pub const SHELL_DEFAULT_CAPS: &str =
    "menus_v1,unified_update_v1,input_watermark_v2,shadow_frame_gate_v2,activity_report_v1,update_snapshot_v2,file_dialog_v1";

pub const SECTION_WINDOWS_LAYOUT: u16 = 1;
pub const SECTION_COMPOSER_DRAFTS: u16 = 2;
pub const SECTION_TERMINAL_SCROLLS: u16 = 3;
pub const SECTION_DECK_DRAFTS: u16 = 5;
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

/// Machine-readable build & protocol contract emitted by `<binary> --release-info` (Doc 07 §3.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComponentReleaseInfo {
    pub component: String,
    pub version: String,
    pub build: u64,
    pub commit: String,
    pub build_id: String,
    pub arch: String,
    pub protocols: BTreeMap<String, (u32, u32)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activation_epoch: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff_read: Option<(u32, u32)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff_write: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub db_read: Option<(u32, u32)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub db_write: Option<u32>,
}

/// Compile-time build number injected by the unified release packager (`SNAILDOCK_BUILD_NUMBER`),
/// defaulting cleanly to `CARGO_PKG_VERSION_PATCH` (min 1) during raw `cargo test` / `cargo run`.
/// Fixed-size 160-byte ASCII release stamp slot (`@@SNAILDOCK_EMBEDDED_RELEASE_STAMP_V1:<ver>|<build>|<commit>...@@`).
/// Untouched (spaces) in normal builds; allows isolated multi-version archive gates (`P1-06`) to
/// stamp genuinely distinct compiled Mach-O binaries with native `(version, build, commit)`
/// identity without C wrapper shims.
#[used]
pub static EMBEDDED_RELEASE_STAMP_SLOT: [u8; 160] =
    *b"@@SNAILDOCK_EMBEDDED_RELEASE_STAMP_V1:                                                                                                                        @@";

fn parsed_embedded_release_stamp() -> Option<&'static (String, u64, String)> {
    static PARSED: std::sync::OnceLock<Option<(String, u64, String)>> = std::sync::OnceLock::new();
    PARSED
        .get_or_init(|| {
            let ptr = std::hint::black_box(EMBEDDED_RELEASE_STAMP_SLOT.as_ptr());
            let mut raw = [0u8; 160];
            for (idx, slot) in raw.iter_mut().enumerate() {
                // Volatile read prevents LLVM from constant-folding the initial space-padded array.
                *slot = unsafe { std::ptr::read_volatile(ptr.add(idx)) };
            }
            let s = std::str::from_utf8(&raw).ok()?;
            let inner = s
                .strip_prefix("@@SNAILDOCK_EMBEDDED_RELEASE_STAMP_V1:")?
                .strip_suffix("@@")?
                .trim();
            if inner.is_empty() {
                return None;
            }
            let mut parts = inner.splitn(3, '|');
            let ver = parts.next()?.trim();
            let build: u64 = parts.next()?.trim().parse().ok()?;
            let commit = parts.next()?.trim();
            if ver.is_empty() || build == 0 || commit.is_empty() {
                return None;
            }
            Some((ver.to_string(), build, commit.to_string()))
        })
        .as_ref()
}

pub fn effective_release_version() -> &'static str {
    static VER: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    VER.get_or_init(|| {
        if let Some((v, _, _)) = parsed_embedded_release_stamp() {
            return v.clone();
        }
        option_env!("SNAILDOCK_RELEASE_VERSION")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(env!("CARGO_PKG_VERSION"))
            .to_string()
    })
    .as_str()
}

pub fn compiled_build_number() -> u64 {
    if let Some((_, b, _)) = parsed_embedded_release_stamp() {
        return *b;
    }
    option_env!("SNAILDOCK_BUILD_NUMBER")
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&n| n > 0)
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION_PATCH").parse::<u64>().unwrap_or(1).max(1))
}

pub fn compiled_commit_sha() -> &'static str {
    option_env!("SNAILDOCK_COMMIT_SHA")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("dev-local")
}

pub fn effective_commit_sha() -> &'static str {
    static SHA: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    SHA.get_or_init(|| {
        if let Some((_, _, c)) = parsed_embedded_release_stamp() {
            return c.clone();
        }
        compiled_commit_sha().to_string()
    })
    .as_str()
}

#[allow(clippy::too_many_arguments)]
pub fn build_component_release_info(
    component: &str,
    protocols: &[(&str, (u32, u32))],
    activation_epoch: Option<u32>,
    handoff_read: Option<(u32, u32)>,
    handoff_write: Option<u32>,
    db_read: Option<(u32, u32)>,
    db_write: Option<u32>,
) -> ComponentReleaseInfo {
    let version = effective_release_version().to_string();
    let build = compiled_build_number();
    let commit = effective_commit_sha().to_string();
    let short_commit: String = commit.chars().take(12).collect();
    let build_id = format!("{component}-{version}-b{build}-{short_commit}");
    let mut proto_map = BTreeMap::new();
    for &(k, v) in protocols {
        proto_map.insert(k.to_string(), v);
    }
    ComponentReleaseInfo {
        component: component.to_string(),
        version,
        build,
        commit,
        build_id,
        arch: host_release_arch().to_string(),
        protocols: proto_map,
        activation_epoch,
        handoff_read,
        handoff_write,
        db_read,
        db_write,
    }
}

/// Unified Update Engine state machine phases (Doc 07 §7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum UpdatePhase {
    #[default]
    Idle,
    Checking,
    Downloading,
    Verifying,
    Staging,
    Ready,
    WaitingSafe,
    Preparing,
    Activating,
    Observing,
    RuntimeCommitted,
    Installing,
    AwaitingShellRestart,
    FullyApplied,
    Recovering,
    RecoveryRequired,
    /// Mixed compatible generations: e.g. UI Worker updated while compatible older daemon was
    /// deferred, or daemon(s) upgraded while UI Worker cutover rolled back/deferred (R07, Doc 07 §7).
    /// Always appended at the end of the enum for postcard wire ordering compatibility; legacy
    /// workers without `SHELL_CAP_UPDATE_SNAPSHOT_V2` receive a downgraded snapshot.
    PartialCompatible,
}

impl UpdatePhase {
    pub fn is_busy(self) -> bool {
        matches!(
            self,
            Self::Checking
                | Self::Downloading
                | Self::Verifying
                | Self::Staging
                | Self::Preparing
                | Self::Activating
                | Self::Observing
                | Self::Installing
                | Self::Recovering
        )
    }
}

/// Operations tracked in the unified Update Engine ledger (Doc 07 §7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum UpdateOperation {
    #[default]
    Check,
    Prepare,
    ImportLocal,
    Apply,
    ReloadUi,
    RestartShell,
    Retry,
    Cancel,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateErrorDto {
    pub code: String,
    pub stage: String,
    pub retryable: bool,
    pub display_message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct DeferredComponentDto {
    pub role: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ComponentRuntimeDto {
    pub role: String,
    pub version: String,
    pub build: u64,
    pub build_id: String,
    pub component_hash: String,
    pub pid: Option<u32>,
    pub exec_generation: u64,
    pub health: String,
    pub protocol_summary: String,
    /// Verified `ReleaseId` hex when matched in `ReleaseStore` (R07).
    pub release_id: Option<String>,
    /// Verified `BootstrapAnchor` ID when running from initial signed `.app` bundle (R07).
    pub bootstrap_id: Option<String>,
    /// OS process start identity (`start_sec:start_usec`) preventing PID reuse confusion (R07).
    pub pid_start_identity: Option<String>,
    /// Measured writer epoch (`cored` active generation / worker generation) (R07).
    pub writer_epoch: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ReleaseSummaryDto {
    pub release_id: String,
    pub channel: String,
    pub version: String,
    pub build: u64,
    pub release_tag: String,
    pub published_at: Option<String>,
    pub archive_size: Option<u64>,
}

/// Read-only update snapshot pushed by Tier 1 Shell to GPUI Worker and returned by CLI JSON (Doc 07 §12).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct UpdateSnapshotDto {
    pub schema_version: u32,
    pub seq: u64,
    pub live_probed: bool,
    pub tx_id: Option<String>,
    pub operation: Option<UpdateOperation>,
    pub phase: UpdatePhase,
    pub result: String,
    pub retry_after_epoch: Option<i64>,
    pub downloaded_bytes: u64,
    pub expected_bytes: u64,
    pub available_release: Option<ReleaseSummaryDto>,
    pub staged_release: Option<ReleaseSummaryDto>,
    pub installed_release: Option<ReleaseSummaryDto>,
    pub desired_release: Option<ReleaseSummaryDto>,
    pub runtime_components: Vec<ComponentRuntimeDto>,
    pub shell_restart_required: bool,
    pub bundle_sync_pending: bool,
    pub deferred_reason: Option<String>,
    pub can_cancel: bool,
    pub error: Option<UpdateErrorDto>,
    /// Side-effect inputs whose external execution outcome could not be proven on rollback (R04).
    #[serde(default)]
    pub unknown_side_effects: Vec<UnknownSideEffectNotice>,
    /// Deferred or un-upgraded runtime components with explicit per-role reasons (R07).
    #[serde(default)]
    pub deferred_components: Vec<DeferredComponentDto>,
    /// Independent flag: true whenever runtime components are in a legal mixed-generation state (R07).
    #[serde(default)]
    pub partial_compatible: bool,
    /// Explicit machine-readable next step aligned with Doc 08 R07's status table (R07).
    #[serde(default)]
    pub next_action: String,
    /// Optional release whose App source-code fingerprint (`SNAILDOCK_SHELL_CODE_FP`) matches the
    /// currently running App binary when disk was updated in-place without relaunching (P03).
    #[serde(default)]
    pub code_compatible_release: Option<ReleaseSummaryDto>,
}

impl UpdateSnapshotDto {
    /// Downgrade a snapshot for legacy HSPv1 Workers that do NOT advertise
    /// `SHELL_CAP_UPDATE_SNAPSHOT_V2` so they never observe unknown `UpdatePhase::PartialCompatible`
    /// while still seeing `result = "partial_compatible"` and per-role reasons in `deferred_reason`.
    pub fn downgrade_for_legacy_receiver(&self) -> Self {
        let mut out = self.clone();
        if out.phase == UpdatePhase::PartialCompatible {
            out.phase = UpdatePhase::RuntimeCommitted;
            if out.result.is_empty() || out.result == "fully_applied" {
                out.result = "partial_compatible".into();
            }
            if out.deferred_reason.is_none() && !out.deferred_components.is_empty() {
                let summary = out
                    .deferred_components
                    .iter()
                    .map(|d| format!("{}: {}", d.role, d.reason))
                    .collect::<Vec<_>>()
                    .join("; ");
                out.deferred_reason = Some(summary);
            }
        }
        out
    }
}

/// User-configurable update preferences synced from GPUI settings to Tier 1 Shell (Doc 07 §12.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct UpdatePolicyDto {
    pub auto_check: bool,
    pub auto_install: bool,
    pub allow_background_shell_restart: bool,
    pub check_interval_secs: u64,
    pub proxy_mode: String,
    pub proxy_custom_url: String,
}

/// Explicit intent messages sent by GPUI UI Worker to Tier 1 Shell (UI never downloads/stages/writes).
/// Uses standard externally-tagged Serde encoding so `postcard` (`HSP1`) can round-trip every variant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkerUpdateAction {
    Check,
    Prepare,
    Apply,
    Cancel {
        tx_id: Option<String>,
    },
    Retry {
        tx_id: Option<String>,
    },
    ReloadUi,
    RestartShell {
        #[serde(default)]
        silent: bool,
    },
    SyncPolicy(UpdatePolicyDto),
}

/// Explicit per-window render completion proof for Shadow/Promote cutover (Doc 07 §9.1 step 6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadyToPresentToken {
    pub tx_id: String,
    pub handoff_revision: u64,
    pub window_id: u64,
    pub topology_epoch: u64,
    pub resize_token: u64,
    pub surface_generation: u64,
    pub frame_seq: u64,
    /// Swapchain slot index actually rendered for this ready token (R05).
    #[serde(default)]
    pub slot_index: u8,
    /// Whether this window actually consumed the queued `HandoffEnvelope` for `handoff_revision` (R05).
    #[serde(default)]
    pub handoff_consumed: bool,
}

/// Classification of an input event for cutover / rollback safety (R04, Doc 07 §9.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputSideEffectClass {
    /// Editable text / navigation / scroll / IME composition state safe to preserve or replay.
    EditableState,
    /// Command submit, shortcut, mouse click, menu action, close request, or newline paste that may
    /// trigger PTY execution, disk writes, or external side effects. NEVER treated as plain text.
    SideEffectCandidate,
}

/// Classify a [`RemoteInputEvent`] into editable state vs potential external side effect (R04).
pub fn classify_input_event(ev: &RemoteInputEvent) -> InputSideEffectClass {
    match ev {
        RemoteInputEvent::KeyDown {
            key,
            key_char,
            modifiers,
            ..
        } => {
            if modifiers.control || modifiers.platform || modifiers.alt {
                return InputSideEffectClass::SideEffectCandidate;
            }
            if key.eq_ignore_ascii_case("enter")
                || key.eq_ignore_ascii_case("return")
                || key.eq_ignore_ascii_case("escape")
                || key.eq_ignore_ascii_case("tab")
                || key_char
                    .as_deref()
                    .is_some_and(|s| s.contains('\n') || s.contains('\r'))
            {
                return InputSideEffectClass::SideEffectCandidate;
            }
            InputSideEffectClass::EditableState
        }
        RemoteInputEvent::KeyUp { modifiers, .. } => {
            if modifiers.control || modifiers.platform || modifiers.alt {
                InputSideEffectClass::SideEffectCandidate
            } else {
                InputSideEffectClass::EditableState
            }
        }
        RemoteInputEvent::Ime(RemoteImeEvent::InsertText { text }) => {
            if text.contains('\n') || text.contains('\r') {
                InputSideEffectClass::SideEffectCandidate
            } else {
                InputSideEffectClass::EditableState
            }
        }
        RemoteInputEvent::MouseDown { .. }
        | RemoteInputEvent::MouseUp { .. }
        | RemoteInputEvent::MenuAction { .. }
        | RemoteInputEvent::CloseRequested => InputSideEffectClass::SideEffectCandidate,
        RemoteInputEvent::Ime(RemoteImeEvent::SetMarkedText { .. } | RemoteImeEvent::UnmarkText)
        | RemoteInputEvent::MouseMove { .. }
        | RemoteInputEvent::MouseExited { .. }
        | RemoteInputEvent::ScrollWheel { .. }
        | RemoteInputEvent::ModifiersChanged { .. }
        | RemoteInputEvent::FocusChanged { .. }
        | RemoteInputEvent::FullscreenChanged { .. }
        | RemoteInputEvent::WindowMoved { .. } => InputSideEffectClass::EditableState,
    }
}

/// Business-operation commit status reported across `Worker <-> Shell` (R04).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpCommitStatus {
    /// Durably committed / confirmed by daemon (`muxd` full PTY write, `cored`, or atomic file save).
    Committed,
    /// Confirmed NOT executed (e.g., rejected pre-mutation by fencing token or preflight); safe to resubmit.
    ConfirmedNotExecuted,
    /// Outcome cannot be proven (e.g., crash between write and ACK); MUST NOT blind replay.
    UnknownExternalEffect,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpAckRecord {
    pub op_id: String,
    #[serde(default)]
    pub input_seq: u64,
    #[serde(default)]
    pub window_id: u64,
    pub status: OpCommitStatus,
    #[serde(default)]
    pub detail: Option<String>,
}

/// User-visible notice when a side-effect input's external outcome could not be confirmed after rollback (R04).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnknownSideEffectNotice {
    pub window_id: u64,
    pub input_seq: u64,
    pub event_id: String,
    pub summary: String,
}

/// Live worker UI activity snapshot reported to Shell for safe-point decisions (R06).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct WorkerActivityReport {
    pub active_modal: bool,
    pub dirty_unsaved_draft: bool,
    pub in_flight_document_save: bool,
    pub ime_marked_text: bool,
    pub window_ids: Vec<u64>,
    pub report_revision: u64,
    pub captured_at_mono_ms: u64,
}

/// Tracks dispatched vs applied input sequence numbers both globally and per-window,
/// strictly advancing contiguous watermarks without ever skipping gaps or losing out-of-order ACKs (R04).
#[derive(Debug, Clone, Default)]
pub struct ContiguousInputTracker {
    global_pending: BTreeSet<u64>,
    global_out_of_order_applied: BTreeSet<u64>,
    global_contiguous: u64,
    global_received_max: u64,
    windows: HashMap<u64, WindowInputTracker>,
    seq_to_window: HashMap<u64, u64>,
}

#[derive(Debug, Clone, Default)]
struct WindowInputTracker {
    pending: BTreeSet<u64>,
    out_of_order_applied: BTreeSet<u64>,
    contiguous: u64,
    received_max: u64,
}

impl WindowInputTracker {
    fn record_dispatched(&mut self, seq: u64) {
        if seq == 0 {
            return;
        }
        self.received_max = self.received_max.max(seq);
        if seq > self.contiguous {
            self.pending.insert(seq);
            self.drain_contiguous();
        }
    }

    fn record_applied(&mut self, seq: u64) {
        if seq == 0 || seq <= self.contiguous {
            return;
        }
        self.out_of_order_applied.insert(seq);
        self.drain_contiguous();
    }

    fn drain_contiguous(&mut self) {
        while let Some(&next) = self.pending.first() {
            if self.out_of_order_applied.remove(&next) {
                self.pending.pop_first();
                self.contiguous = self.contiguous.max(next);
            } else {
                break;
            }
        }
        // Prune any stale out-of-order entries already covered by `contiguous`.
        self.out_of_order_applied.retain(|&s| s > self.contiguous);
    }
}

impl ContiguousInputTracker {
    pub fn record_dispatched(&mut self, window_id: u64, seq: u64) {
        if seq == 0 {
            return;
        }
        self.global_received_max = self.global_received_max.max(seq);
        if seq > self.global_contiguous {
            self.global_pending.insert(seq);
            self.seq_to_window.insert(seq, window_id);
            self.drain_global();
        }
        self.windows
            .entry(window_id)
            .or_default()
            .record_dispatched(seq);
    }

    /// Record that a single input sequence number finished processing on the main thread.
    /// Duplicate and out-of-order ACKs are handled idempotently and NEVER advance the
    /// contiguous watermark across an unapplied gap.
    pub fn record_applied(&mut self, window_id: Option<u64>, seq: u64) {
        if seq == 0 {
            return;
        }
        let resolved_wid = window_id.or_else(|| self.seq_to_window.get(&seq).copied());
        if let Some(wid) = resolved_wid {
            self.windows.entry(wid).or_default().record_applied(seq);
        }
        if seq > self.global_contiguous {
            self.global_out_of_order_applied.insert(seq);
            self.drain_global();
        }
    }

    /// Seed inherited handoff watermarks on a newly promoted candidate worker so it knows
    /// all inputs up to the handoff cutover point were already applied by its predecessor (R04).
    pub fn seed_baseline(&mut self, global_seq: u64, by_window: &BTreeMap<u64, u64>) {
        if global_seq > self.global_contiguous {
            self.global_contiguous = global_seq;
            self.global_received_max = self.global_received_max.max(global_seq);
            self.global_pending.retain(|&s| s > global_seq);
            self.global_out_of_order_applied.retain(|&s| s > global_seq);
            self.seq_to_window.retain(|&s, _| s > global_seq);
        }
        for (&wid, &wseq) in by_window {
            let w = self.windows.entry(wid).or_default();
            if wseq > w.contiguous {
                w.contiguous = wseq;
                w.received_max = w.received_max.max(wseq);
                w.pending.retain(|&s| s > wseq);
                w.out_of_order_applied.retain(|&s| s > wseq);
            }
        }
    }

    /// Account for a sequence number that was settled (committed or explicitly withheld) on
    /// another worker generation during rollback so it never leaves a permanent watermark gap (R04).
    pub fn record_settled_skipped(&mut self, window_id: u64, seq: u64) {
        if seq == 0 {
            return;
        }
        self.record_dispatched(window_id, seq);
        self.record_applied(Some(window_id), seq);
    }

    /// Legacy monotonic watermark update for workers that do not advertise `input_watermark_v2`.
    pub fn record_legacy_applied_watermark(&mut self, watermark: u64) {
        if watermark <= self.global_contiguous {
            return;
        }
        self.global_contiguous = watermark;
        self.global_pending.retain(|&s| s > watermark);
        self.global_out_of_order_applied.retain(|&s| s > watermark);
        self.seq_to_window.retain(|&s, _| s > watermark);
        for w in self.windows.values_mut() {
            w.contiguous = w.contiguous.max(w.received_max.min(watermark));
            w.pending.retain(|&s| s > watermark);
            w.out_of_order_applied.retain(|&s| s > watermark);
        }
    }

    fn drain_global(&mut self) {
        while let Some(&next) = self.global_pending.first() {
            if self.global_out_of_order_applied.remove(&next) {
                self.global_pending.pop_first();
                self.seq_to_window.remove(&next);
                self.global_contiguous = self.global_contiguous.max(next);
            } else {
                break;
            }
        }
        self.global_out_of_order_applied
            .retain(|&s| s > self.global_contiguous);
    }

    pub fn global_contiguous_applied(&self) -> u64 {
        self.global_contiguous
    }

    pub fn global_received_max(&self) -> u64 {
        self.global_received_max
    }

    pub fn pending_count(&self) -> usize {
        self.global_pending
            .iter()
            .filter(|s| !self.global_out_of_order_applied.contains(s))
            .count()
    }

    pub fn window_contiguous_applied(&self, window_id: u64) -> u64 {
        self.windows.get(&window_id).map_or(0, |w| w.contiguous)
    }

    pub fn window_contiguous_applied_map(&self) -> BTreeMap<u64, u64> {
        self.windows
            .iter()
            .map(|(&wid, w)| (wid, w.contiguous))
            .collect()
    }

    pub fn window_received_max_map(&self) -> BTreeMap<u64, u64> {
        self.windows
            .iter()
            .map(|(&wid, w)| (wid, w.received_max))
            .collect()
    }

    /// Return true iff all inputs up to `expected_global` (and every per-window expectation)
    /// have been contiguously applied with zero pending gaps.
    pub fn is_caught_up(
        &self,
        expected_global: u64,
        expected_by_window: &BTreeMap<u64, u64>,
    ) -> bool {
        if self.global_contiguous < expected_global {
            return false;
        }
        if self.global_pending.iter().any(|&s| s <= expected_global) {
            return false;
        }
        if self.global_received_max > self.global_contiguous {
            return false;
        }
        for (&wid, &exp) in expected_by_window {
            if exp > 0 && self.window_contiguous_applied(wid) < exp {
                return false;
            }
        }
        true
    }
}

/// Per-window placement & display identity saved before a controlled Tier 1 Shell restart (R06).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct WindowRelaunchRecord {
    pub window_id: u64,
    pub kind: String,
    pub title: String,
    pub frame: [f64; 4],
    pub display_id: u32,
    pub display_uuid: Option<String>,
    pub was_fullscreen: bool,
    pub was_borderless_fullscreen: bool,
    pub was_minimized: bool,
    pub is_active: bool,
    pub is_dark_mode: bool,
}

/// One-shot handoff state persisted immediately before a Tier 1 Shell restart so the replacement
/// `.app` preserves multi-window placement, display UUIDs, native fullscreen intent, boot nonce,
/// silent launch, and a short-lived `0600` draft/layout checkpoint retained until confirmed restored (R06).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ShellRelaunchState {
    pub tx_id: Option<String>,
    pub linked_install_tx_id: Option<String>,
    pub boot_nonce: Option<String>,
    pub silent: bool,
    pub target_version: Option<String>,
    pub target_build: Option<u64>,
    pub created_at_epoch: i64,
    pub frame: Option<[f64; 4]>,
    pub display_uuid: Option<String>,
    pub was_fullscreen: bool,
    pub was_borderless_fullscreen: bool,
    pub was_minimized: bool,
    pub windows: Vec<WindowRelaunchRecord>,
    pub focused_window_id: Option<u64>,
    pub handoff_checkpoint_path: Option<String>,
    pub handoff_checkpoint_sha256: Option<String>,
}

/// Control socket requests served exclusively by Tier 1 Shell (`shell-ctl.sock`, 0600 + peer UID).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ShellControlRequest {
    Status,
    StatusForTx {
        tx_id: String,
    },
    UpdateCheck,
    UpdatePrepare,
    UpdateImportLocal {
        dmg_path: String,
        envelope_path: String,
        #[serde(default)]
        stage_only: bool,
        #[serde(default)]
        explicit_shell_restart: bool,
    },
    UpdateApply {
        #[serde(default)]
        tx_id: Option<String>,
        #[serde(default)]
        explicit_shell_restart: bool,
    },
    UpdateRetry {
        tx_id: String,
    },
    UpdateCancel {
        #[serde(default)]
        tx_id: Option<String>,
    },
    UpdateRestartShell {
        #[serde(default)]
        silent: bool,
    },
    UpdateDoctor,
    ReloadUi {
        #[serde(default)]
        tx_id: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ShellControlResponse {
    Snapshot {
        snapshot: UpdateSnapshotDto,
    },
    Doctor {
        report: serde_json::Value,
    },
    Error {
        code: String,
        stage: String,
        retryable: bool,
        message: String,
    },
}

pub const fn host_release_arch() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "x86_64"
    }
}

/// Forward-compatible TLV envelope for transferring ephemeral UI state between UI Worker generations.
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
    pub worktree_path: Option<String>,
    pub active_session_id: Option<String>,
    pub display_uuid: Option<String>,
    pub is_focused: bool,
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
    /// Stable deduplication / business-op correlation ID assigned by Tier 1 Shell (R04).
    #[serde(default)]
    pub event_id: String,
    /// Writer authority generation epoch active when this event was dispatched (R04).
    #[serde(default)]
    pub epoch: u64,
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
        /// Monotonic per-window swapchain allocation generation (R05).
        #[serde(default)]
        surface_generation: u64,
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
    FreezeAndExportHandoff {
        tx_id: String,
        handoff_revision: u64,
        last_input_seq: u64,
        /// Per-window dispatched input seq expectations so Worker verifies every window caught up (R04).
        #[serde(default)]
        expected_window_seqs: BTreeMap<u64, u64>,
    },
    /// Read-only shadow pre-import before cutover barrier (Doc 07 §9.1 step 5).
    PrepareShadowHandoff {
        tx_id: String,
        handoff_revision: u64,
        topology_epoch: u64,
        handoff: HandoffEnvelope,
    },
    PromoteToActive {
        tx_id: String,
        handoff_revision: u64,
        topology_epoch: u64,
        generation_id: u64,
        handoff: Option<HandoffEnvelope>,
        replay_inputs: Vec<SequencedInputEvent>,
        #[serde(default)]
        baseline_input_seq: u64,
        #[serde(default)]
        baseline_window_seqs: BTreeMap<u64, u64>,
    },
    /// Deliver buffered cutover inputs strictly once AFTER authority ACK and flip (R05).
    DeliverBufferedInputs {
        tx_id: String,
        generation_id: u64,
        replay_inputs: Vec<SequencedInputEvent>,
    },
    /// Query live worker activity (modal/draft/in-flight save) for safe-point decisions (R06).
    QueryActivityState {
        request_id: u64,
    },
    EnterStandby,
    RestoreFromStandby {
        generation_id: u64,
        replay_inputs: Vec<SequencedInputEvent>,
        /// `(window_id, input_seq)` pairs settled on the crashed candidate (committed or withheld)
        /// and intentionally NOT replayed to standby (R04).
        #[serde(default)]
        settled_skipped_seqs: Vec<(u64, u64)>,
    },
    Shutdown,
    InvokeMenuAction {
        action_id: u32,
    },
    ProbeMainThread {
        probe_id: u64,
    },
    /// Authoritative read-only update snapshot pushed by Tier 1 Shell (Doc 07 §12.1).
    UpdateSnapshot(UpdateSnapshotDto),
    /// Result of a native open-file/folder dialog (`SHELL_CAP_FILE_DIALOG_V1`).
    PromptForPathsResult {
        request_id: u64,
        paths: Option<Vec<String>>,
    },
    /// Result of a native save-file dialog (`SHELL_CAP_FILE_DIALOG_V1`).
    PromptForNewPathResult {
        request_id: u64,
        path: Option<String>,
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
    /// Explicit per-window ready proof tied to `(tx_id, handoff_revision, topology_epoch, frame_seq)`.
    ReadyToPresent(ReadyToPresentToken),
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
        tx_id: String,
        handoff_revision: u64,
        /// Contiguous globally applied input seq (NEVER inflated with received/requested seq!).
        last_input_seq: u64,
        /// Contiguous applied input seq per window (R04).
        #[serde(default)]
        applied_seq_by_window: BTreeMap<u64, u64>,
        /// Highest received (not necessarily applied) input seq for gap detection (R04).
        #[serde(default)]
        last_received_input_seq: u64,
        /// `false` if the GPUI main-queue barrier, pending inputs, or in-flight save drain timed out.
        coherent: bool,
        #[serde(default)]
        incoherence_reason: Option<String>,
        #[serde(default)]
        op_acks: Vec<OpAckRecord>,
        envelope: HandoffEnvelope,
    },
    Heartbeat {
        mono_ms: u64,
        frame_count: u64,
        generation_id: u64,
    },
    RequestQuit,
    SetMenus {
        menus: Vec<RemoteMenu>,
    },
    /// Unified update intent forwarded to Tier 1 Shell (UI never downloads or stages packages).
    UpdateAction(WorkerUpdateAction),
    /// Confirm inputs applied on GPUI's main thread plus executed side-effect op IDs.
    InputApplied {
        last_applied_seq: u64,
        /// Window whose input completed on the main thread (R04).
        #[serde(default)]
        window_id: Option<u64>,
        /// Exact individual input seq that just completed (allows strict gap detection in Shell).
        #[serde(default)]
        applied_seq: Option<u64>,
        /// Contiguous applied watermark for `window_id` (R04).
        #[serde(default)]
        applied_window_seq: Option<u64>,
        op_acks: Vec<String>,
        #[serde(default)]
        op_outcomes: Vec<OpAckRecord>,
    },
    /// Reply to [`ShellToWorker::ProbeMainThread`] from the GPUI main thread.
    MainThreadPong {
        probe_id: u64,
        frame_count: u64,
        last_applied_input_seq: u64,
        #[serde(default)]
        applied_seq_by_window: BTreeMap<u64, u64>,
    },
    /// Explicit authority activation acknowledgement before delivering buffered inputs (R05).
    AuthorityAck {
        tx_id: String,
        generation_id: u64,
        ok: bool,
        #[serde(default)]
        detail: Option<String>,
    },
    /// Live worker activity state pushed or returned in response to `QueryActivityState` (R06).
    ActivityState {
        #[serde(default)]
        request_id: Option<u64>,
        report: WorkerActivityReport,
    },
    /// Ask Tier 1 Shell to present a native open-file/folder dialog (`SHELL_CAP_FILE_DIALOG_V1`).
    PromptForPaths {
        request_id: u64,
        files: bool,
        directories: bool,
        multiple: bool,
        prompt: Option<String>,
    },
    /// Ask Tier 1 Shell to present a native save-file dialog (`SHELL_CAP_FILE_DIALOG_V1`).
    PromptForNewPath {
        request_id: u64,
        directory: String,
        suggested_name: Option<String>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bucketed_resize_and_handoff_tlv_roundtrip() {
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
    }

    #[test]
    fn document_workbench_v2_handoff_and_unified_update_dtos_roundtrip() {
        let mut env = HandoffEnvelope::default();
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
                diagram_cameras: vec![],
            }],
        };
        env.put_section(SECTION_DOCUMENT_WORKBENCH_V2, &v2).unwrap();
        let decoded: HandoffEnvelope =
            serde_json::from_slice(&serde_json::to_vec(&env).unwrap()).unwrap();
        assert_eq!(
            decoded.get_section::<DocumentWorkbenchHandoffV2>(SECTION_DOCUMENT_WORKBENCH_V2),
            Some(v2)
        );

        let snap = UpdateSnapshotDto {
            schema_version: 1,
            seq: 3,
            live_probed: true,
            tx_id: Some("tx-1".into()),
            operation: Some(UpdateOperation::Apply),
            phase: UpdatePhase::AwaitingShellRestart,
            result: "waiting".into(),
            shell_restart_required: true,
            ..Default::default()
        };
        let encoded = serde_json::to_string(&snap).unwrap();
        let parsed: UpdateSnapshotDto = serde_json::from_str(&encoded).unwrap();
        assert_eq!(parsed, snap);
        assert!(SHELL_DEFAULT_CAPS.contains(SHELL_CAP_UNIFIED_UPDATE_V1));
        assert!(SHELL_DEFAULT_CAPS.contains(SHELL_CAP_INPUT_WATERMARK_V2));
        assert!(SHELL_DEFAULT_CAPS.contains(SHELL_CAP_SHADOW_FRAME_GATE_V2));
        assert!(SHELL_DEFAULT_CAPS.contains(SHELL_CAP_ACTIVITY_REPORT_V1));
        assert!(SHELL_DEFAULT_CAPS.contains(SHELL_CAP_UPDATE_SNAPSHOT_V2));
        assert!(SHELL_DEFAULT_CAPS.contains(SHELL_CAP_FILE_DIALOG_V1));

        // R07: PartialCompatible + extended ComponentRuntimeDto round-trip & legacy downgrade.
        let partial = UpdateSnapshotDto {
            schema_version: 1,
            seq: 9,
            live_probed: true,
            tx_id: Some("tx-r07".into()),
            operation: Some(UpdateOperation::Apply),
            phase: UpdatePhase::PartialCompatible,
            result: "partial_compatible".into(),
            partial_compatible: true,
            bundle_sync_pending: true,
            shell_restart_required: true,
            next_action: "apply_missing_steps".into(),
            deferred_components: vec![DeferredComponentDto {
                role: "muxd".into(),
                reason: "compatible older muxd kept while PTYs active".into(),
            }],
            runtime_components: vec![ComponentRuntimeDto {
                role: "ui_worker".into(),
                version: "0.2.0".into(),
                build: 70,
                build_id: "ui_worker-0.2.0-b70".into(),
                component_hash: "abc".into(),
                pid: Some(42),
                exec_generation: 0,
                health: "healthy".into(),
                protocol_summary: "{}".into(),
                release_id: Some("rel-2".into()),
                bootstrap_id: None,
                pid_start_identity: Some("100:200".into()),
                writer_epoch: 3,
            }],
            ..Default::default()
        };
        let json_partial = serde_json::to_string(&partial).unwrap();
        let parsed_partial: UpdateSnapshotDto = serde_json::from_str(&json_partial).unwrap();
        assert_eq!(parsed_partial, partial);

        // Legacy JSON missing new R07 fields deserializes cleanly via #[serde(default)].
        let legacy_json = r#"{"schema_version":1,"seq":2,"live_probed":false,"phase":"ready","result":"ready","runtime_components":[{"role":"shell","version":"0.1.6","build":1,"build_id":"b1","component_hash":"h1","pid":10,"exec_generation":0,"health":"live_not_probed","protocol_summary":"{}"}]}"#;
        let parsed_legacy: UpdateSnapshotDto = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(parsed_legacy.phase, UpdatePhase::Ready);
        assert!(parsed_legacy.deferred_components.is_empty());
        assert!(!parsed_legacy.partial_compatible);
        assert_eq!(parsed_legacy.runtime_components[0].release_id, None);
        assert_eq!(parsed_legacy.runtime_components[0].writer_epoch, 0);

        // Legacy HSPv1 receiver downgrade maps PartialCompatible -> RuntimeCommitted with summary.
        let downgraded = partial.downgrade_for_legacy_receiver();
        assert_eq!(downgraded.phase, UpdatePhase::RuntimeCommitted);
        assert_eq!(downgraded.result, "partial_compatible");
        assert!(downgraded.partial_compatible);
        assert!(downgraded.bundle_sync_pending);
        assert!(downgraded.shell_restart_required);
        assert!(downgraded
            .deferred_reason
            .as_deref()
            .unwrap_or("")
            .contains("muxd"));
    }

    #[test]
    fn contiguous_input_tracker_handles_gaps_duplicates_out_of_order_and_windows() {
        let mut t = ContiguousInputTracker::default();
        // Dispatch seqs 1..=12 across 2 windows: odd -> win 1, even -> win 2.
        for s in 1..=12 {
            let wid = if s % 2 == 1 { 1 } else { 2 };
            t.record_dispatched(wid, s);
        }
        assert_eq!(t.global_received_max(), 12);
        assert_eq!(t.global_contiguous_applied(), 0);

        // Apply 1..=10 cleanly.
        for s in 1..=10 {
            let wid = if s % 2 == 1 { 1 } else { 2 };
            t.record_applied(Some(wid), s);
        }
        assert_eq!(t.global_contiguous_applied(), 10);
        assert_eq!(t.window_contiguous_applied(1), 9);
        assert_eq!(t.window_contiguous_applied(2), 10);

        // Duplicate ACK for 10 & out-of-order ACK for 12 while 11 is still delayed!
        t.record_applied(Some(2), 10);
        t.record_applied(Some(2), 12);
        t.record_applied(Some(2), 12);
        // Global contiguous MUST NOT jump past 10 because 11 is unapplied!
        assert_eq!(t.global_contiguous_applied(), 10);
        assert_eq!(t.pending_count(), 1);
        // Window 2 has no gap between 10 and 12 (11 belongs to win 1), so win 2 advances to 12,
        // while win 1 stays at 9!
        assert_eq!(t.window_contiguous_applied(2), 12);
        assert_eq!(t.window_contiguous_applied(1), 9);

        let exp = BTreeMap::from([(1, 11), (2, 12)]);
        assert!(!t.is_caught_up(12, &exp));

        // Now delayed seq 11 finishes -> global jumps cleanly 10 -> 12 and win 1 advances 9 -> 11!
        t.record_applied(Some(1), 11);
        assert_eq!(t.global_contiguous_applied(), 12);
        assert_eq!(t.window_contiguous_applied(1), 11);
        assert_eq!(t.window_contiguous_applied(2), 12);
        assert_eq!(t.pending_count(), 0);
        assert!(t.is_caught_up(12, &exp));
    }

    #[test]
    fn classify_input_event_separates_editable_text_from_side_effect_candidates() {
        assert_eq!(
            classify_input_event(&RemoteInputEvent::KeyDown {
                key: "a".into(),
                key_char: Some("a".into()),
                is_held: false,
                modifiers: RemoteModifiers::default(),
            }),
            InputSideEffectClass::EditableState
        );
        assert_eq!(
            classify_input_event(&RemoteInputEvent::Ime(RemoteImeEvent::InsertText {
                text: "中文草稿".into(),
            })),
            InputSideEffectClass::EditableState
        );
        // Enter, shortcuts, mouse clicks, menu actions, newline pastes are NEVER plain editable text.
        assert_eq!(
            classify_input_event(&RemoteInputEvent::KeyDown {
                key: "enter".into(),
                key_char: Some("\n".into()),
                is_held: false,
                modifiers: RemoteModifiers::default(),
            }),
            InputSideEffectClass::SideEffectCandidate
        );
        assert_eq!(
            classify_input_event(&RemoteInputEvent::KeyDown {
                key: "s".into(),
                key_char: None,
                is_held: false,
                modifiers: RemoteModifiers {
                    platform: true,
                    ..Default::default()
                },
            }),
            InputSideEffectClass::SideEffectCandidate
        );
        assert_eq!(
            classify_input_event(&RemoteInputEvent::MouseDown {
                button: RemoteMouseButton::Left,
                x: 10.0,
                y: 20.0,
                click_count: 1,
                modifiers: RemoteModifiers::default(),
            }),
            InputSideEffectClass::SideEffectCandidate
        );
        assert_eq!(
            classify_input_event(&RemoteInputEvent::Ime(RemoteImeEvent::InsertText {
                text: "echo hi\n".into(),
            })),
            InputSideEffectClass::SideEffectCandidate
        );
        assert_eq!(
            classify_input_event(&RemoteInputEvent::MenuAction {
                action_id: "save".into(),
            }),
            InputSideEffectClass::SideEffectCandidate
        );
    }
}
