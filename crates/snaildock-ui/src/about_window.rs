use std::time::{Duration, Instant};

use gpui::{
    div, prelude::*, px, rgb, App, ClipboardItem, Context, FocusHandle, Focusable, KeyDownEvent,
    Render, Timer, Window,
};
use snaildock_domain::{app_version_with_build as app_ver, I18n, Settings};
use snaildock_platform as plat;
use snaildock_storage::SnailDockStorage;

use crate::{
    actions::CloseTerminal,
    icons::render_app_icon,
    theme::hex_with_alpha as ha,
    ui_kit::UiExt,
    workspace::{
        clear_about_window_handle, render_toast_pill, resolve_palette_for_settings,
        resolve_window_uid,
    },
};

const MONO: &str = "MesloLGS NF";
const BRAND_SLOGAN: &str = "Dock Every AI. Own Your Shell.";
const TOAST_TTL: Duration = Duration::from_millis(2600);
pub(crate) const ABOUT_WINDOW_SIZE: (f32, f32) = (460.0, 340.0);

/// Lightweight standalone "About SnailDock" window (`460×340`).
///
/// Decoupled from `SnailDockWorkspaceView` and `SnailDockCoordinator` so opening the About window
/// never allocates terminal/sidebar/statusline/deck/dashboard state or joins the session hub.
pub struct AboutWindowView {
    pub(crate) window_uid: u64,
    focus_handle: FocusHandle,
    settings: Settings,
    toast: Option<(String, Instant)>,
}

impl Focusable for AboutWindowView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Drop for AboutWindowView {
    fn drop(&mut self) {
        plat::release_macos_window_uid_tracking(self.window_uid);
        clear_about_window_handle(self.window_uid);
    }
}

impl AboutWindowView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let fh = cx.focus_handle();
        window.focus(&fh);
        let bounds = window.bounds();
        let (rw, rh) = (
            f32::from(bounds.size.width).max(ABOUT_WINDOW_SIZE.0),
            f32::from(bounds.size.height).max(ABOUT_WINDOW_SIZE.1),
        );
        let uid = resolve_window_uid(window);
        plat::bind_macos_window_uid_with_size_hint(uid, window.is_window_active(), rw, rh);
        let settings = load_settings();

        cx.observe_window_activation(window, |v, w, cx| {
            if w.is_window_active() {
                plat::bind_macos_window_uid_to_key_window(v.window_uid);
                v.settings = load_settings();
                cx.notify();
            }
        })
        .detach();

        cx.observe_window_appearance(window, |v, _, cx| {
            v.settings = load_settings();
            cx.notify();
        })
        .detach();

        Self {
            window_uid: uid,
            focus_handle: fh,
            settings,
            toast: None,
        }
    }

    pub(crate) fn reload_settings(&mut self) {
        self.settings = load_settings();
    }

    fn copy_version(&mut self, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(about_version_copy_text()));
        let msg = I18n::global()
            .get(self.settings.language, "about.versionCopied")
            .to_string();
        let shown_at = Instant::now();
        self.toast = Some((msg, shown_at));
        cx.notify();

        cx.spawn(async move |wk, cx| {
            Timer::after(TOAST_TTL).await;
            let _ = wk.update(cx, |v, cx| {
                if v.toast.as_ref().is_some_and(|(_, at)| *at == shown_at) {
                    v.toast = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }
}

impl Render for AboutWindowView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if crate::remote_hooks::is_remote_worker_mode() {
            let _ = crate::remote_hooks::take_pending_handoff_for_window(self.window_uid);
        }
        let pal = resolve_palette_for_settings(&self.settings, None, None);
        let toast = self
            .toast
            .as_ref()
            .filter(|(_, at)| at.elapsed() < TOAST_TTL)
            .map(|(m, _)| m.clone());

        let version_pill = div()
            .id("about-version-pill")
            .mt(px(14.0))
            .pad(14.0, 4.5)
            .surface_a(ha(pal.card_bg, 0.92), ha(pal.border_subtle, 0.95), 999.0)
            .rounded_full()
            .font_family(MONO)
            .txt(12.0, pal.accent)
            .cursor_pointer()
            .hover(|s| s.border_color(rgb(pal.accent)))
            .on_click(cx.listener(|v, _, _, cx| v.copy_version(cx)))
            .child(app_ver());

        let logo = div()
            .row(14.0)
            .justify_center()
            .child(render_app_icon(60.0))
            .child(div().txt_b(30.0, pal.text_primary).child("SnailDock"));

        let tagline = div()
            .mt(px(22.0))
            .txt_b(13.5, pal.text_primary)
            .child(BRAND_SLOGAN);

        let center = div()
            .col(0.0)
            .items_center()
            .child(logo)
            .child(version_pill)
            .child(tagline);

        let footer = div()
            .row(5.0)
            .font_family(MONO)
            .text_size(px(11.5))
            .child(div().text_color(rgb(pal.text_muted)).child("Powered By"))
            .child(div().txt_b(11.5, pal.text_primary).child("snaillonely"));

        let card = div()
            .size_full()
            .relative()
            .overflow_hidden()
            .bg(rgb(pal.modal_bg))
            .px(px(28.0))
            .py(px(24.0))
            .col(0.0)
            .items_center()
            .justify_between()
            .child(div().h(px(8.0)))
            .child(center)
            .child(footer);

        div()
            .id("snaildock-standalone-about-root")
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .overflow_hidden()
            .bg(rgb(pal.modal_bg))
            .text_color(rgb(pal.text_primary))
            .track_focus(&self.focus_handle)
            .key_context("SnailDockWorkspace")
            .on_key_down(cx.listener(|_, ev: &KeyDownEvent, w, cx| {
                if ev.keystroke.key.as_str() == "escape" {
                    cx.stop_propagation();
                    w.remove_window();
                }
            }))
            .on_action(cx.listener(|_, _: &CloseTerminal, w, _| w.remove_window()))
            .child(card)
            .when_some(toast, |el, msg| {
                el.child(render_toast_pill(msg, pal.card_bg, 1.0, true, &pal))
            })
    }
}

fn about_version_copy_text() -> String {
    format!("SnailDock {}", app_ver())
}

fn load_settings() -> Settings {
    SnailDockStorage::open_default()
        .map(|s| s.load_settings())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn about_window_metadata_and_copy_text_are_clean() {
        assert_eq!(ABOUT_WINDOW_SIZE, (460.0, 340.0));
        assert_eq!(TOAST_TTL, Duration::from_millis(2600));
        assert!(about_version_copy_text().starts_with("SnailDock "));
    }
}
