use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};

pub const HANDOFF_ENVELOPE_SCHEMA_VERSION: u32 = 1;

pub const SECTION_WINDOWS_LAYOUT: u16 = 1;
pub const SECTION_COMPOSER_DRAFTS: u16 = 2;
pub const SECTION_TERMINAL_SCROLLS: u16 = 3;
pub const SECTION_DECK_DRAFTS: u16 = 5;
pub const SECTION_DOCUMENT_WORKBENCH_V2: u16 = 8;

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
    /// Deferred or un-upgraded runtime components with explicit per-role reasons.
    #[serde(default)]
    pub deferred_components: Vec<DeferredComponentDto>,
    /// Independent flag: true whenever runtime components are in a legal mixed-generation state.
    #[serde(default)]
    pub partial_compatible: bool,
    /// Explicit machine-readable next step.
    #[serde(default)]
    pub next_action: String,
    /// Optional release whose App source-code fingerprint (`SNAILDOCK_APP_CODE_FP`) matches the
    /// currently running App binary when disk was updated in-place without relaunching.
    #[serde(default)]
    pub code_compatible_release: Option<ReleaseSummaryDto>,
}

/// User-configurable update preferences synced from GPUI settings to Tier 1 Shell (Doc 07 §12.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct UpdatePolicyDto {
    pub auto_check: bool,
    pub auto_install: bool,
    pub check_interval_secs: u64,
    pub proxy_mode: String,
    pub proxy_custom_url: String,
}

/// Explicit intent messages sent by GPUI UI to UnifiedAppUpdateManager (UI never downloads/stages/writes).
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
    RestartShell {
        #[serde(default)]
        silent: bool,
    },
    SyncPolicy(UpdatePolicyDto),
}

/// Live in-process GPUI UI activity snapshot reported for safe-point decisions.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handoff_tlv_roundtrip() {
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
            schema_version: 2,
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

        let partial = UpdateSnapshotDto {
            schema_version: 2,
            seq: 9,
            live_probed: true,
            tx_id: Some("tx-2proc".into()),
            operation: Some(UpdateOperation::Apply),
            phase: UpdatePhase::PartialCompatible,
            result: "partial_compatible".into(),
            partial_compatible: true,
            bundle_sync_pending: false,
            shell_restart_required: false,
            next_action: "wait_for_idle_muxd".into(),
            deferred_components: vec![DeferredComponentDto {
                role: "muxd".into(),
                reason: "compatible older muxd kept while PTYs active".into(),
            }],
            runtime_components: vec![ComponentRuntimeDto {
                role: "app".into(),
                version: "0.2.0".into(),
                build: 70,
                build_id: "app-0.2.0-b70".into(),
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
    }
}
