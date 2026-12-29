use std::{
    collections::HashMap,
    mem::{replace, take},
    ops::Range,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use gpui::{
    div, point, prelude::*, px, relative, rgb, size, AnyElement, App, Bounds, ClipboardItem,
    Context, Div, EntityInputHandler, FocusHandle, Focusable, FontWeight as FW, Hsla,
    InteractiveElement, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, ParentElement, PathPromptOptions, Pixels, Point, Render, SharedString as SS,
    Stateful, StatefulInteractiveElement, Styled, Timer, UTF16Selection, WeakEntity, Window,
};
use snaildock_adapters::validate_account_alias;
use snaildock_domain::{
    AccountAuthState as Auth, AgentAccount, AgentKind, AppearanceMode as AM, I18n, Language,
    ProxyMode as PM, Settings, StatuslineConfig, ThemeId, APP_VERSION,
};
use snaildock_platform::{
    self as plat, app_data_dir, current_key_window_display_key, reveal_in_finder,
};
use snaildock_runtime::{SnailDockCoordinator, SettingsProbeSnapshot};

use crate::{
    actions::{CloseTerminal, CopyFromTerminal, PasteToTerminal, TerminalSelectAll},
    icons::{render_agent_mark as mark, render_app_icon},
    menus,
    sidebar::shorten_home_path,
    text_input::{
        self as ti, render_single_line_input as r_in, InputSurfaceId, InputSurfaceId as IS,
        SingleLineInputHost, TextInputBuffer, TextInputDragState,
    },
    theme::ThemePalette,
    ui_kit::{on_click, on_click_cx, pick, Ui, UiExt},
    workspace::{
        available_system_monospace_fonts, clear_settings_window_handle, cursor_blink_visible_at,
        open_about_window_with_parent, render_toast_pill, resolve_window_uid,
        request_shell_restart_now, resolve_palette_for_settings, sync_update_policy_to_shell,
        SettingsTab, SettingsTab as ST, SnailDockWorkspaceView,
    },
};

type P = ThemePalette;
type SD = Stateful<Div>;
type El = AnyElement;
type AK = AgentKind;
type SV = SettingsWindowView;
type Cx<'a, 'b> = &'a Context<'b, SV>;
type SvCx<'a, 'b> = &'a mut Context<'b, SV>;
type SldFn = (fn(&mut SV) -> &mut bool, fn(&mut SV, f32));
type UpdFn = fn(&mut SV, SvCx<'_, '_>);
type UpdErr = Option<(String, u32, f32, f32)>;
type UpdShellReady = Option<(String, String)>;
struct UpdViewModel {
    st_txt: String,
    st_col: u32,
    bdg_txt: String,
    bdg_col: u32,
    upd_lbl: String,
    busy: bool,
    can_apply: bool,
    can_retry: bool,
    can_cancel: bool,
    checking: bool,
    hot: bool,
    err: UpdErr,
    shell_ready: UpdShellReady,
    components_line: Option<String>,
}

const MONO: &str = "MesloLGS NF";
const APPEAR_MODES: &[(AM, &str)] = &[
    (AM::Auto, "跟随系统"),
    (AM::Dark, "深色"),
    (AM::Light, "浅色"),
];
const UI_SCALES: &[(f32, &str)] = &[
    (0.9, "settings.uiScaleCompact"),
    (1.0, "settings.uiScaleStandard"),
    (1.1, "settings.uiScaleComfortable"),
    (1.2, "settings.uiScaleLarge"),
];
const PROXY_MODES: &[(PM, &str)] = &[
    (PM::System, "modeSystem"),
    (PM::Custom, "modeCustom"),
    (PM::Off, "modeOff"),
];

macro_rules! ic {
    ($n:literal) => {
        concat!("icons/ui/", $n, ".svg")
    };
    ($u:expr, $n:literal, $z:expr, $c:expr) => {
        $u.icon(concat!("icons/ui/", $n, ".svg"), $z, $c)
    };
}
macro_rules! tg {
    ($m:expr, $id:expr, $t:expr, $d:expr, $($f:ident).+) => {{
        let on = $m.0.coordinator.settings.$($f).+;
        $m.st_tog($id, $t, $d, on, |s| s.$($f).+ = !s.$($f).+)
    }};
}

trait Sx: Styled + Sized {
    fn f1(self) -> Self {
        self.flex_1().min_w(px(0.0))
    }
    fn fs0(self) -> Self {
        self.flex_shrink_0()
    }
    fn wf(self) -> Self {
        self.w_full()
    }
    fn wfs(self) -> Self {
        self.wf().min_w(px(0.0)).fs0()
    }
    fn clip(self) -> Self {
        self.overflow_hidden()
    }
    fn f1c(self) -> Self {
        self.f1().clip()
    }
    fn trc(self) -> Self {
        self.f1().truncate()
    }
    fn nw(self) -> Self {
        self.whitespace_nowrap()
    }
    fn wrap(self) -> Self {
        self.flex_wrap()
    }
    fn frow(self) -> Self {
        self.flex().flex_row()
    }
    fn jb(self) -> Self {
        self.justify_between()
    }
    fn je(self) -> Self {
        self.justify_end()
    }
    fn med(self) -> Self {
        self.font_weight(FW::MEDIUM)
    }
    fn semi(self) -> Self {
        self.font_weight(FW::SEMIBOLD)
    }
    fn bb(self, c: Hsla) -> Self {
        self.border_b_1().border_color(c)
    }
    fn bt(self, c: Hsla) -> Self {
        self.border_t_1().border_color(c)
    }
    fn br(self, c: Hsla) -> Self {
        self.border_r_1().border_color(c)
    }
    fn bd1(self, c: Hsla) -> Self {
        self.border_1().border_color(c)
    }
    fn ptr(self) -> Self {
        self.cursor_pointer()
    }
    fn sa(self, bg: Hsla, bd: Hsla, r: f32, z: f32) -> Self {
        self.surface_a(bg, bd, r * z)
    }
    fn spa(self, xy: (f32, f32), bg: Hsla, bd: Hsla, r: f32, z: f32) -> Self {
        self.pad(xy.0 * z, xy.1 * z).surface_a(bg, bd, r * z)
    }
    fn spr(self, xy: (f32, f32), r: f32, bg: Hsla, z: f32) -> Self {
        self.pad(xy.0 * z, xy.1 * z).rounded(px(r * z)).bg(bg)
    }
}
impl<T: Styled + Sized> Sx for T {}

trait Ae: IntoElement + Sized {
    fn ae(self) -> El {
        self.into_any_element()
    }
}
impl<T: IntoElement + Sized> Ae for T {}

trait Pe: ParentElement + Sized {
    fn c2(self, a: impl IntoElement, b: impl IntoElement) -> Self {
        self.child(a).child(b)
    }
    fn c3(self, a: impl IntoElement, b: impl IntoElement, c: impl IntoElement) -> Self {
        self.child(a).child(b).child(c)
    }
    fn co<E: IntoElement>(self, it: impl IntoIterator<Item = E>) -> Self {
        self.children(it)
    }
}
impl<T: ParentElement + Sized> Pe for T {}

trait Clk: StatefulInteractiveElement + Sized {
    fn oy(self) -> Self {
        self.overflow_y_scroll()
    }
    fn clk(self, cx: Cx<'_, '_>, f: impl Fn(&mut SV) + 'static) -> Self {
        self.on_click(on_click(cx, f))
    }
    fn clk_cx(self, cx: Cx<'_, '_>, f: impl Fn(&mut SV, &mut Context<SV>) + 'static) -> Self {
        self.on_click(on_click_cx(cx, f))
    }
}
impl<T: StatefulInteractiveElement + Sized> Clk for T {}

trait Hv: InteractiveElement + Styled + Sized {
    fn hov_bg(self, bg: Hsla) -> Self {
        self.cursor_pointer().hover(move |x| x.bg(bg))
    }
    fn hov_bd(self, bd: Hsla) -> Self {
        self.cursor_pointer().hover(move |x| x.border_color(bd))
    }
}
impl<T: InteractiveElement + Styled + Sized> Hv for T {}

/// Dedicated GPUI view for Settings Window & Account Configuration.
///
/// Used both as:
/// - the standalone Settings window root (`host: None`, opened as fallback when no workspace exists),
/// - an embedded modal entity inside `SnailDockWorkspaceView` (`host: Some(ws)`).
pub struct SettingsWindowView {
    pub(crate) window_uid: u64,
    host: Option<WeakEntity<SnailDockWorkspaceView>>,
    pub(crate) coordinator: SnailDockCoordinator,
    focus_handle: FocusHandle,
    needs_focus: bool,
    pub(crate) settings_tab: SettingsTab,
    pub(crate) add_account_open: bool,
    add_account_only: bool,
    theme_preview_override: Option<ThemeId>,
    dragging_fontsize_slider: bool,
    available_monospace_fonts: Vec<String>,
    cached_display_key: Option<String>,
    last_display_env_epoch: u64,
    last_occlusion_epoch: u64,
    window_active: bool,
    window_occluded: bool,
    last_window_width: f32,
    last_window_height: f32,
    settings_probe_cache: SettingsProbeSnapshot,
    settings_probe_gen: u64,
    settings_probe_last_project: Option<String>,
    connections_show_backups_for: Option<AgentKind>,
    proxy_test_status: Option<String>,
    proxy_url_buf: TextInputBuffer,
    proxy_bypass_buf: TextInputBuffer,
    editing_account_id: Option<String>,
    account_form_agent: AgentKind,
    account_form_expose: bool,
    account_form_error: Option<String>,
    account_form_focus_field: u8,
    account_label_buf: TextInputBuffer,
    account_dir_buf: TextInputBuffer,
    account_alias_buf: TextInputBuffer,
    active_input_surface: Option<InputSurfaceId>,
    active_input_bounds: Bounds<Pixels>,
    input_bounds_map: HashMap<InputSurfaceId, (Bounds<Pixels>, f32, f32)>,
    dragging_text_input: Option<TextInputDragState>,
    ime_marked_text: String,
    ime_marked_selection_utf16: Option<Range<usize>>,
    cursor_blink_epoch: Instant,
    cursor_blink_on: bool,
    last_seen_update_rev: u64,
}

impl Focusable for SettingsWindowView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Drop for SettingsWindowView {
    fn drop(&mut self) {
        if self.host.is_none() && self.window_uid != 0 {
            plat::release_macos_window_uid_tracking(self.window_uid);
            clear_settings_window_handle(self.window_uid);
        }
        self.coordinator.release_window_slot();
    }
}

impl SingleLineInputHost for SettingsWindowView {
    fn input_focus_handle(&self) -> FocusHandle {
        self.focus_handle.clone()
    }
    fn focus_input_surface(&mut self, surface: InputSurfaceId) {
        self.ime_marked_text.clear();
        self.ime_marked_selection_utf16 = None;
        self.reset_cursor_blink();
        self.active_input_surface = Some(surface);
        match surface {
            IS::AccountLabel => self.account_form_focus_field = 0,
            IS::AccountDir => self.account_form_focus_field = 1,
            IS::AccountAlias => self.account_form_focus_field = 2,
            _ => {}
        }
    }
    fn active_input_bounds_mut(&mut self) -> &mut Bounds<Pixels> {
        &mut self.active_input_bounds
    }
    fn input_bounds_map_mut(&mut self) -> &mut HashMap<InputSurfaceId, (Bounds<Pixels>, f32, f32)> {
        &mut self.input_bounds_map
    }
    fn dragging_text_input(&self) -> Option<TextInputDragState> {
        self.dragging_text_input
    }
    fn set_dragging_text_input(&mut self, drag: Option<TextInputDragState>) {
        self.dragging_text_input = drag;
    }
    fn reset_cursor_blink(&mut self) {
        self.cursor_blink_epoch = Instant::now();
        self.cursor_blink_on = true;
    }
    fn input_buffer_mut(&mut self, surface: InputSurfaceId) -> Option<&mut TextInputBuffer> {
        match surface {
            IS::SettingsProxyUrl => Some(&mut self.proxy_url_buf),
            IS::SettingsProxyBypass => Some(&mut self.proxy_bypass_buf),
            IS::AccountLabel => Some(&mut self.account_label_buf),
            IS::AccountDir => Some(&mut self.account_dir_buf),
            IS::AccountAlias => Some(&mut self.account_alias_buf),
            _ => None,
        }
    }
}

impl SettingsWindowView {
    pub fn new_standalone(
        initial_tab: SettingsTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut c = SnailDockCoordinator::initialize().expect("init settings coordinator");
        c.set_owns_terminal_stage(false);
        let bounds = window.bounds();
        let (rw, rh) = (
            f32::from(bounds.size.width).max(860.0),
            f32::from(bounds.size.height).max(600.0),
        );
        let uid = resolve_window_uid(window);
        plat::bind_macos_window_uid_with_size_hint(uid, window.is_window_active(), rw, rh);
        let mut this = Self::build_inner(uid, None, c, initial_tab, false, (rw, rh), cx);
        window.focus(&this.focus_handle);
        this.needs_focus = false;
        this.window_active = window.is_window_active();
        this.refresh_display_and_occlusion();

        cx.observe_window_activation(window, |v, w, cx| {
            v.window_active = w.is_window_active();
            if v.window_active {
                plat::bind_macos_window_uid_to_key_window(v.window_uid);
                v.last_display_env_epoch = 0;
                v.last_occlusion_epoch = 0;
                v.refresh_settings_probes_async(cx);
            }
            v.refresh_display_and_occlusion();
            v.reset_cursor_blink();
            cx.notify();
        })
        .detach();

        cx.observe_window_appearance(window, |v, _, cx| {
            v.refresh_display_and_occlusion();
            cx.notify();
        })
        .detach();

        this
    }

    pub fn new_modal(
        host: WeakEntity<SnailDockWorkspaceView>,
        initial_tab: SettingsTab,
        add_account_only: bool,
        win_dims: (f32, f32),
        cx: &mut Context<Self>,
    ) -> Self {
        let mut c = SnailDockCoordinator::initialize().expect("init settings modal coordinator");
        c.set_owns_terminal_stage(false);
        Self::build_inner(
            0,
            Some(host),
            c,
            initial_tab,
            add_account_only,
            win_dims,
            cx,
        )
    }

    fn build_inner(
        uid: u64,
        host: Option<WeakEntity<SnailDockWorkspaceView>>,
        mut c: SnailDockCoordinator,
        initial_tab: SettingsTab,
        add_account_only: bool,
        win_dims: (f32, f32),
        cx: &mut Context<Self>,
    ) -> Self {
        let fh = cx.focus_handle();
        let wake_rx = c.take_ui_wake_receiver();
        let px_u = c.settings.proxy.custom_url.clone();
        let px_b = c.settings.proxy.bypass.clone();
        let need_agents = c.agent_statuses.is_empty();
        let last_rev = crate::remote_hooks::remote_update_snapshot_seq();
        let disp_key = if uid != 0 {
            plat::cached_window_display_snapshot(uid).display_key
        } else {
            current_key_window_display_key()
        };

        let mut this = Self {
            window_uid: uid,
            host,
            coordinator: c,
            focus_handle: fh,
            needs_focus: true,
            settings_tab: initial_tab,
            add_account_open: add_account_only,
            add_account_only,
            theme_preview_override: None,
            dragging_fontsize_slider: false,
            available_monospace_fonts: Vec::new(),
            cached_display_key: disp_key,
            last_display_env_epoch: plat::macos_display_env_epoch(),
            last_occlusion_epoch: plat::macos_occlusion_epoch(),
            window_active: true,
            window_occluded: false,
            last_window_width: win_dims.0.max(860.0),
            last_window_height: win_dims.1.max(600.0),
            settings_probe_cache: SettingsProbeSnapshot::default(),
            settings_probe_gen: 0,
            settings_probe_last_project: None,
            connections_show_backups_for: None,
            proxy_test_status: None,
            proxy_url_buf: TextInputBuffer::new_single_line(px_u),
            proxy_bypass_buf: TextInputBuffer::new_single_line(px_b),
            editing_account_id: None,
            account_form_agent: AK::Codex,
            account_form_expose: true,
            account_form_error: None,
            account_form_focus_field: 0,
            account_label_buf: TextInputBuffer::new_single_line("账号 2"),
            account_dir_buf: TextInputBuffer::new_single_line("~/.codex-2"),
            account_alias_buf: TextInputBuffer::new_single_line("codex2"),
            active_input_surface: add_account_only.then_some(IS::AccountLabel),
            active_input_bounds: Bounds::default(),
            input_bounds_map: HashMap::new(),
            dragging_text_input: None,
            ime_marked_text: String::new(),
            ime_marked_selection_utf16: None,
            cursor_blink_epoch: Instant::now(),
            cursor_blink_on: true,
            last_seen_update_rev: last_rev,
        };

        this.refresh_settings_probes_async(cx);
        if need_agents {
            this.recheck_agents_async(cx);
        }

        if let Some(rx) = wake_rx {
            cx.spawn(async move |wk, cx| {
                while rx.recv().await.is_ok() {
                    while rx.try_recv().is_ok() {}
                    if wk
                        .update(cx, |v, cx| {
                            if v.coordinator.pull_from_hub_if_newer() {
                                v.refresh_settings_probes_async(cx);
                                cx.notify();
                            }
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            })
            .detach();
        }

        cx.spawn(async move |wk, cx| {
            let mut n = 0u64;
            loop {
                Timer::after(Duration::from_millis(180)).await;
                n = n.wrapping_add(1);
                if wk.update(cx, |v, cx| v.maint_tick(n, cx)).is_err() {
                    break;
                }
            }
        })
        .detach();

        this
    }

    pub(crate) fn reconfigure_for_open(
        &mut self,
        tab: SettingsTab,
        add_account_only: bool,
        cx: &mut Context<Self>,
    ) {
        self.coordinator.pull_from_hub_if_newer();
        let (u, b) = (
            self.coordinator.settings.proxy.custom_url.clone(),
            self.coordinator.settings.proxy.bypass.clone(),
        );
        self.proxy_url_buf.set_text(u);
        self.proxy_bypass_buf.set_text(b);
        self.settings_tab = tab;
        self.add_account_open = add_account_only;
        self.add_account_only = add_account_only;
        self.editing_account_id = None;
        self.account_form_error = None;
        self.set_theme_preview(None, cx);
        self.needs_focus = true;
        if add_account_only {
            self.focus_input_surface(IS::AccountLabel);
        } else {
            self.active_input_surface = None;
        }
        self.refresh_settings_probes_async(cx);
        if self.coordinator.agent_statuses.is_empty() {
            self.recheck_agents_async(cx);
        }
        cx.notify();
    }

    fn is_standalone(&self) -> bool {
        self.host.is_none()
    }

    fn cfg(&self) -> &Settings {
        &self.coordinator.settings
    }

    fn cfg_mut(&mut self) -> &mut Settings {
        &mut self.coordinator.settings
    }

    fn tr(&self, k: &'static str) -> &'static str {
        I18n::global().get(self.cfg().language, k)
    }

    fn active_display_key(&self) -> Option<String> {
        self.cached_display_key
            .clone()
            .or_else(current_key_window_display_key)
    }

    fn effective_palette(&self) -> ThemePalette {
        resolve_palette_for_settings(
            self.cfg(),
            self.theme_preview_override,
            self.cached_display_key.as_deref(),
        )
    }

    fn effective_input_surface(&self) -> InputSurfaceId {
        if self.add_account_open {
            return [IS::AccountLabel, IS::AccountDir, IS::AccountAlias]
                [(self.account_form_focus_field as usize).min(2)];
        }
        if self.settings_tab == ST::General && self.cfg().proxy.mode == PM::Custom {
            return pick(
                self.active_input_surface == Some(IS::SettingsProxyBypass),
                IS::SettingsProxyBypass,
                IS::SettingsProxyUrl,
            );
        }
        IS::Terminal
    }

    fn refresh_display_and_occlusion(&mut self) {
        let de = plat::macos_display_env_epoch();
        if self.last_display_env_epoch != de {
            self.last_display_env_epoch = de;
            self.cached_display_key = if self.window_uid != 0 {
                plat::cached_window_display_snapshot(self.window_uid).display_key
            } else {
                current_key_window_display_key()
            };
        }
        if self.window_uid != 0 {
            let oe = plat::macos_occlusion_epoch();
            if self.last_occlusion_epoch != oe {
                self.last_occlusion_epoch = oe;
                self.window_occluded = plat::is_macos_window_occluded(self.window_uid);
            }
        }
    }

    fn maint_tick(&mut self, n: u64, cx: &mut Context<Self>) {
        self.refresh_display_and_occlusion();
        if self.window_occluded {
            return;
        }
        let mut chg = self.coordinator.pull_from_hub_if_newer()
            | self.coordinator.expire_toast_if_needed();
        let rev = crate::remote_hooks::remote_update_snapshot_seq();
        if self.last_seen_update_rev != rev {
            self.last_seen_update_rev = rev;
            chg = true;
        }
        if n.is_multiple_of(6)
            && self.coordinator.active_project_path() != self.settings_probe_last_project
        {
            self.refresh_settings_probes_async(cx);
        }
        let next_b =
            !self.window_active || cursor_blink_visible_at(self.cursor_blink_epoch.elapsed());
        let blink_chg = replace(&mut self.cursor_blink_on, next_b) != next_b;
        let has_cur = self.window_active && self.effective_input_surface() != IS::Terminal;
        if chg || (blink_chg && has_cur) {
            cx.notify();
        }
    }

    fn show_toast(&mut self, msg: impl Into<String>, cx: &mut Context<Self>) {
        let msg = msg.into();
        if let Some(host) = self.host.clone() {
            let _ = host.update(cx, |ws, cx| {
                ws.coordinator.show_toast(msg);
                cx.notify();
            });
        } else {
            self.coordinator.show_toast(msg);
            cx.notify();
        }
    }

    fn save_and_sync(&mut self, sync_menus: bool, cx: &mut Context<Self>) {
        self.coordinator.save_settings();
        sync_update_policy_to_shell(self.cfg());
        if let Some(host) = self.host.clone() {
            let _ = host.update(cx, |ws, cx| {
                ws.coordinator.pull_from_hub_if_newer();
                if sync_menus {
                    ws.sync_native_menus(cx);
                }
                cx.notify();
            });
        } else if sync_menus {
            menus::install_native_menus_with_statuses(
                cx,
                self.cfg(),
                &self.coordinator.agent_statuses,
            );
        }
    }

    fn set_theme_preview(&mut self, preview: Option<ThemeId>, cx: &mut Context<Self>) {
        if self.theme_preview_override != preview {
            self.theme_preview_override = preview;
            if let Some(host) = self.host.clone() {
                let _ = host.update(cx, |ws, cx| {
                    ws.theme_preview_override = preview;
                    cx.notify();
                });
            }
            cx.notify();
        }
    }

    fn close_settings(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.set_theme_preview(None, cx);
        if let Some(host) = self.host.clone() {
            let _ = host.update(cx, |ws, cx| {
                ws.close_settings_modal(Some(w), cx);
            });
        } else {
            w.remove_window();
        }
    }

    fn go_workspace(&mut self, w: Option<&mut Window>, cx: &mut Context<Self>) {
        self.set_theme_preview(None, cx);
        if let Some(host) = self.host.clone() {
            let _ = host.update(cx, |ws, cx| {
                ws.coordinator.pull_from_hub_if_newer();
                ws.close_settings_modal(w, cx);
                ws.route = crate::workspace::MainRoute::Workspace;
                cx.notify();
            });
        } else {
            self.add_account_open = false;
            self.editing_account_id = None;
            cx.notify();
        }
    }

    fn spawn_bg<T: Send + 'static>(
        cx: &mut Context<Self>,
        work: impl FnOnce() -> T + Send + 'static,
        done: impl FnOnce(&mut Self, T, &mut Context<Self>) + 'static,
    ) {
        let bg = cx.background_executor().spawn(async move { work() });
        cx.spawn(async move |wk, cx| {
            let r = bg.await;
            let _ = wk.update(cx, |v, cx| {
                done(v, r, cx);
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn refresh_settings_probes_async(&mut self, cx: &mut Context<Self>) {
        self.settings_probe_gen = self.settings_probe_gen.wrapping_add(1);
        let gen = self.settings_probe_gen;
        let acc = self.cfg().agent_accounts.clone();
        let proj = self.coordinator.active_project_path();
        self.settings_probe_last_project = proj.clone();
        Self::spawn_bg(
            cx,
            move || SnailDockCoordinator::probe_settings_snapshot_bg(acc, proj),
            move |v, snap, _| {
                if v.settings_probe_gen == gen {
                    v.settings_probe_cache = snap;
                }
            },
        );
    }

    fn recheck_agents_async(&mut self, cx: &mut Context<Self>) {
        Self::spawn_bg(
            cx,
            SnailDockCoordinator::probe_agents_and_proxy_bg,
            |v, (st, px_), cx| {
                v.coordinator.apply_rechecked_agents(st, px_);
                v.refresh_settings_probes_async(cx);
                v.save_and_sync(true, cx);
                v.show_toast("✓ 已重新检测五家 Agent CLI 状态", cx);
            },
        );
    }

    fn refresh_system_proxy_async(&mut self, cx: &mut Context<Self>) {
        Self::spawn_bg(cx, plat::detect_system_proxy, |v, p, _| {
            v.coordinator.detected_system_proxy = p;
        });
    }

    fn test_proxy_reachability_async(&mut self, cx: &mut Context<Self>) {
        let tgt = match self.cfg().proxy.mode {
            PM::Custom => Some(self.cfg().proxy.custom_url.clone()),
            PM::System => self.coordinator.detected_system_proxy.clone(),
            PM::Off => None,
        };
        let Some(u) = tgt else {
            self.proxy_test_status = Some(self.tr("settings.proxy.testNoProxy").into());
            cx.notify();
            return;
        };
        self.proxy_test_status = Some("⏳ 正在检测代理连通性…".into());
        cx.notify();
        Self::spawn_bg(
            cx,
            move || plat::test_proxy_reachability(&u),
            |v, r, _| {
                v.proxy_test_status = Some(match r {
                    Ok(ms) => format!("✓ 连通正常 · {ms} ms"),
                    Err(e) => format!("✕ {e}"),
                });
            },
        );
    }

    fn prompt_folder_async<F>(&self, prompt_msg: &str, cx: &mut Context<Self>, on_picked: F)
    where
        F: FnOnce(&mut Self, PathBuf, &mut Context<Self>) + 'static,
    {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(SS::from(prompt_msg.to_string())),
        });
        cx.spawn(async move |wk, cx| {
            if let Ok(Ok(Some(ps))) = rx.await {
                if let Some(dir) = ps.into_iter().next() {
                    let _ = wk.update(cx, |v, cx| {
                        on_picked(v, dir, cx);
                        cx.notify();
                    });
                }
            }
        })
        .detach();
    }

    fn apply_theme(&mut self, theme: ThemeId, cx: &mut Context<Self>) {
        self.set_theme_preview(None, cx);
        let cfg = self.cfg_mut();
        cfg.theme = theme;
        if theme.is_light() {
            cfg.light_theme = theme;
            if cfg.appearance_mode == AM::Dark {
                cfg.appearance_mode = AM::Light;
            }
        } else {
            cfg.dark_theme = theme;
            if cfg.appearance_mode == AM::Light {
                cfg.appearance_mode = AM::Dark;
            }
        }
        self.save_and_sync(true, cx);
    }

    fn apply_appearance_mode(&mut self, mode: AM, cx: &mut Context<Self>) {
        self.set_theme_preview(None, cx);
        let dk = self.active_display_key();
        let cfg = self.cfg_mut();
        cfg.appearance_mode = mode;
        cfg.theme = cfg.effective_theme(plat::is_macos_dark_mode(), dk.as_deref());
        self.save_and_sync(true, cx);
    }

    fn set_current_display_ui_scale(&mut self, scale: f32, cx: &mut Context<Self>) {
        if let Some(k) = self.active_display_key() {
            let s = scale.clamp(0.75, 1.5);
            self.cfg_mut().ui_scale_by_display.insert(k, s);
            self.cfg_mut().ui_scale = s;
            self.save_and_sync(true, cx);
        }
    }

    fn reset_current_display_ui_scale(&mut self, cx: &mut Context<Self>) {
        if let Some(k) = self.active_display_key() {
            self.cfg_mut().ui_scale_by_display.remove(&k);
            self.save_and_sync(true, cx);
        }
    }

    fn set_scheduled_update_check_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if let Some(host) = self.host.clone() {
            let _ = host.update(cx, |ws, cx| {
                ws.set_scheduled_update_check_enabled(enabled, cx)
            });
            self.coordinator.pull_from_hub_if_newer();
        } else {
            self.cfg_mut().auto_check_updates = enabled;
            if !enabled {
                self.cfg_mut().auto_install_updates = false;
                self.cfg_mut().allow_background_shell_restart = false;
            }
            self.save_and_sync(false, cx);
        }
        cx.notify();
    }

    fn set_auto_install_updates_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if let Some(host) = self.host.clone() {
            let _ = host.update(cx, |ws, cx| {
                ws.set_auto_install_updates_enabled(enabled, cx)
            });
            self.coordinator.pull_from_hub_if_newer();
        } else {
            self.cfg_mut().auto_install_updates = enabled;
            if enabled {
                self.cfg_mut().auto_check_updates = true;
            } else {
                self.cfg_mut().allow_background_shell_restart = false;
            }
            self.save_and_sync(false, cx);
        }
        cx.notify();
    }

    fn set_allow_background_shell_restart_enabled(
        &mut self,
        enabled: bool,
        cx: &mut Context<Self>,
    ) {
        if let Some(host) = self.host.clone() {
            let _ = host.update(cx, |ws, cx| {
                ws.set_allow_background_shell_restart_enabled(enabled, cx)
            });
            self.coordinator.pull_from_hub_if_newer();
        } else {
            self.cfg_mut().allow_background_shell_restart = enabled;
            if enabled {
                self.cfg_mut().auto_check_updates = true;
                self.cfg_mut().auto_install_updates = true;
            }
            self.save_and_sync(false, cx);
        }
        cx.notify();
    }

    fn on_input_surface_mutated(&mut self, s: InputSurfaceId, cx: &mut Context<Self>) {
        match s {
            IS::SettingsProxyUrl | IS::SettingsProxyBypass => {
                let u = s == IS::SettingsProxyUrl;
                let v = pick(
                    u,
                    self.proxy_url_buf.as_str(),
                    self.proxy_bypass_buf.as_str(),
                )
                .trim()
                .to_string();
                if u {
                    self.cfg_mut().proxy.custom_url = v;
                } else {
                    self.cfg_mut().proxy.bypass = v;
                }
                self.save_and_sync(false, cx);
            }
            IS::AccountLabel | IS::AccountDir | IS::AccountAlias => {
                self.account_form_error = None;
            }
            _ => {}
        }
    }

    fn commit_text_input(&mut self, text: &str, cx: &mut Context<Self>) {
        let surf = self.effective_input_surface();
        if surf == IS::Terminal {
            return;
        }
        if let Some(b) = self.input_buffer_mut(surf) {
            if b.insert_str(text) {
                self.on_input_surface_mutated(surf, cx);
                cx.notify();
            }
        }
    }

    fn copy_active_input(&mut self, cx: &mut Context<Self>) {
        let surf = self.effective_input_surface();
        if surf == IS::Terminal {
            return;
        }
        if let Some(sel) = self.input_buffer_mut(surf).and_then(|b| b.selected_text()) {
            cx.write_to_clipboard(ClipboardItem::new_string(sel));
        }
    }

    fn paste_active_input(&mut self, cx: &mut Context<Self>) {
        let surf = self.effective_input_surface();
        if surf == IS::Terminal {
            return;
        }
        if let Some(txt) = cx
            .read_from_clipboard()
            .and_then(|i| i.text())
            .filter(|t| !t.is_empty())
        {
            self.commit_text_input(&txt, cx);
        }
    }

    fn select_all_active_input(&mut self, cx: &mut Context<Self>) {
        let surf = self.effective_input_surface();
        if surf == IS::Terminal {
            return;
        }
        if let Some(b) = self.input_buffer_mut(surf) {
            b.select_all();
            cx.notify();
        }
    }

    fn handle_mouse_move(&mut self, ev: &MouseMoveEvent, w: &mut Window, cx: &mut Context<Self>) {
        if self.dragging_text_input.is_some() {
            if ev.dragging() {
                self.extend_text_input_drag_selection(ev.position.x, w);
                cx.notify();
            } else {
                self.dragging_text_input = None;
            }
        }
    }

    fn handle_key_down(&mut self, ev: &KeyDownEvent, w: &mut Window, cx: &mut Context<Self>) {
        self.reset_cursor_blink();
        let key = ev.keystroke.key.as_str();
        let surf = self.effective_input_surface();

        if key == "escape" {
            if self.add_account_open {
                self.editing_account_id = None;
                self.account_form_error = None;
                if self.add_account_only {
                    self.close_settings(w, cx);
                } else {
                    self.add_account_open = false;
                    self.active_input_surface = None;
                    cx.notify();
                }
            } else {
                self.close_settings(w, cx);
            }
            cx.stop_propagation();
            return;
        }
        if key == "tab" {
            if self.add_account_open {
                self.account_form_focus_field = (self.account_form_focus_field + 1) % 3;
                cx.stop_propagation();
                cx.notify();
                return;
            }
            if self.settings_tab == ST::General && self.cfg().proxy.mode == PM::Custom {
                let next = pick(
                    surf == IS::SettingsProxyBypass,
                    IS::SettingsProxyUrl,
                    IS::SettingsProxyBypass,
                );
                self.focus_input_surface(next);
                cx.stop_propagation();
                cx.notify();
                return;
            }
        }
        if key == "enter" && self.add_account_open {
            save_account_form(self, Some(w), cx);
            cx.stop_propagation();
            cx.notify();
            return;
        }
        if surf != IS::Terminal {
            if let Some((true, mutated)) = self
                .input_buffer_mut(surf)
                .map(|b| b.handle_key_down(ev, cx))
            {
                self.sync_surface_single_line_scroll(surf, w);
                if mutated {
                    self.on_input_surface_mutated(surf, cx);
                }
                cx.stop_propagation();
                cx.notify();
            }
        }
    }
}

impl EntityInputHandler for SettingsWindowView {
    fn text_for_range(
        &mut self,
        r: Range<usize>,
        adj: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        ti::ime_text_for_range(&self.ime_marked_text, r, adj)
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        ti::ime_selected_text_range(
            &self.ime_marked_text,
            self.ime_marked_selection_utf16.as_ref(),
        )
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        ti::ime_marked_text_range(&self.ime_marked_text)
    }

    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        if !self.ime_marked_text.is_empty() || self.ime_marked_selection_utf16.is_some() {
            self.ime_marked_text.clear();
            self.ime_marked_selection_utf16 = None;
            self.reset_cursor_blink();
            cx.notify();
        }
    }

    fn replace_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        txt: &str,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ime_marked_text.clear();
        self.ime_marked_selection_utf16 = None;
        self.reset_cursor_blink();
        self.commit_text_input(txt, cx);
        let surf = self.effective_input_surface();
        if surf != IS::Terminal {
            self.sync_surface_single_line_scroll(surf, w);
        }
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        txt: &str,
        sel: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ime_marked_text = txt.to_string();
        let len = self.ime_marked_text.encode_utf16().count();
        self.ime_marked_selection_utf16 = sel.map(|r| ti::clamp_utf16_range(r, len));
        self.reset_cursor_blink();
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        eb: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let surf = self.effective_input_surface();
        let (ox, oy, ew) = (
            f32::from(eb.origin.x),
            f32::from(eb.origin.y),
            f32::from(eb.size.width),
        );
        let cur = self.input_buffer_mut(surf).map_or(0, |b| b.cursor);
        let dx = (10.0 + cur as f32 * 7.8).min((ew - 16.0).max(10.0));
        Some(Bounds::new(
            point(px(ox + dx), px(oy + 4.0)),
            size(px(8.0), px(22.0)),
        ))
    }

    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        Some(0)
    }
}

impl Render for SettingsWindowView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.host.is_none()
            && self.window_uid != 0
            && crate::remote_hooks::is_remote_worker_mode()
        {
            let _ = crate::remote_hooks::take_pending_handoff_for_window(self.window_uid);
        }
        if take(&mut self.needs_focus) {
            window.focus(&self.focus_handle);
        }
        self.refresh_display_and_occlusion();
        let b = window.bounds();
        let (bw, bh) = (f32::from(b.size.width), f32::from(b.size.height));
        if bw > 100.0 {
            self.last_window_width = bw;
        }
        if bh > 100.0 {
            self.last_window_height = bh;
        }
        if self.available_monospace_fonts.is_empty() {
            self.available_monospace_fonts = available_system_monospace_fonts(window);
        }

        let pal = self.effective_palette();
        let u = Ui::new(self.cfg().ui_scale.max(0.75), &pal);
        let up = cx.listener(|t, _: &MouseUpEvent, _, cx| {
            let mut chg = t.dragging_text_input.take().is_some();
            if take(&mut t.dragging_fontsize_slider) {
                t.save_and_sync(false, cx);
                chg = true;
            }
            if chg {
                cx.notify();
            }
        });
        let on_mv = cx.listener(Self::handle_mouse_move);
        let on_kd = cx.listener(|t, ev: &KeyDownEvent, w, cx| t.handle_key_down(ev, w, cx));
        let on_cls = cx.listener(|t, _: &CloseTerminal, w, cx| t.close_settings(w, cx));
        let on_cp = cx.listener(|t, _: &CopyFromTerminal, _, cx| t.copy_active_input(cx));
        let on_ps = cx.listener(|t, _: &PasteToTerminal, _, cx| t.paste_active_input(cx));
        let on_sa = cx.listener(|t, _: &TerminalSelectAll, _, cx| t.select_all_active_input(cx));

        if self.is_standalone() {
            let toast = self
                .coordinator
                .active_toast()
                .map(|(m, _)| m.to_string());
            let card = render_settings_window_card(self, &pal, cx);
            let add_ov = self.add_account_open.then(|| {
                let ac = render_add_account_card(self, u, cx);
                let body = div()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(ac);
                let dn = cx.listener(|t, _, _, cx| {
                    t.editing_account_id = None;
                    t.add_account_open = false;
                    t.active_input_surface = None;
                    cx.notify();
                });
                div()
                    .id("settings-add-account-backdrop")
                    .absolute()
                    .inset_0()
                    .occlude()
                    .bg(u.a(pal.scrim, 0.56))
                    .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
                    .on_mouse_down(MouseButton::Left, dn)
                    .centered()
                    .child(body)
            });
            return div()
                .id("snaildock-standalone-settings-root")
                .relative()
                .flex()
                .flex_col()
                .size_full()
                .overflow_hidden()
                .bg(rgb(pal.modal_bg))
                .text_color(rgb(pal.text_primary))
                .track_focus(&self.focus_handle)
                .key_context("SnailDockWorkspace")
                .on_key_down(on_kd)
                .on_action(on_cls)
                .on_action(on_cp)
                .on_action(on_ps)
                .on_action(on_sa)
                .on_mouse_move(on_mv)
                .on_mouse_up(MouseButton::Left, up)
                .child(card)
                .children(add_ov)
                .when_some(toast, |el, msg| {
                    el.child(render_toast_pill(msg, pal.card_bg, 1.0, false, &pal))
                })
                .into_any_element();
        }

        let card: El = if self.add_account_open {
            render_add_account_card(self, u, cx).ae()
        } else {
            render_settings_window_card(self, &pal, cx).ae()
        };

        div()
            .id("snaildock-settings-modal-host")
            .track_focus(&self.focus_handle)
            .key_context("SnailDockWorkspace")
            .on_key_down(on_kd)
            .on_action(on_cls)
            .on_action(on_cp)
            .on_action(on_ps)
            .on_action(on_sa)
            .on_mouse_move(on_mv)
            .on_mouse_up(MouseButton::Left, up)
            .child(card)
            .into_any_element()
    }
}

fn h(c: u32) -> Hsla {
    rgb(c).into()
}
fn sid(s: String) -> SS {
    SS::from(s)
}
fn tr_s(v: &SV, k: &'static str) -> &'static str {
    v.tr(k)
}
fn toast_k(v: &mut SV, k: &'static str, cx: SvCx<'_, '_>) {
    v.show_toast(tr_s(v, k), cx);
}
fn toast_k1(v: &mut SV, k: &'static str, a: &str, cx: SvCx<'_, '_>) {
    let m = I18n::global().format(v.coordinator.settings.language, k, &[a]);
    v.show_toast(m, cx);
}
fn flip_zsh(s: &mut Settings, name: &str) {
    s.shell.builtin_plugins_enabled = true;
    if let Some(pos) = s.disabled_zsh_plugins.iter().position(|x| x == name) {
        s.disabled_zsh_plugins.remove(pos);
    } else {
        s.disabled_zsh_plugins.push(name.into());
    }
}
fn auth_badge(st: Auth, p: &P) -> (&'static str, u32) {
    match st {
        Auth::Authorized => ("已授权", p.ready),
        Auth::NeedsLogin => ("待登录", p.warning),
        Auth::Initialized => ("已初始化", p.text_muted),
    }
}
fn open_privacy_prefs(v: &mut SV, cx: SvCx<'_, '_>) {
    plat::open_macos_privacy_settings();
    toast_k(v, "permissions.openedFallback", cx);
}
fn set_proxy_mode(v: &mut SV, mode: PM, cx: SvCx<'_, '_>) {
    let pr = &mut v.coordinator.settings.proxy;
    pr.mode = mode;
    if mode == PM::Custom {
        let (u, b) = (pr.custom_url.clone(), pr.bypass.clone());
        v.proxy_url_buf.set_text(u);
        v.proxy_bypass_buf.set_text(b);
        v.focus_input_surface(IS::SettingsProxyUrl);
    }
    v.save_and_sync(false, cx);
}
fn pin_disp_scale(v: &mut SV, cx: SvCx<'_, '_>) {
    let s = v.cfg().ui_scale;
    v.set_current_display_ui_scale(s, cx);
    v.show_toast("✓ 已为当前屏幕保存独立缩放", cx);
}
fn rst_disp_scale(v: &mut SV, cx: SvCx<'_, '_>) {
    v.reset_current_display_ui_scale(cx);
    v.show_toast("已恢复跟随全局缩放", cx);
}
fn login_acct(v: &mut SV, id: &str, w: &mut Window, cx: SvCx<'_, '_>) {
    let _ = v.coordinator.launch_account_login_session(id);
    v.go_workspace(Some(w), cx);
}
fn run_acct(v: &mut SV, ak: AK, id: &str, w: &mut Window, cx: SvCx<'_, '_>) {
    if let Some(p) = v.coordinator.active_project_path() {
        let _ = v.coordinator.spawn_session(&p, ak, Some(id.into()));
        v.go_workspace(Some(w), cx);
    }
}
fn rm_acct(v: &mut SV, id: &str, cx: SvCx<'_, '_>) {
    v.coordinator.remove_agent_account(id);
    toast_k(v, "toast.account.removed", cx);
    v.refresh_settings_probes_async(cx);
    v.save_and_sync(true, cx);
}
fn sel_acct_ag(v: &mut SV, k: AK) {
    v.account_form_agent = k;
    let n = v
        .coordinator
        .settings
        .agent_accounts
        .iter()
        .filter(|a| a.agent_kind == k)
        .count()
        + 2;
    v.account_label_buf.set_text(format!("账号 {n}"));
    v.account_dir_buf.set_text(format!("~/.{}-{n}", k.id()));
    v.account_alias_buf.set_text(format!("{}{n}", k.id()));
    v.account_form_error = None;
}
fn open_add_acct(v: &mut SV) {
    v.editing_account_id = None;
    v.account_form_error = None;
    v.add_account_open = true;
    v.add_account_only = false;
    v.focus_input_surface(IS::AccountLabel);
}
fn open_edit_acct(v: &mut SV, a: &AgentAccount) {
    v.editing_account_id = Some(a.id.clone());
    v.account_form_error = None;
    v.account_form_agent = a.agent_kind;
    v.account_form_expose = a.expose_externally;
    v.account_label_buf.set_text(a.label.clone());
    v.account_dir_buf.set_text(a.config_dir.clone());
    v.account_alias_buf
        .set_text(a.command_alias.clone().unwrap_or_default());
    v.add_account_open = true;
    v.add_account_only = false;
    v.focus_input_surface(IS::AccountLabel);
}
fn cancel_acct(v: &mut SV, w: &mut Window, cx: SvCx<'_, '_>) {
    v.editing_account_id = None;
    v.account_form_error = None;
    if v.add_account_only {
        v.close_settings(w, cx);
    } else {
        v.add_account_open = false;
        v.active_input_surface = None;
        cx.notify();
    }
}
fn recheck_perms(v: &mut SV, cx: SvCx<'_, '_>) {
    v.refresh_settings_probes_async(cx);
    toast_k(v, "permissions.rechecked", cx);
}
fn restore_appearance(v: &mut SV, cx: SvCx<'_, '_>) {
    v.set_theme_preview(None, cx);
    let st = v.cfg_mut();
    st.theme = ThemeId::TokyoNight;
    st.font_family = MONO.into();
    st.font_size = 14.0;
    st.ui_scale = 1.0;
    st.statusline = StatuslineConfig::default();
    v.save_and_sync(true, cx);
    v.show_toast("✓ 已恢复默认主题与字体", cx);
}
fn toggle_l3_hook(v: &mut SV, k: AK, hooked: bool, cx: SvCx<'_, '_>) {
    if hooked {
        if v.coordinator.disconnect_l3_hook(k).is_ok() {
            v.show_toast(
                format!("已断开 {} L3 Hook 并恢复备份配置", k.short_name()),
                cx,
            );
        }
    } else if v.coordinator.connect_l3_hook(k).is_ok() {
        toast_k1(v, "toast.agents.hookConnected", k.short_name(), cx);
    }
    v.refresh_settings_probes_async(cx);
    v.save_and_sync(true, cx);
}
fn reveal_cfg(v: &mut SV, path: &Path, k: AK, cx: SvCx<'_, '_>) {
    reveal_in_finder(path);
    toast_k1(v, "toast.agents.revealedConfig", k.short_name(), cx);
}
fn reveal_data_dir(v: &mut SV, sub: Option<&str>, toast: &'static str, cx: SvCx<'_, '_>) {
    let d = sub.map_or_else(app_data_dir, |s| app_data_dir().join(s));
    if sub.is_some() {
        let _ = std::fs::create_dir_all(&d);
    }
    reveal_in_finder(&d);
    toast_k(v, toast, cx);
}
fn pick_acct_dir(v: &mut SV, cx: SvCx<'_, '_>) {
    let pr = tr_s(v, "workspace.account.chooseDirPrompt").to_string();
    v.prompt_folder_async(&pr, cx, |v, f, _| {
        v.account_dir_buf.set_text(f.to_string_lossy().to_string())
    });
}
fn import_disc_acct(v: &mut SV, dk: AK, dl: &str, dd: &str, da: &str, cx: SvCx<'_, '_>) {
    let _ = v
        .coordinator
        .add_agent_account(dk, dl.into(), dd.into(), Some(da.into()), true);
    let msg = I18n::global().format(
        v.coordinator.settings.language,
        "toast.account.imported",
        &[dk.short_name(), dl],
    );
    v.show_toast(msg, cx);
    v.refresh_settings_probes_async(cx);
    v.save_and_sync(true, cx);
}
fn save_account_form(v: &mut SV, w: Option<&mut Window>, cx: SvCx<'_, '_>) {
    let (al, eid) = (
        v.account_alias_buf.as_str().trim().to_string(),
        v.editing_account_id.clone(),
    );
    if v.account_form_expose || !al.is_empty() {
        if let Err(ek) =
            validate_account_alias(&al, &v.coordinator.settings.agent_accounts, eid.as_deref())
        {
            v.account_form_error = Some(ek.into());
            return;
        }
    }
    let (a_opt, exp) = ((!al.is_empty()).then_some(al), v.account_form_expose);
    let (l, d, ag) = (
        v.account_label_buf.as_str().trim().to_string(),
        v.account_dir_buf.as_str().trim().to_string(),
        v.account_form_agent,
    );
    if let Some(id) = eid {
        if v.coordinator
            .update_agent_account(&id, l, d, a_opt, exp)
            .is_ok()
        {
            v.editing_account_id = None;
            v.add_account_open = false;
            v.refresh_settings_probes_async(cx);
            v.save_and_sync(true, cx);
        }
    } else if v
        .coordinator
        .add_agent_account(ag, l, d, a_opt, exp)
        .is_ok()
    {
        let newest = v
            .coordinator
            .settings
            .agent_accounts
            .last()
            .map(|a| a.id.clone());
        if let Some(proj) = v.coordinator.active_project_path() {
            let _ = v.coordinator.spawn_session(&proj, ag, newest);
        }
        v.refresh_settings_probes_async(cx);
        v.save_and_sync(true, cx);
        v.go_workspace(w, cx);
    }
}
fn set_fs(v: &mut SV, r: f32) {
    v.coordinator.settings.font_size = ((10.0 + r * 18.0) * 2.0).round() * 0.5;
}
fn live_ag(v: &SV, k: AK) -> usize {
    v.coordinator
        .sessions
        .iter()
        .filter(|x| x.effective_agent_kind() == k)
        .count()
}
fn toggle_bak(v: &mut SV, k: AK) {
    v.connections_show_backups_for = (v.connections_show_backups_for != Some(k)).then_some(k);
}
fn set_def_acct(v: &mut SV, ak: AK, is_def: bool, id: &str, cx: SvCx<'_, '_>) {
    v.coordinator
        .set_default_agent_account(ak, (!is_def).then(|| id.to_string()));
    v.save_and_sync(false, cx);
}
fn sld_ratio(x: Pixels, w: &Window, off: f32, span: f32, s: f32) -> f32 {
    ((f32::from(x) - (f32::from(w.bounds().size.width) * 0.5 - off * s)) / (span * s))
        .clamp(0.0, 1.0)
}
fn mono_fonts(v: &SV) -> Vec<String> {
    let av = &v.available_monospace_fonts;
    if av.is_empty() {
        [MONO, "JetBrains Mono", "Menlo", "Monaco"]
            .map(String::from)
            .into()
    } else {
        av.iter().take(14).cloned().collect()
    }
}
fn perm_flags(v: &SV) -> [bool; 5] {
    let p = v.settings_probe_cache.permissions.as_ref();
    [
        p.is_some_and(|x| x.notifications_available),
        p.is_some_and(|x| x.full_disk_access),
        p.is_some_and(|x| x.accessibility_trusted),
        p.is_some_and(|x| x.screen_recording_granted),
        v.settings_probe_cache.crash_log_exists,
    ]
}
fn bak_text(baks: &[PathBuf]) -> String {
    if baks.is_empty() {
        "当前暂无 .bak 历史备份文件".into()
    } else {
        format!("自动备份 ({} 个)：{}", baks.len(), baks[0].display())
    }
}
fn bump_fs(s: &mut Settings, d: f32) {
    s.font_size = (s.font_size + d).clamp(10.0, 28.0);
}
fn tab_key(t: ST) -> &'static str {
    match t {
        ST::Appearance => "appearance",
        ST::General => "general",
        ST::Agents => "agents",
    }
}
fn agent_counts(v: &SV) -> (usize, usize) {
    let s = &v.coordinator.agent_statuses;
    (
        s.iter().filter(|x| x.installed).count(),
        s.iter().filter(|x| x.installed && x.hook_connected).count(),
    )
}
fn upd_chk(v: &mut SV, cx: SvCx<'_, '_>) {
    if !crate::remote_hooks::send_remote_update_action(snaildock_domain::WorkerUpdateAction::Check)
    {
        v.show_toast("更新由 SnailDock 外壳统一管理，请运行 `snaildock update check`", cx);
    }
}
fn upd_apply(v: &mut SV, cx: SvCx<'_, '_>) {
    if !crate::remote_hooks::send_remote_update_action(snaildock_domain::WorkerUpdateAction::Apply)
    {
        v.show_toast("更新由 SnailDock 外壳统一管理，请运行 `snaildock update apply`", cx);
    }
}
fn upd_retry(v: &mut SV, cx: SvCx<'_, '_>) {
    let tx_id = crate::remote_hooks::latest_remote_update_snapshot().tx_id;
    if !crate::remote_hooks::send_remote_update_action(snaildock_domain::WorkerUpdateAction::Retry {
        tx_id,
    }) {
        v.show_toast("重试更新请求未发送（未连接 SnailDock 外壳）", cx);
    }
}
fn upd_cancel(v: &mut SV, cx: SvCx<'_, '_>) {
    let tx_id = crate::remote_hooks::latest_remote_update_snapshot().tx_id;
    if !crate::remote_hooks::send_remote_update_action(
        snaildock_domain::WorkerUpdateAction::Cancel { tx_id },
    ) {
        v.show_toast("取消更新请求未发送（未连接 SnailDock 外壳）", cx);
    }
}
fn upd_info(v: &SV, p: &P) -> UpdViewModel {
    use snaildock_domain::UpdatePhase as UP;
    let upd = crate::remote_hooks::latest_remote_update_snapshot();
    let en = v.coordinator.settings.language == Language::En;
    let bi = |zh: &'static str, en_s: &'static str| pick(en, en_s, zh);
    let busy = upd.phase.is_busy();
    let checking = upd.phase == UP::Checking;
    let actionable_rel = crate::remote_hooks::actionable_update_release(&upd);
    let target_rel = actionable_rel
        .or(upd.staged_release.as_ref())
        .or(upd.available_release.as_ref())
        .or(upd.desired_release.as_ref());
    let has_nu = actionable_rel.is_some();
    let vsuf = target_rel.map_or_else(String::new, |r| {
        if r.build > 0 {
            format!(" v{} ({})", r.version, r.build)
        } else {
            format!(" v{}", r.version)
        }
    });
    let dl_prog = if upd.phase == UP::Downloading && (upd.downloaded_bytes > 0 || upd.expected_bytes > 0) {
        let mb = |b: u64| b as f64 / (1024.0 * 1024.0);
        if upd.expected_bytes > 0 {
            let pct = ((upd.downloaded_bytes.min(upd.expected_bytes) as f64
                / upd.expected_bytes as f64)
                * 100.0)
                .round() as u8;
            Some((
                format!(
                    " ({pct}% · {:.1}/{:.1} MB)",
                    mb(upd.downloaded_bytes),
                    mb(upd.expected_bytes)
                ),
                Some(pct),
            ))
        } else {
            Some((format!(" ({:.1} MB)", mb(upd.downloaded_bytes)), None))
        }
    } else {
        None
    };

    let (st_txt, st_col) = match upd.phase {
        UP::Checking => (bi("正在检测新版本…", "Checking for updates…").into(), p.text_secondary),
        UP::Downloading => {
            let extra = dl_prog.as_ref().map_or("", |(s, _)| s.as_str());
            (
                format!("{}{vsuf}{extra}…", bi("下载中", "Downloading")),
                p.accent,
            )
        }
        UP::Verifying | UP::Staging => (
            format!("{}{vsuf}…", bi("校验并暂存中", "Verifying & staging")),
            p.accent,
        ),
        UP::Ready => (
            format!("{}{vsuf}", bi("已校验就绪", "Verified & ready")),
            p.ready,
        ),
        UP::WaitingSafe => (
            match upd.deferred_reason.as_deref() {
                Some(r) => format!("{}：{r}", bi("下载完成，等待安全时机", "Waiting for safe window")),
                None => bi("下载完成，等待安全时机", "Waiting for safe window").into(),
            },
            p.warning,
        ),
        UP::Preparing | UP::Activating | UP::Observing => (
            format!("{}{vsuf}…", bi("正在切换并验证健康", "Activating & verifying")),
            p.accent,
        ),
        UP::Installing => (
            format!("{}{vsuf}…", bi("正在安全同步磁盘应用包", "Syncing app bundle on disk")),
            p.accent,
        ),
        UP::PartialCompatible => {
            let roles = upd
                .deferred_components
                .iter()
                .map(|d| format!("{} ({})", d.role, d.reason))
                .collect::<Vec<_>>()
                .join("; ");
            let mut flags = Vec::new();
            if upd.bundle_sync_pending {
                flags.push(bi("磁盘待同步", "disk sync pending"));
            }
            if upd.shell_restart_required {
                flags.push(bi("外壳待重启", "Shell restart pending"));
            }
            let extra = if flags.is_empty() {
                String::new()
            } else {
                format!(" [{}]", flags.join(" · "))
            };
            (
                if roles.is_empty() {
                    format!("{}{extra}", bi("部分组件已兼容更新", "Partially updated (compatible)"))
                } else {
                    format!("{}：{roles}{extra}", bi("部分组件已兼容更新", "Partially updated"))
                },
                p.warning,
            )
        }
        UP::RuntimeCommitted if upd.bundle_sync_pending => {
            let suffix = if upd.shell_restart_required {
                bi("（且外壳待重启）", " (Shell restart also pending)")
            } else {
                ""
            };
            (
                format!(
                    "{}{suffix}",
                    bi(
                        "界面与服务已更新，磁盘应用包待同步",
                        "Runtime updated; disk bundle sync pending",
                    )
                ),
                p.warning,
            )
        }
        UP::RuntimeCommitted | UP::FullyApplied => (
            bi("全部组件已更新", "All components updated").into(),
            p.ready,
        ),
        UP::AwaitingShellRestart => (
            bi("已安装，外壳待重启（终端不断流）", "Installed; Shell restart pending").into(),
            p.accent,
        ),
        UP::Recovering => (bi("正在自动恢复状态…", "Recovering update state…").into(), p.warning),
        UP::RecoveryRequired => (bi("需要恢复", "Recovery required").into(), p.danger),
        UP::Idle if upd.result == "rolled_back" => (
            bi("切换未完成，原界面正常", "Rolled back; UI remains healthy").into(),
            p.warning,
        ),
        UP::Idle if upd.available_release.is_some() => (
            format!(
                "{}{vsuf}",
                bi("可更新", "Update available")
            ),
            p.ready,
        ),
        UP::Idle if upd.error.is_some() => (bi("检测或更新未完成", "Update failed").into(), p.warning),
        UP::Idle if upd.seq > 0 => (bi("已是最新版本", "Up to date").into(), p.text_muted),
        UP::Idle => (
            bi(
                "热更新期间终端与 AI 会话不断流",
                "Hot updates keep terminals alive",
            )
            .into(),
            p.text_muted,
        ),
    };

    let can_retry = !busy
        && (upd.bundle_sync_pending
            || upd.partial_compatible
            || upd.phase == UP::PartialCompatible
            || upd.phase == UP::WaitingSafe
            || upd.phase == UP::RecoveryRequired
            || upd.error.is_some());
    let can_apply = !busy && (has_nu || can_retry);
    let hot = busy
        || has_nu
        || upd.shell_restart_required
        || upd.bundle_sync_pending
        || upd.partial_compatible
        || upd.phase == UP::PartialCompatible
        || upd.phase == UP::WaitingSafe
        || upd.phase == UP::RecoveryRequired;

    let (bdg_txt, bdg_col, upd_lbl) = match upd.phase {
        UP::Downloading => match dl_prog.as_ref().and_then(|(_, pct)| *pct) {
            Some(pct) => {
                let lbl = format!("{} {pct}%", bi("下载中", "Downloading"));
                (lbl.clone(), p.accent, lbl)
            }
            None => {
                let lbl: String = bi("下载中…", "Downloading…").into();
                (lbl.clone(), p.accent, lbl)
            }
        },
        UP::Verifying | UP::Staging => {
            let lbl: String = bi("校验中…", "Verifying…").into();
            (lbl.clone(), p.accent, lbl)
        }
        UP::Preparing | UP::Activating | UP::Observing | UP::Installing | UP::Recovering => {
            let lbl: String = bi("切换中…", "Activating…").into();
            (lbl.clone(), p.accent, lbl)
        }
        UP::AwaitingShellRestart => (
            bi("待重启外壳", "Restart Shell").into(),
            p.accent,
            bi("应用更新", "Apply").into(),
        ),
        UP::RecoveryRequired => (
            bi("需要恢复", "Recovery").into(),
            p.danger,
            bi("重试", "Retry").into(),
        ),
        UP::PartialCompatible => (
            bi("部分热更新", "Partial").into(),
            p.warning,
            bi("继续剩余步骤", "Apply Remaining").into(),
        ),
        UP::WaitingSafe => (
            bi("等待安全时机", "Waiting").into(),
            p.warning,
            bi("重试切换", "Retry").into(),
        ),
        UP::RuntimeCommitted if upd.bundle_sync_pending => (
            bi("磁盘待同步", "Sync Pending").into(),
            p.warning,
            bi("重试同步", "Retry Sync").into(),
        ),
        _ if has_nu => {
            let cur_shell = upd.runtime_components.iter().find(|c| c.role == "shell");
            let cur_ver = cur_shell.map(|c| c.version.as_str()).unwrap_or(APP_VERSION);
            let cur_build = cur_shell
                .map(|c| c.build)
                .unwrap_or_else(snaildock_domain::compiled_build_number);
            let (bdg, ver_lbl) = actionable_rel.map_or_else(
                || (format!("v{APP_VERSION}"), format!("v{APP_VERSION}")),
                |r| crate::remote_hooks::format_update_version_transition(cur_ver, cur_build, r),
            );
            (
                bdg,
                p.ready,
                format!(
                    "{}{}{}",
                    pick(en, "Update to ", "更新 ("),
                    ver_lbl,
                    pick(en, "", ")")
                ),
            )
        }
        _ if can_retry => (
            format!("v{APP_VERSION}"),
            p.warning,
            bi("重试", "Retry").into(),
        ),
        _ => (
            format!("v{APP_VERSION}"),
            p.text_secondary,
            bi("更新", "Update").into(),
        ),
    };

    let err = upd.error.as_ref().map(|e| {
        let col = pick(upd.phase == UP::RecoveryRequired, p.danger, p.warning);
        let (ba, bda) = pick(upd.phase == UP::RecoveryRequired, (0.14_f32, 0.45_f32), (0.12, 0.32));
        (format!("[{}] {}", e.code, e.display_message), col, ba, bda)
    });

    let shell_ready = upd.shell_restart_required.then(|| {
        let cur_shell = upd
            .runtime_components
            .iter()
            .find(|c| c.role == "shell")
            .map(|c| c.version.clone())
            .unwrap_or_else(|| APP_VERSION.to_string());
        let new_ver = upd
            .installed_release
            .as_ref()
            .or(upd.desired_release.as_ref())
            .map(|r| r.version.clone())
            .unwrap_or_else(|| APP_VERSION.to_string());
        (cur_shell, new_ver)
    });

    let components_line = (!upd.runtime_components.is_empty()).then(|| {
        upd.runtime_components
            .iter()
            .map(|c| {
                let name = match c.role.as_str() {
                    "shell" => "Shell",
                    "ui_worker" => "UI",
                    "muxd" => "muxd",
                    "cored" => "cored",
                    "hook" => "hook",
                    other => other,
                };
                if c.build > 0 {
                    format!("{name} v{} ({})", c.version, c.build)
                } else {
                    format!("{name} v{}", c.version)
                }
            })
            .collect::<Vec<_>>()
            .join(" · ")
    });

    UpdViewModel {
        st_txt,
        st_col,
        bdg_txt,
        bdg_col,
        upd_lbl,
        busy,
        can_apply,
        can_retry,
        can_cancel: upd.can_cancel,
        checking,
        hot,
        err,
        shell_ready,
        components_line,
    }
}

fn theme_thumb(u: Ui<'_>, sw: &P) -> Div {
    let b = |w, ht, c, al| div().wh(w * u.s, ht * u.s).rounded_full().bg(u.a(c, al));
    let sb = u
        .col(3.5)
        .w(u.px(26.0))
        .h_full()
        .bg(rgb(sw.sidebar_bg))
        .br(u.a(sw.border_subtle, 0.7))
        .p(u.px(4.5))
        .c3(
            b(13.0, 2.5, sw.accent, 1.0),
            b(16.0, 2.0, sw.text_muted, 0.7),
            b(11.0, 2.0, sw.text_muted, 0.5),
        );
    let r1 = u.row(4.0).c3(
        b(14.0, 2.5, sw.ready, 1.0),
        b(20.0, 2.5, sw.accent, 1.0),
        b(16.0, 2.5, sw.text_secondary, 0.7),
    );
    let r2 = u
        .row(4.0)
        .co([sw.warning, sw.purple, sw.cyan].map(|c| u.dot(4.5, c)))
        .child(b(18.0, 2.0, sw.text_muted, 0.65));
    let term = u
        .col(0.0)
        .flex_1()
        .h_full()
        .bg(rgb(sw.term_bg))
        .p(u.px(6.5))
        .jb()
        .c2(r1, r2);
    div()
        .wf()
        .h(u.px(48.0))
        .sa(h(sw.window_bg), u.a(sw.border_subtle, 0.9), 6.5, u.s)
        .frow()
        .clip()
        .c2(sb, term)
}

fn inp(v: &SV, u: Ui<'_>, cx: SvCx<'_, '_>, id: &'static str) -> El {
    let (sf, buf, pk, sz) = match id {
        "settings-proxy-url-input" => (
            IS::SettingsProxyUrl,
            &v.proxy_url_buf,
            "settings.proxy.urlPlaceholder",
            12.0,
        ),
        "settings-proxy-bypass-input" => (
            IS::SettingsProxyBypass,
            &v.proxy_bypass_buf,
            "settings.proxy.bypassPlaceholder",
            11.5,
        ),
        "af-field-label" => (
            IS::AccountLabel,
            &v.account_label_buf,
            "workspace.account.labelPlaceholder",
            12.5,
        ),
        "af-field-dir" => (
            IS::AccountDir,
            &v.account_dir_buf,
            "workspace.account.dirPlaceholder",
            12.5,
        ),
        _ => (
            IS::AccountAlias,
            &v.account_alias_buf,
            "workspace.account.aliasPlaceholder",
            12.5,
        ),
    };
    let (ph, act, blk, ime, fs, p) = (
        tr_s(v, pk),
        v.effective_input_surface() == sf,
        v.cursor_blink_on,
        &v.ime_marked_text,
        sz * u.s,
        u.pal,
    );
    r_in(id, sf, buf, ph, act, blk, ime, fs, p, cx).ae()
}

#[derive(Clone, Copy)]
struct M<'a, 'b>(&'a SV, Ui<'a>, &'a P, f32, Language, Cx<'a, 'b>);
impl<'a, 'b> M<'a, 'b> {
    fn new(v: &'a SV, u: Ui<'a>, cx: Cx<'a, 'b>) -> Self {
        Self(v, u, u.pal, u.s, v.coordinator.settings.language, cx)
    }
    fn t(self, k: &str) -> &str {
        I18n::global().get(self.4, k)
    }
    fn cols(self) -> (u32, u32, u32, u32) {
        let p = self.2;
        (p.text_primary, p.text_secondary, p.text_muted, p.accent)
    }
    fn tp(self, pfx: &str, k: &str) -> String {
        I18n::global().get(self.4, &format!("{pfx}.{k}")).into()
    }
    fn bi(self, zh: &'static str, en: &'static str) -> &'static str {
        pick(self.4 == Language::En, en, zh)
    }
    fn bd(self, a: f32) -> Hsla {
        self.1.a(self.2.border_subtle, a)
    }
    fn top(self, a: f32) -> Hsla {
        self.1.a(self.2.topbar_bg, a)
    }
    fn cbg(self) -> Hsla {
        h(self.2.card_bg)
    }
    fn btw(self, a: impl IntoElement, b: impl IntoElement) -> Div {
        self.1.between().wf().c2(a, b)
    }
    fn btwg(self, g: f32, a: impl IntoElement, b: impl IntoElement) -> Div {
        self.btw(a, b).gap(self.1.px(g))
    }
    fn r2(self, g: f32, a: impl IntoElement, b: impl IntoElement) -> Div {
        self.1.row(g).c2(a, b)
    }
    fn c2(self, g: f32, a: impl IntoElement, b: impl IntoElement) -> Div {
        self.1.col(g).c2(a, b)
    }
    fn ba(self, id: impl Into<SS>, l: impl Into<SS>, col: u32, a: f32) -> SD {
        self.1.btn(id, l, col, self.1.a(col, a))
    }
    fn tb(self, id: impl Into<SS>, l: impl Into<SS>, col: u32) -> SD {
        self.1.btn(id, l, col, self.top(0.8))
    }
    fn sb(self, id: impl Into<SS>, l: impl Into<SS>) -> SD {
        self.1.btn(id, l, self.2.text_secondary, self.cbg())
    }
    fn cta(self, id: impl Into<SS>, l: impl Into<SS>, col: u32) -> SD {
        self.1.cta(id, l, col, self.2.on_solid(col))
    }
    fn modal(self, w: f32, p: f32, g: f32, bd: Hsla, r: f32) -> Div {
        let u = self.1;
        u.col(g)
            .w(u.px(w))
            .p(u.px(p))
            .sa(h(self.2.modal_bg), bd, r, self.3)
    }
    fn st_clk(self, d: SD, f: impl Fn(&mut Settings) + 'static) -> SD {
        d.clk_cx(self.5, move |v, cx| {
            f(v.cfg_mut());
            v.save_and_sync(false, cx);
        })
    }
    fn sync_clk(self, d: SD, f: impl Fn(&mut Settings) + 'static) -> SD {
        d.clk_cx(self.5, move |v, cx| {
            f(v.cfg_mut());
            v.save_and_sync(true, cx);
        })
    }
    fn st_tog(self, id: &'static str, t: &str, d: &str, on: bool, f: fn(&mut Settings)) -> Div {
        let cb = on_click_cx(self.5, move |v, cx| {
            f(v.cfg_mut());
            v.save_and_sync(false, cx);
        });
        self.1.toggle(id, t.to_string(), d.to_string(), on, cb)
    }
    fn ag_tiles(self, pfx: &'static str, ags: &[AK], sel: AK, on: fn(&mut SV, AK)) -> Vec<SD> {
        let (u, p, s) = (self.1, self.2, self.3);
        ags.iter()
            .copied()
            .map(|k| {
                let act = k == sel;
                let bg = pick(act, u.a(p.row_active_bg, 0.9), self.cbg());
                let bd = pick(act, h(p.accent), self.bd(0.65));
                let id = sid(format!("{pfx}-ag-{}", k.id()));
                let d = u.col(3.5).id(id).flex_1().spa((6.0, 7.5), bg, bd, 8.0, s);
                let nm = u
                    .c(
                        k.compact_name(),
                        10.5,
                        pick(act, p.text_primary, p.text_secondary),
                    )
                    .nw();
                d.items_center()
                    .ptr()
                    .clk(self.5, move |v| on(v, k))
                    .c2(mark(k, 16.0 * s, p), nm)
            })
            .collect()
    }
    fn slider(self, id: &'static str, r: f32, g: (u32, f32, f32), f: SldFn) -> SD {
        let (u, s, (col, off, span), (flag, apply)) = (self.1, self.3, g, f);
        let trk = div()
            .wf()
            .h(u.px(6.0))
            .rounded_full()
            .bg(self.top(0.9))
            .child(div().w(relative(r)).h_full().rounded_full().bg(rgb(col)));
        let dn = self.5.listener(move |v, ev: &MouseDownEvent, w, cx| {
            *flag(v) = true;
            apply(v, sld_ratio(ev.position.x, w, off, span, s));
            v.save_and_sync(false, cx);
            cx.notify();
        });
        let mv = self.5.listener(move |v, ev: &MouseMoveEvent, w, cx| {
            if *flag(v) && ev.dragging() {
                apply(v, sld_ratio(ev.position.x, w, off, span, s));
                v.save_and_sync(false, cx);
                cx.notify();
            }
        });
        div()
            .id(id)
            .flex_1()
            .h(u.px(18.0))
            .flex()
            .items_center()
            .ptr()
            .on_mouse_down(MouseButton::Left, dn)
            .on_mouse_move(mv)
            .child(trk)
    }
}

fn render_settings_window_card(
    view: &SV,
    pal: &ThemePalette,
    cx: SvCx<'_, '_>,
) -> impl IntoElement {
    let (coord, tab) = (&view.coordinator, view.settings_tab);
    let standalone = view.is_standalone();
    let u = Ui::new(coord.settings.ui_scale.max(0.75), pal);
    let body: El = match tab {
        ST::Appearance => render_settings_appearance(M::new(view, u, cx)).ae(),
        ST::General => render_settings_general(view, u, cx).ae(),
        ST::Agents => render_settings_agents(M::new(view, u, cx)).ae(),
    };
    let m = M::new(view, u, cx);
    let (M(_, _, _, s, _, cx), (fg, sec, mu, ac)) = (m, m.cols());
    let mw = (880.0 * s).min(view.last_window_width.max(1100.0) - 44.0);
    let mh = (636.0 * s).min(view.last_window_height.max(600.0) - 44.0);
    let (inst, hooked) = agent_counts(view);
    let (hbg, ratio) = (u.a(pal.row_hover_bg, 0.6), Some(format!("{hooked}/{inst}")));
    let tabs = [
        (ST::Appearance, "appearance", ic!("sparkles"), None),
        (ST::General, "general", ic!("sliders"), None),
        (ST::Agents, "agents", ic!("layers"), ratio),
    ];
    let tb_k = tab_key(tab);
    let nav_items = tabs.into_iter().map(|(t, k, icon, bdg)| {
        let act = tab == t;
        let bg = pick(act, u.a(pal.row_active_bg, 0.72), u.a(0, 0.0));
        let bd = pick(act, u.a(pal.border_active, 0.55), u.a(0, 0.0));
        let (fw, lc) = (pick(act, FW::SEMIBOLD, FW::NORMAL), pick(act, fg, sec));
        let lbl = u.c(m.tp("settings.tab", k), 13.0, lc).font_weight(fw);
        let ico = u.icon(icon, 14.0, pick(act, ac, sec));
        let id = sid(format!("st-nav-settings.tab.{k}"));
        let d = u.between().id(id).wf().hov_bg(hbg);
        let d = d.spa((11.0, 8.5), bg, bd, 9.0, s);
        let d = d.clk_cx(cx, move |v, cx| {
            v.set_theme_preview(None, cx);
            v.settings_tab = t;
        });
        let b_el = bdg.map(|b| u.mono(b, 11.0, mu));
        d.child(m.r2(9.0, ico, lbl)).co(b_el)
    });
    let ab_ck = cx.listener(|_, _, w, cx| open_about_window_with_parent(cx, Some(w.bounds())));
    let ver = u.mono(format!("v{APP_VERSION}"), 11.0, ac);
    let b_txt = m.c2(1.5, u.b("SnailDock", 13.0), ver);
    let b_bg = u.a(pal.card_bg, 0.72);
    let brand = u.row(10.0).id("st-brand-about-card").wf();
    let brand = brand.p(u.px(10.0)).sa(b_bg, m.bd(0.85), 11.0, s);
    let brand = brand.hov_bd(u.a(ac, 0.55)).on_click(ab_ck);
    let brand = brand.c2(render_app_icon((32.0 * s).round()), b_txt);
    let nav_t = m.t("menu.settings").trim_end_matches('…');
    let nav_t = nav_t.trim_end_matches("...").to_string();
    let nav_hd = u.m(nav_t, 11.5).px(u.px(10.0)).pb(u.px(8.0)).med();
    let top_l = u.col(4.0).child(nav_hd).co(nav_items);
    let pt = u.px(pick(standalone, 36.0, 16.0));
    let rail = u.col(0.0).fs0().w(u.px(192.0)).h_full();
    let rail = rail.px(u.px(12.0)).pb(u.px(12.0)).pt(pt);
    let rail = rail.bg(rgb(pal.sidebar_bg)).br(m.bd(0.65)).jb();
    let rail = rail.c2(top_l, brand);
    let (ba, r_bg) = (pal.border_active, u.a(pal.card_bg, 0.85));
    let rst = u.btn("appearance-restore-default-hdr", "恢复默认外观", sec, r_bg);
    let rst = rst.bd1(m.bd(0.85)).clk_cx(cx, restore_appearance);
    let rst = rst.hover(move |st| st.text_color(rgb(fg)).border_color(rgb(ba)));
    let cls_f = cx.listener(|v, _, w, cx| v.close_settings(w, cx));
    let cls_h = u.a(pal.row_hover_bg, 0.7);
    let cls = u.center().id("settings-close").wh(28.0 * s, 28.0 * s);
    let cls = cls.rounded(u.px(7.0)).ptr().txt(14.0 * s, mu);
    let cls = cls.on_click(cls_f).child("✕");
    let cls = cls.hover(move |st| st.bg(cls_h).text_color(rgb(fg)));
    let ht = m.tp("settings.tab", tb_k);
    let hs = m.tp("settings.tab", &format!("{tb_k}Subtitle"));
    let hdr_l = m.c2(3.0, u.b(ht, 18.5), u.m(hs, 12.0)).f1();
    let rst_o = (tab == ST::Appearance).then_some(rst);
    let hdr_r = u.row(12.0).fs0().co(rst_o).child(cls);
    let hdr = u.between().fs0().wf().px(u.px(26.0)).pt(u.px(20.0));
    let hdr = hdr.pb(u.px(14.0)).gap(u.px(12.0)).bb(m.bd(0.6));
    let scr = u.col(0.0).id("settings-body-scroll").wf().fill();
    let scr = scr.pad(25.0 * s, 20.0 * s).oy();
    let scr = scr.overflow_x_hidden().child(body);
    let d = div().id("settings-window-card").when(standalone, |d| {
        d.size_full().on_click(move |ev, w, _| {
            crate::statusline::handle_titlebar_double_click(ev, 74.0, Some(36.0 * s), w);
        })
    });
    let d = d.when(!standalone, |d| {
        let d = d.w(px(mw)).h(px(mh)).rounded(u.px(14.0));
        d.bd1(m.bd(0.92))
    });
    let right = u.col(0.0).fill().h_full().clip();
    let right = right.c2(hdr.c2(hdr_l, hdr_r), scr);
    d.bg(rgb(pal.modal_bg)).frow().clip().c2(rail, right)
}

fn render_settings_appearance(m: M<'_, '_>) -> Div {
    let (M(v, u, _, s, _, cx), (fg, sec, _, ac)) = (m, m.cols());
    let (st, at) = (&v.coordinator.settings, |k: &str| {
        m.tp("settings.appearance", k)
    });
    let cur_th = st.theme;
    let (fs, ui_sc) = (st.font_size, st.ui_scale);
    let font_fam = st.font_family.clone();
    let dk_opt = v.active_display_key();
    let dk_s = dk_opt.as_deref();
    let has_d = dk_s.is_some_and(|k| st.ui_scale_by_display.contains_key(k));
    let mode_pills = APPEAR_MODES.iter().copied().map(|(am, l)| {
        let p = u.pill(format!("appear-mode-{am:?}"), l, st.appearance_mode == am);
        p.clk_cx(cx, move |v, cx| v.apply_appearance_mode(am, cx))
    });
    let dk = dk_s.unwrap_or("主屏");
    let ds = pick(has_d, "已独立覆盖", "跟随全局");
    let pin_b = m.ba("disp-scale-pin-btn", "锁定到当前屏", ac, 0.2);
    let pin_b = pin_b.clk_cx(cx, pin_disp_scale);
    let rst_b = m.tb("disp-scale-reset-btn", "恢复跟随全局", sec);
    let rst_b = rst_b.clk_cx(cx, rst_disp_scale);
    let d_btns = u.row(6.0).child(pin_b).co(has_d.then_some(rst_b));
    let d_lbl = u.sec(format!("当前屏幕独立缩放（{dk}）：{ds}"), 11.5);
    let disp_row = m.btw(d_lbl, d_btns).pt(u.px(4.0)).bt(m.bd(0.5));
    let t0_t = "自动提升终端文字对比度（WCAG 4.2:1 校正）";
    let t0_d = "防止浅色纸面主题下硬编码亮色文字发白，或深色主题下暗色文字不可见";
    let t1_t = "强制终端颜色收敛至主题 ANSI 色板";
    let t1_d = "将 CLI 硬编码 256/TrueColor 前景映射至当前主题的校准 16 色板";
    let (id0, id1) = ("toggle-term-contrast", "toggle-term-force-ansi");
    let t0 = tg!(m, id0, t0_t, t0_d, improve_terminal_contrast);
    let t1 = tg!(m, id1, t1_t, t1_d, force_terminal_theme_palette);
    let c0_h = m.btw(u.b("明暗外观与终端可读性", 14.0), u.row(6.0).co(mode_pills));
    let card0 = u.card(15.0, 11.0).co([c0_h, t0, t1, disp_row]);
    let theme_cards = ThemeId::ALL.into_iter().map(|th| {
        let (act, sw) = (th == cur_th, ThemePalette::for_theme(th));
        let thumb = theme_thumb(u, &sw);
        let nm = u.c(th.display_name(), 11.5, sw.text_primary);
        let nm = nm.font_weight(pick(act, FW::BOLD, FW::MEDIUM)).truncate();
        let hov = cx.listener(move |v, h: &bool, _, cx| v.set_theme_preview(h.then_some(th), cx));
        let chk = act.then(|| ic!(u, "check", 12.0, ac));
        let foot = u.between().wf().px(u.px(2.0)).child(nm).co(chk);
        let id = sid(format!("th-card-{}", th.id()));
        let bd = pick(act, h(ac), m.bd(0.75));
        let d = u.col(7.0).id(id).w(u.px(138.0)).p(u.px(8.0));
        let d = d.sa(u.a(sw.card_bg, 0.92), bd, 10.0, s).ptr();
        let d = d
            .on_hover(hov)
            .clk_cx(cx, move |v, cx| v.apply_theme(th, cx));
        d.c2(thumb, foot)
    });
    let c1_h = m.btw(u.b(at("darkThemes"), 14.0), u.m(at("themeHint"), 11.5));
    let c1_g = u.row(9.5).id("theme-cards-grid").wf().wrap();
    let card1 = u.card(16.0, 12.0).c2(c1_h, c1_g.co(theme_cards));
    let fs_fn: SldFn = (|v| &mut v.dragging_fontsize_slider, set_fs);
    let (fs_r, fs_g) = (((fs - 10.0) / 18.0).clamp(0.0, 1.0), (ac, 40.0, 200.0));
    let fs_tr = m.slider("fontsize-slider-track", fs_r, fs_g, fs_fn);
    let p_bg_fn = |act: bool| pick(act, u.a(ac, 0.24), m.top(0.65));
    let fs_ps = [12.0_f32, 14.0, 16.0, 24.0].into_iter().map(|vf| {
        let (i, bg) = (vf as i32, p_bg_fn((fs - vf).abs() < 0.2));
        let b = u.btn(format!("fs-p-{i}"), format!("{i}pt"), sec, bg);
        m.st_clk(b, move |s| s.font_size = vf)
    });
    let f_dec = m.st_clk(m.tb("font-dec", "−", fg), |s| bump_fs(s, -0.5));
    let f_inc = m.st_clk(m.tb("font-inc", "+", fg), |s| bump_fs(s, 0.5));
    let fs_lbl = u.sec(format!("终端字号: {fs:.1} pt"), 12.0).w(u.px(136.0));
    let fs_row = u.between().wf().gap(u.px(10.0)).c3(fs_lbl, f_dec, fs_tr);
    let fs_row = fs_row.c2(f_inc, u.row(4.0).co(fs_ps));
    let sc_pills = UI_SCALES.iter().copied().map(|(sc, k)| {
        let pl = u.pill(format!("sc-{k}"), m.t(k), (ui_sc - sc).abs() < 0.04);
        m.sync_clk(pl, move |s| s.ui_scale = sc)
    });
    let sc_lbl = u.sec(format!("界面缩放比例: {:.0}%", ui_sc * 100.0), 12.0);
    let sc_top = m.btw(sc_lbl, u.row(5.0).co(sc_pills));
    let sc_h = u.m(m.t("settings.uiScaleHint"), 11.0);
    let sc_row = m.c2(4.0, sc_top, sc_h).wf().pt(u.px(4.0));
    let font_pills = mono_fonts(v).into_iter().map(|ff| {
        let (act, ff2) = (font_fam.eq_ignore_ascii_case(&ff), ff.clone());
        let pl = u.pill(format!("ff-{ff}"), ff.clone(), act);
        let pl = m.st_clk(pl, move |s| s.font_family = ff2.clone());
        pl.font_family(sid(ff))
    });
    let f_t = u.b(m.t("settings.appearance.fontAndScale"), 14.0);
    let f_s = u.m(
        I18n::format_template(m.t("settings.defaultFont"), &[&font_fam]),
        11.0,
    );
    let f_r = u.row(6.0).wrap().co(font_pills);
    let f_sec = m.c2(8.0, m.btw(f_t, f_s), f_r);
    let c3_b = u.col(12.0).c2(fs_row, sc_row);
    let card3 = u.card(16.0, 14.0).c2(f_sec, c3_b);
    u.col(18.0).wfs().co([card0, card1, card3])
}

fn render_settings_general(view: &SV, u: Ui<'_>, cx: SvCx<'_, '_>) -> Div {
    let (c, st) = (&view.coordinator, &view.coordinator.settings);
    let pm = st.proxy.mode;
    let custom_ins = (pm == PM::Custom).then(|| {
        let a = inp(view, u, cx, "settings-proxy-url-input");
        let b = inp(view, u, cx, "settings-proxy-bypass-input");
        (a, b)
    });
    let m = M::new(view, u, cx);
    let (M(_, _, p, s, lang, cx), (fg, sec, mu, ac)) = (m, m.cols());
    let pr = |k: &str| m.tp("settings.proxy", k);
    let pm_t = |k: &str| m.tp("permissions", k);
    let eff_proxy = match pm {
        PM::System => c.detected_system_proxy.clone().unwrap_or_default(),
        PM::Custom => st.proxy.custom_url.clone(),
        PM::Off => String::new(),
    };
    let lang_pills = Language::ALL.into_iter().map(|l| {
        let id = format!("lang-btn-{}", l.code());
        let pl = u.pill(id, l.display_name(), l == lang);
        m.sync_clk(pl, move |s| s.language = l)
    });
    let l_lbl = u.sec(m.t("settings.workspace.language"), 12.5);
    let l_row = m.c2(6.0, l_lbl, u.row(6.0).wrap().co(lang_pills));
    let rt1 = m.t("settings.restoreWorkspace");
    let rd1 = m.t("settings.workspace.restoreDesc");
    let rt2 = m.t("settings.workspace.copyOnSelect");
    let rd2 = m.t("settings.workspace.copyOnSelectDesc");
    let tg1 = tg!(m, "st-toggle-restore", rt1, rd1, restore_workspace);
    let tg2 = tg!(m, "st-toggle-copysel", rt2, rd2, copy_on_select);
    let c1_t = u.b(m.t("settings.workspace.behaviorTitle"), 14.0);
    let card1 = u.card(15.0, 12.0).co([c1_t, l_row, tg1, tg2]);
    let has_z = |n: &str| {
        st.shell.builtin_plugins_enabled && !st.disabled_zsh_plugins.iter().any(|x| x == n)
    };
    let zt = |id: &'static str, t: &'static str, d: &'static str, key: &'static str| {
        let cb = on_click_cx(cx, move |v, cx| {
            flip_zsh(v.cfg_mut(), key);
            v.save_and_sync(false, cx);
        });
        u.toggle(id, t, d, has_z(key), cb)
    };
    let sh_t = u.b(m.t("settings.shell.title"), 14.0);
    let sh_h = m.c2(2.5, sh_t, u.m(m.t("settings.shell.unifiedDesc"), 11.0));
    let s1_t = "Shell 深度集成 (Zsh / Bash)";
    let s1_d = "自动注入 OSC 7 目录同步与 OSC 133 提示符语义边界（对已有 ~/.zshrc 零侵入）";
    let s2_t = "内置 z 目录极速跳转";
    let s2_d = "记录常访项目目录，在终端输入 z <关键词> 瞬间切换工作路径";
    let s3_t = "内置 Zsh 自动补全阴影 (autosuggestions)";
    let s3_d = "无需手工安装插件，根据历史命令实时投射灰色候选后缀";
    let s4_t = "内置 Zsh 实时语法高亮 (syntax-highlighting)";
    let s4_d = "输入命令时即时校验可执行二进制路径并以青/红高亮反馈";
    let (zi1, zi2) = ("st-toggle-shell-int", "st-toggle-shell-zjump");
    let sh1 = tg!(m, zi1, s1_t, s1_d, shell.integration_enabled);
    let sh2 = tg!(m, zi2, s2_t, s2_d, shell.directory_jump_enabled);
    let sh3 = zt("st-toggle-zsh-autosug", s3_t, s3_d, "autosuggestions");
    let sh4 = zt("st-toggle-zsh-synhl", s4_t, s4_d, "syntax-highlighting");
    let card2 = u.card(15.0, 11.0).co([sh_h, sh1, sh2, sh3, sh4]);
    let p_desc = match pm {
        PM::System => {
            let sp = c.detected_system_proxy.as_deref();
            sp.map_or_else(
                || pr("systemNone"),
                |x| I18n::format_template(pr("envDetected"), &[x]),
            )
        }
        PM::Custom => format!("{}：{}", pr("urlLabel"), st.proxy.custom_url),
        PM::Off => pr("offDesc"),
    };
    let pm_pills = PROXY_MODES.iter().copied().map(|(mode, k)| {
        let pl = u.pill(format!("pm-settings.proxy.{k}"), pr(k), pm == mode);
        pl.clk_cx(cx, move |v, cx| set_proxy_mode(v, mode, cx))
    });
    let r_cb = cx.listener(|v, _, _, cx| v.refresh_system_proxy_async(cx));
    let t_cb = cx.listener(|v, _, _, cx| v.test_proxy_reachability_async(cx));
    let p_ref = m
        .tb("proxy-refresh-sys-btn", pr("refreshSystem"), sec)
        .on_click(r_cb);
    let p_tst = m.ba("proxy-test-btn", pr("test"), ac, 0.22).on_click(t_cb);
    let ref_o = (pm == PM::System).then_some(p_ref);
    let p_acts = u.row(6.0).co(ref_o).child(p_tst);
    let (pt, pd) = (pr("applyToShell"), pr("applyToShellDesc"));
    let p_sh = tg!(m, "st-proxy-apply-shell", &pt, &pd, proxy.apply_to_shell);
    let p_ins = custom_ins.map(|(a, b)| u.col(7.0).c3(a, b, u.m(pr("bypassHint"), 11.0)));
    let is_sk = eff_proxy.starts_with("socks");
    let p_sk = is_sk.then(|| u.c(pr("socksOnlyHint"), 11.0, p.warning));
    let is_pac = eff_proxy.ends_with(".pac") || eff_proxy.contains("/pac");
    let p_pc = is_pac.then(|| {
        let txt = I18n::format_template(pr("systemPacHint"), &[&eff_proxy]);
        u.c(txt, 11.0, p.warning)
    });
    let p_ts = view.proxy_test_status.clone().map(|x| {
        let col = pick(x.starts_with('✓'), p.ready, p.warning);
        u.c(x, 11.5, col)
    });
    let c3_h = m.btw(u.b(pr("title"), 14.0), u.row(5.0).co(pm_pills));
    let c3_r = m.btw(u.sec(p_desc, 12.0), p_acts);
    let card3 = u.card(15.0, 11.0).c2(c3_h, c3_r).co(p_ins).co(p_sk);
    let card3 = card3.co(p_pc).co(p_ts).c2(p_sh, u.m(pr("footnote"), 11.0));
    let uv = upd_info(view, p);
    let can_upd = uv.can_apply;
    let (b_bg, b_bd) = (
        u.a(uv.bdg_col, pick(uv.hot, 0.16, 0.10)),
        u.a(uv.bdg_col, 0.35),
    );
    let bdg = u.c(uv.bdg_txt, 11.0, uv.bdg_col).med().fs0().nw();
    let bdg = bdg.spa((9.0, 3.5), b_bg, b_bd, 999.0, s);
    let cur_s = format!("{} v{APP_VERSION}", m.bi("当前版本", "Current"));
    let sub_u = u.row(6.0).items_start().wf().min_w(px(0.0)).line_height(u.px(16.0));
    let sub_u = sub_u.c3(
        u.m(cur_s, 11.5).fs0().nw(),
        u.m("·", 11.5).fs0(),
        u.c(uv.st_txt, 11.5, uv.st_col).f1(),
    );
    let u_ttl = m.c2(2.5, u.b(m.bi("应用更新", "App Updates"), 14.0), sub_u).f1();
    let upd_hdr = m.btwg(8.0, u_ttl, bdg).min_w(px(0.0));
    let u_comp_el = uv
        .components_line
        .map(|line| u.m(line, 10.5).wf().line_height(u.px(14.0)));
    let u_btn =
        |id: &'static str, l: String, c: (u32, Hsla, Hsla, Hsla), eo: (bool, f32), f: UpdFn| {
            let cb = cx.listener(move |v, _, _, cx| f(v, cx));
            let b = u.btn(id, l, c.0, c.1).bd1(c.2);
            let b = b.when(!eo.0, |e| e.opacity(eo.1).cursor_default());
            b.when(eo.0, |e| e.hover(move |st| st.bg(c.3)).on_click(cb))
        };
    let (l1, l2) = (m.bi("检测中…", "Checking…"), m.bi("手动检测", "Check Now"));
    let (cf, ch) = (pick(uv.busy, mu, fg), h(p.row_hover_bg));
    let chk_c = (cf, m.top(0.82), m.bd(0.72), ch);
    let (cid, aid) = ("st-mux-recheck-remote-btn", "st-mux-apply-upgrade-btn");
    let chk_l: String = pick(uv.checking, l1, l2).into();
    let chk_b = u_btn(cid, chk_l, chk_c, (!uv.busy, 0.55), upd_chk);
    let cancel_b = uv.can_cancel.then(|| {
        let cc = (p.warning, u.a(p.warning, 0.14), u.a(p.warning, 0.42), u.a(p.warning, 0.26));
        u_btn(
            "st-mux-cancel-upgrade-btn",
            m.bi("取消", "Cancel").into(),
            cc,
            (true, 1.0),
            upd_cancel,
        )
    });
    let app_accent = pick(uv.can_retry && !uv.busy, p.warning, p.ready);
    let app_bg = pick(can_upd, u.a(app_accent, 0.22), m.top(0.5));
    let app_bd = pick(can_upd, u.a(app_accent, 0.55), m.bd(0.45));
    let (af, ah) = (pick(can_upd, app_accent, mu), u.a(app_accent, 0.34));
    let app_c = (af, app_bg, app_bd, ah);
    let app_fn: UpdFn = if uv.can_retry { upd_retry } else { upd_apply };
    let app_b = u_btn(aid, uv.upd_lbl, app_c, (can_upd, 0.48), app_fn).semi();
    let u_err_el = uv.err.map(|(msg, col, ba, bda)| {
        let d = u.c(msg, 11.0, col).wf().pad(10.0 * s, 6.0 * s);
        d.tint(col, ba, bda, 7.0 * s)
    });
    let u_shell_el = (!uv.busy).then_some(uv.shell_ready).flatten().map(|(old_sv, new_v)| {
        let auto_bg = st.allow_background_shell_restart;
        let msg = if m.4 == Language::En {
            if auto_bg {
                format!("App shell v{new_v} is installed on disk (running v{old_sv}). Will restart silently when idle in background, or click to restart now.")
            } else {
                format!("App shell v{new_v} is installed on disk (running v{old_sv}). Restart shell to activate; terminals stay alive.")
            }
        } else if auto_bg {
            format!("应用外壳已安装至 v{new_v}（当前运行 v{old_sv}），切至后台安全空闲后将静默重启外壳，也可立即手动重启，终端不断流。")
        } else {
            format!("应用外壳已安装至 v{new_v}（当前运行 v{old_sv}），重启后启用新版外壳与输入法，终端不断流。")
        };
        let btn_lbl = m.bi("重启外壳", "Restart Shell");
        let cb = cx.listener(|v, _, _, cx| {
            if let Err(err) = request_shell_restart_now() {
                v.show_toast(format!("重启外壳失败：{err}"), cx);
            }
        });
        let rbtn = u
            .btn("st-relaunch-shell-btn", btn_lbl, p.accent, u.a(p.accent, 0.22))
            .bd1(u.a(p.accent, 0.55))
            .semi()
            .fs0()
            .nw()
            .hover(move |st| st.bg(u.a(p.accent, 0.34)))
            .on_click(cb);
        let txt = u.c(msg, 11.0, p.accent).f1().line_height(u.px(15.5));
        m.btwg(10.0, txt, rbtn)
            .min_w(px(0.0))
            .pad(10.0 * s, 7.0 * s)
            .tint(p.accent, 0.11, 0.34, 7.0 * s)
    });
    let (ac_u, ai_u, ab_u) = (
        st.auto_check_updates,
        st.auto_install_updates,
        st.allow_background_shell_restart,
    );
    let ut1_cb = cx.listener(move |v, _, _, cx| v.set_scheduled_update_check_enabled(!ac_u, cx));
    let ut2_cb = cx.listener(move |v, _, _, cx| v.set_auto_install_updates_enabled(!ai_u, cx));
    let ut3_cb =
        cx.listener(move |v, _, _, cx| v.set_allow_background_shell_restart_enabled(!ab_u, cx));
    let t1 = m.bi("自动检测", "Auto Check");
    let t2 = m.bi("自动下载并热更新", "Auto Download & Hot Update");
    let t3 = m.bi("允许后台安全重启外壳", "Allow Silent Background Shell Restart");
    let d1 = m.bi(
        "定期在后台检测新版本",
        "Periodically check for new versions in the background",
    );
    let d2 = m.bi(
        "检测到新版本后自动下载、校验并在安全时机执行热更新",
        "Automatically download, verify, and hot-update at a safe point",
    );
    let d3 = m.bi(
        "应用切到后台后自动无感重启外壳（支持全屏后台重启并自动保留草稿、窗口与终端会话）",
        "Silently restart Shell when switched to background (supports fullscreen background restart while preserving drafts, windows, and terminal sessions)",
    );
    let ut1 = u.toggle("st-toggle-auto-check-updates", t1, d1, ac_u, ut1_cb);
    let ut2 = u.toggle("st-toggle-auto-install-updates", t2, d2, ai_u, ut2_cb);
    let ut3 = u.toggle("st-toggle-auto-bg-shell-restart", t3, d3, ab_u, ut3_cb);
    let uc = pick(uv.hot, uv.bdg_col, p.border_subtle);
    let ua = pick(uv.hot, 0.48, 0.72);
    let u_ft = u
        .row(8.0)
        .co(cancel_b)
        .c2(chk_b, app_b)
        .wf()
        .pt(u.px(8.0))
        .bt(m.bd(0.45))
        .je();
    let u_togs = u.col(10.0).c3(ut1, ut2, ut3).pt(u.px(2.0));
    let card_upd = u
        .card(15.0, 12.0)
        .border_color(u.a(uc, ua))
        .child(upd_hdr)
        .co(u_comp_el)
        .co(u_shell_el)
        .co(u_err_el)
        .c2(u_togs, u_ft);
    let [n_ok, fd_ok, ax_ok, sc_ok, crash] = perm_flags(view);
    let nk = pick(n_ok, "notifications.allowed", "notifications.notDetermined");
    let fk = pick(fd_ok, "fileAccess.fullDiskAllowed", "fileAccess.status");
    let prow = |l: String, r: String, col| m.btw(u.sec(l, 12.0), u.c(r, 12.0, col));
    let pr_k = |lk, rk, ok, fc| prow(pm_t(lk), pm_t(rk), pick(ok, p.ready, fc));
    let opt = |ok, l: &str| {
        let s: String = pick(ok, "已授权", "未授权（可选）").into();
        prow(l.into(), s, pick(ok, p.ready, mu))
    };
    let r1 = pr_k("notifications.title", nk, n_ok, p.warning);
    let r2 = opt(ax_ok, "辅助功能权限（AXIsProcessTrusted）");
    let r3 = opt(sc_ok, "屏幕录制权限（CGPreflightScreenCaptureAccess）");
    let r4 = pr_k("fileAccess.fullDisk", fk, fd_ok, mu);
    let p_rc = m
        .tb("perm-recheck-btn", pm_t("recheck"), sec)
        .clk_cx(cx, recheck_perms);
    let p_op = m
        .ba("perm-open-sys-settings", pm_t("openSettings"), ac, 0.2)
        .clk_cx(cx, open_privacy_prefs);
    let d_log = m.tb("st-open-logs-dir", m.t("settings.system.details"), sec);
    let k_dg = "toast.workspace.revealedDiagnosticsDir";
    let d_log = d_log.clk_cx(cx, move |v, cx| reveal_data_dir(v, Some("logs"), k_dg, cx));
    let d_dir = m.tb("st-open-datadir-btn", m.t("settings.general.openDataDir"), ac);
    let k_dd = "toast.workspace.revealedDataDir";
    let d_dir = d_dir.clk_cx(cx, move |v, cx| reveal_data_dir(v, None, k_dd, cx));
    let k_ab = "settings.system.crashLogsAbnormal";
    let cr_k = pick(crash, k_ab, "settings.system.crashLogsClean");
    let cr_el = u.c(m.t(cr_k), 11.0, pick(crash, p.warning, p.ready));
    let dl_t = u.sec(m.t("settings.general.diagnosticsLogs"), 12.0);
    let diag_row = m.btw(m.r2(8.0, dl_t, cr_el), m.r2(6.0, d_log, d_dir));
    let diag_row = diag_row.pt(u.px(6.0)).bt(m.bd(0.55));
    let p_t = u.b(m.t("settings.general.maintenanceTitle"), 14.0);
    let p_hdr = m.btw(p_t, m.r2(6.0, p_rc, p_op));
    let card_perm = u.card(15.0, 10.0).co([p_hdr, r1, r2, r3, r4, diag_row]);
    let root = u.col(16.0).wfs();
    root.co([card1, card2, card3, card_upd, card_perm])
}

fn render_settings_agents(m: M<'_, '_>) -> Div {
    let (M(v, u, p, s, _, cx), (fg, sec, mu, ac)) = (m, m.cols());
    let (coord, ag_t) = (&v.coordinator, |k: &str| m.tp("settings.agents", k));
    let statuses = coord.agent_statuses.clone();
    let accounts = coord.settings.agent_accounts.clone();
    let defaults = coord.settings.default_account_by_agent.clone();
    let prb = &v.settings_probe_cache;
    let disc_dirs = prb.discovered_account_dirs.clone();
    let codex_tr = !prb.loaded || prb.codex_project_trusted;
    let (exp_bak, sock_alive) = (v.connections_show_backups_for, prb.hook_socket_alive);
    let sl = pick(sock_alive, "● snaildock-hook.sock 在线", "○ IPC 待初始化");
    let sc = pick(sock_alive, p.ready, p.warning);
    let sock_lbl = u.c(sl, 11.0, sc).fs0().nw();
    let sig_t = u.b("信号中枢 · L1 / L2 / L3 三层实时感知", 13.5).f1();
    let sig_h = m.btwg(8.0, sig_t, sock_lbl);
    let sig_hint = u.m(m.t("connections.authorizeHint"), 11.5).wf();
    let sig_c = u.card(13.0, 6.0).border_color(u.a(ac, 0.38));
    let signal_card = sig_c.c2(sig_h, sig_hint);
    let (aid, alb) = ("ag-open-add-account-modal", ag_t("addAccountShort"));
    let add_b = m.ba(aid, alb, ac, 0.22).clk(cx, open_add_acct);
    let rc_l = m.t("connections.recheck");
    let rc_b = u.btn("ag-recheck-btn", rc_l, sec, u.a(p.card_bg, 0.8));
    let rc_b = rc_b
        .bd1(m.bd(0.7))
        .clk_cx(cx, |v, cx| v.recheck_agents_async(cx));
    let tb_l = u.m(ag_t("toolbarHint"), 12.0).f1();
    let toolbar = m.btwg(8.0, tb_l, m.r2(7.0, add_b, rc_b).fs0());
    let agent_cards = statuses.into_iter().map(|st| {
        let (k, cfg_p, baks) = (st.kind, st.config_path.clone(), st.backup_paths.clone());
        let (show_baks, hooked, live) = (exp_bak == Some(k), st.hook_connected, live_ag(v, k));
        let sh_p = |x: PathBuf| shorten_home_path(&x.to_string_lossy());
        let bin = st.binary_path.map_or_else(|| ag_t("cliNotFound"), sh_p);
        let (scol, stxt) = match (hooked, st.installed) {
            (true, _) => (p.ready, format!("✓ {}", ag_t("statusSynced"))),
            (_, true) => (p.warning, ag_t("hookMissing")),
            _ => (mu, "未安装".into()),
        };
        let cfg_disp = cfg_p.to_string_lossy().to_string();
        let ibox = u.center().fs0().wh(34.0 * s, 34.0 * s);
        let ibox = ibox.sa(u.a(p.capsule_bg, 0.85), m.bd(0.6), 8.5, s);
        let ibox = ibox.child(mark(k, 18.0 * s, p));
        let lv_tag = (live > 0).then(|| {
            let txt = I18n::format_template(ag_t("liveSessions"), &[&live.to_string()]);
            u.tag(txt, ac, 0.18)
        });
        let nm = u.sb(k.display_name(), 13.5, fg).nw();
        let trow = u.row(7.0).child(nm).co(lv_tag);
        let b_el = u.mono(bin, 11.0, mu).wf().truncate();
        let info = m.c2(2.0, trow, b_el).f1c();
        let left = m.r2(11.0, ibox, info).f1();
        let hc = pick(hooked, p.warning, p.ready);
        let hook_b = st.installed.then(|| {
            let lbl = pick(hooked, "恢复备份", m.t("connections.authorize"));
            let b = m.ba(format!("hook-toggle-{}", k.id()), lbl, hc, 0.2);
            b.clk_cx(cx, move |v, cx| toggle_l3_hook(v, k, hooked, cx))
        });
        let det_id = format!("bak-details-{}", k.id());
        let det_b = m.tb(det_id, m.t("connections.details"), sec);
        let det_b = det_b.clk(cx, move |v| toggle_bak(v, k));
        let fin_b = m.tb(format!("rev-cfg-{}", k.id()), "Finder", sec);
        let fin_b = fin_b.clk_cx(cx, move |v, cx| reveal_cfg(v, &cfg_p, k, cx));
        let cdx = (k == AK::Codex && st.installed).then(|| {
            let l = pick(codex_tr, "项目已信任", "项目待信任");
            u.tag(l, pick(codex_tr, p.ready, p.warning), 0.16)
        });
        let right = u.row(6.0).fs0().co(cdx).child(u.tag(stxt, scol, 0.18));
        let right = right.co(hook_b).c2(det_b, fin_b);
        let bak_el = show_baks.then(|| {
            let b1 = u.mono(format!("目标配置文件：{cfg_disp}"), 11.0, sec);
            let bt = u.mono(bak_text(&baks), 10.5, mu);
            let bx = m.c2(4.0, b1, bt).p(u.px(9.0));
            bx.rounded(u.px(7.5)).bg(m.top(0.8))
        });
        let row = m.btwg(10.0, left, right);
        u.card(12.0, 8.0).child(row).co(bak_el)
    });
    let disc_panel = (!disc_dirs.is_empty()).then(|| {
        let h_txt = format!("{} ({})", ag_t("foundLocalDir"), disc_dirs.len());
        let hdr = u.sb(h_txt, 12.0, ac);
        let rows = disc_dirs.into_iter().take(8).map(|d| {
            let (dk, dd) = (d.agent_kind, d.config_dir.clone());
            let (dl, da) = (d.suggested_label.clone(), d.suggested_alias.clone());
            let (al, ac_c) = auth_badge(d.auth_state, p);
            let imp = m.ba(format!("imp-acc-{}", d.config_dir), "一键导入", ac, 0.22);
            let imp = imp.clk_cx(cx, move |v, cx| import_disc_acct(v, dk, &dl, &dd, &da, cx));
            let (sn, sl, cd) = (dk.short_name(), &d.suggested_label, &d.config_dir);
            let t_el = u.t(format!("{sn} · {sl} ({cd})"), 12.0).trc();
            let left = u.row(8.0).f1c();
            let left = left.c3(mark(dk, 15.0 * s, p), t_el, u.tag(al, ac_c, 0.18));
            let bg = u.a(p.card_bg, 0.85);
            let row = m.btwg(8.0, left, imp);
            row.spr((10.0, 6.5), 7.5, bg, s)
        });
        let box_d = u.col(7.0).wf().mt(u.px(4.0)).p(u.px(12.0));
        box_d.tint(ac, 0.09, 0.35, 10.0 * s).child(hdr).co(rows)
    });
    let acct_panel = (!accounts.is_empty()).then(|| {
        let rows = accounts.into_iter().map(|a| {
            let (ak, id) = (a.agent_kind, a.id.clone());
            let au = prb.account_auth_states.get(&id).copied();
            let auth = au.unwrap_or(Auth::Initialized);
            let (al, ac_c) = auth_badge(auth, p);
            let is_def = defaults.get(ak.id()).map(String::as_str) == Some(id.as_str());
            let (id1, id2, id4, id5) = (id.clone(), id.clone(), id.clone(), id.clone());
            let ca = a.command_alias.as_deref();
            let alias_t = ca.map_or_else(String::new, |x| format!("(`{x}`)"));
            let nm_s = format!("{} · {}", ak.short_name(), a.label);
            let nm = u.t(nm_s, 12.5).med().nw();
            let def_tag = is_def.then(|| u.tag("默认", ac, 0.22));
            let r1 = u.row(6.0).c2(nm, u.tag(al, ac_c, 0.18)).co(def_tag);
            let r2 = u.mono(format!("{}  {alias_t}", a.config_dir), 11.0, mu);
            let info = m.c2(2.0, r1, r2.wf().truncate()).f1c();
            let dl = pick(is_def, "取消默认", "设为默认");
            let b_def = m.sb(format!("acct-def-{id}"), dl);
            let b_def = b_def.clk_cx(cx, move |v, cx| set_def_acct(v, ak, is_def, &id1, cx));
            let b_log = (auth != Auth::Authorized).then(|| {
                let b = m.ba(format!("acct-login-{id}"), "登录", p.warning, 0.2);
                b.on_click(cx.listener(move |v, _, w, cx| login_acct(v, &id2, w, cx)))
            });
            let a_ed = a.clone();
            let b_ed = u.btn(format!("acct-edit-{id}"), "编辑", ac, m.cbg());
            let b_ed = b_ed.clk(cx, move |v| open_edit_acct(v, &a_ed));
            let b_run = m.ba(format!("acct-run-{id}"), "启动", p.ready, 0.2);
            let b_run =
                b_run.on_click(cx.listener(move |v, _, w, cx| run_acct(v, ak, &id4, w, cx)));
            let b_rm = m.ba(format!("acct-rm-{id}"), "移除", p.danger, 0.16);
            let b_rm = b_rm.clk_cx(cx, move |v, cx| rm_acct(v, &id5, cx));
            let acts = u.row(5.0).fs0().child(b_def).co(b_log);
            let acts = acts.c3(b_ed, b_run, b_rm);
            let left = m.r2(9.0, mark(ak, 16.0 * s, p), info).f1c();
            let row = m.btwg(8.0, left, acts);
            row.spr((11.0, 8.5), 8.5, m.top(0.7), s)
        });
        let box_a = u.col(7.0).wf().mt(u.px(4.0));
        box_a.child(u.b("已配置的多账号与隔离环境", 13.0)).co(rows)
    });
    let root = u.col(12.0).wfs().c2(signal_card, toolbar).co(agent_cards);
    root.co(disc_panel).co(acct_panel)
}

fn render_add_account_card(view: &SV, u: Ui<'_>, cx: SvCx<'_, '_>) -> Div {
    let lbl_in = inp(view, u, cx, "af-field-label");
    let dir_in = inp(view, u, cx, "af-field-dir");
    let alias_in = inp(view, u, cx, "af-field-alias");
    let m = M::new(view, u, cx);
    let (M(_, _, p, _, _, cx), (_, sec, _, ac)) = (m, m.cols());
    let (ak, editing) = (view.account_form_agent, view.editing_account_id.is_some());
    let act = |k: &str| m.tp("accounts", k);
    let ags = m.ag_tiles("af", &AK::AI_AGENTS, ak, sel_acct_ag);
    let pick_dir = u.btn("af-pick-dir", "浏览…", ac, m.cbg());
    let pick_dir = pick_dir.clk_cx(cx, pick_acct_dir);
    let cancel = m
        .sb("af-cancel", "返回")
        .on_click(cx.listener(|v, _, w, cx| cancel_acct(v, w, cx)));
    let save = (ak != AK::Agy).then(|| {
        let lbl = pick(editing, "保存修改".into(), act("saveAndLogin"));
        let b = m.cta("af-save-login", lbl, ac);
        b.on_click(cx.listener(|v, _, w, cx| {
            save_account_form(v, Some(w), cx);
            cx.notify();
        }))
    });
    let note = |k: &str, c, bg| u.c(act(k), 11.0, c).p(u.px(8.5)).rounded(u.px(7.0)).bg(bg);
    let fld = |k: &str, body: El| m.c2(4.0, u.sec(act(k), 11.5), body);
    let tk = pick(editing, "editTitle", "addTitle");
    let hdr = m.c2(3.0, u.b(act(tk), 16.0), u.m(act("addSubtitle"), 11.5));
    let n_agy = (ak == AK::Agy).then(|| note("agySingleSlotNote", p.warning, u.a(p.warning, 0.16)));
    let n_cdx = (ak == AK::Codex).then(|| note("codexFileStoreNote", sec, u.a(ac, 0.14)));
    let dir_r = m.r2(6.0, div().flex_1().child(dir_in), pick_dir).ae();
    let f_lbl = fld("labelField", lbl_in);
    let (f_dir, f_al) = (fld("dirField", dir_r), fld("aliasField", alias_in));
    let exp_cb = on_click(cx, |v| v.account_form_expose = !v.account_form_expose);
    let (el, eo) = (act("exposeExternal"), view.account_form_expose);
    let exp_t = u.toggle("af-toggle-expose", el, "~/.local/bin/<alias>", eo, exp_cb);
    let err_el = view.account_form_error.as_deref();
    let err_el = err_el.map(|ek| u.c(m.t(ek).to_string(), 11.5, p.danger));
    let foot = u.row(10.0).je().child(cancel).co(save);
    let card = m.modal(500.0, 20.0, 12.0, h(p.border_active), 13.0);
    let card = card.c2(hdr, u.row(6.0).co(ags)).co(n_agy).co(n_cdx);
    let card = card.c3(f_lbl, f_dir, f_al);
    card.child(exp_t).co(err_el).child(foot)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_window_pure_helpers() {
        let mut s = Settings {
            font_size: 14.0,
            ..Default::default()
        };
        bump_fs(&mut s, 2.0);
        assert_eq!(s.font_size, 16.0);
        bump_fs(&mut s, 99.0);
        assert_eq!(s.font_size, 28.0);
        bump_fs(&mut s, -99.0);
        assert_eq!(s.font_size, 10.0);

        assert_eq!(tab_key(ST::Appearance), "appearance");
        assert_eq!(tab_key(ST::General), "general");
        assert_eq!(tab_key(ST::Agents), "agents");

        assert_eq!(bak_text(&[]), "当前暂无 .bak 历史备份文件");
        let baks = vec![
            PathBuf::from("/tmp/settings.json.bak.1"),
            PathBuf::from("/tmp/settings.json.bak.2"),
        ];
        assert!(bak_text(&baks).contains("自动备份 (2 个)"));
        assert!(bak_text(&baks).contains("settings.json.bak.1"));

        let pal = ThemePalette::for_theme(ThemeId::TokyoNight);
        assert_eq!(auth_badge(Auth::Authorized, &pal), ("已授权", pal.ready));
        assert_eq!(auth_badge(Auth::NeedsLogin, &pal), ("待登录", pal.warning));
        assert_eq!(
            auth_badge(Auth::Initialized, &pal),
            ("已初始化", pal.text_muted)
        );
    }
}
