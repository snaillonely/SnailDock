use serde::{Deserialize, Serialize};

use crate::{CtlRequest, CtlResponse, HookEnvelope, OrchestrationStoreFile, Settings, WorktreeStoreFile};

pub const CORED_PROTOCOL_VERSION: u32 = 1;
pub const CORED_HANDOFF_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaViewerMode {
    Image,
    Video,
    Audio,
    RawDocument,
}

pub type CoredMediaMode = MediaViewerMode;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PreviewThemeColors {
    pub bg: u32,
    pub fg: u32,
    pub card_bg: u32,
    pub accent: u32,
    pub muted: u32,
}

pub type CoredMediaColors = PreviewThemeColors;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SerializedMediaGrant {
    pub window_id: u64,
    pub grant_id: usize,
    pub url: String,
    pub target_path: String,
    pub is_project_root: bool,
    pub project_root: Option<String>,
    pub file_path: String,
    pub mode: CoredMediaMode,
    pub colors: CoredMediaColors,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoredCtlIdentityRecord {
    pub session_id: String,
    pub role: String,
    pub depth: u32,
    pub run_id: Option<String>,
    pub step_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CoredPendingCtlDelivery {
    pub delivery_id: u64,
    pub request: CtlRequest,
    pub caller: CoredCtlIdentityRecord,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CoredSequencedHook {
    pub seq: u64,
    pub envelope: HookEnvelope,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CoredRequest {
    Ping,
    ClaimActiveGeneration {
        worker_pid: u32,
        #[serde(default)]
        expected_generation: Option<u64>,
        #[serde(default)]
        tx_id: Option<String>,
    },
    PersistWorkspace {
        generation_id: u64,
        workspace_json: String,
    },
    SaveSettings {
        generation_id: u64,
        settings: Box<Settings>,
    },
    PublishOrchestration {
        generation_id: u64,
        store: OrchestrationStoreFile,
    },
    SaveWorktreeStore {
        generation_id: u64,
        store: WorktreeStoreFile,
    },
    RegisterCtlIdentity {
        generation_id: u64,
        token_hash: String,
        identity: CoredCtlIdentityRecord,
    },
    DrainHooks {
        since_seq: u64,
    },
    PollCtlRequests {
        generation_id: u64,
    },
    ReplyCtlRequest {
        generation_id: u64,
        delivery_id: u64,
        response: CtlResponse,
    },
    GrantMediaPreview {
        generation_id: u64,
        window_id: u64,
        project_root: Option<String>,
        file_path: String,
        mode: CoredMediaMode,
        colors: CoredMediaColors,
    },
    ReleaseMediaWindow {
        generation_id: u64,
        window_id: u64,
    },
    BlueGreenUpgrade {
        binary_path: String,
        #[serde(default)]
        expected_version: Option<String>,
        #[serde(default)]
        tx_id: Option<String>,
        #[serde(default)]
        expected_generation: Option<u64>,
    },
    ClaimSideEffectOp {
        generation_id: u64,
        op_id: String,
    },
    QuerySideEffectOp {
        op_id: String,
    },
    Shutdown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CoredResponse {
    Pong {
        protocol_version: u32,
        daemon_version: String,
        daemon_pid: u32,
        active_generation: u64,
        active_worker_pid: u32,
        media_port: u16,
        media_token_prefix: String,
        hook_seq: u64,
        pending_ctl_count: usize,
        #[serde(default)]
        last_tx_id: Option<String>,
        #[serde(default)]
        db_schema_version: u32,
    },
    GenerationClaimed {
        generation_id: u64,
        active_worker_pid: u32,
        media_port: u16,
    },
    Ack,
    HooksDrained {
        latest_seq: u64,
        hooks: Vec<CoredSequencedHook>,
    },
    CtlPolled {
        deliveries: Vec<CoredPendingCtlDelivery>,
    },
    MediaGranted {
        url: String,
        port: u16,
    },
    UpgradeCommitted {
        old_pid: u32,
        new_pid: u32,
        media_port: u16,
        active_generation: u64,
    },
    SideEffectOpClaimed {
        op_id: String,
        newly_claimed: bool,
    },
    SideEffectOpStatus {
        op_id: String,
        committed: bool,
    },
    Error {
        code: String,
        message: String,
    },
}
