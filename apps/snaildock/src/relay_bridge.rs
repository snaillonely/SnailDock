//! Main-Thread GPUI Bridge Commands & Relay Diagnostics Helpers for 2-Phase Dual-Window Relay.

use std::fs;
use std::io::Write;
use std::path::Path;

use snaildock_domain::{HandoffEnvelope, WindowRelaunchRecord};
use crate::relay::{HandoffRelayMode, RelayStageTimings};
use snaildock_ui::remote_hooks::{
    export_live_handoff_envelope, queue_apply_handoff_envelope_with_revision,
};
use snaildock_ui::workspace::{
    active_cutover_input_context, apply_queued_handoff_to_all_workspace_windows,
    are_all_workspace_windows_first_frame_painted, deliver_verified_cutover_text_inputs,
    promote_all_workspace_windows_after_relay,
};

/// System-wide OS monotonic clock in microseconds (`CLOCK_MONOTONIC`), comparable across
/// processes `A` and `B` on the same machine so `t_operable - t_freeze_start` is exact.
pub fn os_monotonic_us() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe {
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts);
    }
    (ts.tv_sec.max(0) as u64)
        .saturating_mul(1_000_000)
        .saturating_add((ts.tv_nsec.max(0) as u64) / 1_000)
}

pub(crate) fn relay_fault_point() -> Option<String> {
    std::env::var("SNAILDOCK_RELAY_FAULT_POINT")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub(crate) enum MainUiRelayCmd {
    QueryCutoverContext {
        reply: std::sync::mpsc::SyncSender<(Option<u64>, Option<String>, u32)>,
    },
    FreezeAndSnapshotForCutover {
        reply: std::sync::mpsc::SyncSender<(Option<u64>, Option<String>, u32, HandoffEnvelope)>,
    },
    UnfreezeAfterAbort {
        reply: std::sync::mpsc::SyncSender<()>,
    },
    ApplyWarmupRevision {
        rev: u64,
        handoff: HandoffEnvelope,
        windows: Vec<WindowRelaunchRecord>,
        fullscreen_warmup: bool,
        reply: std::sync::mpsc::SyncSender<bool>,
    },
    PrepareStandbyFinalCutover {
        rev: u64,
        handoff: HandoffEnvelope,
        windows: Vec<WindowRelaunchRecord>,
        fullscreen_mode: bool,
        bg_rgb_hex: u32,
        reply: std::sync::mpsc::SyncSender<()>,
    },
    RevealAndOpenStandbyGate {
        windows: Vec<WindowRelaunchRecord>,
        was_app_active: bool,
        silent: bool,
        enter_fullscreen: bool,
        expected_window_uid: Option<u64>,
        expected_session_id: Option<String>,
        queued_texts: Vec<String>,
        reply: std::sync::mpsc::SyncSender<usize>,
    },
    PromoteActivationPolicy {
        activate: bool,
        reply: std::sync::mpsc::SyncSender<()>,
    },
}

pub(crate) fn attach_gpui_main_relay_loop(
    cx: &mut gpui::App,
    rx: async_channel::Receiver<MainUiRelayCmd>,
) {
    cx.spawn(async move |cx: &mut gpui::AsyncApp| {
        while let Ok(cmd) = rx.recv().await {
            let _ = cx.update(|app| match cmd {
                MainUiRelayCmd::QueryCutoverContext { reply } => {
                    let (wid, sid) = active_cutover_input_context(app);
                    let dark = snaildock_platform::is_macos_dark_mode();
                    let bg = if dark { 0x12151e } else { 0xf7f8fb };
                    let _ = reply.send((wid, sid, bg));
                }
                MainUiRelayCmd::FreezeAndSnapshotForCutover { reply } => {
                    #[cfg(target_os = "macos")]
                    gpui::set_macos_input_gate_frozen(true);
                    let (wid, sid) = active_cutover_input_context(app);
                    let dark = snaildock_platform::is_macos_dark_mode();
                    let bg = if dark { 0x12151e } else { 0xf7f8fb };
                    let env = export_live_handoff_envelope(snaildock_sys::monotonic_ms());
                    let _ = reply.send((wid, sid, bg, env));
                }
                MainUiRelayCmd::UnfreezeAfterAbort { reply } => {
                    #[cfg(target_os = "macos")]
                    {
                        let _ = gpui::drain_macos_frozen_inputs();
                        gpui::set_macos_input_gate_frozen(false);
                    }
                    let _ = reply.send(());
                }
                MainUiRelayCmd::ApplyWarmupRevision {
                    rev,
                    handoff,
                    windows,
                    fullscreen_warmup,
                    reply,
                } => {
                    queue_apply_handoff_envelope_with_revision(rev, handoff);
                    apply_queued_handoff_to_all_workspace_windows(app);
                    snaildock_platform::macos_apply_standby_window_geometries(
                        &windows,
                        fullscreen_warmup,
                    );
                    #[cfg(target_os = "macos")]
                    let _ = gpui::force_render_all_macos_windows_synchronously();
                    let painted = are_all_workspace_windows_first_frame_painted(app);
                    let _ = reply.send(painted);
                }
                MainUiRelayCmd::PrepareStandbyFinalCutover {
                    rev,
                    handoff,
                    windows,
                    fullscreen_mode,
                    bg_rgb_hex,
                    reply,
                } => {
                    queue_apply_handoff_envelope_with_revision(rev, handoff);
                    apply_queued_handoff_to_all_workspace_windows(app);
                    snaildock_platform::macos_apply_standby_window_geometries(
                        &windows,
                        fullscreen_mode,
                    );
                    #[cfg(target_os = "macos")]
                    let _ = gpui::force_render_all_macos_windows_synchronously();
                    if fullscreen_mode {
                        let fs_uuid = windows
                            .iter()
                            .find(|w| w.was_fullscreen)
                            .and_then(|w| w.display_uuid.as_deref());
                        snaildock_platform::macos_show_fullscreen_relay_cover(fs_uuid, bg_rgb_hex);
                    }
                    let _ = reply.send(());
                }
                MainUiRelayCmd::RevealAndOpenStandbyGate {
                    windows,
                    was_app_active,
                    silent,
                    enter_fullscreen,
                    expected_window_uid,
                    expected_session_id,
                    queued_texts,
                    reply,
                } => {
                    #[cfg(target_os = "macos")]
                    if enter_fullscreen && !silent {
                        gpui::promote_macos_standby_activation_policy(true);
                    }
                    promote_all_workspace_windows_after_relay(app, &windows, silent);
                    snaildock_platform::macos_reveal_standby_windows_for_cutover(
                        &windows,
                        was_app_active && !silent,
                        silent,
                        enter_fullscreen,
                    );
                    let delivered = deliver_verified_cutover_text_inputs(
                        app,
                        expected_window_uid,
                        expected_session_id.as_deref(),
                        &queued_texts,
                    );
                    #[cfg(target_os = "macos")]
                    {
                        gpui::set_macos_input_gate_frozen(false);
                        let _ = gpui::start_all_macos_window_display_links();
                    }
                    let _ = reply.send(delivered);
                }
                MainUiRelayCmd::PromoteActivationPolicy { activate, reply } => {
                    #[cfg(target_os = "macos")]
                    {
                        gpui::promote_macos_standby_activation_policy(activate);
                        if activate {
                            snaildock_platform::bring_all_windows_to_front();
                        }
                    }
                    let _ = reply.send(());
                }
            });
        }
    })
    .detach();
}

pub(crate) fn append_relay_timings_jsonl(
    data_dir: &Path,
    tx_id: &str,
    mode: HandoffRelayMode,
    timings: &RelayStageTimings,
) {
    let dir = data_dir.join(snaildock_update::UPDATE_LEDGER_SUBDIR);
    let _ = fs::create_dir_all(&dir);
    let path = dir.join("relay_timings.jsonl");
    let row = serde_json::json!({
        "ts": chrono::Utc::now().to_rfc3339(),
        "tx_id": tx_id,
        "mode": mode.as_str(),
        "verify_ms": timings.verify_ms,
        "disk_sync_ms": timings.disk_sync_ms,
        "standby_spawn_ms": timings.standby_spawn_ms,
        "first_frame_ms": timings.first_frame_ms,
        "quiesce_freeze_ms": timings.quiesce_freeze_ms,
        "mux_transfer_ms": timings.mux_transfer_ms,
        "cutover_operable_ms": timings.cutover_operable_ms,
        "boot_receipt_ms": timings.boot_receipt_ms,
    });
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{row}");
    }
}
