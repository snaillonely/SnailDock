pub mod about_window;
pub mod actions;
pub mod app_menu;
pub mod assets;
pub mod dashboard;
pub mod deck_editor;
pub mod deck_view;
pub mod diff_render;
pub mod document_host;
pub mod drawers;
pub mod files_window;
pub mod icons;
pub mod lightbox;
pub mod menus;
pub mod mission_control;
pub mod modals;
pub mod orchestration;
pub mod prompt_search;
pub mod radial;
pub mod remote_hooks;
pub mod settings_window;
pub mod sidebar;
pub mod sidebar_transition;
pub mod split_workspace;
pub mod statusline;
pub mod terminal;
pub mod text_input;
pub mod theme;
pub mod ui_kit;
pub mod workspace;
pub mod worktree_ui;

use gpui::{App, Application};
use snaildock_storage::SnailDockStorage;

use crate::actions::QuitApp;
use crate::assets::{register_embedded_fonts, EmbeddedAssets};
use crate::menus::{install_native_menus, register_keybindings};
use crate::workspace::{
    flush_all_window_states_on_quit, mark_app_shutting_down,
    open_standby_workspace_windows_from_records, open_workspace_window,
};

/// Startup configuration for the unified 2-process (`App + muxd`) native GPUI host.
pub struct UnifiedGpuiAppConfig {
    /// True when booting Candidate `App B` in hidden Standby mode (`--standby-relay`).
    pub standby_relay: bool,
    /// Initial window records when pre-opening hidden Standby `NSWindow`s.
    pub standby_window_records: Vec<snaildock_domain::WindowRelaunchRecord>,
    /// True when Standby `App B` is warming up for a foreground fullscreen cutover.
    pub standby_fullscreen_warmup: bool,
    /// True when normal active startup was launched silently in background (`SNAILDOCK_SILENT_RELAUNCH=1`).
    pub silent_launch: bool,
    /// In-process callbacks connecting `snaildock-ui` update/activity hooks directly to the
    /// in-process `UpgradeCoordinator` while keeping `snaildock_platform::is_remote_worker_mode() == false`.
    pub host_callbacks: Option<std::sync::Arc<dyn crate::remote_hooks::RemoteUiHostCallbacks>>,
    /// Hook invoked inside `Application::run` right after menus & initial windows are created so
    /// the in-process relay driver can attach an async GPUI main-thread command channel.
    pub on_launched: Option<Box<dyn FnOnce(&mut App) + 'static>>,
}

impl Default for UnifiedGpuiAppConfig {
    fn default() -> Self {
        Self {
            standby_relay: false,
            standby_window_records: Vec::new(),
            standby_fullscreen_warmup: false,
            silent_launch: false,
            host_callbacks: None,
            on_launched: None,
        }
    }
}

/// Run SnailDock as a single unified in-process native GPUI application (`Shell + UI + cored`
/// merged into one `App` process, paired only with lean `snaildock-muxd`).
pub fn run_unified_in_process_gpui_app(mut cfg: UnifiedGpuiAppConfig) {
    snaildock_platform::set_remote_worker_mode(false);

    if cfg.standby_relay {
        // Candidate `App B` boots strictly side-effect-free:
        // - No `.instance.lock` acquisition until Phase 2 ownership commit!
        // - Read-only SQLite storage, deferred media server, strict read-only `muxd` attach.
        // - `NSApplicationActivationPolicyAccessory` (zero duplicate Dock icon) + frozen input gate.
        snaildock_runtime::set_standby_relay_mode(true);
        #[cfg(target_os = "macos")]
        {
            gpui::set_macos_standby_activation_policy(true);
            gpui::set_macos_input_gate_frozen(true);
        }
        snaildock_platform::install_crash_log_panic_hook(
            snaildock_platform::app_data_dir().join("logs/crash.log"),
            "snaildock-standby",
            None,
        );
    } else {
        snaildock_runtime::set_standby_relay_mode(false);
        #[cfg(target_os = "macos")]
        {
            gpui::set_macos_standby_activation_policy(false);
            gpui::set_macos_input_gate_frozen(false);
        }
        if let Err(owner_pid) = snaildock_platform::install_crash_guard_and_instance_lock() {
            eprintln!(
                "[snaildock] Another GUI instance (pid={:?}) holds the single-writer instance lock; aborting startup.",
                owner_pid
            );
            std::process::exit(1);
        }
    }

    if let Some(cb) = cfg.host_callbacks.take() {
        crate::remote_hooks::register_remote_ui_callbacks(cb);
    }

    let standby_relay = cfg.standby_relay;
    let standby_records = std::mem::take(&mut cfg.standby_window_records);
    let standby_fs = cfg.standby_fullscreen_warmup;
    let silent_launch = cfg.silent_launch;
    let on_launched = cfg.on_launched.take();

    Application::new()
        .with_assets(EmbeddedAssets)
        .run(move |cx: &mut App| {
            register_embedded_fonts(cx);
            if !standby_relay && !silent_launch {
                cx.activate(true);
            }
            cx.on_action(|_: &QuitApp, cx: &mut App| {
                flush_all_window_states_on_quit(cx);
                mark_app_shutting_down();
                if !snaildock_runtime::is_standby_relay_mode()
                    && !snaildock_runtime::is_runtime_handed_off_skip_quit_save()
                {
                    snaildock_runtime::prepare_hot_detach_all("app-quit", 60);
                    snaildock_platform::clear_instance_lock();
                }
                cx.quit();
            });
            register_keybindings(cx);
            let boot_settings = SnailDockStorage::open_default()
                .map(|s| s.load_settings())
                .unwrap_or_default();
            install_native_menus(cx, &boot_settings);
            if standby_relay {
                if !standby_records.is_empty() {
                    open_standby_workspace_windows_from_records(cx, &standby_records, standby_fs);
                }
            } else {
                open_workspace_window(cx);
            }
            if let Some(hook) = on_launched {
                hook(cx);
            }
        });

    if !snaildock_runtime::is_standby_relay_mode()
        && !snaildock_runtime::is_runtime_handed_off_skip_quit_save()
        && !snaildock_storage::is_storage_standby_readonly()
    {
        snaildock_runtime::flush_all_sessions_to_disk();
        snaildock_platform::clear_instance_lock();
    }
}

pub fn run_app() {
    // SECURITY (Doc 07 P1-1): Strictly enforce single-writer kernel flock BEFORE initializing
    // GPUI, SQLite storage, or Hook/CTL sockets — never allow a second writer to start!
    if let Err(owner_pid) = snaildock_platform::install_crash_guard_and_instance_lock() {
        eprintln!(
            "[snaildock] Another GUI instance (pid={:?}) holds the single-writer instance lock; aborting startup.",
            owner_pid
        );
        std::process::exit(1);
    }

    Application::new()
        .with_assets(EmbeddedAssets)
        .run(move |cx: &mut App| {
            register_embedded_fonts(cx);
            cx.activate(true);
            cx.on_action(|_: &QuitApp, cx: &mut App| {
                flush_all_window_states_on_quit(cx);
                mark_app_shutting_down();
                snaildock_runtime::prepare_hot_detach_all("app-quit", 60);
                snaildock_platform::clear_instance_lock();
                cx.quit();
            });
            register_keybindings(cx);
            let boot_settings = SnailDockStorage::open_default()
                .map(|s| s.load_settings())
                .unwrap_or_default();
            install_native_menus(cx, &boot_settings);
            open_workspace_window(cx);
        });
    snaildock_runtime::flush_all_sessions_to_disk();
    snaildock_platform::clear_instance_lock();
}

/// Launch `snaildock-ui` inside a Tier 2 stateless UI Worker process backed by GPUI's `remote_mac`
/// cross-process `IOSurface` + Metal renderer.
///
/// Unlike [`run_app`], this does NOT acquire `.instance.lock` (Tier 1 Shell owns single-instance
/// arbitration and runs Active v1 + Shadow v2 simultaneously) and does NOT own any AppKit `NSWindow`.
#[cfg(target_os = "macos")]
pub fn run_app_with_remote_surface(
    bridge: std::sync::Arc<dyn gpui::remote_surface::RemoteSurfaceBridge>,
    host_callbacks: std::sync::Arc<dyn crate::remote_hooks::RemoteUiHostCallbacks>,
) {
    snaildock_platform::set_remote_worker_mode(true);
    crate::remote_hooks::register_remote_ui_callbacks(host_callbacks);
    Application::with_remote_surface(bridge)
        .with_assets(EmbeddedAssets)
        .run(move |cx: &mut App| {
            register_embedded_fonts(cx);
            cx.on_action(|_: &QuitApp, cx: &mut App| {
                flush_all_window_states_on_quit(cx);
                mark_app_shutting_down();
                snaildock_runtime::prepare_hot_detach_all("worker-quit", 60);
                cx.quit();
            });
            register_keybindings(cx);
            let boot_settings = SnailDockStorage::open_default()
                .map(|s| s.load_settings())
                .unwrap_or_default();
            install_native_menus(cx, &boot_settings);
            open_workspace_window(cx);
        });
    if !snaildock_runtime::is_tier2_shadow_readonly() {
        snaildock_runtime::flush_all_sessions_to_disk();
    }
}
