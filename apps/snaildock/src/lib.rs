//! SnailDock Unified 2-Process (`App + muxd`) Host Library.
//!
//! Exposes the single authoritative [`UnifiedAppUpdateManager`], control socket server/client,
//! policy rules, read-only status projection, `0600` relaunch checkpoints, and 2-phase dual-window
//! relay primitives to both the `snaildock` binary and end-to-end integration tests.

pub mod checkpoint;
pub mod control;
pub mod policy;
pub mod projection;
pub mod relay;
pub mod relay_bridge;
pub mod unified_host;

pub use checkpoint::{
    confirm_relaunch_checkpoint_restored, inspect_relaunch_state_and_checkpoint,
    load_fresh_relaunch_state, load_relaunch_handoff_checkpoint, save_relaunch_handoff_checkpoint,
    save_relaunch_state, RelaunchStateInspection,
};
pub use control::{
    exit_code_for_command_snapshot, format_shell_control_response_json, send_shell_control_request,
    send_shell_control_request_classified, wait_for_tx_terminal, CliUpdateCommandKind,
    PausableShellCtlServer, ShellControlError,
};
pub use policy::AppUpdatePolicy;
pub use relay_bridge::os_monotonic_us;
pub use unified_host::{
    capture_boot_running_identity, execute_startup_recovery, resolve_trust_root_for_data_dir,
    resolve_trust_root_for_data_dir_for_channel, run_standby_relay_candidate,
    run_unified_app_host, ActivityProbeHook, BootRunningIdentity, StandbyRelayHook,
    TestUpdateManagerOptions, UnifiedAppUpdateManager,
};
