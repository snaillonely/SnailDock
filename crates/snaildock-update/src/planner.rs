use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use snaildock_domain::{DeferredComponentDto, UpdatePhase};

use crate::contract::{
    compare_dotted_version, ComponentId, ComponentSpec, ProtocolRange, ReleaseId, ReleasePayload,
    UPDATE_ENGINE_SCHEMA_V1,
};

/// Live observed identity & protocol capability of a single component.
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
    /// Optional embedded Tier 1 Shell source-code fingerprint (`SHELL_CODE_FP_V1`), independent of
    /// build number, commit SHA, UI worker hash, and Apple bundle code signature.
    #[serde(default)]
    pub shell_code_fingerprint: Option<String>,
    pub pid: Option<u32>,
    pub pid_start_identity: Option<String>,
    pub exec_generation: u64,
    pub writer_epoch: u64,
    pub protocols: BTreeMap<String, ProtocolRange>,
    pub activation_epoch: Option<u32>,
    pub handoff_read: Option<ProtocolRange>,
    pub handoff_write: Option<u32>,
    pub db_read: Option<ProtocolRange>,
    pub db_write: Option<u32>,
    pub reachable: bool,
    /// Optional explicit health classification (e.g. `"healthy"`, `"unreachable"`,
    /// `"disk_entry_verified"`, `"disk_entry_unverified"`, `"live_not_probed"`) (R07).
    #[serde(default)]
    pub health_detail: Option<String>,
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

/// Complete observed runtime snapshot fed into the pure compatibility planner (Doc 07 §8).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeInventory {
    pub host_os_version: String,
    pub host_arch: String,
    pub engine_schema: u32,
    pub shell: LiveComponentInventory,
    pub worker: Option<LiveComponentInventory>,
    pub muxd: Option<LiveComponentInventory>,
    pub cored: Option<LiveComponentInventory>,
    pub hook: Option<LiveComponentInventory>,
    pub disk: DiskInventory,
    pub activity: ActivityInventory,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PlanOptions {
    /// True when the user explicitly requested Shell restart (`--restart-shell` or UI button).
    pub explicit_shell_restart: bool,
    /// True when running an automatic background update (stricter deferral on native fullscreen / active UI).
    pub automatic: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivationStep {
    PreflightDaemon { component: ComponentId },
    WarmShadowWorker,
    HandoffMuxd,
    HandoffCored,
    CutoverWorker,
    ObserveProbation,
    CommitRuntime,
    SyncDiskBundle,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollbackSetSpec {
    pub description: String,
    pub worker_uses_standby: bool,
    pub keep_new_muxd_if_healthy: bool,
    pub keep_new_cored_if_healthy: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionPreservationContract {
    pub preserve_pty_sessions: bool,
    pub preserve_cored_daemons: bool,
    pub save_window_geometry_and_drafts: bool,
    pub native_fullscreen_space_preserved: bool,
    pub silent_background_eligible: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeferredComponentReason {
    pub component: ComponentId,
    pub reason: String,
}

/// Pure planning result (Doc 07 §8): every mixed-generation state is proven legal before execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ActivationPlan {
    Noop {
        reason: String,
    },
    Hot {
        ordered_steps: Vec<ActivationStep>,
        rollback_sets: Vec<RollbackSetSpec>,
        deferred_components: Vec<ComponentId>,
        #[serde(default)]
        deferred_reasons: Vec<DeferredComponentReason>,
        shell_restart_after_sync: bool,
    },
    RestartShell {
        reason: String,
        session_preservation_contract: SessionPreservationContract,
    },
    Deferred {
        reason: String,
        unblock_condition: String,
    },
    Reject {
        reason: String,
    },
}

/// Return true when the currently running Tier 1 Shell binary is functionally identical to
/// `target_shell` (either exact binary SHA-256 match, or matching embedded `SHELL_CODE_FP_V1`
/// fingerprint with no activation epoch increase).
pub fn shell_code_matches(
    inv_shell: &LiveComponentInventory,
    target_shell: &ComponentSpec,
    target_shell_code_fp: Option<&str>,
) -> bool {
    if !inv_shell.component_hash.is_empty() && inv_shell.component_hash == target_shell.sha256 {
        return true;
    }
    if let (Some(cur_fp), Some(tgt_fp)) = (
        inv_shell.shell_code_fingerprint.as_deref(),
        target_shell_code_fp,
    ) {
        if !cur_fp.is_empty() && cur_fp == tgt_fp {
            let cur_epoch = inv_shell.activation_epoch.unwrap_or(1);
            let tgt_epoch = target_shell.activation_epoch.unwrap_or(1);
            return tgt_epoch <= cur_epoch;
        }
    }
    false
}

/// Pure compatibility planner: zero I/O, zero GPUI, zero IPC (Doc 07 §2.1, §8).
pub fn plan_activation(
    target: &ReleasePayload,
    target_id: ReleaseId,
    inv: &RuntimeInventory,
    opts: PlanOptions,
) -> ActivationPlan {
    plan_activation_with_shell_fp(target, target_id, inv, opts, None)
}

/// Pure compatibility planner with optional target Shell source-code fingerprint (`SHELL_CODE_FP_V1`)
/// so pure UI/daemon builds whose Tier 1 Shell source did not change never require a Shell restart.
pub fn plan_activation_with_shell_fp(
    target: &ReleasePayload,
    _target_id: ReleaseId,
    inv: &RuntimeInventory,
    opts: PlanOptions,
    target_shell_code_fp: Option<&str>,
) -> ActivationPlan {
    // 1. Platform / arch / engine schema checks.
    if target.min_update_engine_schema > inv.engine_schema
        || target.min_update_engine_schema > UPDATE_ENGINE_SCHEMA_V1
    {
        return ActivationPlan::Reject {
            reason: format!(
                "target requires update engine schema >= {}, current engine supports {}",
                target.min_update_engine_schema, inv.engine_schema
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

    let (Some(t_shell), Some(t_muxd), Some(t_hook)) = (
        target.component(ComponentId::Shell),
        target.component(ComponentId::Muxd),
        target.component(ComponentId::Hook),
    ) else {
        return ActivationPlan::Reject {
            reason: "target release payload missing one or more required components".into(),
        };
    };
    let t_worker_opt = target.component(ComponentId::UiWorker);
    let t_cored_opt = target.component(ComponentId::Cored);

    // 2-Process (`App + muxd`) unified planner branch when target is a 3-component bundle
    // (`[Shell (App), Muxd, Hook]`).
    if t_worker_opt.is_none() && t_cored_opt.is_none() {
        let app_code_matches = shell_code_matches(&inv.shell, t_shell, target_shell_code_fp);
        let disk_matches = inv
            .disk
            .installed_tree_sha256
            .as_deref()
            .is_some_and(|h| h == target.bundle.tree_sha256);

        if !opts.explicit_shell_restart
            && app_code_matches
            && (inv.disk.target_bundle_path.is_none() || disk_matches)
        {
            return ActivationPlan::Noop {
                reason: format!(
                    "App and installed bundle already match v{} (build {})",
                    target.version, target.build
                ),
            };
        }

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
        if !inv.disk.writable && inv.disk.target_bundle_path.is_some() {
            return ActivationPlan::Deferred {
                reason: "target .app directory is not writable by current user".into(),
                unblock_condition: "grant write permission or install manually".into(),
            };
        }

        // Verify muxd protocol compatibility: normal 2-process App upgrades NEVER invoke
        // `HotExecUpgrade` on muxd while protocol overlaps (`docs/architecture.md`, `docs/updates.md`).
        let muxd_proto_compatible = inv.muxd.as_ref().is_none_or(|cur_mux| {
            cur_mux.reachable
                && (protocol_overlap_live(cur_mux, t_muxd, "mux").is_some()
                    || handoff_forward_compat(cur_mux, t_muxd))
        });
        if let Some(ref cur_mux) = inv.muxd {
            if !cur_mux.reachable {
                return ActivationPlan::Deferred {
                    reason: "muxd daemon is unreachable; refusing silent skip".into(),
                    unblock_condition: "restore muxd connectivity or restart SnailDock".into(),
                };
            }
            if !muxd_proto_compatible && inv.activity.live_pty_count > 0 {
                return ActivationPlan::Deferred {
                    reason: "active Agent/PTY sessions have no compatible muxd protocol path for upgrade".into(),
                    unblock_condition: "finish active terminal sessions before upgrading incompatible muxd protocol".into(),
                };
            }
        }

        // Build/signature-only change (`app_code_matches == true`) without `--relaunch-app` / `--restart-shell`:
        // sync `.app` bundle on disk in-place with zero process relaunch ("已安装，下次启动生效").
        if app_code_matches && !opts.explicit_shell_restart {
            let mut steps = vec![ActivationStep::CommitRuntime];
            if !disk_matches && inv.disk.target_bundle_path.is_some() {
                steps.push(ActivationStep::SyncDiskBundle);
            }
            return ActivationPlan::Hot {
                ordered_steps: steps,
                rollback_sets: Vec::new(),
                deferred_components: Vec::new(),
                deferred_reasons: Vec::new(),
                shell_restart_after_sync: false,
            };
        }

        // App code changed OR user explicitly requested `--relaunch-app` / `--restart-shell`:
        // run 2-Phase Interactive-Warmup Standby Relay (`A -> B`) automatically (without requiring
        // `--restart-shell` on everyday upgrades!).
        if let Some((reason, unblock)) =
            check_shell_restart_safepoint(&inv.activity, !opts.explicit_shell_restart && opts.automatic)
        {
            return ActivationPlan::Deferred {
                reason,
                unblock_condition: unblock,
            };
        }
        let reason = if opts.explicit_shell_restart {
            format!(
                "explicit App standby relay verification requested for v{} (build {})",
                target.version, target.build
            )
        } else {
            format!(
                "App code updated to v{} (build {}); activating via background warmup + dual-window relay",
                target.version, target.build
            )
        };
        return ActivationPlan::RestartShell {
            reason,
            session_preservation_contract: SessionPreservationContract {
                preserve_pty_sessions: muxd_proto_compatible,
                preserve_cored_daemons: true,
                save_window_geometry_and_drafts: true,
                native_fullscreen_space_preserved: false,
                silent_background_eligible: !inv.activity.app_active
                    && !inv.activity.active_modal
                    && !inv.activity.in_flight_document_save,
            },
        };
    }

    let (Some(t_worker), Some(t_cored)) = (t_worker_opt, t_cored_opt) else {
        return ActivationPlan::Reject {
            reason: "target release payload missing one or more required legacy components".into(),
        };
    };

    // 2. Check if already fully applied (all present running components + installed disk bundle match target).
    let shell_matches = shell_code_matches(&inv.shell, t_shell, target_shell_code_fp);
    let worker_matches = inv
        .worker
        .as_ref()
        .is_some_and(|w| w.component_hash == t_worker.sha256);
    let muxd_matches = inv
        .muxd
        .as_ref()
        .is_none_or(|m| m.component_hash == t_muxd.sha256);
    let cored_matches = inv
        .cored
        .as_ref()
        .is_none_or(|c| c.component_hash == t_cored.sha256);
    let disk_matches = inv
        .disk
        .installed_tree_sha256
        .as_deref()
        .is_some_and(|h| h == target.bundle.tree_sha256);

    if !opts.explicit_shell_restart
        && shell_matches
        && worker_matches
        && muxd_matches
        && cored_matches
        && (inv.disk.target_bundle_path.is_none() || disk_matches)
    {
        return ActivationPlan::Noop {
            reason: format!(
                "all components and installed bundle already match v{} (build {})",
                target.version, target.build
            ),
        };
    }

    // 3. Disk target sanity checks (App Translocation / read-only volume / permissions).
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

    // 4. Determine whether Shell MUST be replaced before running the target release.
    let current_shell_epoch = inv.shell.activation_epoch.unwrap_or(1);
    let target_shell_epoch = t_shell.activation_epoch.unwrap_or(1);
    let shell_epoch_bumped = target_shell_epoch > current_shell_epoch;

    let shell_worker_compat =
        protocol_overlap_live(&inv.shell, t_worker, "surface").is_some()
            && protocol_overlap_live(&inv.shell, t_worker, "control")
                .or_else(|| {
                    // Worker doesn't always expose control separately; check shell surface compat.
                    protocol_overlap_live(&inv.shell, t_worker, "surface")
                })
                .is_some();

    // Check cored DB migration irreversibility (Doc 07 §8 #3).
    let cored_db_irreversible = inv.cored.as_ref().is_some_and(|cur_cored| {
        let cur_db_read = cur_cored.db_read.unwrap_or(ProtocolRange(1, 1));
        let tgt_db_write = t_cored.db_write.unwrap_or(1);
        !cur_db_read.contains(tgt_db_write)
    });

    if shell_epoch_bumped || !shell_worker_compat || cored_db_irreversible {
        // Even for Shell restart, verify target bundle is writable and user is at a safe point.
        if !inv.disk.writable && inv.disk.target_bundle_path.is_some() {
            return ActivationPlan::Deferred {
                reason: "target .app directory is not writable by current user".into(),
                unblock_condition: "grant write permission or install manually".into(),
            };
        }
        if let Some((reason, unblock)) =
            check_shell_restart_safepoint(&inv.activity, !opts.explicit_shell_restart && opts.automatic)
        {
            return ActivationPlan::Deferred {
                reason,
                unblock_condition: unblock,
            };
        }
        if inv.activity.native_fullscreen
            && (!opts.automatic || inv.activity.app_active)
            && !opts.explicit_shell_restart
        {
            return ActivationPlan::Deferred {
                reason: "Shell restart required while window is in native fullscreen / Split View"
                    .into(),
                unblock_condition:
                    "switch app to background, exit native fullscreen, or trigger explicit Restart Shell"
                        .into(),
            };
        }

        // Verify PTY session preservation compatibility across Shell restart.
        let preserve_pty = inv.muxd.as_ref().is_none_or(|cur_mux| {
            protocol_overlap_live(cur_mux, t_worker, "mux").is_some()
                || handoff_forward_compat(cur_mux, t_muxd)
        });
        if inv.activity.live_pty_count > 0 && !preserve_pty {
            return ActivationPlan::Deferred {
                reason: "active Agent/PTY sessions have no compatible muxd handoff path for Shell restart".into(),
                unblock_condition: "finish active terminal sessions before restarting Shell".into(),
            };
        }

        let reason = if shell_epoch_bumped {
            format!(
                "Shell activation_epoch increased ({current_shell_epoch} -> {target_shell_epoch})"
            )
        } else if cored_db_irreversible {
            "target cored introduces an irreversible database schema migration".into()
        } else {
            "target UI worker requires newer Shell surface protocol".into()
        };

        return ActivationPlan::RestartShell {
            reason,
            session_preservation_contract: SessionPreservationContract {
                preserve_pty_sessions: preserve_pty,
                preserve_cored_daemons: !cored_db_irreversible,
                save_window_geometry_and_drafts: true,
                native_fullscreen_space_preserved: false,
                silent_background_eligible: !inv.activity.app_active
                    && !inv.activity.active_modal
                    && !inv.activity.in_flight_document_save,
            },
        };
    }

    // 4b. When the user explicitly requested `--restart-shell` on a compatible release, keep the
    // running Shell alive while syncing `.app` on disk (`SyncWhileShellAlive`) and handing off
    // daemons, then hand over via the fast dual-window overlap relay (skipping redundant 5s worker
    // hot-swap probation inside the exiting Shell).
    if opts.explicit_shell_restart {
        if !inv.disk.writable && inv.disk.target_bundle_path.is_some() {
            return ActivationPlan::Deferred {
                reason: "target .app directory is not writable by current user".into(),
                unblock_condition: "grant write permission or install manually".into(),
            };
        }
        if let Some((reason, unblock)) = check_shell_restart_safepoint(&inv.activity, false) {
            return ActivationPlan::Deferred {
                reason,
                unblock_condition: unblock,
            };
        }
        let preserve_pty = inv.muxd.as_ref().is_none_or(|cur_mux| {
            protocol_overlap_live(cur_mux, t_worker, "mux").is_some()
                || handoff_forward_compat(cur_mux, t_muxd)
        });
        if inv.activity.live_pty_count > 0 && !preserve_pty {
            return ActivationPlan::Deferred {
                reason: "active Agent/PTY sessions have no compatible muxd handoff path for Shell restart".into(),
                unblock_condition: "finish active terminal sessions before restarting Shell".into(),
            };
        }
    }

    // 5. Check safe-point blockers for hot activation (never reject/blacklist!).
    if let Some((reason, unblock)) = check_hot_activity_deferral(&inv.activity) {
        return ActivationPlan::Deferred {
            reason,
            unblock_condition: unblock,
        };
    }

    // 6. Validate daemon handoff & mixed-generation compatibility matrix (Doc 07 §8 #1-#4).
    let mut ordered_steps = Vec::new();
    let mut deferred_components = Vec::new();
    let mut deferred_reasons = Vec::new();
    let mut muxd_will_upgrade = false;
    let mut cored_will_upgrade = false;

    if let Some(ref cur_muxd) = inv.muxd {
        if !cur_muxd.reachable {
            return ActivationPlan::Deferred {
                reason: "muxd daemon is unreachable; refusing silent skip".into(),
                unblock_condition: "restore muxd connectivity or restart SnailDock".into(),
            };
        }
        if cur_muxd.component_hash != t_muxd.sha256 {
            let can_handoff_mux = handoff_forward_compat(cur_muxd, t_muxd);
            let old_worker_ok_with_new_mux = inv
                .worker
                .as_ref()
                .is_none_or(|ow| protocol_overlap_live(ow, t_muxd, "mux").is_some());
            let new_worker_ok_with_new_mux =
                protocol_overlap_specs(t_worker, t_muxd, "mux").is_some();

            if can_handoff_mux && old_worker_ok_with_new_mux && new_worker_ok_with_new_mux {
                ordered_steps.push(ActivationStep::PreflightDaemon {
                    component: ComponentId::Muxd,
                });
                muxd_will_upgrade = true;
            } else if inv.activity.live_pty_count == 0
                && protocol_overlap_live(cur_muxd, t_worker, "mux").is_some()
            {
                // Keep compatible old muxd for this hot pass if direct handoff isn't supported.
                deferred_components.push(ComponentId::Muxd);
                deferred_reasons.push(DeferredComponentReason {
                    component: ComponentId::Muxd,
                    reason: "muxd hot handoff not supported between versions; keeping compatible running muxd".into(),
                });
            } else if protocol_overlap_live(cur_muxd, t_worker, "mux").is_some() {
                // Active sessions present & muxd checkpoint incompatible -> keep old muxd safely (Doc 07 §9.3).
                deferred_components.push(ComponentId::Muxd);
                deferred_reasons.push(DeferredComponentReason {
                    component: ComponentId::Muxd,
                    reason: "muxd handoff deferred to protect active PTY sessions; keeping compatible running muxd".into(),
                });
            } else {
                return ActivationPlan::Deferred {
                    reason: "muxd protocol/checkpoint incompatible with hot handoff while PTYs are active".into(),
                    unblock_condition: "wait until active PTY sessions close or perform controlled Shell restart".into(),
                };
            }
        }
    }

    if let Some(ref cur_cored) = inv.cored {
        if !cur_cored.reachable {
            return ActivationPlan::Deferred {
                reason: "cored daemon is unreachable; refusing silent skip".into(),
                unblock_condition: "restore cored connectivity or restart SnailDock".into(),
            };
        }
        if cur_cored.component_hash != t_cored.sha256 {
            let can_handoff_cored = handoff_forward_compat(cur_cored, t_cored);
            let old_worker_ok = inv
                .worker
                .as_ref()
                .is_none_or(|ow| protocol_overlap_live(ow, t_cored, "cored").is_some());
            let new_worker_ok = protocol_overlap_specs(t_worker, t_cored, "cored").is_some();
            let old_hook_ok = inv
                .hook
                .as_ref()
                .is_none_or(|oh| protocol_overlap_live(oh, t_cored, "cored").is_some());
            let new_hook_ok = protocol_overlap_specs(t_hook, t_cored, "cored").is_some();

            if can_handoff_cored && old_worker_ok && new_worker_ok && old_hook_ok && new_hook_ok {
                ordered_steps.push(ActivationStep::PreflightDaemon {
                    component: ComponentId::Cored,
                });
                cored_will_upgrade = true;
            } else if protocol_overlap_live(cur_cored, t_worker, "cored").is_some() {
                deferred_components.push(ComponentId::Cored);
                deferred_reasons.push(DeferredComponentReason {
                    component: ComponentId::Cored,
                    reason: if !old_hook_ok {
                        "cored hot handoff deferred because existing hook protocol is incompatible with target cored; keeping compatible running cored".into()
                    } else {
                        "cored hot handoff not supported between versions; keeping compatible running cored".into()
                    },
                });
            } else {
                return ActivationPlan::Deferred {
                    reason: "cored protocol/handoff incompatible with live hot switch".into(),
                    unblock_condition: "perform controlled Shell restart when idle".into(),
                };
            }
        }
    }

    // Check UI Worker handoff compatibility (including rollback readability!).
    // When `explicit_shell_restart` is true, skip the in-place Worker shadow/cutover/probation
    // inside the exiting Shell because the new Shell will immediately boot the target Worker via
    // dual-window overlap relay.
    let worker_needs_upgrade = !worker_matches && !opts.explicit_shell_restart;
    if worker_needs_upgrade {
        if let Some(ref cur_w) = inv.worker {
            if !handoff_forward_compat(cur_w, t_worker) {
                return ActivationPlan::RestartShell {
                    reason: "UI worker handoff schema is not compatible for hot cutover".into(),
                    session_preservation_contract: SessionPreservationContract {
                        preserve_pty_sessions: true,
                        preserve_cored_daemons: true,
                        save_window_geometry_and_drafts: true,
                        native_fullscreen_space_preserved: false,
                        silent_background_eligible: !inv.activity.app_active
                            && !inv.activity.active_modal
                            && !inv.activity.in_flight_document_save,
                    },
                };
            }
            // Also verify rollback readability: old worker can read state if probation fails.
            let old_read = cur_w.handoff_read.unwrap_or(ProtocolRange(1, 1));
            let new_write = t_worker.handoff_write.unwrap_or(1);
            if !old_read.contains(new_write) {
                return ActivationPlan::RestartShell {
                    reason: "target UI worker handoff is one-way; cannot guarantee standby rollback"
                        .into(),
                    session_preservation_contract: SessionPreservationContract {
                        preserve_pty_sessions: true,
                        preserve_cored_daemons: true,
                        save_window_geometry_and_drafts: true,
                        native_fullscreen_space_preserved: false,
                        silent_background_eligible: !inv.activity.app_active
                            && !inv.activity.active_modal
                            && !inv.activity.in_flight_document_save,
                    },
                };
            }
        }
    }

    // Build ordered execution sequence (Doc 07 §9.1: warm shadow BEFORE daemon cutover to avoid
    // changing daemons when UI fails to boot!).
    if worker_needs_upgrade {
        ordered_steps.push(ActivationStep::WarmShadowWorker);
    }
    if muxd_will_upgrade {
        ordered_steps.push(ActivationStep::HandoffMuxd);
    }
    if cored_will_upgrade {
        ordered_steps.push(ActivationStep::HandoffCored);
    }
    if worker_needs_upgrade {
        ordered_steps.push(ActivationStep::CutoverWorker);
        ordered_steps.push(ActivationStep::ObserveProbation);
    }
    ordered_steps.push(ActivationStep::CommitRuntime);

    let can_sync_disk = inv.disk.target_bundle_path.is_some() && inv.disk.writable;
    let mut shell_deferred_reason: Option<String> = None;
    if !disk_matches && inv.disk.target_bundle_path.is_some() {
        if can_sync_disk {
            ordered_steps.push(ActivationStep::SyncDiskBundle);
        } else {
            shell_deferred_reason = Some(
                "target .app directory is not writable by current user; disk bundle sync pending"
                    .into(),
            );
        }
    }

    if !shell_matches && inv.disk.target_bundle_path.is_some() {
        if shell_deferred_reason.is_none() {
            shell_deferred_reason = Some(
                "running Shell process is on an older build and requires controlled restart".into(),
            );
        }
    }
    if let Some(reason) = shell_deferred_reason {
        if !deferred_components.contains(&ComponentId::Shell) {
            deferred_components.push(ComponentId::Shell);
        }
        deferred_reasons.push(DeferredComponentReason {
            component: ComponentId::Shell,
            reason,
        });
    }

    let rollback_sets = vec![RollbackSetSpec {
        description: "Restore warm standby Worker under fresh writer epoch while keeping any already-verified compatible upgraded daemons".into(),
        worker_uses_standby: true,
        keep_new_muxd_if_healthy: muxd_will_upgrade,
        keep_new_cored_if_healthy: cored_will_upgrade,
    }];

    let shell_restart_after_sync =
        opts.explicit_shell_restart || (!shell_matches && inv.disk.target_bundle_path.is_some());

    ActivationPlan::Hot {
        ordered_steps,
        rollback_sets,
        deferred_components,
        deferred_reasons,
        shell_restart_after_sync,
    }
}

/// Measured inputs fed into [`evaluate_deployment_outcome`] — the SINGLE authoritative status
/// evaluation function shared across online `UpgradeCoordinator`, offline `snapshot_from_journal`,
/// `doctor_report`, and GPUI (R07, Doc 08 §3 R07 truth table).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DeploymentStatusInput {
    pub recovery_required: bool,
    pub recovery_reason: Option<String>,
    pub waiting_safe_reason: Option<String>,
    pub has_target_release: bool,
    pub runtime_committed: bool,
    pub shell_matches_target: bool,
    pub worker_matches_target: Option<bool>,
    pub muxd_matches_target: Option<bool>,
    pub cored_matches_target: Option<bool>,
    pub has_managed_disk_bundle: bool,
    pub disk_matches_target: bool,
    pub disk_writable: bool,
    pub disk_sync_error: Option<String>,
    pub shell_update_required: bool,
    pub boot_receipt_pending: bool,
    pub cleanup_pending: bool,
    pub deferred_components: Vec<DeferredComponentDto>,
}

/// Evaluated deployment status preserving ALL independent pending flags with `RecoveryRequired`
/// taking strict priority (R07).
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

/// Single pure outcome evaluator shared by online coordinator, offline journal snapshot, doctor,
/// and UI (R07). Never uses one phase to hide independent pending tasks; `RecoveryRequired` always
/// takes top priority.
pub fn evaluate_deployment_outcome(input: &DeploymentStatusInput) -> EvaluatedDeploymentStatus {
    let worker_new = input.worker_matches_target == Some(true);
    let worker_old = input.worker_matches_target == Some(false);
    let muxd_new = input.muxd_matches_target == Some(true);
    let muxd_old = input.muxd_matches_target == Some(false);
    let cored_new = input.cored_matches_target == Some(true);
    let cored_old = input.cored_matches_target == Some(false);

    let any_non_shell_new = worker_new || muxd_new || cored_new;
    let any_non_shell_old = worker_old || muxd_old || cored_old;

    // Collect explicit non-Shell deferred components (plus any measured mixed-generation roles).
    let mut deferred_components: Vec<DeferredComponentDto> = input
        .deferred_components
        .iter()
        .filter(|d| d.role != ComponentId::Shell.as_str())
        .cloned()
        .collect();
    let ensure_deferred =
        |list: &mut Vec<DeferredComponentDto>, role: ComponentId, default_reason: &str| {
            let role_s = role.as_str();
            if !list.iter().any(|d| d.role == role_s) {
                list.push(DeferredComponentDto {
                    role: role_s.to_string(),
                    reason: default_reason.to_string(),
                });
            }
        };
    if input.has_target_release && input.runtime_committed && any_non_shell_new {
        if worker_old {
            ensure_deferred(
                &mut deferred_components,
                ComponentId::UiWorker,
                "UI worker remained on previous compatible generation while service(s) upgraded",
            );
        }
        if muxd_old {
            ensure_deferred(
                &mut deferred_components,
                ComponentId::Muxd,
                "compatible previous muxd generation kept running",
            );
        }
        if cored_old {
            ensure_deferred(
                &mut deferred_components,
                ComponentId::Cored,
                "compatible previous cored generation kept running",
            );
        }
    }

    let partial_compatible = input.has_target_release
        && (!deferred_components.is_empty()
            || (input.runtime_committed && any_non_shell_new && any_non_shell_old));

    let activation_progressed =
        input.runtime_committed || (input.has_managed_disk_bundle && input.disk_matches_target);

    let bundle_sync_pending = input.has_target_release
        && (input.disk_sync_error.is_some()
            || (input.has_managed_disk_bundle
                && !input.disk_matches_target
                && activation_progressed));

    let shell_restart_required = input.has_target_release
        && (input.shell_update_required
            || input.boot_receipt_pending
            || (input.has_managed_disk_bundle
                && !input.shell_matches_target
                && activation_progressed));

    let recovery_required = input.recovery_required;

    let format_deferred_summary = |list: &[DeferredComponentDto]| -> Option<String> {
        if list.is_empty() {
            return None;
        }
        Some(
            list.iter()
                .map(|d| format!("{}: {}", d.role, d.reason))
                .collect::<Vec<_>>()
                .join("; "),
        )
    };

    // Priority 1: RecoveryRequired (unprovable owner, identity, migration, or recovery outcome).
    if recovery_required {
        return EvaluatedDeploymentStatus {
            phase: UpdatePhase::RecoveryRequired,
            result: "recovery_required".into(),
            next_action: "stop_for_manual_recovery".into(),
            recovery_required: true,
            partial_compatible,
            bundle_sync_pending,
            shell_restart_required,
            deferred_components,
            deferred_reason: input.recovery_reason.clone(),
        };
    }

    // Priority 2: Safe-point deferral BEFORE any mixed partial runtime mutation.
    if let Some(ref safe_reason) = input.waiting_safe_reason {
        if !partial_compatible {
            return EvaluatedDeploymentStatus {
                phase: UpdatePhase::WaitingSafe,
                result: "waiting_safe".into(),
                next_action: "retry_after_safe_point".into(),
                recovery_required: false,
                partial_compatible: false,
                bundle_sync_pending,
                shell_restart_required,
                deferred_components,
                deferred_reason: Some(safe_reason.clone()),
            };
        }
    }

    // Priority 3: Legal mixed compatible generations (UI new + old daemon, or daemon new + old UI).
    if partial_compatible {
        let mut parts = Vec::new();
        if let Some(summary) = format_deferred_summary(&deferred_components) {
            parts.push(summary);
        }
        if let Some(ref safe_r) = input.waiting_safe_reason {
            if !parts.iter().any(|p| p.contains(safe_r.as_str())) {
                parts.push(safe_r.clone());
            }
        }
        if bundle_sync_pending {
            parts.push(
                input
                    .disk_sync_error
                    .clone()
                    .unwrap_or_else(|| "disk bundle sync pending".into()),
            );
        }
        return EvaluatedDeploymentStatus {
            phase: UpdatePhase::PartialCompatible,
            result: "partial_compatible".into(),
            next_action: "apply_missing_steps".into(),
            recovery_required: false,
            partial_compatible: true,
            bundle_sync_pending,
            shell_restart_required,
            deferred_components,
            deferred_reason: (!parts.is_empty()).then(|| parts.join("; ")),
        };
    }

    // Priority 4: Runtime committed, but disk `.app` is still old/unwritable or post-commit cleanup pending.
    if bundle_sync_pending {
        let reason = input.disk_sync_error.clone().unwrap_or_else(|| {
            if !input.disk_writable {
                "target .app directory is not writable by current user; grant write permission and retry disk bundle sync".into()
            } else {
                "installed disk .app bundle does not match target release; retry disk bundle sync"
                    .into()
            }
        });
        return EvaluatedDeploymentStatus {
            phase: UpdatePhase::RuntimeCommitted,
            result: "runtime_committed_bundle_pending".into(),
            next_action: "retry_bundle_sync".into(),
            recovery_required: false,
            partial_compatible: false,
            bundle_sync_pending: true,
            shell_restart_required,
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
            partial_compatible: false,
            bundle_sync_pending: false,
            shell_restart_required,
            deferred_components,
            deferred_reason: Some("post-commit standby/lease cleanup pending".into()),
        };
    }

    // Priority 5: Disk updated (or Shell restart explicitly required), running Shell is still old.
    if shell_restart_required {
        let reason = if input.boot_receipt_pending {
            "disk bundle updated; awaiting verified Shell restart boot confirmation".into()
        } else {
            "installed disk .app matches target release while running Shell is older; awaiting controlled Shell restart".into()
        };
        return EvaluatedDeploymentStatus {
            phase: UpdatePhase::AwaitingShellRestart,
            result: "awaiting_shell_restart".into(),
            next_action: "restart_shell".into(),
            recovery_required: false,
            partial_compatible: false,
            bundle_sync_pending: false,
            shell_restart_required: true,
            deferred_components,
            deferred_reason: Some(reason),
        };
    }

    // Priority 6: No target release staged/desired -> Idle.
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

    // Priority 7: Verified & staged only (not yet activated).
    let all_runtime_match = input.worker_matches_target.unwrap_or(true)
        && input.muxd_matches_target.unwrap_or(true)
        && input.cored_matches_target.unwrap_or(true);
    let disk_and_shell_satisfied =
        !input.has_managed_disk_bundle || (input.disk_matches_target && input.shell_matches_target);

    if activation_progressed && all_runtime_match && disk_and_shell_satisfied {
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

/// Pure safe-point blocker check shared by planning and final cutover verification (R06).
pub fn check_hot_activity_deferral(act: &ActivityInventory) -> Option<(String, String)> {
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
            "worker UI activity state unknown or stale (query timed out)".into(),
            "wait for active UI worker to report fresh activity state".into(),
        ));
    }
    None
}

/// Pure safe-point check for controlled Shell restart — shared across planner, background
/// scheduler, and pre-exit verification in `restart_shell_locked` (R06).
///
/// - Both silent and explicit restarts defer while an atomic document save, IME preedit, mouse
///   drag, fullscreen transition, interactive modal, or unknown/stale UI activity state is active.
/// - Silent background restarts additionally defer while the app is active in the foreground.
/// - Both explicit and background silent restarts allow native fullscreen (when backgrounded, the
///   Space is off-screen and new Shell defers fullscreen re-entry until activated) and unsaved
///   drafts (protected by a verified `0600` `HandoffEnvelope` checkpoint before stopping workers,
///   with immediate abort if coherent export fails).
pub fn check_shell_restart_safepoint(
    act: &ActivityInventory,
    silent: bool,
) -> Option<(String, String)> {
    if let Some(blocker) = check_hot_activity_deferral(act) {
        return Some(blocker);
    }
    if silent && act.app_active {
        return Some((
            "silent Shell restart deferred while app is active".into(),
            "switch app to background or trigger explicit Restart Shell".into(),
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

fn protocol_overlap_specs(
    a: &ComponentSpec,
    b: &ComponentSpec,
    proto: &str,
) -> Option<u32> {
    let ra = a.protocols.get(proto).copied()?;
    let rb = b.protocols.get(proto).copied()?;
    ra.highest_overlap(rb)
}

fn handoff_forward_compat(live: &LiveComponentInventory, target: &ComponentSpec) -> bool {
    let old_write = live.handoff_write.unwrap_or(1);
    let target_read = target.handoff_read.unwrap_or(ProtocolRange(1, 1));
    target_read.contains(old_write)
}
