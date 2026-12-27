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
    flush_all_window_states_on_quit, mark_app_shutting_down, open_workspace_window,
};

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
