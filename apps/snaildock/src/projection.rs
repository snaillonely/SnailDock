//! Pure Read-Only Status & Diagnostic Projection Helpers.
//!
//! `status`, `doctor`, and the GPUI Settings view all project from the same read-only combination
//! of persisted journal state and live-observed component probes without mutating SQLite rows on
//! query (`B6`).

use snaildock_domain::{
    ComponentRuntimeDto, ReleaseSummaryDto, ShellControlResponse, UpdateErrorDto,
};
use snaildock_update::{
    LiveComponentInventory, ReleaseCandidate, UpdateError, VerifiedRelease,
};

pub fn err_to_dto(e: &UpdateError) -> UpdateErrorDto {
    UpdateErrorDto {
        code: e.code.as_str().to_string(),
        stage: e.stage.as_str().to_string(),
        retryable: e.is_retryable(),
        display_message: e.message.clone(),
    }
}

pub fn err_to_ctl(e: UpdateError) -> ShellControlResponse {
    ShellControlResponse::Error {
        code: e.code.as_str().to_string(),
        stage: e.stage.as_str().to_string(),
        retryable: e.is_retryable(),
        message: e.message,
    }
}

pub fn candidate_to_summary(c: &ReleaseCandidate) -> ReleaseSummaryDto {
    let p = c.payload();
    ReleaseSummaryDto {
        release_id: c.release_id.to_hex(),
        channel: p.channel.as_str().to_string(),
        version: p.version.clone(),
        build: p.build,
        release_tag: p.release_tag.clone(),
        published_at: Some(p.published_at.clone()),
        archive_size: Some(p.archive.size),
    }
}

pub fn verified_to_summary(v: &VerifiedRelease) -> ReleaseSummaryDto {
    let p = v.payload();
    ReleaseSummaryDto {
        release_id: v.id().to_hex(),
        channel: p.channel.as_str().to_string(),
        version: p.version.clone(),
        build: p.build,
        release_tag: p.release_tag.clone(),
        published_at: Some(p.published_at.clone()),
        archive_size: Some(p.archive.size),
    }
}

pub fn live_to_dto(role: &str, c: &LiveComponentInventory) -> ComponentRuntimeDto {
    let proto_summary = serde_json::to_string(&c.protocols).unwrap_or_else(|_| "{}".into());
    ComponentRuntimeDto {
        role: role.to_string(),
        version: c.version.clone(),
        build: c.build,
        build_id: c.build_id.clone(),
        component_hash: c.component_hash.clone(),
        pid: c.pid,
        exec_generation: c.exec_generation,
        health: c.health_detail.clone().unwrap_or_else(|| "healthy".into()),
        protocol_summary: proto_summary,
        release_id: c.release_id.map(|r| r.to_hex()),
        bootstrap_id: c.bootstrap_id.clone(),
        pid_start_identity: c.pid_start_identity.clone(),
        writer_epoch: c.writer_epoch,
    }
}
