use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Coarse pipeline stage where an update error occurred.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorStage {
    Discover,
    Trust,
    Download,
    Extract,
    Verify,
    Stage,
    Store,
    Journal,
    Plan,
    Activate,
    Observe,
    Install,
    Restart,
    Recover,
}

impl ErrorStage {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Discover => "discover",
            Self::Trust => "trust",
            Self::Download => "download",
            Self::Extract => "extract",
            Self::Verify => "verify",
            Self::Stage => "stage",
            Self::Store => "store",
            Self::Journal => "journal",
            Self::Plan => "plan",
            Self::Activate => "activate",
            Self::Observe => "observe",
            Self::Install => "install",
            Self::Restart => "restart",
            Self::Recover => "recover",
        }
    }
}

/// Structured, machine-readable error codes matching Doc 07 §11.1 failure classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateErrorCode {
    // Transient / network
    Offline,
    Timeout,
    RateLimited,
    ServerError,
    NetworkError,
    Cancelled,

    // Config / Auth / Environment
    AuthRequired,
    NotFound,
    ProxyInvalid,
    DiskInsufficient,
    PermissionDenied,
    AppTranslocated,

    // Security / Integrity (never bypassable)
    InvalidEnvelope,
    InvalidSignature,
    UntrustedKey,
    WrongTeam,
    InvalidCodeSignature,
    NotarizationRejected,
    NotarizationUnavailable,
    HashMismatch,
    SizeMismatch,
    SizeLimitExceeded,
    PathEscape,
    ArchiveInvalid,
    BundleLayoutInvalid,
    BundleTreeMismatch,
    ComponentMissing,
    ComponentMismatch,
    DowngradeRejected,
    BuildEquivocation,
    ChannelMismatch,

    // Compatibility / Planning
    SchemaUnsupported,
    PlatformIncompatible,
    ProtocolIncompatible,
    IrreversibleMigration,

    // Runtime / Activity / Activation
    BusySafePoint,
    ShadowTimeout,
    FrameNotReady,
    DaemonPreflightFailed,
    DaemonHandoffFailed,
    DaemonPartialCompatible,
    CandidateCrash,
    StandbyRestoreFailed,
    UnknownAuthority,

    // Storage / Disk / Recovery
    LockContended,
    DiskInstallFailed,
    TargetIdentityChanged,
    JournalCorrupted,
    RecoveryRequired,
    Internal,
}

impl UpdateErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Offline => "offline",
            Self::Timeout => "timeout",
            Self::RateLimited => "rate_limited",
            Self::ServerError => "server_error",
            Self::NetworkError => "network_error",
            Self::Cancelled => "cancelled",
            Self::AuthRequired => "auth_required",
            Self::NotFound => "not_found",
            Self::ProxyInvalid => "proxy_invalid",
            Self::DiskInsufficient => "disk_insufficient",
            Self::PermissionDenied => "permission_denied",
            Self::AppTranslocated => "app_translocated",
            Self::InvalidEnvelope => "invalid_envelope",
            Self::InvalidSignature => "invalid_signature",
            Self::UntrustedKey => "untrusted_key",
            Self::WrongTeam => "wrong_team",
            Self::InvalidCodeSignature => "invalid_code_signature",
            Self::NotarizationRejected => "notarization_rejected",
            Self::NotarizationUnavailable => "notarization_unavailable",
            Self::HashMismatch => "hash_mismatch",
            Self::SizeMismatch => "size_mismatch",
            Self::SizeLimitExceeded => "size_limit_exceeded",
            Self::PathEscape => "path_escape",
            Self::ArchiveInvalid => "archive_invalid",
            Self::BundleLayoutInvalid => "bundle_layout_invalid",
            Self::BundleTreeMismatch => "bundle_tree_mismatch",
            Self::ComponentMissing => "component_missing",
            Self::ComponentMismatch => "component_mismatch",
            Self::DowngradeRejected => "downgrade_rejected",
            Self::BuildEquivocation => "build_equivocation",
            Self::ChannelMismatch => "channel_mismatch",
            Self::SchemaUnsupported => "schema_unsupported",
            Self::PlatformIncompatible => "platform_incompatible",
            Self::ProtocolIncompatible => "protocol_incompatible",
            Self::IrreversibleMigration => "irreversible_migration",
            Self::BusySafePoint => "busy_safe_point",
            Self::ShadowTimeout => "shadow_timeout",
            Self::FrameNotReady => "frame_not_ready",
            Self::DaemonPreflightFailed => "daemon_preflight_failed",
            Self::DaemonHandoffFailed => "daemon_handoff_failed",
            Self::DaemonPartialCompatible => "daemon_partial_compatible",
            Self::CandidateCrash => "candidate_crash",
            Self::StandbyRestoreFailed => "standby_restore_failed",
            Self::UnknownAuthority => "unknown_authority",
            Self::LockContended => "lock_contended",
            Self::DiskInstallFailed => "disk_install_failed",
            Self::TargetIdentityChanged => "target_identity_changed",
            Self::JournalCorrupted => "journal_corrupted",
            Self::RecoveryRequired => "recovery_required",
            Self::Internal => "internal",
        }
    }

    /// True if this error is transient / retryable without violating security invariants.
    pub fn is_retryable(self) -> bool {
        matches!(
            self,
            Self::Offline
                | Self::Timeout
                | Self::RateLimited
                | Self::ServerError
                | Self::NetworkError
                | Self::Cancelled
                | Self::NotarizationUnavailable
                | Self::HashMismatch
                | Self::BusySafePoint
                | Self::ShadowTimeout
                | Self::FrameNotReady
                | Self::DaemonPartialCompatible
                | Self::LockContended
                | Self::DiskInstallFailed
                | Self::DiskInsufficient
                | Self::PermissionDenied
        )
    }

    /// True if this error represents a hard security/cryptographic/integrity rejection that
    /// manual retry must never bypass.
    pub fn is_security_rejection(self) -> bool {
        matches!(
            self,
            Self::InvalidEnvelope
                | Self::InvalidSignature
                | Self::UntrustedKey
                | Self::WrongTeam
                | Self::InvalidCodeSignature
                | Self::NotarizationRejected
                | Self::PathEscape
                | Self::ArchiveInvalid
                | Self::BundleLayoutInvalid
                | Self::BundleTreeMismatch
                | Self::ComponentMissing
                | Self::ComponentMismatch
                | Self::DowngradeRejected
                | Self::BuildEquivocation
                | Self::ChannelMismatch
                | Self::SizeLimitExceeded
        )
    }

    /// Quarantine scope according to Doc 07 §11.1.
    pub fn quarantine_policy(self) -> QuarantinePolicy {
        match self {
            Self::InvalidSignature
            | Self::UntrustedKey
            | Self::WrongTeam
            | Self::InvalidCodeSignature
            | Self::NotarizationRejected
            | Self::PathEscape
            | Self::ArchiveInvalid
            | Self::BundleLayoutInvalid
            | Self::BundleTreeMismatch
            | Self::ComponentMissing
            | Self::ComponentMismatch
            | Self::BuildEquivocation
            | Self::ChannelMismatch
            | Self::SizeLimitExceeded => QuarantinePolicy::RejectDigest,
            Self::HashMismatch => QuarantinePolicy::QuarantineCorruptBytes,
            Self::CandidateCrash => QuarantinePolicy::HealthRetryBudget(3),
            _ => QuarantinePolicy::Never,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuarantinePolicy {
    /// Never quarantine or blacklist (transient network, render timeout, busy, disk space, etc.).
    Never,
    /// Reject the bad byte object / download part without banning the version.
    QuarantineCorruptBytes,
    /// Reject this specific cryptographic digest permanently.
    RejectDigest,
    /// Stop automatic retries after `N` consecutive attributable health crashes (manual retry allowed).
    HealthRetryBudget(u32),
}

/// Primary structured error type for the entire update engine.
#[derive(Debug, Error)]
#[error("[{stage:?}:{code:?}] {message}")]
pub struct UpdateError {
    pub code: UpdateErrorCode,
    pub stage: ErrorStage,
    pub message: String,
    pub retry_after_secs: Option<u64>,
    #[source]
    pub source: Option<anyhow::Error>,
}

impl UpdateError {
    pub fn new(stage: ErrorStage, code: UpdateErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            stage,
            message: message.into(),
            retry_after_secs: None,
            source: None,
        }
    }

    pub fn with_source(
        stage: ErrorStage,
        code: UpdateErrorCode,
        message: impl Into<String>,
        source: impl Into<anyhow::Error>,
    ) -> Self {
        Self {
            code,
            stage,
            message: message.into(),
            retry_after_secs: None,
            source: Some(source.into()),
        }
    }

    pub fn with_retry_after(mut self, secs: u64) -> Self {
        self.retry_after_secs = Some(secs);
        self
    }

    pub fn is_retryable(&self) -> bool {
        self.code.is_retryable()
    }

    pub fn is_security_rejection(&self) -> bool {
        self.code.is_security_rejection()
    }
}

pub type UpdateResult<T> = std::result::Result<T, UpdateError>;
