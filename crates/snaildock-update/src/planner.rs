use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use snaildock_domain::{DeferredComponentDto, UpdatePhase};

use crate::contract::{
    compare_dotted_version, ComponentId, ComponentSpec, ProtocolRange, ReleaseId, ReleasePayload,
    UPDATE_ENGINE_SCHEMA_V2,
};

/// Live observed identity & protocol capability of a single component (`App` or `muxd`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveComponentInventory {
    pub id: ComponentId,
    pub release_id: Option<ReleaseId>,
    #[serde(default)]
    pub bootstrap_id: Option<String>,
    pub version: String,
    pub build: u64,
    pub build_id: String,
    pub component_hash: String,
    /// Optional embedded functional source-code fingerprint (`SNAILDOCK_APP_CODE_FP` or
    /// `SNAILDOCK_MUXD_CODE_FP`), independent of build number, commit SHA, timestamps, and codesign.
    #[serde(default)]
    pub code_fingerprint: Option<String>,
    pub pid: Option<u32>,
    pub pid_start_identity: Option<String>,
    pub exec_generation: u64,
    pub writer_epoch: u64,
    pub protocols: BTreeMap<String, ProtocolRange>,
    pub handoff_read: Option<ProtocolRange>,
    pub handoff_write: Option<u32>,
    pub reachable: bool,
    #[serde(default)]
    pub health_detail: Option<String>,
}

/// Explicit tri-state observation of the resident `muxd` daemon (`A3`: probe failure is NEVER
/// collapsed into `NotRunning` or `0` sessions!).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum MuxdProbeState {
    /// Socket confirmed absent / no live `muxd` daemon running.
    NotRunning,
    /// Connected, pinged, and queried session list successfully.
    Healthy {
        live: LiveComponentInventory,
        live_pty_count: usize,
    },
    /// Socket present or RPC failed (`Ping` or `List` failed / timed out) — session count is unknown!
    ProbeFailed {
        reason: String,
    },
}

impl Default for MuxdProbeState {
    fn default() -> Self {
        Self::NotRunning
    }
}

impl MuxdProbeState {
    pub fn live_inventory(&self) -> Option<&LiveComponentInventory> {
        match self {
            Self::Healthy { live, .. } => Some(live),
            Self::NotRunning | Self::ProbeFailed { .. } => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskInventory {
    pub target_bundle_path: Option<String>,
    pub installed_tree_sha256: Option<String>,
    pub installed_version: Option<String>,
    pub installed_build: Option<u64>,
    pub writable: bool,
    pub app_translocated: bool,
    pub read_only_volume: bool,
    pub free_bytes: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ActivityInventory {
    pub native_fullscreen: bool,
    pub fullscreen_transition: bool,
    pub ime_marked_text: bool,
    pub mouse_drag_active: bool,
    pub active_modal: bool,
    pub dirty_unsaved_draft: bool,
    pub in_flight_document_save: bool,
    pub activity_state_unknown: bool,
    pub live_pty_count: usize,
    pub app_active: bool,
}

/// Observed 2-process (`App + muxd`) runtime snapshot fed into the pure upgrade planner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeInventory {
    pub host_os_version: String,
    pub host_arch: String,
    pub engine_schema: u32,
    pub app: LiveComponentInventory,
    pub muxd: MuxdProbeState,
    pub disk: DiskInventory,
    pub activity: ActivityInventory,
    /// True when an unconfirmed disk install (`pending_install_json`) is still awaiting boot confirmation.
    #[serde(default)]
    pub pending_install_unconfirmed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PlanOptions {
    /// True when the user explicitly requested App dual-window relay (`--relaunch-app` / `relaunch-app`).
    /// Skips functional-fingerprint optimization ONLY — never bypasses signature, protocol, or interaction checks.
    pub explicit_relaunch_app: bool,
    /// True when running an automatic background scheduler check/apply.
    pub automatic: bool,
}

/// Unified 2-process (`App + muxd`) upgrade planning outcome (`docs/app-muxd-refactor-plan.md`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ActivationPlan {
    Noop {
        reason: String,
    },
    InstallOnly {
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        deferred_muxd: Option<String>,
    },
    Relay {
        reason: String,
        silent_background_eligible: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        deferred_muxd: Option<String>,
    },
    Deferred {
        reason: String,
        unblock_condition: String,
    },
    Reject {
        reason: String,
    },
}

/// Return true when a running component binary is functionally equivalent to `target_spec`
/// (exact SHA-256 match OR matching embedded functional code fingerprint). If either fingerprint
/// is absent and binary hashes differ, returns `false` conservatively (`B5`).
pub fn component_code_matches(
    live: &LiveComponentInventory,
    target_spec: &ComponentSpec,
    target_code_fp: Option<&str>,
) -> bool {
    if !live.component_hash.is_empty() && live.component_hash == target_spec.sha256 {
        return true;
    }
    if let (Some(cur_fp), Some(tgt_fp)) = (live.code_fingerprint.as_deref(), target_code_fp) {
        if !cur_fp.is_empty() && cur_fp == tgt_fp {
            return true;
        }
    }
    false
}

/// Pure 2-process (`App + muxd`) upgrade planner: zero I/O, zero GPUI, zero IPC.
pub fn plan_activation(
    target: &ReleasePayload,
    target_id: ReleaseId,
    inv: &RuntimeInventory,
    opts: PlanOptions,
) -> ActivationPlan {
    plan_activation_with_fingerprints(target, target_id, inv, opts, None, None)
}

/// Pure 2-process (`App + muxd`) upgrade planner with optional target functional code fingerprints
/// (`SNAILDOCK_APP_CODE_FP` and `SNAILDOCK_MUXD_CODE_FP`).
pub fn plan_activation_with_fingerprints(
    target: &ReleasePayload,
    _target_id: ReleaseId,
    inv: &RuntimeInventory,
    opts: PlanOptions,
    target_app_code_fp: Option<&str>,
    target_muxd_code_fp: Option<&str>,
) -> ActivationPlan {
    // 1. Strict contract, schema, architecture, OS, and 3-component capability checks FIRST (before Noop!).
    if target.schema != UPDATE_ENGINE_SCHEMA_V2
        || target.min_update_engine_schema > inv.engine_schema
        || target.min_update_engine_schema > UPDATE_ENGINE_SCHEMA_V2
    {
        return ActivationPlan::Reject {
            reason: format!(
                "target release schema ({}, min {}) incompatible with engine schema {}",
                target.schema, target.min_update_engine_schema, inv.engine_schema
            ),
        };
    }
    if target.arch != inv.host_arch {
        return ActivationPlan::Reject {
            reason: format!(
                "target arch '{}' incompatible with host arch '{}'",
                target.arch, inv.host_arch
            ),
        };
    }
    if compare_dotted_version(&inv.host_os_version, &target.min_macos).is_lt() {
        return ActivationPlan::Reject {
            reason: format!(
                "macOS {} is older than required min_macos {}",
                inv.host_os_version, target.min_macos
            ),
        };
    }
    if target.bundle.components.len() != ComponentId::ALL.len() {
        return ActivationPlan::Reject {
            reason: format!(
                "unsupported bundle layout with {} components (expected strictly 3: app, muxd, hook)",
                target.bundle.components.len()
            ),
        };
    }
    let (Some(t_app), Some(t_muxd), Some(_t_hook)) = (
        target.component(ComponentId::App),
        target.component(ComponentId::Muxd),
        target.component(ComponentId::Hook),
    ) else {
        return ActivationPlan::Reject {
            reason: "target release payload missing required [app, muxd, hook] components".into(),
        };
    };

    // 2. Check live `muxd` reachability and protocol compatibility BEFORE `Noop` (`A3`):
    //    - ProbeFailed -> Deferred (never collapse into 0 sessions or Noop!).
    //    - Protocol mismatch against live muxd -> Deferred (block disk swap & relay without killing tasks!).
    let mut deferred_muxd: Option<String> = None;
    let muxd_code_satisfied: bool;
    match &inv.muxd {
        MuxdProbeState::ProbeFailed { reason } => {
            return ActivationPlan::Deferred {
                reason: format!("muxd status unknown ({reason}); refusing automatic disk swap or relay"),
                unblock_condition: "restore muxd connectivity and retry".into(),
            };
        }
        MuxdProbeState::Healthy {
            live,
            live_pty_count,
        } => {
            if !live.reachable {
                return ActivationPlan::Deferred {
                    reason: "muxd daemon is unreachable; refusing silent skip".into(),
                    unblock_condition: "restore muxd connectivity and retry".into(),
                };
            }
            let app_to_live_mux_ok = protocol_overlap_specs_and_live(t_app, live, "mux")
                .or_else(|| protocol_overlap_live(live, t_muxd, "mux"))
                .is_some();
            if !app_to_live_mux_ok {
                return ActivationPlan::Deferred {
                    reason: "running muxd protocol is incompatible with candidate App; refusing disk swap or relay to protect terminal tasks".into(),
                    unblock_condition: "close active terminal sessions and let old muxd exit before upgrading".into(),
                };
            }
            let mux_code_eq = component_code_matches(live, t_muxd, target_muxd_code_fp);
            if !mux_code_eq {
                if *live_pty_count > 0 {
                    deferred_muxd = Some(format!(
                        "muxd 代码已更新，当前有 {live_pty_count} 个活跃终端会话，保持现有 muxd 持续运行，待会话空闲后生效"
                    ));
                    muxd_code_satisfied = false;
                } else {
                    deferred_muxd = Some(
                        "muxd 代码已更新，保持现有空闲守护进程平滑退出后启用新版".into(),
                    );
                    muxd_code_satisfied = false;
                }
            } else {
                muxd_code_satisfied = true;
            }
        }
        MuxdProbeState::NotRunning => {
            muxd_code_satisfied = true;
        }
    }

    let app_code_matches = component_code_matches(&inv.app, t_app, target_app_code_fp);
    let disk_matches = inv
        .disk
        .target_bundle_path
        .is_none()
        || inv
            .disk
            .installed_tree_sha256
            .as_deref()
            .is_some_and(|h| h == target.bundle.tree_sha256);

    // 3. Noop: disk and running target satisfied, AND no unconfirmed pending install!
    if !opts.explicit_relaunch_app
        && !inv.pending_install_unconfirmed
        && app_code_matches
        && disk_matches
        && muxd_code_satisfied
    {
        return ActivationPlan::Noop {
            reason: format!(
                "App, muxd, and installed bundle already satisfy v{} (build {})",
                target.version, target.build
            ),
        };
    }

    // 4. Disk target sanity checks when disk bundle needs to be installed/swapped.
    if !disk_matches && inv.disk.target_bundle_path.is_some() {
        if inv.disk.app_translocated {
            return ActivationPlan::Deferred {
                reason: "application is running under macOS App Translocation".into(),
                unblock_condition: "move SnailDock.app into /Applications and relaunch".into(),
            };
        }
        if inv.disk.read_only_volume {
            return ActivationPlan::Deferred {
                reason: "installed bundle resides on a read-only volume (e.g. mounted DMG)".into(),
                unblock_condition: "copy SnailDock.app to a writable Applications directory".into(),
            };
        }
        if !inv.disk.writable {
            return ActivationPlan::Deferred {
                reason: "target .app directory is not writable by current user".into(),
                unblock_condition: "grant write permission or install manually".into(),
            };
        }
    }

    // 5. InstallOnly: App functional fingerprint matches (only build metadata / signature / muxd changed)
    //    and no unconfirmed install requires App boot confirmation.
    if app_code_matches && !opts.explicit_relaunch_app && !inv.pending_install_unconfirmed {
        return ActivationPlan::InstallOnly {
            reason: format!(
                "已安装 v{} (build {})，App 功能代码一致，无需重启窗口（下次启动切换新二进制）",
                target.version, target.build
            ),
            deferred_muxd,
        };
    }

    // 6. Relay: App code changed, fingerprint unavailable, unconfirmed install pending, or `--relaunch-app`.
    //    Interaction safe-point checks ALWAYS apply (even for `--relaunch-app`).
    let silent = !opts.explicit_relaunch_app && opts.automatic;
    if let Some((reason, unblock)) = check_relay_safepoint(&inv.activity, silent) {
        return ActivationPlan::Deferred {
            reason,
            unblock_condition: unblock,
        };
    }

    let reason = if opts.explicit_relaunch_app {
        format!(
            "explicit App dual-window relay requested for v{} (build {})",
            target.version, target.build
        )
    } else {
        format!(
            "App code updated to v{} (build {}); activating via background warmup + dual-window relay",
            target.version, target.build
        )
    };

    ActivationPlan::Relay {
        reason,
        silent_background_eligible: !inv.activity.app_active
            && !inv.activity.active_modal
            && !inv.activity.in_flight_document_save,
        deferred_muxd,
    }
}

/// Measured inputs fed into [`evaluate_deployment_outcome`] — the SINGLE read-only status projection
/// shared across `status`, `doctor`, offline journal reads, and GPUI (`B6`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DeploymentStatusInput {
    pub recovery_required: bool,
    pub recovery_reason: Option<String>,
    pub waiting_safe_reason: Option<String>,
    pub has_target_release: bool,
    pub runtime_committed: bool,
    pub app_matches_target: bool,
    pub muxd_matches_target: Option<bool>,
    pub has_managed_disk_bundle: bool,
    pub disk_matches_target: bool,
    pub disk_writable: bool,
    pub disk_sync_error: Option<String>,
    pub app_relay_required: bool,
    pub boot_receipt_pending: bool,
    pub cleanup_pending: bool,
    pub deferred_components: Vec<DeferredComponentDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvaluatedDeploymentStatus {
    pub phase: UpdatePhase,
    pub result: String,
    pub next_action: String,
    pub recovery_required: bool,
    pub partial_compatible: bool,
    pub bundle_sync_pending: bool,
    pub shell_restart_required: bool,
    pub deferred_components: Vec<DeferredComponentDto>,
    pub deferred_reason: Option<String>,
}

/// Single pure outcome evaluator shared by online `UnifiedAppUpdateManager`, offline journal
/// snapshot, `doctor`, and GPUI.
pub fn evaluate_deployment_outcome(input: &DeploymentStatusInput) -> EvaluatedDeploymentStatus {
    let mut deferred_components: Vec<DeferredComponentDto> = input
        .deferred_components
        .iter()
        .filter(|d| d.role != ComponentId::App.as_str())
        .cloned()
        .collect();
    if input.has_target_release
        && input.runtime_committed
        && input.muxd_matches_target == Some(false)
        && !deferred_components
            .iter()
            .any(|d| d.role == ComponentId::Muxd.as_str())
    {
        deferred_components.push(DeferredComponentDto {
            role: ComponentId::Muxd.as_str().to_string(),
            reason: "compatible previous muxd process kept running while active sessions finish"
                .into(),
        });
    }

    let partial_compatible = input.has_target_release && !deferred_components.is_empty();
    let activation_progressed =
        input.runtime_committed || (input.has_managed_disk_bundle && input.disk_matches_target);

    let bundle_sync_pending = input.has_target_release
        && (input.disk_sync_error.is_some()
            || (input.has_managed_disk_bundle
                && !input.disk_matches_target
                && activation_progressed));

    let app_relay_required = input.has_target_release
        && (input.app_relay_required
            || input.boot_receipt_pending
            || (input.has_managed_disk_bundle
                && !input.app_matches_target
                && activation_progressed));

    let format_deferred_summary = |list: &[DeferredComponentDto]| -> Option<String> {
        (!list.is_empty()).then(|| {
            list.iter()
                .map(|d| format!("{}: {}", d.role, d.reason))
                .collect::<Vec<_>>()
                .join("; ")
        })
    };

    if input.recovery_required {
        return EvaluatedDeploymentStatus {
            phase: UpdatePhase::RecoveryRequired,
            result: "recovery_required".into(),
            next_action: "stop_for_manual_recovery".into(),
            recovery_required: true,
            partial_compatible,
            bundle_sync_pending,
            shell_restart_required: app_relay_required,
            deferred_components,
            deferred_reason: input.recovery_reason.clone(),
        };
    }

    if let Some(ref safe_reason) = input.waiting_safe_reason {
        if !partial_compatible {
            return EvaluatedDeploymentStatus {
                phase: UpdatePhase::WaitingSafe,
                result: "waiting_safe".into(),
                next_action: "retry_after_safe_point".into(),
                recovery_required: false,
                partial_compatible: false,
                bundle_sync_pending,
                shell_restart_required: app_relay_required,
                deferred_components,
                deferred_reason: Some(safe_reason.clone()),
            };
        }
    }

    if partial_compatible && !app_relay_required && !bundle_sync_pending {
        return EvaluatedDeploymentStatus {
            phase: UpdatePhase::PartialCompatible,
            result: "partial_compatible".into(),
            next_action: "wait_for_muxd_idle".into(),
            recovery_required: false,
            partial_compatible: true,
            bundle_sync_pending: false,
            shell_restart_required: false,
            deferred_reason: format_deferred_summary(&deferred_components),
            deferred_components,
        };
    }

    if bundle_sync_pending {
        let reason = input.disk_sync_error.clone().unwrap_or_else(|| {
            if !input.disk_writable {
                "target .app directory is not writable by current user".into()
            } else {
                "installed disk .app bundle does not match target release".into()
            }
        });
        return EvaluatedDeploymentStatus {
            phase: UpdatePhase::RuntimeCommitted,
            result: "runtime_committed_bundle_pending".into(),
            next_action: "retry_bundle_sync".into(),
            recovery_required: false,
            partial_compatible,
            bundle_sync_pending: true,
            shell_restart_required: app_relay_required,
            deferred_components,
            deferred_reason: Some(reason),
        };
    }

    if input.cleanup_pending {
        return EvaluatedDeploymentStatus {
            phase: UpdatePhase::RuntimeCommitted,
            result: "runtime_committed_cleanup_pending".into(),
            next_action: "retry_cleanup".into(),
            recovery_required: false,
            partial_compatible,
            bundle_sync_pending: false,
            shell_restart_required: app_relay_required,
            deferred_components,
            deferred_reason: Some("post-commit backup/lease cleanup pending".into()),
        };
    }

    if app_relay_required {
        let reason = if input.boot_receipt_pending {
            "disk bundle updated; awaiting verified App relay boot confirmation".into()
        } else {
            "installed disk .app matches target release while running App is older; awaiting dual-window relay".into()
        };
        return EvaluatedDeploymentStatus {
            phase: UpdatePhase::AwaitingShellRestart,
            result: "awaiting_app_relay".into(),
            next_action: "relaunch_app".into(),
            recovery_required: false,
            partial_compatible,
            bundle_sync_pending: false,
            shell_restart_required: true,
            deferred_components,
            deferred_reason: Some(reason),
        };
    }

    if !input.has_target_release {
        return EvaluatedDeploymentStatus {
            phase: UpdatePhase::Idle,
            result: "idle".into(),
            next_action: "none".into(),
            recovery_required: false,
            partial_compatible: false,
            bundle_sync_pending: false,
            shell_restart_required: false,
            deferred_components,
            deferred_reason: None,
        };
    }

    let muxd_ok = input.muxd_matches_target.unwrap_or(true);
    let disk_and_app_satisfied =
        !input.has_managed_disk_bundle || (input.disk_matches_target && input.app_matches_target);

    if activation_progressed && muxd_ok && disk_and_app_satisfied {
        EvaluatedDeploymentStatus {
            phase: UpdatePhase::FullyApplied,
            result: "fully_applied".into(),
            next_action: "none".into(),
            recovery_required: false,
            partial_compatible: false,
            bundle_sync_pending: false,
            shell_restart_required: false,
            deferred_components,
            deferred_reason: None,
        }
    } else {
        EvaluatedDeploymentStatus {
            phase: UpdatePhase::Ready,
            result: "ready".into(),
            next_action: "wait_for_activation".into(),
            recovery_required: false,
            partial_compatible: false,
            bundle_sync_pending: false,
            shell_restart_required: false,
            deferred_components,
            deferred_reason: None,
        }
    }
}

/// Pure interaction safe-point blocker check shared by planning and pre-cutover verification.
pub fn check_interaction_deferral(act: &ActivityInventory) -> Option<(String, String)> {
    if act.fullscreen_transition {
        return Some((
            "macOS fullscreen transition in progress".into(),
            "wait for fullscreen transition to finish".into(),
        ));
    }
    if act.ime_marked_text {
        return Some((
            "IME composition (marked text) active".into(),
            "finish current IME composition".into(),
        ));
    }
    if act.mouse_drag_active {
        return Some((
            "mouse drag gesture in progress".into(),
            "release mouse button".into(),
        ));
    }
    if act.in_flight_document_save {
        return Some((
            "atomic document save in flight".into(),
            "wait for document save completion".into(),
        ));
    }
    if act.active_modal {
        return Some((
            "interactive modal dialog is active".into(),
            "dismiss modal dialog".into(),
        ));
    }
    if act.activity_state_unknown {
        return Some((
            "UI activity state unknown or stale".into(),
            "wait for App UI to report fresh activity state".into(),
        ));
    }
    None
}

/// Pure safe-point check for dual-window App relay.
/// Silent automatic relays additionally require the App to be in the background (`!act.app_active`).
pub fn check_relay_safepoint(act: &ActivityInventory, silent: bool) -> Option<(String, String)> {
    if let Some(blocker) = check_interaction_deferral(act) {
        return Some(blocker);
    }
    if silent && act.app_active {
        return Some((
            "automatic background relay deferred while App is active in foreground".into(),
            "switch App to background or click Apply Now".into(),
        ));
    }
    None
}

fn protocol_overlap_live(
    live: &LiveComponentInventory,
    spec: &ComponentSpec,
    proto: &str,
) -> Option<u32> {
    let a = live.protocols.get(proto).copied()?;
    let b = spec.protocols.get(proto).copied()?;
    a.highest_overlap(b)
}

fn protocol_overlap_specs_and_live(
    spec: &ComponentSpec,
    live: &LiveComponentInventory,
    proto: &str,
) -> Option<u32> {
    let a = spec.protocols.get(proto).copied()?;
    let b = live.protocols.get(proto).copied()?;
    a.highest_overlap(b)
}
