use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

use gpui::{
    div, prelude::*, px, rgb, App, Context, Entity, FocusHandle, Focusable, IntoElement,
    ParentElement, Render, Styled, Subscription, Timer, Window, WindowBounds, WindowHandle,
};
use snaildock_domain::WindowGeometry;
use snaildock_platform::{self as plat, move_key_window_to_next_display};

use crate::{
    actions::{
        BringAllWindowsToFront, CloseTerminal, MinimizeWindow, MoveWindowToNextDisplay,
        ToggleWindowFullscreen, ZoomIn, ZoomOut, ZoomReset, ZoomWindow,
    },
    deck_view::{DeckHost, DeckLightboxOverlay, ProjectDeckView},
    theme::ThemePalette as Pal,
    ui_kit::{badge, ghost_btn, on_click_cx, on_click_win, pick, pill_btn, Ui},
    workspace::{
        apply_live_window_bounds_to_geometry, clear_files_window_handle,
        dock_files_window_to_main_workspace as dock_main, is_app_shutting_down, resolve_window_uid,
        render_toast_pill, skip_bounds_capture, window_split_fs, BoundsCaptureKey, DeckMode,
        PendingUnsavedMdAction as Act,
    },
};

/// Persistent independent Files & Diff window (`980×720`, `⌘⇧O`).
///
/// Decoupled from `SnailDockWorkspaceView`: owns only `ProjectDeckView`, files-window geometry
/// persistence, and follow-active / lock-root / dock-to-main controls.
pub struct FilesWindowView {
    pub(crate) window_uid: u64,
    pub(crate) deck: Entity<ProjectDeckView>,
    lightbox_overlay: Entity<DeckLightboxOverlay>,
    pub(crate) closing_window: bool,
    pub(crate) is_window_fullscreen: bool,
    pub(crate) is_window_split_view_fullscreen: bool,
    pub(crate) pending_restore_window_mode: Option<(bool, bool, Instant)>,
    last_captured_bounds_key: Option<BoundsCaptureKey>,
    last_display_env_epoch: u64,
    cached_display_uuid: Option<String>,
    last_screen_width: f32,
    pending_settings_save_at: Option<Instant>,
    last_deck_toast: Option<(String, Instant)>,
    last_deck_has_lb: bool,
    _window_bounds_sub: Subscription,
}

impl Focusable for FilesWindowView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.deck.read(cx).focus_handle.clone()
    }
}

impl Drop for FilesWindowView {
    fn drop(&mut self) {
        clear_files_window_handle(self.window_uid);
        crate::remote_hooks::remove_window_handoff_mirror(self.window_uid);
    }
}

impl FilesWindowView {
    pub fn new(
        root_dir: Option<String>,
        initial_file: Option<PathBuf>,
        initial_mode: DeckMode,
        follow_active: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let uid = resolve_window_uid(window);
        let b = window.bounds();
        let (rw, rh) = (
            f32::from(b.size.width).max(640.0),
            f32::from(b.size.height).max(460.0),
        );
        plat::bind_macos_window_uid_with_size_hint(uid, window.is_window_active(), rw, rh);
        let disp = plat::cached_window_display_snapshot(uid);
        let sw = if disp.screen_width > 100.0 {
            disp.screen_width
        } else {
            rw
        };
        let fs = window.is_fullscreen();
        let sp_fs =
            plat::is_split_view_tiled_fullscreen(fs, f32::from(b.size.width) as f64, sw as f64);

        let locked_root = (!follow_active).then(|| root_dir.clone()).flatten();
        let host = DeckHost::PersistentFilesWindow {
            follow_active,
            locked_root,
        };
        let deck = cx.new(|cx| {
            let mut d = ProjectDeckView::new(uid, host, None, (rw, rh), cx);
            d.apply_deck_state(root_dir, initial_file, initial_mode);
            d
        });
        let pend_res = deck
            .read(cx)
            .cfg()
            .files_window_geometry
            .as_ref()
            .and_then(|g| {
                (g.fullscreen || g.maximized).then(|| (g.fullscreen, g.maximized, Instant::now()))
            });
        let lightbox_overlay = cx.new(|_| DeckLightboxOverlay::new(deck.downgrade()));

        cx.observe(&deck, |v, deck, cx| {
            let (toast, has_lb) = {
                let d = deck.read(cx);
                (d.active_toast(), d.has_lightbox())
            };
            if v.last_deck_toast != toast || v.last_deck_has_lb != has_lb {
                v.last_deck_toast = toast;
                v.last_deck_has_lb = has_lb;
                cx.notify();
            }
        })
        .detach();

        let fh = deck.read(cx).focus_handle.clone();
        window.focus(&fh);

        let wb_sub = cx.observe_window_bounds(window, |v, w, cx| {
            if w.is_window_active() {
                plat::bind_macos_window_uid_to_key_window(v.window_uid);
                v.last_display_env_epoch = 0;
            }
            v.capture_geometry_from_window(w, cx, false);
        });

        let wk_close = cx.entity().downgrade();
        window.on_window_should_close(cx, move |w, cx| {
            let _ = wk_close.update(cx, |v, cx| {
                v.flush_persisted_state_with_window(w, cx);
                v.closing_window = true;
            });
            true
        });

        cx.observe_window_activation(window, |v, w, cx| {
            let active = w.is_window_active();
            if active {
                plat::bind_macos_window_uid_to_key_window(v.window_uid);
                v.last_display_env_epoch = 0;
            }
            v.refresh_display_snapshot();
            v.deck.update(cx, |d, cx| {
                d.set_window_active(active);
                cx.notify();
            });
            cx.notify();
        })
        .detach();

        cx.observe_window_appearance(window, |v, _, cx| {
            v.refresh_display_snapshot();
            v.deck.update(cx, |_, cx| cx.notify());
            cx.notify();
        })
        .detach();

        cx.spawn(async move |wk, cx| loop {
            Timer::after(Duration::from_millis(250)).await;
            let Ok(()) = wk.update(cx, |v, cx| {
                if v.pending_settings_save_at
                    .is_some_and(|t| t.elapsed() >= Duration::from_millis(250))
                {
                    v.pending_settings_save_at = None;
                    v.deck.update(cx, |d, _| d.save());
                }
            }) else {
                break;
            };
        })
        .detach();

        Self {
            window_uid: uid,
            deck,
            lightbox_overlay,
            closing_window: false,
            is_window_fullscreen: fs,
            is_window_split_view_fullscreen: sp_fs,
            pending_restore_window_mode: pend_res,
            last_captured_bounds_key: None,
            last_display_env_epoch: plat::macos_display_env_epoch(),
            cached_display_uuid: disp.display_uuid,
            last_screen_width: sw,
            pending_settings_save_at: None,
            last_deck_toast: None,
            last_deck_has_lb: false,
            _window_bounds_sub: wb_sub,
        }
    }

    pub(crate) fn is_dirty(&self, cx: &App) -> bool {
        self.deck.read(cx).deck_dirty
    }

    fn refresh_display_snapshot(&mut self) {
        let de = plat::macos_display_env_epoch();
        if self.last_display_env_epoch != de {
            self.last_display_env_epoch = de;
            let s = plat::cached_window_display_snapshot(self.window_uid);
            self.cached_display_uuid = s.display_uuid;
            if s.screen_width > 100.0 {
                self.last_screen_width = s.screen_width;
            }
        }
    }

    fn capture_geometry_from_window(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
        flush_immediately: bool,
    ) {
        if self.closing_window || is_app_shutting_down() {
            return;
        }
        let fb_sw = {
            let s = plat::cached_window_display_snapshot(self.window_uid);
            if s.screen_width > 200.0 {
                s.screen_width as f64
            } else {
                0.0
            }
        };
        let (nfs, sp_fs, wb) = window_split_fs(window, fb_sw, cx);
        let (bx, by, bw, bh) = (
            f32::from(wb.origin.x),
            f32::from(wb.origin.y),
            f32::from(wb.size.width),
            f32::from(wb.size.height),
        );
        if bw < 200.0 || bh < 120.0 {
            return;
        }
        self.is_window_fullscreen = nfs;
        self.is_window_split_view_fullscreen = sp_fs;
        let is_fs = nfs && !sp_fs;
        let is_max = !nfs && window.is_maximized();
        let key: BoundsCaptureKey = (
            nfs,
            is_fs,
            is_max,
            bx.round() as i32,
            by.round() as i32,
            bw.round() as i32,
            bh.round() as i32,
        );
        if skip_bounds_capture(
            &mut self.last_captured_bounds_key,
            key,
            &mut self.pending_restore_window_mode,
            (nfs, is_max, flush_immediately),
        ) {
            return;
        }
        let fs_rb = is_fs
            .then(|| match window.window_bounds() {
                WindowBounds::Fullscreen(b) => Some(b),
                _ => None,
            })
            .flatten();
        let mut geom = self
            .deck
            .read(cx)
            .cfg()
            .files_window_geometry
            .clone()
            .unwrap_or_else(|| WindowGeometry {
                x: 160.0,
                y: 90.0,
                width: 980.0,
                height: 720.0,
                ..Default::default()
            });
        let du = self.cached_display_uuid.clone();
        let (chg, urg) = apply_live_window_bounds_to_geometry(
            &mut geom, is_fs, is_max, wb, fs_rb, du, 640.0, 460.0,
        );
        if chg || flush_immediately {
            self.deck.update(cx, |d, _| {
                d.coordinator.pull_from_hub_if_newer();
                d.cfg_mut().files_window_geometry = Some(geom);
                if flush_immediately || urg {
                    d.save();
                }
            });
            self.pending_settings_save_at = (!flush_immediately && !urg).then(Instant::now);
        }
    }

    pub(crate) fn flush_persisted_state_with_window(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        self.capture_geometry_from_window(window, cx, false);
        self.pending_settings_save_at = None;
        self.deck.update(cx, |d, _| d.save());
    }

    fn run_topbar_action(&mut self, i: u8, win: &mut Window, cx: &mut Context<Self>) {
        match i {
            0 => self.deck.update(cx, |d, cx| {
                d.deck_mode = DeckMode::Files;
                d.refresh_deck_files();
                cx.notify();
            }),
            1 => self
                .deck
                .update(cx, |d, cx| d.request_switch_deck_to_changes(cx)),
            2 => {
                let (Ok(m) | Err(m)) = move_key_window_to_next_display();
                self.deck.update(cx, |d, cx| {
                    d.toast(m);
                    cx.notify();
                });
            }
            _ => {
                let dirty = self.deck.read(cx).deck_dirty;
                if dirty {
                    self.deck.update(cx, |d, cx| {
                        d.pending_unsaved_md_action = Some(Act::CloseWindow);
                        cx.notify();
                    });
                } else {
                    let (r, fp, mode) = {
                        let d = self.deck.read(cx);
                        (
                            d.current_deck_root()
                                .map(|p| p.to_string_lossy().into_owned()),
                            d.deck_selected_full_path.clone(),
                            d.deck_mode,
                        )
                    };
                    self.flush_persisted_state_with_window(win, cx);
                    self.closing_window = true;
                    dock_main(cx, r, fp, mode);
                    win.remove_window();
                }
            }
        }
    }

    fn render_topbar(&self, p: &Pal, cx: &Context<Self>) -> impl IntoElement {
        let deck = self.deck.read(cx);
        let (s, mode, flw) = (
            deck.cfg().ui_scale.max(0.75),
            deck.deck_mode,
            deck.is_follow_active(),
        );
        let root = deck
            .current_deck_root()
            .as_deref()
            .map_or("未选择项目".into(), |r| {
                r.file_name()
                    .unwrap_or(r.as_os_str())
                    .to_string_lossy()
                    .into_owned()
            });
        let u = Ui::new(s, p);
        let f_bd = pick(flw, rgb(p.accent).into(), u.a(p.border_subtle, 0.85));
        let fb = pill_btn(
            "files-win-follow-toggle",
            pick(flw, "● 跟随主窗", "🔒 锁定目录"),
            s,
            flw,
            p,
        )
        .border_1()
        .border_color(f_bd)
        .on_click(on_click_cx(cx, |v, cx| {
            v.deck
                .update(cx, |d, cx| d.toggle_files_window_follow_mode(cx));
            cx.notify();
        }));
        let left = u
            .row(8.0)
            .min_w(px(0.0))
            .children([
                badge("独立文件窗", p.accent, 0.18, 10.5 * s),
                u.t(root, 12.0).truncate(),
            ])
            .child(fb);
        let items = [
            ("files-win-tab-files", "文件", Some(mode == DeckMode::Files)),
            (
                "files-win-tab-changes",
                "变更",
                Some(mode == DeckMode::Changes),
            ),
            ("files-win-move-display", "移至另一屏", None),
            ("files-win-dock-main", "收回主窗", None),
        ];
        let right = u
            .row(6.0)
            .children(items.into_iter().enumerate().map(|(i, (id, l, on))| {
                let b = on.map_or_else(|| ghost_btn(id, l, s, p), |a| pill_btn(id, l, s, a, p));
                b.when(i == 3, |d| d.text_color(rgb(p.text_primary)))
                    .on_click(on_click_win(cx, move |v, w, cx| {
                        v.run_topbar_action(i as u8, w, cx)
                    }))
            }));
        u.between()
            .w_full()
            .h(u.px(38.0))
            .gap(u.px(8.0))
            .pl(px(78.0))
            .pr(u.px(12.0))
            .bg(rgb(p.topbar_bg))
            .border_b_1()
            .border_color(rgb(p.border_subtle))
            .children([left, right])
    }
}

impl Render for FilesWindowView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.refresh_display_snapshot();
        self.capture_geometry_from_window(window, cx, false);
        if let Some(env) = crate::remote_hooks::take_pending_handoff_for_window(self.window_uid) {
            if let Some(restored) =
                crate::document_host::extract_window_handoff(&env, self.window_uid)
            {
                self.deck.update(cx, |deck, _| {
                    deck.apply_workbench_handoff(&restored);
                });
            }
        }
        let (deck_draft, workbench_v2, has_lb, deck_dirty, deck_ime) = {
            let d = self.deck.read(cx);
            let (dd, wb) = d.export_workbench_handoff();
            (
                dd,
                wb,
                d.has_lightbox(),
                d.deck_dirty || d.workbench.is_dirty(),
                !d.ime_marked_text.is_empty(),
            )
        };
        crate::remote_hooks::update_document_window_handoff_mirror(
            self.window_uid,
            deck_draft,
            workbench_v2,
        );
        crate::remote_hooks::report_window_ui_activity(
            self.window_uid,
            has_lb,
            deck_dirty,
            deck_ime,
        );
        let (pal, toast) = {
            let d = self.deck.read(cx);
            (d.effective_palette(), d.active_toast().map(|(m, _)| m))
        };
        let topbar = self.render_topbar(&pal, cx);
        let deck_el = self.deck.clone();
        let lb_el = has_lb.then(|| self.lightbox_overlay.clone());

        div()
            .id("snaildock-persistent-files-window-root")
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .overflow_hidden()
            .bg(rgb(pal.drawer_bg))
            .key_context("SnailDockWorkspace")
            .on_action(cx.listener(|v, _: &CloseTerminal, w, cx| {
                if v.is_dirty(cx) {
                    v.deck.update(cx, |d, cx| {
                        d.pending_unsaved_md_action = Some(Act::CloseWindow);
                        cx.notify();
                    });
                } else {
                    v.flush_persisted_state_with_window(w, cx);
                    v.closing_window = true;
                    w.remove_window();
                }
            }))
            .on_action(cx.listener(|v, _: &MoveWindowToNextDisplay, _, cx| {
                let (Ok(m) | Err(m)) = move_key_window_to_next_display();
                v.deck.update(cx, |d, cx| d.toast_n(m, cx));
            }))
            .on_action(cx.listener(|_, _: &BringAllWindowsToFront, _, _| {
                plat::bring_all_windows_to_front();
            }))
            .on_action(cx.listener(|_, _: &MinimizeWindow, w, _| w.minimize_window()))
            .on_action(cx.listener(|v, _: &ZoomWindow, w, _| {
                v.pending_restore_window_mode = None;
                w.zoom_window();
            }))
            .on_action(cx.listener(|v, _: &ToggleWindowFullscreen, w, _| {
                v.pending_restore_window_mode = None;
                w.toggle_fullscreen();
            }))
            .on_action(cx.listener(|v, _: &ZoomIn, _, cx| {
                v.deck.update(cx, |d, cx| {
                    d.handle_zoom_action(1);
                    cx.notify();
                });
            }))
            .on_action(cx.listener(|v, _: &ZoomOut, _, cx| {
                v.deck.update(cx, |d, cx| {
                    d.handle_zoom_action(-1);
                    cx.notify();
                });
            }))
            .on_action(cx.listener(|v, _: &ZoomReset, _, cx| {
                v.deck.update(cx, |d, cx| {
                    d.handle_zoom_action(0);
                    cx.notify();
                });
            }))
            .child(topbar)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w(px(0.0))
                    .min_h(px(0.0))
                    .overflow_hidden()
                    .child(deck_el),
            )
            .children(lb_el)
            .when_some(toast, |el, msg| {
                el.child(render_toast_pill(msg, pal.modal_bg, 1.0, false, &pal))
            })
    }
}

pub(crate) fn schedule_files_window_restore(
    h: WindowHandle<FilesWindowView>,
    dfs: bool,
    emax: bool,
    cx: &mut App,
) {
    cx.spawn(async move |cx| {
        Timer::after(Duration::from_millis(120)).await;
        if dfs {
            let _ = h.update(cx, |v, w, _| {
                if !is_app_shutting_down()
                    && !v.closing_window
                    && matches!(v.pending_restore_window_mode, Some((true, _, _)))
                    && !w.is_fullscreen()
                    && plat::macos_request_window_enter_fullscreen(v.window_uid, true) == 0
                {
                    plat::macos_prepare_app_for_fullscreen_restore();
                    w.activate_window();
                    w.toggle_fullscreen();
                }
            });
        } else if emax {
            let _ = h.update(cx, |v, w, _| {
                if !is_app_shutting_down()
                    && !v.closing_window
                    && matches!(v.pending_restore_window_mode, Some((false, true, _)))
                    && !w.is_fullscreen()
                    && !w.is_maximized()
                {
                    w.activate_window();
                    w.zoom_window();
                }
            });
        }
    })
    .detach();
}

/// Standalone File / Markdown / Diff Preview popup window (`760×680`).
///
/// Decoupled from `SnailDockWorkspaceView`: owns only `ProjectDeckView` and auto-closes when its
/// `owner_session_id` terminates.
pub struct FilePreviewWindowView {
    pub(crate) window_uid: u64,
    pub(crate) deck: Entity<ProjectDeckView>,
    lightbox_overlay: Entity<DeckLightboxOverlay>,
    owner_session_id: Option<String>,
    last_deck_toast: Option<(String, Instant)>,
    last_deck_has_lb: bool,
}

impl Focusable for FilePreviewWindowView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.deck.read(cx).focus_handle.clone()
    }
}

impl FilePreviewWindowView {
    pub fn new(
        full_path: PathBuf,
        owner_session_id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let uid = resolve_window_uid(window);
        let b = window.bounds();
        let (rw, rh) = (
            f32::from(b.size.width).max(520.0),
            f32::from(b.size.height).max(420.0),
        );
        plat::bind_macos_window_uid_with_size_hint(uid, window.is_window_active(), rw, rh);
        let deck = cx.new(|cx| {
            ProjectDeckView::new(
                uid,
                DeckHost::StandaloneFilePreview,
                Some(full_path),
                (rw, rh),
                cx,
            )
        });
        let lightbox_overlay = cx.new(|_| DeckLightboxOverlay::new(deck.downgrade()));
        cx.observe(&deck, |v, deck, cx| {
            let (toast, has_lb) = {
                let d = deck.read(cx);
                (d.active_toast(), d.has_lightbox())
            };
            if v.last_deck_toast != toast || v.last_deck_has_lb != has_lb {
                v.last_deck_toast = toast;
                v.last_deck_has_lb = has_lb;
                cx.notify();
            }
        })
        .detach();
        let fh = deck.read(cx).focus_handle.clone();
        window.focus(&fh);

        cx.observe_window_activation(window, |v, w, cx| {
            let active = w.is_window_active();
            if active {
                plat::bind_macos_window_uid_to_key_window(v.window_uid);
            }
            v.deck.update(cx, |d, cx| {
                d.set_window_active(active);
                cx.notify();
            });
            cx.notify();
        })
        .detach();

        cx.observe_window_appearance(window, |v, _, cx| {
            v.deck.update(cx, |_, cx| cx.notify());
            cx.notify();
        })
        .detach();

        Self {
            window_uid: uid,
            deck,
            lightbox_overlay,
            owner_session_id,
            last_deck_toast: None,
            last_deck_has_lb: false,
        }
    }
}

impl Drop for FilePreviewWindowView {
    fn drop(&mut self) {
        crate::remote_hooks::remove_window_handoff_mirror(self.window_uid);
    }
}

impl Render for FilePreviewWindowView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(env) = crate::remote_hooks::take_pending_handoff_for_window(self.window_uid) {
            if let Some(restored) =
                crate::document_host::extract_window_handoff(&env, self.window_uid)
            {
                self.deck.update(cx, |deck, _| {
                    deck.apply_workbench_handoff(&restored);
                });
            }
        }
        let (deck_draft, workbench_v2, has_lb, deck_dirty, deck_ime) = {
            let d = self.deck.read(cx);
            let (dd, wb) = d.export_workbench_handoff();
            (
                dd,
                wb,
                d.has_lightbox(),
                d.deck_dirty || d.workbench.is_dirty(),
                !d.ime_marked_text.is_empty(),
            )
        };
        crate::remote_hooks::update_document_window_handoff_mirror(
            self.window_uid,
            deck_draft,
            workbench_v2,
        );
        crate::remote_hooks::report_window_ui_activity(
            self.window_uid,
            has_lb,
            deck_dirty,
            deck_ime,
        );
        let owner_gone = self.owner_session_id.as_ref().is_some_and(|oid| {
            !self
                .deck
                .read(cx)
                .coordinator
                .sessions
                .iter()
                .any(|s| &s.id == oid)
        });
        if owner_gone {
            window.remove_window();
            return div().size_full().into_any_element();
        }
        let (pal, toast) = {
            let d = self.deck.read(cx);
            (d.effective_palette(), d.active_toast().map(|(m, _)| m))
        };
        let deck_el = self.deck.clone();
        let lb_el = has_lb.then(|| self.lightbox_overlay.clone());

        div()
            .id("snaildock-standalone-preview-root")
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .overflow_hidden()
            .bg(rgb(pal.drawer_bg))
            .key_context("SnailDockWorkspace")
            .on_action(cx.listener(|v, _: &CloseTerminal, w, cx| {
                if v.deck.read(cx).deck_dirty {
                    v.deck.update(cx, |d, cx| {
                        d.pending_unsaved_md_action = Some(Act::CloseWindow);
                        cx.notify();
                    });
                } else {
                    w.remove_window();
                }
            }))
            .on_action(cx.listener(|v, _: &ZoomIn, _, cx| {
                v.deck.update(cx, |d, cx| {
                    d.handle_zoom_action(1);
                    cx.notify();
                });
            }))
            .on_action(cx.listener(|v, _: &ZoomOut, _, cx| {
                v.deck.update(cx, |d, cx| {
                    d.handle_zoom_action(-1);
                    cx.notify();
                });
            }))
            .on_action(cx.listener(|v, _: &ZoomReset, _, cx| {
                v.deck.update(cx, |d, cx| {
                    d.handle_zoom_action(0);
                    cx.notify();
                });
            }))
            .child(deck_el)
            .children(lb_el)
            .when_some(toast, |el, msg| {
                el.child(render_toast_pill(msg, pal.modal_bg, 1.0, false, &pal))
            })
            .into_any_element()
    }
}
