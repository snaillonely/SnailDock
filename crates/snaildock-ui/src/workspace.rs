use std::{
    cell::{Cell, RefCell},
    collections::{hash_map::DefaultHasher, HashMap, HashSet},
    hash::{Hash, Hasher},
    mem::{replace, take},
    ops::Range,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        atomic::{
            AtomicBool, AtomicU64,
            Ordering::{AcqRel, Acquire, Relaxed, SeqCst},
        },
        mpsc::Receiver,
        Arc, OnceLock,
    },
    time::{Duration, Instant},
};

static AVAILABLE_SYSTEM_FONT_NAMES: OnceLock<Vec<String>> = OnceLock::new();

use gpui::{
    div, font, point, prelude::*, px, rgb, size, AnyView, App, AsyncApp, Bounds, ClipboardItem,
    Context, DisplayId, Div, Entity, EntityInputHandler, ExternalPaths, FocusHandle, Focusable,
    InteractiveElement, IntoElement, KeyDownEvent, MouseButton, MouseMoveEvent, MouseUpEvent,
    ParentElement, PathPromptOptions, Pixels, Point, Render, ScrollHandle, ScrollStrategy,
    SharedString, Styled, Subscription, Timer, TitlebarOptions, UTF16Selection,
    UniformListScrollHandle, WeakEntity, Window, WindowBounds, WindowHandle, WindowOptions,
};
use snaildock_domain::{
    self as dom, AgentKind, AgentKind as AK, AppearanceMode, HandoffScope, I18n, Language,
    MatrixLayoutMode, SessionState, Settings, ThemeId, WindowGeometry, WorkspaceUiRestoreState,
    WorktreeConfigManifest, WorktreeMergeBlocker, WorktreeMergeMode,
};
use snaildock_platform::{self as plat, LocalMediaServer};
use snaildock_runtime::{
    self as rt, AvailableHotUpdate, GlobalPromptSearchResult, SnailDockCoordinator, ManagedSession,
    PrApproveCleanupTask,
};
use snaildock_storage::{DashboardPeriod, DashboardSnapshot, SnailDockStorage};
use parking_lot::{Mutex, MutexGuard};

use self::{ActiveModal as AM, MainRoute as MR, SettingsTab as ST};
use crate::{
    about_window::{AboutWindowView, ABOUT_WINDOW_SIZE},
    actions::*,
    app_menu, dashboard,
    deck_view::{DeckHost, DeckLightboxOverlay, ProjectDeckView},
    diff_render::{DiffCacheSlot, DiffCacheSlots, DiffRenderHost, DiffViewMode},
    drawers,
    files_window::{self as fw, FilePreviewWindowView, FilesWindowView},
    menus,
    mission_control::{self as mc, layout as mcl, state as mcs},
    modals, radial,
    settings_window::SettingsWindowView,
    sidebar,
    sidebar_transition::{SidebarTransition, SidebarTransitionStep},
    split_workspace::{self as spw, SplitPaneFocus, SPLIT_SPLITTER_THICKNESS_BASE},
    statusline, terminal,
    text_input::{
        self as ti, InputSurfaceId, InputSurfaceId as IS, TextInputBuffer, TextInputDragState,
    },
    theme::ThemePalette,
    ui_kit::{btn_flat, hstack, lbl, modal_box, on_click, on_down, scrim, Ui, UiExt},
    worktree_ui::{PendingWorktreeClose, PendingWorktreeMerge, PendingWorktreeTrust},
};

type Ws = SnailDockWorkspaceView;
type Ctx<'a> = Context<'a, Ws>;
type WinH = WindowHandle<Ws>;
type Pal = ThemePalette;
macro_rules! sel {
    ($c:expr => $a:expr; $b:expr) => {
        if $c {
            $a
        } else {
            $b
        }
    };
}
macro_rules! fns {
    ($(fn $n:ident $(<$($g:ident $(: $b:path)?),+>)? ($($a:tt)*) $(-> $r:ty)? { $($body:tt)* })*) => {
        $(fn $n $(<$($g $(: $b)?),+>)? ($($a)*) $(-> $r)? { $($body)* })*
    };
}
fns! {
    fn now() -> Instant { Instant::now() }
    fn ms(v: u64) -> Duration { Duration::from_millis(v) }
    fn secs(v: u64) -> Duration { Duration::from_secs(v) }
    fn bnds(x: f32, y: f32, w: f32, h: f32) -> Bounds<Pixels> { Bounds::new(point(px(x), px(y)), size(px(w), px(h))) }
    fn br(b: Bounds<Pixels>) -> [f32; 4] { [b.origin.x.into(), b.origin.y.into(), b.size.width.into(), b.size.height.into()] }
    fn upd_lock() -> MutexGuard<'static, SharedUpdateState> { shared_update_state().lock() }
    fn with_upd<R>(f: impl FnOnce(&mut SharedUpdateState) -> R) -> R { let mut st = upd_lock(); let r = f(&mut st); st.bump_rev(); r }
    fn reg_lock() -> MutexGuard<'static, StandaloneWindowRegistry> { static REG: OnceLock<Mutex<StandaloneWindowRegistry>> = OnceLock::new(); REG.get_or_init(|| Mutex::new(StandaloneWindowRegistry::default())).lock() }
    fn spawn_thread(name: &str, f: impl FnOnce() + Send + 'static) { let _ = std::thread::Builder::new().name(name.into()).spawn(f); }
    fn target_app_bundle() -> PathBuf { plat::current_app_bundle_path().unwrap_or_else(|| PathBuf::from("/Applications/SnailDock.app")) }
    fn step_idx(cur: usize, len: usize, up: bool) -> usize { sel!(up => cur.saturating_sub(1); (cur + 1).min(len.saturating_sub(1))) }
}
macro_rules! ret {
    ($c:expr) => {
        if $c {
            return;
        }
    };
    ($c:expr => $v:expr) => {
        if $c {
            return $v;
        }
    };
}
macro_rules! seq { ($($s:tt)*) => {{ $($s)* }}; }
macro_rules! hm { ($h:expr; $($e:expr),+ $(,)?) => {{ $($e.hash(&mut $h);)+ }}; }
macro_rules! when {
    ($c:expr => { $($a:tt)* } ; else => { $($b:tt)* }) => { if $c { $($a)* } else { $($b)* } };
    ($c:expr => { $($a:tt)* } else { $($b:tt)* }) => { if $c { $($a)* } else { $($b)* } };
    ($c:expr => { $($a:tt)* } ; else => $($b:expr);+ $(;)?) => { if $c { $($a)* } else { $($b;)+ } };
    ($c:expr => $($a:expr);+ ; else => { $($b:tt)* }) => { if $c { $($a;)+ } else { $($b)* } };
    ($c:expr => { $($a:tt)* }) => { if $c { $($a)* } };
    ($c:expr => $($a:expr);+ ; else => $($b:expr);+ $(;)?) => { if $c { $($a;)+ } else { $($b;)+ } };
    ($c:expr => $($e:expr);+ $(;)?) => { if $c { $($e;)+ } };
}
macro_rules! if_some {
    ($p:pat_param = $e:expr => { $($a:tt)* } ; else => { $($b:tt)* }) => { if let Some($p) = $e { $($a)* } else { $($b)* } };
    ($p:pat_param = $e:expr => { $($a:tt)* } else { $($b:tt)* }) => { if let Some($p) = $e { $($a)* } else { $($b)* } };
    ($p:pat_param = $e:expr => { $($a:tt)* } ; else => $($b:expr);+ $(;)?) => { if let Some($p) = $e { $($a)* } else { $($b;)+ } };
    ($p:pat_param = $e:expr => $($a:expr);+ ; else => { $($b:tt)* }) => { if let Some($p) = $e { $($a;)+ } else { $($b)* } };
    ($p:pat_param = $e:expr => { $($a:tt)* }) => { if let Some($p) = $e { $($a)* } };
    ($p:pat_param = $e:expr => $($a:expr);+ ; else => $($b:expr);+ $(;)?) => { if let Some($p) = $e { $($a;)+ } else { $($b;)+ } };
    ($p:pat_param = $e:expr => $($s:expr);+ $(;)?) => { if let Some($p) = $e { $($s;)+ } };
}
macro_rules! some_or {
    ($e:expr => || { $($f:tt)* } ; ret $r:expr) => { match $e { Some(v) => v, None => { { $($f)* }; return $r; } } };
    ($e:expr => || { $($f:tt)* }) => { match $e { Some(v) => v, None => { { $($f)* }; return; } } };
    ($e:expr => || $($f:expr);+ ; ret $r:expr) => { match $e { Some(v) => v, None => { $($f;)+ return $r; } } };
    ($e:expr => || $($f:expr);+) => { match $e { Some(v) => v, None => { $($f;)+ return; } } };
    ($e:expr => $r:expr) => { match $e { Some(v) => v, None => return $r } };
    ($e:expr) => { match $e { Some(v) => v, None => return } };
}
macro_rules! ok_or {
    ($e:expr => |$er:ident| { $($f:tt)* } ; ret $r:expr) => { match $e { Ok(v) => v, Err($er) => { { $($f)* }; return $r; } } };
    ($e:expr => |$er:ident| { $($f:tt)* }) => { match $e { Ok(v) => v, Err($er) => { { $($f)* }; return; } } };
    ($e:expr => |$er:ident| $($f:expr);+ ; ret $r:expr) => { match $e { Ok(v) => v, Err($er) => { $($f;)+ return $r; } } };
    ($e:expr => |$er:ident| $($f:expr);+) => { match $e { Ok(v) => v, Err($er) => { $($f;)+ return; } } };
}
macro_rules! clear_any {
    (b: [$($b:expr),* $(,)?]; o: [$($o:expr),* $(,)?]) => {{
        let mut any = false;
        $(any |= take(&mut $b);)* $(any |= $o.take().is_some();)* any
    }};
}
macro_rules! bg {
    ($cx:expr, $work:expr => |$v:ident, $r:pat_param, $c:pat_param| $($b:tt)*) => {
        Self::spawn_bg($cx, $work, move |$v, $r, $c| { $($b)* })
    };
}
macro_rules! wt_bg {
    ($s:expr, $t:expr, $cx:expr, $work:expr => |$v:ident, $r:pat_param, $c:pat_param| $($b:tt)*) => {
        $s.run_wt_bg($t, $cx, $work, move |$v, $r, $c| { $($b)* })
    };
}
macro_rules! spawn_cx {
    ($cx:expr => |$($p:ident),+| $($b:tt)*) => { $cx.spawn(async move |$($p),+| { $($b)* }).detach() };
}
trait WsExt: ParentElement + Styled + Sized {
    fn ch2(self, a: impl IntoElement, b: impl IntoElement) -> Self {
        self.child(a).child(b)
    }
    fn ch3(self, a: impl IntoElement, b: impl IntoElement, c: impl IntoElement) -> Self {
        self.child(a).child(b).child(c)
    }
    fn clip(self) -> Self {
        self.overflow_hidden()
    }
}
impl<T: ParentElement + Styled + Sized> WsExt for T {}

#[derive(Debug, Clone)]
pub(crate) struct LiveMatrixScopeResolution {
    pub(crate) project_path: String,
    pub(crate) scope_key: String,
    pub(crate) scoped_ids: Vec<String>,
    pub(crate) requested_layout: MatrixLayoutMode,
    pub(crate) container_w_pt: f32,
    pub(crate) resolved: mcl::ResolvedMatrixLayout,
}

macro_rules! copy_enums {
    ($( $(#[$m:meta])* $name:ident { $( $(#[$vm:meta])* $v:ident ),+ $(,)? } );* $(;)?) => {
        $(
            #[derive(Debug, Clone, Copy, PartialEq, Eq)]
            $(#[$m])*
            pub enum $name { $( $(#[$vm])* $v ),+ }
        )*
    };
}
copy_enums!(
    MainRoute { Workspace, ProjectDeck, SplitWorkspace, MissionControl, Dashboard };
    ActiveDrawer { Prompts };
    ActiveModal {
        CommandPalette, GlobalPromptSearch, Settings, NewProject, Handoff, CrossReview,
        RenameSession, Onboarding, ConfirmCloseSession, ConfirmQuitApp, AddAccount,
        WorktreeTrustConfig, WorktreeMerge, WorktreeClose, OrchestrationPlanApproval,
        OrchestrationBoard,
    };
    SettingsTab { General, Appearance, Agents };
    DeckMode { Files, Changes };
    #[derive(Default)] RecentSidebarTab { #[default] Projects, Tasks };
    DeckPreviewMode { Rendered, Raw, Edit, Split };
    DashboardDetailTab { Days, Models, Sessions };
    DashboardDropdownKind { Agent, Account, Project };
    DashboardDistTab { Agent, Model, Project };
    DashboardTrendGroup { Composition, ByAgent };
    DashboardSortMode { Recent, Cost, Tokens };
    DashboardMetric { Tokens, Cost, Sessions };
);

type SignedManifestPair = (Vec<u8>, String);
type RemoteDownloadRx = Receiver<(
    bool,
    Result<(PathBuf, String, Option<SignedManifestPair>), String>,
)>;
type Tier2StageRx = Receiver<(bool, String, String, u64, Result<(), String>)>;
type PromptsDrawerCache = Option<(u64, Rc<Vec<(usize, String, String)>>)>;

#[derive(Debug, Clone)]
pub struct Tier2UpgradeInflight {
    pub tx_id: String,
    pub operation: dom::UpgradeOperation,
    pub version: String,
    pub auto: bool,
    pub started_at: Instant,
    pub started_at_mono_ms: u64,
    pub stalled_notified: bool,
}

#[derive(Default)]
pub struct SharedUpdateState {
    pub rev: u64,
    pub available_remote_update: Option<AvailableHotUpdate>,
    pub checking: bool,
    pub downloading: bool,
    pub preparing: bool,
    pub has_checked: bool,
    pub last_error: Option<String>,
    pub recovery_required: Option<String>,
    pub active_version: Option<String>,
    pub failed_auto_update_version: Option<String>,
    pub download_progress: Option<(u64, Option<u64>)>,
    pub tier2_upgrade_inflight: Option<Tier2UpgradeInflight>,
    pub pending_update_check_rx: Option<Receiver<(bool, Result<AvailableHotUpdate, String>)>>,
    pub pending_remote_download_rx: Option<RemoteDownloadRx>,
    pub pending_tier2_stage_rx: Option<Tier2StageRx>,
    pub cached_local_hot_update: Option<(Instant, Option<AvailableHotUpdate>)>,
}
impl SharedUpdateState {
    pub fn bump_rev(&mut self) {
        self.rev = self.rev.wrapping_add(1);
    }
}
pub fn shared_update_state() -> &'static Mutex<SharedUpdateState> {
    static ST: OnceLock<Mutex<SharedUpdateState>> = OnceLock::new();
    ST.get_or_init(|| Mutex::new(SharedUpdateState::default()))
}

#[derive(Debug, Clone)]
pub struct UpdateUiSnapshot {
    pub available_update: Option<AvailableHotUpdate>,
    pub checking: bool,
    pub downloading: bool,
    pub preparing: bool,
    pub has_checked: bool,
    pub last_error: Option<String>,
    pub recovery_required: Option<String>,
    pub active_version: Option<String>,
    pub download_progress: Option<(u64, Option<u64>)>,
    /// `(running_shell_version, synced_bundle_version)` when `/Applications/SnailDock.app`
    /// already holds a newer Tier 1 Shell on disk than the currently running Tier 1 process.
    pub shell_restart_ready: Option<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingUnsavedMdAction {
    OpenFile(PathBuf),
    OpenDiff {
        rel_path: String,
        switch_to_changes_tab: bool,
    },
    SwitchToChanges,
    CloseDeck,
    CloseWindow,
    SwitchToSession(Option<String>),
}

#[derive(Default)]
struct StandaloneWindowRegistry {
    background_fallbacks_installed: bool,
    workspace_wins: Vec<(u64, u64, WinH)>,
    files_wins: Vec<(u64, WindowHandle<FilesWindowView>)>,
    settings_win: Option<(u64, WindowHandle<SettingsWindowView>)>,
    about_win: Option<(u64, WindowHandle<AboutWindowView>)>,
}
pub(crate) fn next_window_uid() -> u64 {
    static NEXT_UID: AtomicU64 = AtomicU64::new(1);
    NEXT_UID.fetch_add(1, Relaxed)
}
pub(crate) fn clear_about_window_handle(uid: u64) {
    let mut reg = reg_lock();
    if reg.about_win.is_some_and(|(u, _)| u == uid) {
        reg.about_win = None;
    }
}
pub(crate) fn clear_settings_window_handle(uid: u64) {
    let mut reg = reg_lock();
    if reg.settings_win.is_some_and(|(u, _)| u == uid) {
        reg.settings_win = None;
    }
}
pub(crate) fn clear_files_window_handle(uid: u64) {
    reg_lock().files_wins.retain(|(u, _)| *u != uid);
}

macro_rules! chrome_view {
    ($name:ident, |$ws:ident, $pal:ident, $cx:ident| $body:expr) => {
        pub(crate) struct $name {
            workspace: WeakEntity<Ws>,
        }
        impl Render for $name {
            fn render(&mut self, _w: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                self.workspace
                    .update(cx, |$ws, $cx| {
                        let $pal = $ws.effective_palette();
                        $body.into_any_element()
                    })
                    .unwrap_or_else(|_| div().into_any_element())
            }
        }
    };
}
chrome_view!(SidebarChromeView, |ws, pal, cx| sidebar::render_sidebar(
    ws, &pal, cx
));
chrome_view!(StatuslineChromeView, |ws, pal, cx| {
    statusline::render_statusline(ws, &pal, cx)
});
chrome_view!(TerminalStageView, |ws, pal, cx| match ws.route {
    MR::MissionControl => mc::render_mission_control(ws, &pal, cx).into_any_element(),
    _ => terminal::render_terminal_stage(ws, &pal, cx).into_any_element(),
});

pub const SILENT_SHELL_RELAUNCH_IDLE_SECS: u64 = 15;

pub struct HotUpdateWindowState {
    pub preparing: bool,
    pub last_seen_update_rev: u64,
    pub next_auto_update_check_at: Instant,
    pub next_auto_install_retry_at: Instant,
    pub background_since: Option<Instant>,
    pub silent_shell_relaunch_dispatched_for: Option<String>,
    pub first_frame_painted: Arc<AtomicBool>,
}

pub(crate) struct WindowTrackState {
    pub(crate) window_active: bool,
    window_occluded: bool,
    closing_window: bool,
    pub(crate) deferred_fullscreen_until_active: bool,
    /// True after a silent background Tier 1 Shell relaunch while Tier 1 owns deferred native
    /// fullscreen restore: protects saved `window_geometry.fullscreen` without double-toggling.
    pub(crate) shell_deferred_fullscreen_guard: bool,
    pub(crate) deferred_maximize_until_active: bool,
    pub(crate) fullscreen_restore_done: bool,
    pub(crate) fullscreen_restore_degraded: bool,
    degraded_windowed_bounds: Option<[i32; 4]>,
    last_occlusion_epoch: u64,
    last_display_env_epoch: u64,
    pub(crate) cached_display_key: Option<String>,
    cached_display_uuid: Option<String>,
    last_captured_bounds_key: Option<BoundsCaptureKey>,
    last_pty_resize_key: Option<(u16, i32, u32, usize, usize, u64)>,
    pub(crate) pending_restore_window_mode: Option<(bool, bool, Instant)>,
}

#[derive(Default)]
struct WorkspaceBgOpsState {
    last_chrome_osc_cwd: Option<String>,
    worktree_busy: bool,
    worktree_merge_modal_gen: u64,
    find_pending: bool,
    find_jump: bool,
    find_source: Option<(String, String, u64)>,
    pending_settings_save_at: Option<Instant>,
    dashboard_due: Option<Instant>,
    dashboard_running: bool,
    dashboard_totals_dirty: bool,
    prompt_generation: Arc<AtomicU64>,
}

pub struct SnailDockWorkspaceView {
    pub hot_update: HotUpdateWindowState,
    pub(crate) win_track: WindowTrackState,
    bg_ops: WorkspaceBgOpsState,
    pub window_uid: u64,
    pub recent_sessions_rev: u64,
    pub anim_tick: u64,
    pub last_pty_version: u64,
    pub orch_pr_diff_rev: u64,
    pub sidebar_hidden: bool,
    pub(crate) sidebar_transition: SidebarTransition,
    sidebar_anim_tick_only: bool,
    pub show_system_popover: bool,
    pub show_telemetry_popover: bool,
    pub show_app_menu_popover: bool,
    pub app_menu_show_shortcuts: bool,
    pub show_checklist_popover: bool,
    pub dragging_sidebar_splitter: bool,
    pub dragging_split_workspace_splitter: bool,
    pub split_focused_pane: SplitPaneFocus,
    pub split_stage_bounds: Bounds<Pixels>,
    pub sidebar_snap_preview: bool,
    pub can_jump_back_attention: bool,
    pub is_window_fullscreen: bool,
    pub is_window_split_view_fullscreen: bool,
    pub needs_focus: bool,
    pub cursor_blink_on: bool,
    pub terminal_find_open: bool,
    pub term_is_selecting: bool,
    pub term_mouse_captured: bool,
    pub term_cmd_hover_link: bool,
    pub prompt_search_scope_current_project: bool,
    pub new_project_open_existing_mode: bool,
    pub dashboard_search_focused: bool,
    pub dashboard_show_coverage_notes: bool,
    pub sidebar_splitter_menu: Option<(f32, f32)>,
    pub radial_launcher_anchor: Option<(f32, f32)>,
    pub term_context_menu: Option<(f32, f32)>,
    pub sidebar_project_menu: Option<(String, f32, f32)>,
    pub sidebar_session_menu: Option<(String, f32, f32)>,
    pub clear_history_confirm_project: Option<String>,
    pub dragging_sidebar_project: Option<String>,
    pub radial_launcher_project: Option<String>,
    pub pending_multiline_paste: Option<String>,
    pub modal_target_session_id: Option<String>,
    pub active_orchestration_board_run_id: Option<String>,
    pub selected_orchestration_pr_id: Option<String>,
    pub active_orchestration_pr_for_comment: Option<String>,
    pub dashboard_day_override: Option<String>,
    pub dashboard_agent_filter: Option<String>,
    pub dashboard_account_filter: Option<String>,
    pub dashboard_project_filter: Option<String>,
    pub dashboard_model_filter: Option<String>,
    pub dashboard_pricing_popover_model: Option<String>,
    pub dashboard_hovered_trend_bar: Option<String>,
    pub expanded_recent_projects: HashSet<String>,
    pub dismissed_recent_projects: HashSet<String>,
    pub orch_pr_approving: HashSet<String>,
    pub last_window_width: f32,
    pub last_window_height: f32,
    pub last_screen_width: f32,
    pub last_screen_height: f32,
    pub measured_char_width: f32,
    pub term_scroll_accum_y: f32,
    pub active_input_bounds: Bounds<Pixels>,
    pub term_canvas_bounds: Bounds<Pixels>,
    pub matrix_stage_bounds: Bounds<Pixels>,
    pub ime_marked_text: String,
    pub cursor_blink_epoch: Instant,
    pub terminal_find_buf: TextInputBuffer,
    pub palette_buf: TextInputBuffer,
    pub prompt_search_buf: TextInputBuffer,
    pub modal_primary_buf: TextInputBuffer,
    pub new_project_parent_buf: TextInputBuffer,
    pub onboarding_dir_buf: TextInputBuffer,
    pub dashboard_search_buf: TextInputBuffer,
    pub terminal_find_match_idx: usize,
    pub palette_selected_idx: usize,
    pub prompt_search_selected_idx: usize,
    pub prompts_limit: usize,
    pub dashboard_page: usize,
    pub term_selection_anchor: Option<(usize, usize)>,
    pub term_selection_end: Option<(usize, usize)>,
    pub palette_scroll_handle: ScrollHandle,
    pub prompt_search_scroll_handle: UniformListScrollHandle,
    pub modal_selected_agent: AgentKind,
    pub onboarding_selected_agent: AgentKind,
    pub onboarding_step: u8,
    pub orch_diff_view_mode: DiffViewMode,
    pub(crate) dashboard_heatmap_bounds: Rc<Cell<Bounds<Pixels>>>,
    pub(crate) dashboard_trend_bounds: Rc<Cell<Bounds<Pixels>>>,
    sidebar_chrome: Entity<SidebarChromeView>,
    statusline_chrome: Entity<StatuslineChromeView>,
    terminal_stage_view: Entity<TerminalStageView>,
    pub deck_view: Entity<ProjectDeckView>,
    deck_lightbox_overlay: Entity<DeckLightboxOverlay>,
    last_workspace_ui_restore: WorkspaceUiRestoreState,
    pub focus_handle: FocusHandle,
    pub coordinator: SnailDockCoordinator,
    pub route: MainRoute,
    pub active_drawer: Option<ActiveDrawer>,
    pub active_modal: Option<ActiveModal>,
    pub settings_window: Option<Entity<SettingsWindowView>>,
    pub recent_sidebar_tab: RecentSidebarTab,
    pub cached_recent_native_sessions: Vec<snaildock_adapters::DiscoveredNativeSession>,
    _window_bounds_sub: Subscription,
    pub active_input_surface: Option<InputSurfaceId>,
    pub input_bounds_map: HashMap<InputSurfaceId, (Bounds<Pixels>, f32, f32)>,
    pub dragging_text_input: Option<TextInputDragState>,
    pub ime_marked_selection_utf16: Option<Range<usize>>,
    pub(crate) terminal_matches: Arc<Vec<snaildock_terminal::SearchMatch>>,
    pub term_hover_link_cache: Option<(usize, usize, bool, u64)>,
    pub term_hover_token: Option<(String, String, u64, bool, bool)>,
    pub(crate) term_paint_cache: RefCell<crate::terminal::canvas::TerminalPaintCache>,
    pub theme_preview_override: Option<ThemeId>,
    pub prompt_search_result: GlobalPromptSearchResult,
    pub matrix_state: mcs::ProjectMatrixState,
    pub modal_handoff_scope: HandoffScope,
    pub orch_pr_diff_cache: HashMap<String, (u64, Arc<str>)>,
    pub orch_pr_diff_errors: HashMap<String, Instant>,
    pub orch_pr_diff_loading: RefCell<HashSet<String>>,
    pub(crate) diff_cache: RefCell<DiffCacheSlots>,
    pub(crate) prompts_drawer_cache: RefCell<PromptsDrawerCache>,
    pub(crate) palette_items_cache: RefCell<Option<crate::modals::PaletteItemsCache>>,
    pub(crate) sidebar_cache: RefCell<crate::sidebar::SidebarDerivedCache>,
    pub(crate) new_project_path_probe_cache: RefCell<Option<(PathBuf, Instant, bool, bool)>>,
    pub pending_worktree_trust: Option<PendingWorktreeTrust>,
    pub pending_worktree_merge: Option<PendingWorktreeMerge>,
    pub pending_worktree_close: Option<PendingWorktreeClose>,
    pub shown_pending_plan_identity: Option<(String, u64)>,
    pub orchestration_review_comments: crate::orchestration::PerPrReviewDrafts,
    pub orchestration_merge_strategy: Option<WorktreeMergeMode>,
    pub dragging_matrix_splitter: Option<mcs::MatrixSplitterDrag>,
    pub prompts_expanded_indices: HashSet<usize>,
    pub dashboard_period: DashboardPeriod,
    pub dashboard_metric: DashboardMetric,
    pub dashboard_open_dropdown: Option<DashboardDropdownKind>,
    pub dashboard_dist_tab: DashboardDistTab,
    pub dashboard_trend_group: DashboardTrendGroup,
    pub dashboard_sort_mode: DashboardSortMode,
    pub dashboard_detail_tab: DashboardDetailTab,
    pub dashboard_hovered_heatmap_day: Option<(String, u64, u64)>,
    pub(crate) dashboard_rows: RefCell<Option<crate::dashboard::DashboardTableCache>>,
    pub dashboard_snapshot: DashboardSnapshot,
}

impl Focusable for Ws {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl ti::SingleLineInputHost for Ws {
    fn input_focus_handle(&self) -> FocusHandle {
        self.focus_handle.clone()
    }
    fn focus_input_surface(&mut self, surface: InputSurfaceId) {
        Ws::focus_input_surface(self, surface);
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
        Ws::reset_cursor_blink(self);
    }
    fn input_buffer_mut(&mut self, surface: InputSurfaceId) -> Option<&mut TextInputBuffer> {
        Ws::input_buffer_mut(self, surface)
    }
}

impl DiffRenderHost for Ws {
    fn diff_ui_scale(&self) -> f32 {
        self.cfg().ui_scale.max(0.75)
    }
    fn diff_preview_font_scale(&self) -> f32 {
        self.cfg().preview_font_scale
    }
    fn diff_font_family(&self) -> &str {
        &self.cfg().font_family
    }
    fn diff_cache_slots(&self) -> &RefCell<DiffCacheSlots> {
        &self.diff_cache
    }
    fn diff_selected_full_path(&self) -> Option<PathBuf> {
        None
    }
    fn set_diff_view_mode(&mut self, _slot: DiffCacheSlot, mode: DiffViewMode) {
        self.orch_diff_view_mode = mode;
    }
    fn jump_to_diff_line(&mut self, full_path: PathBuf, line: usize, cx: &mut Context<Self>) {
        self.open_file_in_deck_preview(full_path, Some((line, line)), cx);
    }
}

impl Drop for Ws {
    fn drop(&mut self) {
        self.flush_persisted_state_without_window();
        let uid = self.window_uid;
        LocalMediaServer::release_window(uid);
        plat::destroy_preview_webview_for_window(uid);
        fw::release_all_draft_locks_for_window(uid);
        plat::release_macos_window_uid_tracking(uid);
        rt::flush_all_sessions_to_disk();
        let slot = self.coordinator.window_slot_id;
        reg_lock()
            .workspace_wins
            .retain(|(s, u, _)| *s != slot && *u != uid);
        self.coordinator.release_window_slot();
    }
}

impl Ws {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let c = SnailDockCoordinator::initialize().expect("init coordinator");
        Self::new_with_coord(c, window, cx)
    }
    pub fn new_with_detached_session(
        session_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let c = SnailDockCoordinator::initialize_detached_session(session_id)
            .unwrap_or_else(|_| SnailDockCoordinator::initialize().expect("init coordinator"));
        Self::new_with_coord(c, window, cx)
    }
    fns! {
        fn cfg(&self) -> &Settings { &self.coordinator.settings }
        fn cfg_mut(&mut self) -> &mut Settings { &mut self.coordinator.settings }
        fn tr(&self, k: &str) -> String { I18n::global().get(self.cfg().language, k).to_string() }
        fn trf(&self, k: &str, a: &[&str]) -> String { I18n::global().format(self.cfg().language, k, a) }
        fn toast(&mut self, msg: impl Into<String>) { self.coordinator.show_toast(msg); }
        fn toast_n(&mut self, msg: impl Into<String>, cx: &mut Ctx) { self.toast(msg); cx.notify(); }
        fn toast_res(&mut self, r: Result<String, String>) { let (Ok(m) | Err(m)) = r; self.toast(m); }
        fn stop_n(cx: &mut Ctx) { cx.stop_propagation(); cx.notify(); }
        fn save(&mut self) { self.coordinator.save_settings(); }
        fn active_pty(&self) -> Option<&Arc<snaildock_terminal::PtyTerminal>> { self.coordinator.active_session().and_then(|s| s.live_pty()) }
        fn return_to_workspace(&mut self) { (self.route, self.active_input_surface, self.split_focused_pane) = (MR::Workspace, Some(IS::Terminal), SplitPaneFocus::Agent); }
        fn notify_terminal_or_all(&self, cx: &mut Ctx) { when!(self.effective_input_surface() == IS::Terminal && matches!(self.route, MR::Workspace | MR::SplitWorkspace | MR::MissionControl) => self.notify_terminal_only(cx); else => cx.notify()); }
        fn sync_displayed_pty_version(&mut self, vis: bool) -> bool { ret!(!vis => false); let cur = self.displayed_pty_version_sum(); replace(&mut self.last_pty_version, cur) != cur }
        fn guard_worktree_busy(&mut self, cx: &mut Ctx) -> bool { when!(self.bg_ops.worktree_busy => self.toast_n("⏳ 另一个 Worktree 操作正在后台执行中，请稍候…", cx); return true); false }
    }
    fn spawn_bg<T: Send + 'static>(
        cx: &mut Ctx,
        work: impl FnOnce() -> T + Send + 'static,
        done: impl FnOnce(&mut Self, T, &mut Ctx) + 'static,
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

    fn new_with_coord(mut c: SnailDockCoordinator, w: &mut Window, cx: &mut Ctx) -> Self {
        let (fh, wake_rx) = (cx.focus_handle(), c.take_ui_wake_receiver());
        w.focus(&fh);
        let prim = c.window_slot_id == 1;
        let show_ob = prim && !c.settings.welcome_completed;
        let def_par = c
            .settings
            .new_project_parent_dir
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or_else(|| {
                dirs::home_dir()
                    .unwrap_or_else(|| PathBuf::from("/tmp"))
                    .join("projects")
                    .to_string_lossy()
                    .into_owned()
            });
        let ([_, _, bw, bh], fs) = (br(w.bounds()), w.is_fullscreen());
        let (rw, rh) = (bw.max(320.0), bh.max(240.0));
        let (iw, ih, uid) = (rw.max(1100.0), rh.max(600.0), next_window_uid());
        plat::bind_macos_window_uid_with_size_hint(uid, w.is_window_active(), rw, rh);
        let disp = plat::cached_window_display_snapshot(uid);
        let (sw, sh) = sel!(disp.screen_width > 100.0 && disp.screen_height > 100.0 => (disp.screen_width, disp.screen_height); (iw, ih));
        let sp_fs = plat::is_split_view_tiled_fullscreen(fs, bw as f64, sw as f64);
        let def_ai = AK::AI_AGENTS
            .into_iter()
            .find(|&k| c.agent_statuses.iter().any(|s| s.kind == k && s.installed))
            .unwrap_or(AK::Agy);
        when!(prim && c.reattached_mux_count > 0 => {
            let (cnt, en) = (c.reattached_mux_count, c.settings.language == Language::En);
            c.show_toast(sel!(en => format!("✓ Reattached {cnt} live terminal session(s) from snaildock-muxd"); format!("✓ 已从 snaildock-muxd 无缝接管 {cnt} 个活跃终端会话")));
        });
        let g_res = |g: &WindowGeometry| {
            (g.fullscreen || g.maximized).then(|| (g.fullscreen, g.maximized, now()))
        };
        let pend_res = if prim {
            g_res(&c.settings.window_geometry)
        } else {
            None
        };
        let wb_sub = cx.observe_window_bounds(w, |v, w, cx| {
            when!(w.is_window_active() => plat::bind_macos_window_uid_to_key_window(v.window_uid); v.win_track.last_display_env_epoch = 0);
            v.capture_window_geometry_from_window(w, cx, false);
        });
        let wk = cx.entity().downgrade();
        let sb_v = cx.new(|_| SidebarChromeView {
            workspace: wk.clone(),
        });
        let st_v = cx.new(|_| StatuslineChromeView {
            workspace: wk.clone(),
        });
        let tm_v = cx.new(|_| TerminalStageView {
            workspace: wk.clone(),
        });
        let deck_v = cx.new(|cx| {
            ProjectDeckView::new(uid, DeckHost::EmbeddedWorkspace(wk), None, (iw, ih), cx)
        });
        let deck_lb = cx.new(|_| DeckLightboxOverlay::new(deck_v.downgrade()));
        let mut prev_deck_overlay = (None::<(String, Instant)>, false, None::<InputSurfaceId>);
        cx.observe(&deck_v, move |_, deck, cx| {
            let cur = {
                let d = deck.read(cx);
                (d.active_toast(), d.has_lightbox(), d.active_input_surface)
            };
            if prev_deck_overlay != cur {
                prev_deck_overlay = cur;
                cx.notify();
            }
        })
        .detach();
        let (sb_c, st_c, tm_c, me) = (sb_v.clone(), st_v.clone(), tm_v.clone(), cx.entity());
        App::observe(cx, &me, move |ws, app| {
            if ws.read(app).sidebar_anim_tick_only {
                tm_c.update(app, |_, cx| cx.notify());
            } else {
                seq!(
                    sb_c.update(app, |_, cx| cx.notify());
                    st_c.update(app, |_, cx| cx.notify());
                    tm_c.update(app, |_, cx| cx.notify())
                );
            }
        })
        .detach();
        let t0 = now();
        let ob_dir = Path::new(&def_par)
            .join("my-ai-workspace")
            .to_string_lossy()
            .into_owned();
        let init_ui_restore = c.settings.workspace_ui.clone();
        let mut this = Self {
            hot_update: HotUpdateWindowState {
                preparing: false,
                last_seen_update_rev: upd_lock().rev,
                next_auto_update_check_at: t0 + secs(10),
                next_auto_install_retry_at: t0 + secs(10),
                background_since: None,
                silent_shell_relaunch_dispatched_for: None,
                first_frame_painted: Default::default(),
            },
            win_track: WindowTrackState {
                window_active: w.is_window_active(),
                window_occluded: false,
                closing_window: false,
                deferred_fullscreen_until_active: false,
                shell_deferred_fullscreen_guard: false,
                deferred_maximize_until_active: false,
                fullscreen_restore_done: !matches!(pend_res, Some((true, _, _))),
                fullscreen_restore_degraded: false,
                degraded_windowed_bounds: None,
                last_occlusion_epoch: plat::macos_occlusion_epoch(),
                last_display_env_epoch: plat::macos_display_env_epoch(),
                cached_display_key: disp.display_key,
                cached_display_uuid: disp.display_uuid,
                last_captured_bounds_key: None,
                last_pty_resize_key: None,
                pending_restore_window_mode: pend_res,
            },
            bg_ops: WorkspaceBgOpsState {
                dashboard_due: Some(t0),
                dashboard_totals_dirty: true,
                ..Default::default()
            },
            window_uid: uid,
            recent_sessions_rev: 1,
            anim_tick: 0,
            last_pty_version: 0,
            orch_pr_diff_rev: 1,
            sidebar_hidden: false,
            sidebar_transition: SidebarTransition::uninitialized(),
            sidebar_anim_tick_only: false,
            show_system_popover: false,
            show_telemetry_popover: false,
            show_app_menu_popover: false,
            app_menu_show_shortcuts: false,
            show_checklist_popover: false,
            dragging_sidebar_splitter: false,
            dragging_split_workspace_splitter: false,
            split_focused_pane: SplitPaneFocus::Agent,
            split_stage_bounds: Default::default(),
            sidebar_snap_preview: false,
            can_jump_back_attention: false,
            is_window_fullscreen: fs,
            is_window_split_view_fullscreen: sp_fs,
            needs_focus: false,
            cursor_blink_on: true,
            terminal_find_open: false,
            term_is_selecting: false,
            term_mouse_captured: false,
            term_cmd_hover_link: false,
            prompt_search_scope_current_project: false,
            new_project_open_existing_mode: false,
            dashboard_search_focused: false,
            dashboard_show_coverage_notes: false,
            sidebar_splitter_menu: None,
            radial_launcher_anchor: None,
            term_context_menu: None,
            sidebar_project_menu: None,
            sidebar_session_menu: None,
            clear_history_confirm_project: None,
            dragging_sidebar_project: None,
            radial_launcher_project: None,
            pending_multiline_paste: None,
            modal_target_session_id: None,
            active_orchestration_board_run_id: None,
            selected_orchestration_pr_id: None,
            active_orchestration_pr_for_comment: None,
            dashboard_day_override: None,
            dashboard_agent_filter: None,
            dashboard_account_filter: None,
            dashboard_project_filter: None,
            dashboard_model_filter: None,
            dashboard_pricing_popover_model: None,
            dashboard_hovered_trend_bar: None,
            expanded_recent_projects: Default::default(),
            dismissed_recent_projects: Default::default(),
            orch_pr_approving: Default::default(),
            last_window_width: iw,
            last_window_height: ih,
            last_screen_width: sw,
            last_screen_height: sh,
            measured_char_width: 8.1,
            term_scroll_accum_y: 0.0,
            active_input_bounds: Default::default(),
            term_canvas_bounds: Default::default(),
            matrix_stage_bounds: Default::default(),
            ime_marked_text: Default::default(),
            cursor_blink_epoch: t0,
            terminal_find_buf: TextInputBuffer::new_single_line(""),
            palette_buf: TextInputBuffer::new_single_line(""),
            prompt_search_buf: TextInputBuffer::new_single_line(""),
            modal_primary_buf: TextInputBuffer::new_single_line(""),
            new_project_parent_buf: TextInputBuffer::new_single_line(def_par),
            onboarding_dir_buf: TextInputBuffer::new_single_line(ob_dir),
            dashboard_search_buf: TextInputBuffer::new_single_line(""),
            terminal_find_match_idx: 0,
            palette_selected_idx: 0,
            prompt_search_selected_idx: 0,
            prompts_limit: 30,
            dashboard_page: 0,
            term_selection_anchor: None,
            term_selection_end: None,
            palette_scroll_handle: ScrollHandle::new(),
            prompt_search_scroll_handle: UniformListScrollHandle::new(),
            modal_selected_agent: def_ai,
            onboarding_selected_agent: def_ai,
            onboarding_step: 1,
            orch_diff_view_mode: DiffViewMode::Split,
            dashboard_heatmap_bounds: Default::default(),
            dashboard_trend_bounds: Default::default(),
            sidebar_chrome: sb_v,
            statusline_chrome: st_v,
            terminal_stage_view: tm_v,
            deck_view: deck_v,
            deck_lightbox_overlay: deck_lb,
            last_workspace_ui_restore: init_ui_restore,
            focus_handle: fh,
            coordinator: c,
            route: MR::Workspace,
            active_drawer: None,
            active_modal: show_ob.then_some(AM::Onboarding),
            settings_window: None,
            recent_sidebar_tab: Default::default(),
            cached_recent_native_sessions: Default::default(),
            _window_bounds_sub: wb_sub,
            active_input_surface: None,
            input_bounds_map: Default::default(),
            dragging_text_input: None,
            ime_marked_selection_utf16: None,
            terminal_matches: Default::default(),
            term_hover_link_cache: None,
            term_hover_token: None,
            term_paint_cache: Default::default(),
            theme_preview_override: None,
            prompt_search_result: Default::default(),
            matrix_state: Default::default(),
            modal_handoff_scope: HandoffScope::RecentRecommended,
            orch_pr_diff_cache: Default::default(),
            orch_pr_diff_errors: Default::default(),
            orch_pr_diff_loading: Default::default(),
            diff_cache: Default::default(),
            prompts_drawer_cache: Default::default(),
            palette_items_cache: Default::default(),
            sidebar_cache: Default::default(),
            new_project_path_probe_cache: Default::default(),
            pending_worktree_trust: None,
            pending_worktree_merge: None,
            pending_worktree_close: None,
            shown_pending_plan_identity: None,
            orchestration_review_comments: Default::default(),
            orchestration_merge_strategy: None,
            dragging_matrix_splitter: None,
            prompts_expanded_indices: Default::default(),
            dashboard_period: DashboardPeriod::Overview,
            dashboard_metric: DashboardMetric::Tokens,
            dashboard_open_dropdown: None,
            dashboard_dist_tab: DashboardDistTab::Project,
            dashboard_trend_group: DashboardTrendGroup::Composition,
            dashboard_sort_mode: DashboardSortMode::Recent,
            dashboard_detail_tab: DashboardDetailTab::Sessions,
            dashboard_hovered_heatmap_day: None,
            dashboard_rows: Default::default(),
            dashboard_snapshot: Default::default(),
        };
        this.sync_native_menus(cx);
        spawn_cx!(cx => |_w, cx| cx.background_executor().timer(ms(180)).await; let _ = cx.update(|_| plat::apply_macos_native_menu_polish()););
        if prim && this.cfg().restore_workspace && !show_ob {
            let ui_st = this.cfg().workspace_ui.clone();
            this.apply_restored_workspace_ui_state(&ui_st, cx);
        }
        when!(prim => {
            let wk = cx.entity().downgrade();
            w.on_window_should_close(cx, move |w, cx| { let _ = wk.update(cx, |v, cx| { v.flush_persisted_state_with_window(w, cx); v.win_track.closing_window = true; }); true })
        });
        cx.observe_window_activation(w, |v, w, cx| {
            v.win_track.window_active = w.is_window_active();
            when!(v.win_track.window_active => {
                v.hot_update.background_since = None;
                plat::bind_macos_window_uid_to_key_window(v.window_uid);
                seq!(v.win_track.last_display_env_epoch = 0; v.win_track.last_occlusion_epoch = 0);
                if take(&mut v.win_track.shell_deferred_fullscreen_guard) {
                    // Tier 1 Shell (`host_macos.rs`) already dispatches `toggleFullScreen:` on
                    // `windowDidBecomeKey:`. Hold the geometry grace window without double-toggling.
                    if !w.is_fullscreen() {
                        v.win_track.pending_restore_window_mode = Some((true, false, now()));
                    }
                } else if take(&mut v.win_track.deferred_fullscreen_until_active) {
                    v.win_track.deferred_maximize_until_active = false;
                    when!(!w.is_fullscreen() => {
                        seq!(
                            v.win_track.pending_restore_window_mode = Some((true, false, now()));
                            v.win_track.fullscreen_restore_done = false;
                            v.win_track.fullscreen_restore_degraded = false;
                            v.win_track.degraded_windowed_bounds = None
                        );
                        if_some!(h = workspace_handle_for_uid(v.window_uid) => {
                            cx.defer(move |cx| sched_deferred_fs_restore(h, cx));
                        } else {
                            when!(plat::macos_request_window_enter_fullscreen(v.window_uid, true) == 0 => {
                                plat::macos_prepare_app_for_fullscreen_restore();
                                w.toggle_fullscreen();
                            });
                        });
                    });
                } else if take(&mut v.win_track.deferred_maximize_until_active) && !w.is_fullscreen() && !w.is_maximized() {
                    seq!(v.win_track.pending_restore_window_mode = Some((false, true, now())); w.zoom_window());
                }
                if_some!(st = v.settings_window.clone() => st.update(cx, |s, cx| s.refresh_settings_probes_async(cx)));
            });
            let active = v.win_track.window_active;
            v.deck_view.update(cx, |d, _| d.set_window_active(active));
            seq!(v.refresh_cached_display_and_occlusion(); v.reset_cursor_blink(); cx.notify());
        }).detach();
        let on_app = |v: &mut Self, _: &mut Window, cx: &mut Ctx| {
            v.deck_view.update(cx, |_, cx| cx.notify());
            seq!(v.refresh_cached_display_and_occlusion(); cx.notify())
        };
        cx.observe_window_appearance(w, on_app).detach();
        if_some!(rx = wake_rx => spawn_cx!(cx => |wk, cx| {
            let mut last = now() - ms(16);
            while rx.recv().await.is_ok() {
                let dt = last.elapsed();
                if dt < ms(8) { Timer::after(ms(8) - dt).await; while rx.try_recv().is_ok() {} }
                last = now();
                if wk.update(cx, |v, cx| v.handle_ui_wake_tick(cx)).is_err() { break; }
            }
        }));
        spawn_cx!(cx => |wk, cx| {
            let (mut n, mut prev_sync, mut sleep, mut last_sys) = (0u64, true, ms(60), now() - ms(1200));
            loop {
                Timer::after(sleep).await;
                n = n.wrapping_add(1);
                let Ok(next) = wk.update(cx, |v, cx| v.maint_tick(n, &mut prev_sync, &mut last_sys, cx)) else { break };
                sleep = next;
            }
        });
        this
    }

    fn handle_ui_wake_tick(&mut self, cx: &mut Ctx) {
        self.refresh_cached_display_and_occlusion();
        let hub = self.coordinator.pull_from_hub_if_newer();
        when!(hub => self.win_track.last_captured_bounds_key = None);
        let ctl = self.coordinator.poll_ctl_requests();
        ret!(self.is_effectively_occluded());
        let in_term = matches!(
            self.route,
            MR::Workspace | MR::SplitWorkspace | MR::MissionControl
        );
        let pty_vis = !self.is_stage_covered_by_overlay(cx) && in_term;
        let pty_chg = self.sync_displayed_pty_version(pty_vis);
        let act = self
            .coordinator
            .active_session()
            .filter(|s| s.effective_agent_kind() == AK::Shell);
        let osc = act.and_then(|s| s.live_pty()).and_then(|p| p.osc_cwd());
        let cwd_chg = replace(&mut self.bg_ops.last_chrome_osc_cwd, osc.clone()) != osc;
        when!(hub || ctl || cwd_chg => cx.notify(); else => when!(pty_chg => when!(in_term => self.notify_terminal_only(cx); else => cx.notify())));
    }

    fn maint_tick(&mut self, n: u64, ps: &mut bool, ls: &mut Instant, cx: &mut Ctx) -> Duration {
        let was_occ = self.is_effectively_occluded();
        self.refresh_cached_display_and_occlusion();
        let occ = self.is_effectively_occluded();
        let met_vis = self.cfg().statusline.show_system_metrics && !occ;
        let pop_live = self.show_system_popover && self.win_track.window_active && !occ;
        let sample_sys = met_vis && ls.elapsed() >= ms(sel!(pop_live => 240; 1080));
        when!(sample_sys => *ls = now());
        let c = &mut self.coordinator;
        seq!(c.set_window_activity_state(self.win_track.window_active, !occ); c.metrics.set_metrics_visible(met_vis); c.metrics.set_network_monitoring_active(pop_live));
        let mut chg = c.tick(sample_sys)
            | self.poll_hot_update_and_work_ready(cx)
            | self
                .deck_view
                .update(cx, |d, _| d.coordinator.expire_toast_if_needed());
        if crate::remote_hooks::is_remote_worker_mode() {
            chg |= self.sync_remote_handoff_mirror_and_apply(cx);
        }
        let pend = self.coordinator.pending_plan_approval_count();
        if pend > 0 && self.active_modal.is_none() {
            self.active_modal = Some(AM::OrchestrationPlanApproval);
            when!(self.active_input_surface != Some(IS::Terminal) => self.focus_input_surface(IS::Terminal));
            chg = true;
        } else if pend == 0 && self.active_modal == Some(AM::OrchestrationPlanApproval) {
            seq!(self.active_modal = None; self.shown_pending_plan_identity = None; chg = true);
        }
        for (_, title, body) in take(&mut self.coordinator.pending_notifications) {
            plat::send_macos_notification(&title, &body);
        }
        when!(self.bg_ops.pending_settings_save_at.is_some_and(|t| t.elapsed() >= ms(250)) => self.bg_ops.pending_settings_save_at = None; self.save());
        let now_sync = self.coordinator.usage_syncing.load(Relaxed);
        let sync_done = replace(ps, now_sync) && !now_sync;
        when!(sync_done => self.refresh_dashboard_cache());
        when!(!occ && (self.terminal_find_open || self.bg_ops.find_source.is_some()) => self.refresh_terminal_matches(cx));
        when!(!occ => self.poll_dashboard(cx));
        let cov = self.is_stage_covered_by_overlay(cx);
        let bg_vis = !occ && !cov && matches!(self.route, MR::Workspace | MR::SplitWorkspace);
        let pty_vis = !occ
            && !cov
            && matches!(
                self.route,
                MR::Workspace | MR::SplitWorkspace | MR::MissionControl
            );
        let pty_chg = self.sync_displayed_pty_version(pty_vis);
        let vis_run = || {
            self.coordinator
                .visible_sessions()
                .iter()
                .any(|s| s.effective_agent_kind() != AK::Shell && s.state.is_running())
        };
        let sb_spin =
            !occ && self.win_track.window_active && !self.sidebar_hidden && !cov && vis_run();
        when!(self.win_track.window_active && (bg_vis || sb_spin) && n.is_multiple_of(3) => self.anim_tick = self.anim_tick.wrapping_add(1));
        let next_b = !self.win_track.window_active
            || cursor_blink_visible_at(self.cursor_blink_epoch.elapsed());
        let blink_chg = replace(&mut self.cursor_blink_on, next_b) != next_b;
        let has_cur = !occ
            && self.win_track.window_active
            && (pty_vis || self.effective_input_surface() != IS::Terminal);
        let chrome = (was_occ && !occ) || chg || sync_done || (sb_spin && n.is_multiple_of(3));
        let stage = pty_chg || (blink_chg && has_cur);
        when!(!occ && (chrome || stage) => when!(!chrome => self.notify_terminal_or_all(cx); else => cx.notify()));
        let urg = self.bg_ops.pending_settings_save_at.is_some()
            || self.coordinator.pending_handoff_distill.is_some();
        let delay = sel!(urg || (self.win_track.window_active && !occ && sb_spin) => 60; sel!(occ => 500; sel!(!self.win_track.window_active => 250; 180)));
        ms(delay)
    }

    pub fn effective_input_surface(&self) -> InputSurfaceId {
        if let Some(m) = self.active_modal {
            return match m {
                AM::CommandPalette => IS::CommandPalette,
                AM::GlobalPromptSearch => IS::GlobalPromptSearch,
                AM::NewProject => {
                    sel!(self.active_input_surface == Some(IS::NewProjectParentDir) => IS::NewProjectParentDir; IS::ModalPrimary)
                }
                AM::RenameSession | AM::Handoff | AM::CrossReview => IS::ModalPrimary,
                AM::Onboarding if self.onboarding_step == 2 => IS::OnboardingWorkspaceDir,
                AM::OrchestrationBoard => IS::OrchestrationReviewComment,
                _ => IS::Terminal,
            };
        }
        ret!(self.route == MR::Dashboard && self.dashboard_search_focused => IS::DashboardSearch);
        sel!(
            (self.route == MR::Workspace
                || (self.route == MR::SplitWorkspace
                    && self.split_focused_pane == SplitPaneFocus::Agent))
                && self.terminal_find_open => IS::TerminalFind;
            IS::Terminal
        )
    }
    pub fn reset_cursor_blink(&mut self) {
        seq!(self.cursor_blink_epoch = now(); self.cursor_blink_on = true);
    }
    pub fn focus_input_surface(&mut self, surface: InputSurfaceId) {
        seq!(self.ime_marked_text.clear(); self.ime_marked_selection_utf16 = None; self.coordinator.set_active_session_ime_composing(false); self.reset_cursor_blink(); self.active_input_surface = Some(surface));
        when!(surface == IS::DashboardSearch => self.dashboard_search_focused = true);
    }
    fns! {
        fn resolve_orch_pr_id(&self) -> Option<String> { crate::orchestration::resolve_displayed_orchestration_pr_id(&self.coordinator.orchestration_store.runs, self.active_orchestration_board_run_id.as_deref(), self.selected_orchestration_pr_id.as_deref()) }
    }
    pub fn input_buffer_mut(&mut self, surface: InputSurfaceId) -> Option<&mut TextInputBuffer> {
        match surface {
            IS::Terminal => None,
            IS::CommandPalette => Some(&mut self.palette_buf),
            IS::GlobalPromptSearch => Some(&mut self.prompt_search_buf),
            IS::ModalPrimary => Some(&mut self.modal_primary_buf),
            IS::NewProjectParentDir => Some(&mut self.new_project_parent_buf),
            IS::OnboardingWorkspaceDir => Some(&mut self.onboarding_dir_buf),
            IS::DashboardSearch => Some(&mut self.dashboard_search_buf),
            IS::TerminalFind => Some(&mut self.terminal_find_buf),
            IS::OrchestrationReviewComment => {
                let id = self
                    .resolve_orch_pr_id()
                    .or_else(|| self.active_orchestration_pr_for_comment.clone())?;
                self.active_orchestration_pr_for_comment = Some(id.clone());
                Some(self.orchestration_review_comments.buffer_mut_for(&id))
            }
            IS::SettingsProxyUrl
            | IS::SettingsProxyBypass
            | IS::AccountLabel
            | IS::AccountDir
            | IS::AccountAlias
            | IS::DeckMarkdownFind
            | IS::DeckMarkdownEditor
            | IS::DeckGotoLine => None,
        }
    }
    pub fn sync_surface_single_line_scroll(&mut self, surface: InputSurfaceId, window: &Window) {
        let (b, fs, px_) = some_or!(self.input_bounds_map.get(&surface).copied());
        let w = (f32::from(b.size.width) - px_ * 2.0).max(24.0);
        if_some!(buf = self.input_buffer_mut(surface) => buf.sync_single_line_scroll(fs, w, window));
    }
    pub fn extend_text_input_drag_selection(&mut self, mouse_x: Pixels, window: &Window) {
        let d = some_or!(self.dragging_text_input);
        let [ox, _, bw, _] = br(self
            .input_bounds_map
            .get(&d.surface)
            .map_or(self.active_input_bounds, |x| x.0));
        let w = (bw - d.pad_x * 2.0).max(24.0);
        if_some!(buf = self.input_buffer_mut(d.surface) => {
            let rx = (f32::from(mouse_x) - ox - d.pad_x + buf.scroll_x).max(0.0);
            let idx = ti::hit_test_single_line_char_idx(buf.as_str(), d.font_size, rx, window);
            seq!(buf.set_selection_and_cursor(d.anchor_idx, idx); buf.sync_single_line_scroll(d.font_size, w, window))
        });
    }
    fn on_input_surface_mutated(&mut self, s: InputSurfaceId, cx: &mut Ctx) {
        match s {
            IS::CommandPalette => {
                seq!(self.palette_selected_idx = 0; self.theme_preview_override = None; self.reset_palette_scroll())
            }
            IS::GlobalPromptSearch => {
                seq!(self.prompt_search_selected_idx = 0; self.refresh_global_prompt_search(cx))
            }
            IS::DashboardSearch => {
                seq!(self.dashboard_page = 0; self.bg_ops.dashboard_due = Some(now() + ms(100)))
            }
            IS::TerminalFind => {
                seq!(self.bg_ops.find_jump = true; self.bg_ops.find_source = None; self.terminal_matches = Default::default(); self.refresh_terminal_matches(cx))
            }
            _ => {}
        }
    }

    pub fn detach_session_to_new_window(
        &mut self,
        session_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let c = &self.coordinator;
        when!(c.is_isolated_window() && c.visible_sessions().len() <= 1 && c.visible_projects().len() <= 1 => {
            let m = self.tr("session.alreadyStandaloneWindow"); return self.toast_n(m, cx)
        });
        let title = c
            .sessions
            .iter()
            .find(|s| s.id == session_id)
            .map(|s| s.display_title());
        open_detached_session_window(cx, session_id.to_string(), title, Some(window.bounds()));
        when!(self.coordinator.pull_from_hub_if_newer() => self.win_track.last_captured_bounds_key = None);
        cx.notify();
    }
    pub fn recheck_agents_async(&mut self, cx: &mut Context<Self>) {
        bg!(cx, SnailDockCoordinator::probe_agents_and_proxy_bg => |v, (st, px_), cx| {
            v.coordinator.apply_rechecked_agents(st, px_);
            if_some!(s = v.settings_window.clone() => s.update(cx, |s, cx| s.refresh_settings_probes_async(cx)));
            seq!(v.sync_native_menus(cx); v.toast("✓ 已重新检测五家 Agent CLI 状态"))
        });
    }
    fn run_wt_bg<T: Send + 'static>(
        &mut self,
        toast: &str,
        cx: &mut Ctx,
        work: impl FnOnce() -> T + Send + 'static,
        done: impl FnOnce(&mut Self, T, &mut Ctx) + 'static,
    ) {
        seq!(self.bg_ops.worktree_busy = true; self.toast_n(toast, cx));
        bg!(cx, work => |v, r, cx| { v.bg_ops.worktree_busy = false; done(v, r, cx); });
    }
    #[allow(clippy::too_many_arguments)]
    pub fn approve_orchestration_pr_async(
        &mut self,
        pr_id: String,
        comment: String,
        strategy: Option<WorktreeMergeMode>,
        expected_head_commit: String,
        expected_revision: u64,
        drafts: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        ret!(!self.orch_pr_approving.insert(pr_id.clone()));
        let job = ok_or!(self.coordinator.prepare_pr_approve_job(&pr_id, &comment, strategy, Some(&expected_head_commit), Some(expected_revision), drafts) => |e| self.orch_pr_approving.remove(&pr_id); self.toast_n(e, cx));
        self.toast_n("⏳ 正在后台校验并执行本地合入…", cx);
        let lk = self.coordinator.pr_approve_lock_handle();
        let did = job.pr_id.clone();
        let bg = cx.background_executor().spawn(async move {
            let out = rt::execute_pr_approve_git_bg(&job);
            (job, out)
        });
        spawn_cx!(cx => |wk, cx| {
            let (job, out) = bg.await;
            let next = ok_or!(wk.update(cx, |v, cx| match v.coordinator.apply_pr_approve_git_result(&job, out) {
                Ok(x) => Some(x),
                Err(e) => { v.orch_pr_approving.remove(&job.pr_id); v.toast_n(e, cx); None }
            }) => |_e| lk.lock().remove(&did));
            let (head, task) = some_or!(next);
            let wid = match &task { PrApproveCleanupTask::RemoveWorktree { wt } => Some(wt.worktree_id.clone()), _ => None };
            let cres = match task {
                PrApproveCleanupTask::None => Ok(()),
                t => cx.background_executor().spawn(async move { rt::run_pr_approve_cleanup_bg(t) }).await,
            };
            when!(wk.update(cx, |v, cx| {
                v.orch_pr_approving.remove(&job.pr_id);
                let msg = match v.coordinator.finalize_pr_approve_cleanup(&job.run_id, &job.pr_id, &job.comment, head, wid.as_deref(), cres) {
                    Ok(val) => {
                        v.orchestration_review_comments.clear_for(&job.pr_id);
                        val["cleanup_warning"].as_str().map_or_else(|| "✓ 已批准并完成本地合入与安全清理".into(), |w| format!("✓ 已本地合入（副本清理待重试：{w}）"))
                    }
                    Err(e) => e,
                };
                v.toast_n(msg, cx);
            }).is_err() => lk.lock().remove(&did));
        });
    }
    fn run_wt_rec_bg<T: Send + 'static>(
        &mut self,
        wt_id: &str,
        toast: &str,
        cx: &mut Ctx,
        pre: impl FnOnce(&mut Self),
        work: impl FnOnce(&mut dom::SessionWorktreeRecord) -> T + Send + 'static,
        done: impl FnOnce(&mut Self, dom::SessionWorktreeRecord, T, &mut Ctx) + 'static,
    ) {
        ret!(self.guard_worktree_busy(cx));
        let rec = self.coordinator.clone_worktree_record(wt_id);
        pre(self);
        let mut wt = ok_or!(rec => |e| self.toast_n(e, cx));
        wt_bg!(self, toast, cx, move || { let r = work(&mut wt); (wt, r) } => |v, (uwt, r), cx| done(v, uwt, r, cx));
    }
    pub fn enter_worktree_for_project(
        &mut self,
        repo_path: &str,
        agent_kind: AgentKind,
        slug: &str,
        cx: &mut Context<Self>,
    ) {
        ret!(self.guard_worktree_busy(cx));
        let (dir, repo, slug, tr) = (
            self.coordinator.storage_data_dir(),
            repo_path.to_string(),
            slug.to_string(),
            self.coordinator.trusted_worktree_configs.clone(),
        );
        wt_bg!(self, "⏳ 正在后台创建隔离 Worktree…", cx, move || rt::prepare_new_worktree_in_background(&dir, &repo, &slug, None, &tr) => |v, res, cx| {
            let (psid, rec, untrusted, dirty) = ok_or!(res => |e| v.toast(e));
            let (br, wid) = (rec.branch_name.clone(), rec.worktree_id.clone());
            let _ = ok_or!(v.coordinator.attach_prepared_worktree_session(psid, rec, agent_kind, None, true) => |e| v.toast(e));
            v.route = MR::Workspace;
            v.deck_view.update(cx, |d, cx| {
                d.deck_project_override = None;
                d.deck_focus_dir = None;
                d.refresh_deck_files();
                cx.notify();
            });
            v.toast(sel!(dirty > 0 => format!("✓ 已创建 Worktree {br}（主仓 {dirty} 个未提交改动保持原位，未自动搬运）"); format!("✓ 已创建隔离 Worktree {br}")));
            if_some!(manifest = untrusted => seq!(v.pending_worktree_trust = Some(PendingWorktreeTrust { worktree_id: wid, manifest }); v.active_modal = Some(AM::WorktreeTrustConfig)));
        });
    }
    pub fn sync_session_worktree_async(
        &mut self,
        worktree_id: String,
        reopen_merge_modal: bool,
        cx: &mut Context<Self>,
    ) {
        let wid = worktree_id.clone();
        self.run_wt_rec_bg(&wid, "⏳ 正在后台执行同步变基…", cx, |_| {}, rt::sync_worktree_rebase, move |v, uwt, res, cx| {
            v.coordinator.apply_updated_worktree_record(uwt, false);
            match res {
                Ok(_) if reopen_merge_modal => seq!(v.toast("✓ 同步变基完成，正在刷新合入计划…"); v.open_worktree_merge_modal(&worktree_id, cx)),
                Ok(h) => v.toast(format!("✓ 已变基同步至目标分支 ({})", &h[..h.len().min(7)])),
                Err(e) => v.toast(e),
            }
        });
    }
    pub fn trust_and_run_worktree_config_async(
        &mut self,
        worktree_id: String,
        manifest: WorktreeConfigManifest,
        cx: &mut Context<Self>,
    ) {
        let p = ok_or!(self.coordinator.mark_worktree_config_trusted(&worktree_id, &manifest) => |e| self.toast_n(e, cx));
        self.toast_n("⏳ 已保存信任，正在后台执行 Worktree 初始化脚本…", cx);
        let cmds = manifest.setup_commands;
        bg!(cx, move || rt::run_worktree_setup_commands(&p, &cmds) => |v, r, _| v.toast_res(r.map(|o| format!("✓ 已信任并执行 {} 条 Worktree 初始化命令", o.len()))));
    }
    pub fn abandon_session_worktree_async(
        &mut self,
        session_id: String,
        worktree_id: String,
        cx: &mut Context<Self>,
    ) {
        self.run_wt_rec_bg(&worktree_id, "⏳ 正在后台清理 Worktree 副本…", cx, move |v| v.coordinator.close_session(&session_id), |wt| rt::remove_managed_worktree_forced(wt, true), |v, uwt, r, _| {
            seq!(v.coordinator.apply_updated_worktree_record(uwt, r.is_ok()); v.toast_res(r.map(|()| "✓ 已放弃并彻底清理 Worktree".into())));
        });
    }
    fn open_wt_merge(&mut self, wt_id: &str, toast_ref: bool, cx: &mut Ctx) {
        let prev = self
            .pending_worktree_merge
            .as_ref()
            .filter(|p| p.worktree_id == wt_id)
            .map(|p| (p.selected_mode, p.auto_stash_main));
        let unsaved: Vec<String> = self
            .dirty_deck_draft_summary(cx)
            .map(|(p, _)| p.to_string_lossy().into_owned())
            .into_iter()
            .collect();
        let inputs = ok_or!(self.coordinator.collect_worktree_merge_plan_inputs(wt_id, unsaved) => |e| self.toast_n(e, cx));
        let wid = wt_id.to_string();
        self.bg_ops.worktree_merge_modal_gen = self.bg_ops.worktree_merge_modal_gen.wrapping_add(1);
        let rgen = self.bg_ops.worktree_merge_modal_gen;
        when!(toast_ref => self.toast_n("⏳ 正在后台重新检查合入条件…", cx));
        bg!(cx, move || { let (r, c, p, d) = inputs; rt::prepare_worktree_merge_plan(&r, c, p, d) } => |v, res, _| {
            ret!(v.bg_ops.worktree_merge_modal_gen != rgen);
            let plan = ok_or!(res => |e| v.toast(e));
            use {WorktreeMergeBlocker as B, WorktreeMergeMode as M};
            let mode = prev.map_or(plan.recommended_mode, |(m, _)| sel!(m == M::FastForward && plan.behind_commits > 0 => plan.recommended_mode; m));
            let dirty = plan.blockers.iter().any(|b| matches!(b, B::MainRepoDirty { .. }));
            let stash = prev.is_some_and(|(_, st)| st && dirty);
            let blocking = plan.ahead_commits == 0 || plan.blockers.iter().any(|b| match b {
                B::MainRepoDirty { .. } => !stash, B::WorktreeDirty { .. } | B::UnsavedMarkdownDraft { .. } => true,
                B::TargetBranchDiverged { .. } => mode == M::FastForward, _ => false,
            });
            let commit_message = plan.suggested_commit_message.clone();
            seq!(v.pending_worktree_merge = Some(PendingWorktreeMerge { worktree_id: wid, plan, selected_mode: mode, commit_message, auto_stash_main: stash }); v.active_modal = Some(AM::WorktreeMerge));
            when!(toast_ref => v.toast(sel!(blocking => "↻ 已重新检查合入条件，仍存在待处理项"; "✓ 安全检查已通过，现在可以执行本地合入")));
        });
    }
    pub fn open_worktree_merge_modal(&mut self, worktree_id: &str, cx: &mut Context<Self>) {
        self.open_wt_merge(worktree_id, false, cx);
    }
    pub fn refresh_worktree_merge_modal(&mut self, worktree_id: &str, cx: &mut Context<Self>) {
        self.open_wt_merge(worktree_id, true, cx);
    }
    pub fn execute_pending_worktree_merge(&mut self, cleanup_after: bool, cx: &mut Context<Self>) {
        ret!(self.guard_worktree_busy(cx));
        let pend = some_or!(self.pending_worktree_merge.take());
        let mut wt = ok_or!(self.coordinator.clone_worktree_record(&pend.worktree_id) => |e| self.pending_worktree_merge = Some(pend); self.toast_n(e, cx));
        when!(self.active_modal == Some(AM::WorktreeMerge) => self.active_modal = None);
        let (mode, msg, stash) = (
            pend.selected_mode,
            pend.commit_message.clone(),
            pend.auto_stash_main,
        );
        wt_bg!(self, "⏳ 正在后台执行本地合入…", cx, move || {
            let r = rt::execute_local_worktree_merge_with_options(&mut wt, mode, &msg, None, stash).map(|(h, sw)| {
                let mut ws: Vec<String> = sw.into_iter().collect();
                let cl = cleanup_after && match rt::remove_managed_worktree(&mut wt, true) { Ok(()) => true, Err(e) => { ws.push(e); false } };
                (h, (!ws.is_empty()).then(|| ws.join("；")), cl)
            });
            (wt, r)
        } => |v, (uwt, res), cx| {
            let (h, warn, cl) = ok_or!(res => |e| v.pending_worktree_merge = Some(pend); v.active_modal = Some(AM::WorktreeMerge); v.toast(e));
            v.coordinator.apply_updated_worktree_record(uwt, cl);
            let sh = &h[..h.len().min(7)];
            when!(cleanup_after => {
                let ids: Vec<String> = v.coordinator.sessions.iter().filter(|s| s.worktree_id.as_deref() == Some(pend.worktree_id.as_str())).map(|s| s.id.clone()).collect();
                for sid in ids { v.coordinator.close_session(&sid); }
            });
            v.refresh_deck_files(cx);
            v.toast(if let Some(w) = warn { format!("⚠ 本地合入 ({sh}) 完成：{w}") }
                else if cleanup_after { format!("✓ 已本地合入 ({sh}) 并清理 Worktree 副本") }
                else { format!("✓ 已本地合入 ({sh})，副本暂留供确认") });
            v.active_modal = None;
        });
    }

    pub fn close_session_and_sync(&mut self, session_id: &str, cx: &mut Context<Self>) {
        self.coordinator.close_session(session_id);
        if self.route == MR::SplitWorkspace {
            self.sync_split_deck_root_to_active_session(cx);
        }
    }

    pub fn request_close_session(&mut self, session_id: &str, cx: &mut Context<Self>) {
        if let Some((worktree_id, branch_name)) = self
            .coordinator
            .is_last_live_member_of_active_worktree(session_id)
        {
            seq!(self.pending_worktree_close = Some(PendingWorktreeClose { session_id: session_id.into(), worktree_id, branch_name, confirm_abandon: false }); self.active_modal = Some(AM::WorktreeClose));
        } else if !self
            .coordinator
            .busy_reasons_for_session_id(session_id)
            .is_empty()
        {
            seq!(self.modal_target_session_id = Some(session_id.into()); self.active_modal = Some(AM::ConfirmCloseSession));
        } else {
            self.close_session_and_sync(session_id, cx);
        }
        cx.notify();
    }
    pub fn request_quit_app(&mut self, cx: &mut Context<Self>) {
        let dm = self.dirty_deck_draft_summary(cx);
        let dirty = dm.as_ref().map(|(p, cf)| (p.as_path(), *cf));
        when!(!self.coordinator.busy_sessions_snapshot(dirty).is_empty() || !self.coordinator.sessions.is_empty() => self.active_modal = Some(AM::ConfirmQuitApp); return cx.notify());
        seq!(self.flush_persisted_state_without_window(); flush_other_window_states(self.window_uid, cx); mark_app_shutting_down(); rt::shutdown_all_sessions_and_muxd(); plat::clear_instance_lock(); cx.quit());
    }
    fns! {
        fn route_to_handoff_str(r: MainRoute) -> &'static str { match r { MR::Workspace => "terminal", MR::MissionControl => "mission_control", MR::ProjectDeck => "project_files", MR::SplitWorkspace => "split_workspace", MR::Dashboard => "dashboard" } }
        fn route_from_handoff_str(s: &str) -> MainRoute { match s { "mission_control" => MR::MissionControl, "project_files" => MR::ProjectDeck, "split_workspace" => MR::SplitWorkspace, "dashboard" => MR::Dashboard, _ => MR::Workspace } }
    }

    pub fn available_newer_hot_update(&self) -> Option<AvailableHotUpdate> {
        available_newer_hot_update_for(&self.coordinator)
    }
    pub fn update_ui_snapshot(&self) -> UpdateUiSnapshot {
        shared_update_ui_snapshot(&self.coordinator)
    }
    pub fn set_scheduled_update_check_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.cfg_mut().auto_check_updates = enabled;
        when!(enabled => self.hot_update.next_auto_update_check_at = now() + secs(600); else => self.cfg_mut().auto_install_updates = false);
        seq!(self.save(); cx.notify());
    }
    pub fn set_auto_install_updates_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.cfg_mut().auto_install_updates = enabled;
        when!(enabled => seq!(self.cfg_mut().auto_check_updates = true; with_upd(|s| seq!(s.failed_auto_update_version = None; s.cached_local_hot_update = None)); self.hot_update.next_auto_install_retry_at = now()));
        self.save();
        when!(enabled => if_some!(u = self.available_newer_hot_update() => self.try_apply_hot_update(u, true, cx)));
        cx.notify();
    }
    pub fn apply_available_hot_update(&mut self, cx: &mut Context<Self>) {
        upd_lock().cached_local_hot_update = None;
        let u = some_or!(self.available_newer_hot_update());
        with_upd(|s| seq!(s.failed_auto_update_version = None; s.last_error = None));
        self.try_apply_hot_update(u, false, cx);
    }
    fns! {
        fn start_tier2_stage_and_upgrade(
            &mut self,
            stg: PathBuf,
            ver: String,
            auto: bool,
            cleanup_dir: Option<PathBuf>,
            signed_manifest: Option<SignedManifestPair>,
            allow_dev_resign: bool,
            cx: &mut Ctx,
        ) -> bool {
            let Some(cb) = crate::remote_hooks::remote_ui_callbacks() else {
                return false;
            };
            let busy = self.hot_update.preparing || {
                let s = upd_lock();
                s.downloading || s.preparing || s.tier2_upgrade_inflight.is_some()
            };
            when!(busy => {
                when!(!auto => self.toast_n("无感热更新正在后台准备中，原窗口可继续正常操作…", cx));
                if let Some(dir) = cleanup_dir {
                    let _ = std::fs::remove_dir_all(dir);
                }
                return false;
            });
            let data_dir = self.coordinator.storage_data_dir().to_path_buf();
            let requested_mono_ms = plat::monotonic_ms();
            let tx_id = format!("upd-{}-{}", std::process::id(), requested_mono_ms);
            let tx_id_bg = tx_id.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            self.hot_update.preparing = true;
            with_upd(|s| {
                s.preparing = true;
                s.pending_tier2_stage_rx = Some(rx);
                s.tier2_upgrade_inflight = None;
                s.active_version = Some(ver.clone());
                s.last_error = None;
                s.recovery_required = None;
            });
            self.toast_n(format!("正在应用无感热更新 v{ver}（原窗口完全不受影响）…"), cx);
            spawn_thread("snaildock-tier2-stage", move || {
                let signed_ref = signed_manifest
                    .as_ref()
                    .map(|(b, s)| (b.as_slice(), s.as_str()));
                let res = rt::stage_immutable_release_slot_with_signed_manifest(
                    &data_dir,
                    &stg,
                    &ver,
                    signed_ref,
                    allow_dev_resign,
                );
                if let Some(dir) = cleanup_dir {
                    let _ = std::fs::remove_dir_all(dir);
                }
                let out = match res {
                    Ok((_slot_name, slot_dir, manifest)) => {
                        let _ = crate::remote_hooks::take_standby_restored();
                        cb.request_hot_upgrade_with_tx(
                            tx_id_bg.clone(),
                            slot_dir.to_string_lossy().into_owned(),
                            manifest,
                            false,
                        );
                        Ok(())
                    }
                    Err(e) => {
                        eprintln!("[snaildock-ui-worker] remote stage failed: {e}");
                        Err(e.to_string())
                    }
                };
                let _ = tx.send((auto, tx_id_bg, ver, requested_mono_ms, out));
            });
            true
        }
        fn start_direct_offline_install(
            &mut self,
            staging_app: PathBuf,
            ver: String,
            cleanup_dir: Option<PathBuf>,
            cx: &mut Ctx,
        ) -> bool {
            let busy = self.hot_update.preparing || {
                let s = upd_lock();
                s.downloading || s.preparing || s.tier2_upgrade_inflight.is_some()
            };
            ret!(!self.guard_upd_start(busy, false, "更新包正在后台准备中…", cx) => false);
            let target_app = target_app_bundle();
            self.flush_persisted_state_without_window();
            flush_other_window_states(self.window_uid, cx);
            rt::prepare_hot_detach_all("direct-offline-install", 300);
            if let Err(e) = plat::spawn_detached_offline_bundle_installer(
                std::process::id(),
                &staging_app,
                &target_app,
                &ver,
                cleanup_dir.as_deref(),
                true,
            ) {
                self.toast_n(format!("启动离线安装更新失败：{e}"), cx);
                return false;
            }
            mark_app_shutting_down();
            plat::clear_instance_lock();
            cx.quit();
            true
        }
        fn try_apply_hot_update(&mut self, u: AvailableHotUpdate, auto: bool, cx: &mut Ctx) -> bool {
            ret!(!u.is_newer || (auto && (!u.auto_install_eligible || u.is_local_dev_source)) => false);
            if crate::remote_hooks::is_remote_worker_mode() {
                if auto {
                    let store = rt::ReleaseSlotStore::new(&self.coordinator.storage_data_dir());
                    if let Some(reason) = store.blacklist_reason(&u.version) {
                        with_upd(|s| {
                            s.failed_auto_update_version = Some(u.version.clone());
                            s.last_error = Some(format!("v{} 已因健康检查异常被自动跳过：{reason}", u.version));
                        });
                        return false;
                    }
                }
                if let Some(stg) = u.staging_app.clone() {
                    let signed = u.manifest_v2_raw_bytes.zip(u.manifest_v2_sig);
                    return self.start_tier2_stage_and_upgrade(
                        stg,
                        u.version,
                        auto,
                        None,
                        signed,
                        u.is_local_dev_source,
                        cx,
                    );
                }
                return u.download_url.is_some() && self.start_remote_dl(u, auto, cx);
            }
            // `--direct` fallback mode: never enter legacy dual-GUI overlap handoff; only run
            // explicit user-confirmed offline exit-and-install.
            if auto {
                return false;
            }
            if_some!(stg = u.staging_app => return self.start_direct_offline_install(stg, u.version, None, cx));
            u.download_url.is_some() && self.start_remote_dl(u, false, cx)
        }
        fn has_dirty_draft(&self, cx: &mut App) -> bool { self.is_deck_dirty(cx) || any_other_window_has_dirty_draft(self.coordinator.window_slot_id, self.window_uid, cx) }
        fn is_dragging_layout(&self, cx: &App) -> bool { let d = self.deck_view.read(cx); self.dragging_matrix_splitter.is_some() || self.dragging_sidebar_splitter || self.dragging_split_workspace_splitter || d.dragging_deck_splitter || d.dragging_toc_splitter }
        fn blocker_msg(pre: &rt::HotUpdatePreflightReport, fb: &str) -> String { pre.blockers.first().map_or_else(|| fb.into(), |b| b.message.clone()) }
        fn preflight_local(&mut self, auto: bool, cx: &mut Ctx) -> bool {
            let msg = if self.has_dirty_draft(cx) {
                Some("存在未保存的编辑器草稿，请先保存后再执行无缝热更新".into())
            } else if self.is_dragging_layout(cx) {
                Some("正在拖拽窗口布局，请释放后再执行无缝热更新".into())
            } else {
                let pre = self.coordinator.preflight_hot_update_local_only_for(auto);
                (!pre.ok).then(|| Self::blocker_msg(&pre, "当前状态不满足无感热更新条件"))
            };
            if_some!(m = msg => { when!(!auto => self.toast_n(m, cx)); return false; });
            true
        }
        fn record_upd_err(&mut self, err: String, auto: bool, fver: Option<String>, toast: String) {
            with_upd(|s| { s.last_error = Some(err); when!(auto => s.failed_auto_update_version = fver.or_else(|| s.active_version.clone())); s.active_version = None; });
            self.toast(toast);
        }
        fn poll_rx<T>(slot: &mut Option<Receiver<T>>) -> Option<std::result::Result<T, ()>> {
            match slot.as_ref()?.try_recv() {
                Ok(v) => { *slot = None; Some(Ok(v)) }
                Err(std::sync::mpsc::TryRecvError::Empty) => None,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => { *slot = None; Some(Err(())) }
            }
        }
        fn guard_upd_start(&mut self, busy: bool, auto: bool, msg: &str, cx: &mut Ctx) -> bool {
            when!(busy => { when!(!auto => self.toast_n(msg, cx)); return false; });
            self.preflight_local(auto, cx)
        }
    }
    fn poll_hot_update_and_work_ready(&mut self, cx: &mut Ctx) -> bool {
        let mut chg = false;
        let is_shadow_or_standby =
            crate::remote_hooks::remote_ui_callbacks().is_some_and(|cb| cb.is_shadow_role());
        let prim = self.coordinator.window_slot_id == 1 && !is_shadow_or_standby;
        let (srev, sbusy) = {
            let s = upd_lock();
            (
                s.rev,
                s.checking || s.downloading || s.preparing || s.tier2_upgrade_inflight.is_some(),
            )
        };
        when!(srev != self.hot_update.last_seen_update_rev => self.hot_update.last_seen_update_rev = srev; chg = true);
        let ready = self.hot_update.first_frame_painted.load(Acquire);
        when!(prim && ready => {
            let t = now();
            when!(!sbusy => {
                when!(self.cfg().auto_check_updates && t >= self.hot_update.next_auto_update_check_at => self.trigger_background_update_check(false, cx); chg = true);
                when!(self.cfg().auto_install_updates && !self.hot_update.preparing && t >= self.hot_update.next_auto_install_retry_at => {
                    if_some!(u = self.available_newer_hot_update() => when!(upd_lock().failed_auto_update_version.as_deref() != Some(u.version.as_str()) => {
                        when!(!self.try_apply_hot_update(u, true, cx) => self.hot_update.next_auto_install_retry_at = t + secs(15));
                        chg = true;
                    }));
                });
            });
            self.maybe_trigger_silent_background_shell_relaunch(t, sbusy, cx);
        });
        let (chk_done, dl_done, t2_done) = {
            let mut s = upd_lock();
            let c = Self::poll_rx(&mut s.pending_update_check_rx)
                .map(|r| r.unwrap_or_else(|()| (false, Err("后台检查更新线程意外中止".into()))));
            when!(c.is_some() => s.checking = false; s.has_checked = true; s.bump_rev());
            let d = Self::poll_rx(&mut s.pending_remote_download_rx)
                .map(|r| r.unwrap_or_else(|()| (false, Err("后台下载更新线程意外中止".into()))));
            when!(d.is_some() => s.downloading = false; s.download_progress = None; s.bump_rev());
            let t2 = Self::poll_rx(&mut s.pending_tier2_stage_rx).map(|r| {
                r.unwrap_or_else(|()| {
                    (
                        false,
                        String::new(),
                        String::new(),
                        0,
                        Err("后台暂存更新槽线程意外中止".into()),
                    )
                })
            });
            (c, d, t2)
        };
        if let Some((manual, res)) = chk_done {
            seq!(self.hot_update.next_auto_update_check_at = now() + secs(600); chg = true);
            match res {
                Ok(u) if u.is_newer => {
                    let (ver, cur) = (u.version.clone(), u.current_version.clone());
                    with_upd(|s| {
                        seq!(s.last_error = None; s.available_remote_update = Some(u.clone()));
                        when!(manual => s.failed_auto_update_version = None);
                    });
                    if self.cfg().auto_install_updates {
                        self.hot_update.next_auto_install_retry_at = now();
                        when!(!self.try_apply_hot_update(u, true, cx) => {
                            self.hot_update.next_auto_install_retry_at = now() + secs(15);
                            when!(manual => self.toast(format!("发现新版本 v{ver}（当前有未保存草稿或活跃输入，空闲后将自动热更新）")));
                        });
                    } else if manual {
                        self.toast(format!(
                            "发现新版本 v{ver}（当前 v{cur}），可点击“更新”无感热更新"
                        ));
                    }
                }
                Ok(_) => {
                    with_upd(|s| seq!(s.last_error = None; s.available_remote_update = None));
                    when!(manual => { let m = format!("{} (v{})", self.tr("update.upToDate"), dom::APP_VERSION); self.toast(m); });
                }
                Err(e) => {
                    with_upd(|s| s.last_error = Some(e.clone()));
                    when!(manual => self.toast(format!("检查更新失败：{e}")));
                }
            }
        }
        if_some!((auto, res) = dl_done => {
            chg = true;
            match res {
                Ok((stg, ver, signed_manifest)) => {
                    let cleanup_dir = stg.parent().map(Path::to_path_buf);
                    if crate::remote_hooks::is_remote_worker_mode() {
                        when!(!self.start_tier2_stage_and_upgrade(stg, ver, auto, cleanup_dir, signed_manifest, false, cx) && auto => self.hot_update.next_auto_install_retry_at = now() + secs(15));
                    } else {
                        let _ = self.start_direct_offline_install(stg, ver, cleanup_dir, cx);
                    }
                }
                Err(e) => self.record_upd_err(e.clone(), auto, None, format!("下载或校验更新包失败（原窗口保持可用）：{e}")),
            }
        });
        if let Some((auto, tx_id, ver, requested_mono_ms, res)) = t2_done {
            chg = true;
            match res {
                Ok(()) => {
                    with_upd(|s| {
                        s.preparing = true;
                        s.tier2_upgrade_inflight = Some(Tier2UpgradeInflight {
                            tx_id,
                            operation: dom::UpgradeOperation::UpgradeVersion,
                            version: ver.clone(),
                            auto,
                            started_at: now(),
                            started_at_mono_ms: requested_mono_ms,
                            stalled_notified: false,
                        });
                    });
                }
                Err(e) => {
                    self.hot_update.preparing = false;
                    with_upd(|s| {
                        s.preparing = false;
                        s.tier2_upgrade_inflight = None;
                    });
                    let fver = (!ver.is_empty()).then_some(ver);
                    self.record_upd_err(
                        e.clone(),
                        auto,
                        fver,
                        format!("准备无感热更新失败（原窗口保持可用）：{e}"),
                    );
                }
            }
        }
        let inflight = upd_lock().tier2_upgrade_inflight.clone();
        if let Some(inf) = inflight {
            let store = rt::ReleaseSlotStore::new(&self.coordinator.storage_data_dir());
            let standby_restored = crate::remote_hooks::take_standby_restored();
            enum InflightAction {
                DoneOk(Option<String>),
                Deferred(String),
                Error(String),
                StillConfirming(String),
            }
            let action = if let Some(tx) = store.load_transaction(&inf.tx_id) {
                match tx.state {
                    dom::UpgradeTxState::Committed => {
                        let msg = (inf.operation == dom::UpgradeOperation::ReloadUi)
                            .then(|| "✓ 界面重载完成（窗口与终端未中断）".to_string());
                        Some(InflightAction::DoneOk(msg))
                    }
                    dom::UpgradeTxState::CommittedBundleSyncPending => {
                        let det = tx
                            .bundle_sync_error
                            .unwrap_or_else(|| "应用包同步待重试".into());
                        Some(InflightAction::DoneOk(Some(format!(
                            "✓ 界面已热更新至 v{}，但外壳包同步暂缓：{det}",
                            inf.version
                        ))))
                    }
                    dom::UpgradeTxState::DeferredShellRequired => {
                        Some(InflightAction::Deferred(tx.error.unwrap_or_else(|| {
                            "当前处于原生全屏，已推迟至退出全屏后更新外壳".into()
                        })))
                    }
                    dom::UpgradeTxState::RolledBack
                    | dom::UpgradeTxState::Failed
                    | dom::UpgradeTxState::RecoveryRequired => Some(InflightAction::Error(
                        tx.error
                            .unwrap_or_else(|| "新版本健康检查失败，已自动回滚".into()),
                    )),
                    other => {
                        let idle_ms = plat::monotonic_ms().saturating_sub(tx.updated_at_mono_ms);
                        if idle_ms >= 35_000 {
                            Some(InflightAction::Error(format!(
                                "Tier 1 事务长时间无进展（阶段：{other:?}），原窗口保持可用"
                            )))
                        } else if inf.started_at.elapsed() >= secs(25) && !inf.stalled_notified {
                            Some(InflightAction::StillConfirming(format!(
                                "无感热更新仍在确认中（阶段：{other:?}），原窗口可继续正常操作…"
                            )))
                        } else {
                            None
                        }
                    }
                }
            } else if let Some(rec) = store.load_hot_upgrade_result().filter(|r| {
                r.version == inf.version && r.updated_at_mono_ms >= inf.started_at_mono_ms
            }) {
                match rec.status.as_str() {
                    "committed" => Some(InflightAction::DoneOk(None)),
                    "rolled_back" => Some(InflightAction::Error(
                        rec.reason
                            .unwrap_or_else(|| "新版本健康检查失败，已自动回滚".into()),
                    )),
                    "failed" => Some(InflightAction::Error(
                        rec.reason.unwrap_or_else(|| "无感热更新执行失败".into()),
                    )),
                    "deferred_shell_required" => {
                        Some(InflightAction::Deferred(rec.reason.unwrap_or_else(|| {
                            "当前处于原生全屏，已推迟至退出全屏后更新外壳".into()
                        })))
                    }
                    _ => None,
                }
            } else if standby_restored {
                let reason = store
                    .blacklist_reason(&inf.version)
                    .unwrap_or_else(|| "新版本健康检查未通过，已回滚至当前版本".into());
                Some(InflightAction::Error(reason))
            } else if inf.operation == dom::UpgradeOperation::UpgradeVersion
                && store.blacklist_reason(&inf.version).is_some()
            {
                let reason = store.blacklist_reason(&inf.version).unwrap_or_default();
                Some(InflightAction::Error(format!(
                    "新版本已被隔离跳过：{reason}"
                )))
            } else if inf.started_at.elapsed() >= secs(25) {
                Some(InflightAction::Error(
                    "等待 Tier 1 无感热更新切换超时，原窗口保持可用".into(),
                ))
            } else {
                None
            };
            match action {
                Some(InflightAction::StillConfirming(msg)) => {
                    with_upd(|s| {
                        if let Some(ref mut cur) = s.tier2_upgrade_inflight {
                            cur.stalled_notified = true;
                        }
                    });
                    self.toast(msg);
                    chg = true;
                }
                Some(InflightAction::DoneOk(msg)) => {
                    chg = true;
                    self.hot_update.preparing = false;
                    with_upd(|s| {
                        s.preparing = false;
                        s.tier2_upgrade_inflight = None;
                        s.active_version = None;
                    });
                    if let Some(m) = msg {
                        self.toast(m);
                    }
                }
                Some(InflightAction::Deferred(reason)) => {
                    chg = true;
                    self.hot_update.preparing = false;
                    with_upd(|s| {
                        s.preparing = false;
                        s.tier2_upgrade_inflight = None;
                        s.active_version = None;
                        when!(inf.auto => s.failed_auto_update_version = Some(inf.version.clone()));
                    });
                    self.toast(format!(
                        "v{} 需要退出原生全屏后更新外壳：{reason}",
                        inf.version
                    ));
                }
                Some(InflightAction::Error(reason)) => {
                    chg = true;
                    self.hot_update.preparing = false;
                    with_upd(|s| {
                        s.preparing = false;
                        s.tier2_upgrade_inflight = None;
                    });
                    if inf.operation == dom::UpgradeOperation::ReloadUi {
                        self.toast(format!("重载界面未完成（原界面保持可用）：{reason}"));
                    } else {
                        self.record_upd_err(
                            reason.clone(),
                            inf.auto,
                            Some(inf.version.clone()),
                            format!(
                                "无感热更新 v{} 未完成（原窗口保持可用）：{reason}",
                                inf.version
                            ),
                        );
                    }
                }
                None => {}
            }
        }
        maybe_sync_legacy_shell_bundle_in_background(
            self.coordinator.storage_data_dir().to_path_buf(),
        );
        if let Some((old_sv, new_v)) = take_shell_restart_ready_toast(&self.coordinator) {
            self.toast(format!(
                "✓ 已热更新至 v{new_v}，应用外壳已同步就绪（当前外壳 v{old_sv}，重启 SnailDock 后启用新版外壳，终端不断流）"
            ));
            chg = true;
        }
        chg
    }
    fn maybe_trigger_silent_background_shell_relaunch(
        &mut self,
        now_inst: Instant,
        sbusy: bool,
        cx: &mut Ctx,
    ) {
        let app_active = any_app_window_active(
            self.coordinator.window_slot_id,
            self.window_uid,
            self.win_track.window_active,
            cx,
        );
        if app_active {
            self.hot_update.background_since = None;
            return;
        }
        let bg_since = *self.hot_update.background_since.get_or_insert(now_inst);
        let bg_elapsed_secs = now_inst.saturating_duration_since(bg_since).as_secs();
        if !self.cfg().auto_install_updates || bg_elapsed_secs < SILENT_SHELL_RELAUNCH_IDLE_SECS {
            return;
        }
        let pending_shell = detect_shell_restart_ready(&self.coordinator);
        let store = rt::ReleaseSlotStore::new(&self.coordinator.storage_data_dir());
        let already_attempted = pending_shell.as_ref().is_some_and(|(run_v, tgt_v)| {
            self.hot_update.silent_shell_relaunch_dispatched_for.as_deref()
                == Some(tgt_v.as_str())
                || store.has_attempted_shell_auto_relaunch(run_v, tgt_v)
        });
        let blocked_by_ui = self.hot_update.preparing
            || self.is_deck_dirty(cx)
            || any_other_window_has_dirty_draft(
                self.coordinator.window_slot_id,
                self.window_uid,
                cx,
            )
            || !self.ime_marked_text.is_empty()
            || self.active_modal.is_some()
            || plat::macos_is_fullscreen_transition_in_progress()
            || crate::remote_hooks::has_any_in_flight_document_save();

        if !should_trigger_silent_shell_relaunch(
            self.cfg().auto_install_updates,
            app_active,
            Some(bg_elapsed_secs),
            pending_shell.is_some(),
            sbusy,
            blocked_by_ui,
            already_attempted,
        ) {
            return;
        }
        let Some((run_ver, target_ver)) = pending_shell else {
            return;
        };
        let was_fs = self.is_window_fullscreen
            || self.win_track.shell_deferred_fullscreen_guard
            || self.win_track.deferred_fullscreen_until_active
            || self.cfg().window_geometry.fullscreen;
        self.flush_persisted_state_without_window();
        flush_other_window_states(self.window_uid, cx);
        let _ = store.record_shell_auto_relaunch_attempt(&run_ver, &target_ver);
        self.hot_update.silent_shell_relaunch_dispatched_for = Some(target_ver.clone());
        let display_uuid = self
            .win_track
            .cached_display_uuid
            .clone()
            .or_else(|| self.cfg().window_geometry.display_uuid.clone());
        let data_dir = self.coordinator.storage_data_dir();
        if let Err(err) = relaunch_updated_shell_app_with_mode(
            true,
            Some(&data_dir),
            Some(&target_ver),
            was_fs,
            display_uuid.as_deref(),
        ) {
            eprintln!("[snaildock-ui-worker] silent background shell relaunch skipped/failed: {err}");
        }
    }

    pub fn trigger_hot_relaunch(&mut self, cx: &mut Context<Self>) {
        if crate::remote_hooks::shell_supports_hot_update_v2() {
            let busy = self.hot_update.preparing || {
                let s = upd_lock();
                s.downloading || s.preparing || s.tier2_upgrade_inflight.is_some()
            };
            when!(busy => return self.toast_n("热更新或界面重载正在进行中…", cx));
            self.flush_persisted_state_without_window();
            flush_other_window_states(self.window_uid, cx);
            let started_at_mono_ms = plat::monotonic_ms();
            let tx_id = format!("reload-{}-{}", std::process::id(), started_at_mono_ms);
            if !crate::remote_hooks::request_remote_ui_reload(tx_id.clone()) {
                self.toast_n("发送界面重载请求失败", cx);
                return;
            }
            self.hot_update.preparing = true;
            with_upd(|s| {
                s.preparing = true;
                s.tier2_upgrade_inflight = Some(Tier2UpgradeInflight {
                    tx_id,
                    operation: dom::UpgradeOperation::ReloadUi,
                    version: dom::APP_VERSION.to_string(),
                    auto: false,
                    started_at: now(),
                    started_at_mono_ms,
                    stalled_notified: false,
                });
            });
            self.toast_n("正在同版本重载界面（窗口与终端保持不动）…", cx);
            return;
        }
        // Legacy Tier 1 Shell (< hot_update_v2) or `--direct` fallback: explicit clean app
        // restart preserving PTY sessions via `muxd` (never enters legacy dual-GUI overlap).
        self.restart_app_preserving_sessions(cx);
    }

    pub fn restart_app_preserving_sessions(&mut self, cx: &mut Context<Self>) {
        self.flush_persisted_state_without_window();
        flush_other_window_states(self.window_uid, cx);
        if crate::remote_hooks::is_remote_worker_mode() {
            if let Err(err) = relaunch_updated_shell_app() {
                self.toast_n(format!("重启应用失败：{err}"), cx);
            }
            return;
        }
        let Some(app_bundle) = plat::current_app_bundle_path()
            .or_else(|| {
                let def = PathBuf::from("/Applications/SnailDock.app");
                def.join("Contents/MacOS/snaildock")
                    .is_file()
                    .then_some(def)
            })
            .filter(|p| p.is_dir())
        else {
            self.toast_n("未检测到可重启的 .app 应用包路径", cx);
            return;
        };
        rt::prepare_hot_detach_all("direct-app-restart", 300);
        if let Err(err) =
            plat::spawn_detached_app_relaunch_after_pid(&app_bundle, std::process::id())
        {
            self.toast_n(format!("启动重启助手失败：{err}"), cx);
            return;
        }
        mark_app_shutting_down();
        plat::clear_instance_lock();
        cx.quit();
    }
    pub fn trigger_background_update_check(&mut self, manual: bool, cx: &mut Context<Self>) {
        let (tx, rx) = std::sync::mpsc::channel();
        {
            let mut s = upd_lock();
            when!(s.checking || s.downloading || s.preparing => { drop(s); when!(manual => self.toast_n("更新任务正在后台进行中…", cx)); return; });
            seq!(s.checking = true; s.pending_update_check_rx = Some(rx));
            when!(manual => s.last_error = None; s.cached_local_hot_update = None);
            s.bump_rev();
        }
        when!(manual => { let m = sel!(self.cfg().language == Language::En => "Checking for updates…"; "正在检测新版本…"); self.toast_n(m, cx); });
        let repo = self.cfg().update_repo.clone();
        let proxy = rt::UpdateProxy::from_config(&self.cfg().proxy);
        spawn_thread("snaildock-update-check", move || {
            let _ = tx.send((
                manual,
                rt::check_remote_hot_update_with_proxy(repo.as_deref(), &proxy)
                    .map_err(|e| e.to_string()),
            ));
        });
    }
    fn start_remote_dl(&mut self, upd: AvailableHotUpdate, auto: bool, cx: &mut Ctx) -> bool {
        let busy = self.hot_update.preparing || {
            let s = upd_lock();
            s.downloading || s.preparing || s.tier2_upgrade_inflight.is_some()
        };
        ret!(!self.guard_upd_start(busy, auto, "更新包正在后台下载或准备中，原窗口可继续正常操作…", cx) => false);
        let url = some_or!(upd.download_url => || { when!(!auto => self.toast_n("远程更新元数据缺少下载地址", cx)) }; ret false);
        let (ver, sha, auth) = (upd.version, upd.sha256, upd.download_auth_required);
        let signed_manifest = upd.manifest_v2_raw_bytes.zip(upd.manifest_v2_sig);
        let proxy = rt::UpdateProxy::from_config(&self.cfg().proxy);
        let (tx, rx) = std::sync::mpsc::channel();
        with_upd(|s| {
            seq!(
                s.downloading = true;
                s.download_progress = Some((0, None));
                s.pending_remote_download_rx = Some(rx);
                s.active_version = Some(ver.clone());
                s.last_error = None;
                s.recovery_required = None
            )
        });
        let msg = format!("正在后台下载并校验 v{ver} 更新包（原窗口可继续正常使用）…");
        self.toast_n(msg, cx);
        spawn_thread("snaildock-update-dl", move || {
            let mut last_ui_push = Instant::now() - secs(1);
            let mut last_bytes = 0u64;
            let r = rt::download_and_stage_remote_update_verified_with_options(
                &url,
                sha.as_deref(),
                Some(&ver),
                auth,
                &proxy,
                |downloaded, total| {
                    let done = total.is_some_and(|t| t > 0 && downloaded >= t);
                    if done
                        || last_ui_push.elapsed() >= ms(200)
                        || downloaded.saturating_sub(last_bytes) >= 512 * 1024
                    {
                        last_ui_push = Instant::now();
                        last_bytes = downloaded;
                        with_upd(|s| {
                            if s.downloading {
                                s.download_progress = Some((downloaded, total));
                            }
                        });
                    }
                },
            )
            .map(|p| (p, ver, signed_manifest))
            .map_err(|e| e.to_string());
            let _ = tx.send((auto, r));
        });
        true
    }
    pub fn check_and_apply_hot_update(&mut self, apply_immediately: bool, cx: &mut Context<Self>) {
        if let Some(u) = self.available_newer_hot_update() {
            when!(apply_immediately => self.try_apply_hot_update(u, false, cx); return);
            let m = sel!(self.cfg().language == Language::En => format!("New version v{} available — click Update in Settings → General", u.version); format!("发现新版本 v{}，正在打开 设置 → 通用 点击更新", u.version));
            seq!(self.toast(m); return self.open_settings_modal(ST::General, cx));
        }
        self.trigger_background_update_check(true, cx);
    }

    pub fn expanded_sidebar_width(&self) -> f32 {
        let cfg = self.cfg();
        let w = sel!(self.last_window_width > 100.0 => self.last_window_width; cfg.window_geometry.width.max(1100.0));
        cfg.computed_sidebar_width(w, false)
    }
    pub fn computed_sidebar_width(&self) -> f32 {
        let cfg = self.cfg();
        let w = sel!(self.last_window_width > 100.0 => self.last_window_width; cfg.window_geometry.width.max(1100.0));
        cfg.computed_sidebar_width(w, self.sidebar_hidden)
    }
    pub fn presented_sidebar_width(&self) -> f32 {
        self.sidebar_transition.width(self.computed_sidebar_width())
    }
    pub fn is_sidebar_live_resizing(&self) -> bool {
        self.sidebar_transition.is_active()
    }
    pub fn should_render_sidebar(&self) -> bool {
        self.sidebar_transition
            .should_render_sidebar(self.sidebar_hidden)
    }
    pub fn prefers_reduced_motion(&self) -> bool {
        plat::macos_prefers_reduced_motion()
    }
    pub fn dismiss_sidebar_overlays(&mut self) {
        self.sidebar_project_menu = None;
        self.sidebar_session_menu = None;
        self.sidebar_splitter_menu = None;
        self.radial_launcher_project = None;
        self.radial_launcher_anchor = None;
        self.show_checklist_popover = false;
    }
    pub fn set_sidebar_hidden(&mut self, hidden: bool, cx: &mut Context<Self>) {
        if self.sidebar_hidden == hidden && !self.sidebar_transition.is_active() {
            return;
        }
        let prev_w = self.presented_sidebar_width();
        let expanded_w = self.expanded_sidebar_width();
        self.sidebar_hidden = hidden;
        self.dragging_sidebar_splitter = false;
        self.sidebar_snap_preview = false;
        if hidden {
            self.dismiss_sidebar_overlays();
        }
        let target_w = self.computed_sidebar_width();
        let reduced = self.prefers_reduced_motion();
        self.sidebar_transition
            .retarget(prev_w, target_w, expanded_w, reduced, now());
        self.sidebar_anim_tick_only = false;
        cx.notify();
    }
    pub fn toggle_sidebar(&mut self, cx: &mut Context<Self>) {
        self.set_sidebar_hidden(!self.sidebar_hidden, cx);
    }
    pub fn snap_sidebar_transition_to_model(&mut self) {
        let target = self.computed_sidebar_width();
        self.sidebar_transition.snap_to(target);
    }
    pub fn is_agent_installed(&self, kind: AgentKind) -> bool {
        kind == AK::Shell
            || self
                .coordinator
                .agent_statuses
                .iter()
                .find(|s| s.kind == kind)
                .is_none_or(|s| s.installed)
    }
    pub fn default_preferred_ai_agent(&self) -> AgentKind {
        if_some!(s = self.coordinator.active_session() => {
            let k = s.effective_agent_kind();
            ret!(k != AK::Shell && self.is_agent_installed(k) => k)
        });
        AK::AI_AGENTS
            .into_iter()
            .find(|&k| self.is_agent_installed(k))
            .unwrap_or(AK::Agy)
    }
    pub fn sync_native_menus(&self, cx: &mut App) {
        menus::install_native_menus_with_statuses(cx, self.cfg(), &self.coordinator.agent_statuses);
    }
    pub fn open_settings_modal(&mut self, tab: SettingsTab, cx: &mut Context<Self>) {
        self.open_settings_surface(tab, false, cx);
    }
    pub fn open_add_account_modal(&mut self, cx: &mut Context<Self>) {
        self.open_settings_surface(ST::Agents, true, cx);
    }
    fn open_settings_surface(
        &mut self,
        tab: SettingsTab,
        add_account_only: bool,
        cx: &mut Context<Self>,
    ) {
        when!(self.coordinator.agent_statuses.is_empty() => self.recheck_agents_async(cx));
        let dims = (self.last_window_width, self.last_window_height);
        if let Some(st) = self.settings_window.clone() {
            st.update(cx, |s, cx| {
                s.reconfigure_for_open(tab, add_account_only, cx)
            });
        } else {
            let host = cx.entity().downgrade();
            self.settings_window =
                Some(cx.new(|cx| {
                    SettingsWindowView::new_modal(host, tab, add_account_only, dims, cx)
                }));
        }
        seq!(
            self.theme_preview_override = None;
            self.active_modal = Some(sel!(add_account_only => AM::AddAccount; AM::Settings));
            self.active_input_surface = None;
            self.show_app_menu_popover = false;
            self.show_telemetry_popover = false;
            self.show_system_popover = false
        );
        cx.notify();
    }
    pub(crate) fn close_settings_modal(
        &mut self,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        self.theme_preview_override = None;
        self.settings_window = None;
        when!(matches!(self.active_modal, Some(AM::Settings | AM::AddAccount)) => self.active_modal = None);
        if let Some(w) = window {
            w.focus(&self.focus_handle);
        } else {
            self.needs_focus = true;
        }
        cx.notify();
    }
    pub fn reset_sidebar_width_one_fifth(&mut self) {
        seq!(self.cfg_mut().sidebar_compact = false; self.cfg_mut().sidebar_width_ratio = 0.2154; self.save(); self.snap_sidebar_transition_to_model());
    }
    pub fn expand_sidebar_full_width(&mut self) {
        seq!(self.cfg_mut().sidebar_compact = false; self.cfg_mut().sidebar_width_ratio = 0.35; self.save(); self.snap_sidebar_transition_to_model());
    }
    pub fn focus_other_window(&self, target_slot: u64, cx: &mut App) {
        let uid = self.window_uid;
        let h = reg_lock()
            .workspace_wins
            .iter()
            .find(|(s, u, _)| *s == target_slot && *u != uid)
            .map(|x| x.2);
        if_some!(h = h => { let _ = h.update(cx, |_, w, _| w.activate_window()); });
    }
    pub fn move_session_to_this_window(&mut self, session_id: &str, cx: &mut Context<Self>) {
        self.coordinator.claim_session_to_this_window(session_id);
        let msg = self.tr("workspace.otherWindow.movedToast");
        self.toast_n(msg, cx);
    }
    pub fn handle_external_drop(
        &mut self,
        paths: &[PathBuf],
        target_session_override: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        ret!(paths.is_empty());
        let (lang, i18n) = (self.cfg().language, I18n::global());
        for p in paths {
            when!(std::fs::metadata(p).is_err() || (p.is_file() && std::fs::File::open(p).is_err()) => {
                let m = plat::detect_blocked_container_app_key(p).map_or_else(
                    || i18n.get(lang, "drop.permissionBlocked.macos").to_string(),
                    |k| i18n.format(lang, "drop.permissionBlocked.macosWithApp", &[i18n.get(lang, k)]),
                );
                return self.toast_n(m, cx)
            });
        }
        when!(target_session_override.is_none() && paths.iter().all(|p| p.is_dir()) => {
            for (i, d) in paths.iter().enumerate() {
                let ds = d.to_string_lossy().into_owned();
                self.coordinator.ensure_project(&ds);
                when!(i == 0 => { let _ = self.coordinator.spawn_session(&ds, AK::Shell, None); });
            }
            self.route = MR::Workspace;
            return cx.notify()
        });
        let sid = some_or!(target_session_override
            .map(str::to_string)
            .or_else(|| self.coordinator.active_session_id.clone()));
        let title = self
            .coordinator
            .sessions
            .iter()
            .find(|s| s.id == sid)
            .map_or_else(|| "Session".into(), |s| s.display_title());
        let fed = self.coordinator.feed_files_to_session(&sid, paths);
        when!(fed > 0 => {
            let first = paths[0].file_name().map_or_else(|| "file".into(), |s| s.to_string_lossy().into_owned());
            let sum = sel!(fed == 1 => first.clone(); i18n.format(lang, "toast.workspace.multiFileSummary", &[&first, &fed.to_string()]));
            let t = i18n.format(lang, "toast.workspace.fedFilesToSession", &[&sum, &title]);
            self.route = MR::Workspace;
            self.toast_n(t, cx)
        });
    }
    #[inline]
    pub(crate) fn notify_terminal_only(&self, cx: &mut App) {
        self.terminal_stage_view.update(cx, |_, cx| cx.notify());
    }
    #[inline]
    pub(crate) fn is_stage_covered_by_overlay(&self, cx: &App) -> bool {
        self.active_modal.is_some() || self.deck_view.read(cx).has_lightbox()
    }
    #[inline]
    pub(crate) fn is_effectively_occluded(&self) -> bool {
        self.win_track.window_occluded && self.hot_update.first_frame_painted.load(Relaxed)
    }
    pub(crate) fn refresh_cached_display_and_occlusion(&mut self) {
        let de = plat::macos_display_env_epoch();
        when!(self.win_track.last_display_env_epoch != de => {
            self.win_track.last_display_env_epoch = de;
            let s = plat::cached_window_display_snapshot(self.window_uid);
            seq!(self.win_track.cached_display_key = s.display_key; self.win_track.cached_display_uuid = s.display_uuid);
            when!(s.screen_width > 100.0 && s.screen_height > 100.0 => seq!(self.last_screen_width = s.screen_width; self.last_screen_height = s.screen_height))
        });
        let oe = plat::macos_occlusion_epoch();
        when!(self.win_track.last_occlusion_epoch != oe => seq!(self.win_track.last_occlusion_epoch = oe; self.win_track.window_occluded = plat::is_macos_window_occluded(self.window_uid)));
    }
    fn sync_remote_handoff_mirror_and_apply(&mut self, cx: &mut Ctx) -> bool {
        let mut applied = false;
        if let Some(env) = crate::remote_hooks::take_pending_handoff_for_window(self.window_uid) {
            if let Some(windows) = env.get_section::<Vec<snaildock_domain::WindowLayoutSnapshot>>(
                snaildock_domain::SECTION_WINDOWS_LAYOUT,
            ) {
                if let Some(win) = windows
                    .iter()
                    .find(|w| w.window_id == self.window_uid)
                    .or_else(|| (windows.len() == 1).then(|| &windows[0]))
                {
                    self.route = Self::route_from_handoff_str(&win.route);
                    self.sidebar_hidden = win.sidebar_collapsed;
                    if let Some(ref sid) = win.active_session_id {
                        self.coordinator.select_session(sid);
                    }
                    applied = true;
                }
            }
            if let Some(restored) =
                crate::document_host::extract_window_handoff(&env, self.window_uid)
            {
                self.deck_view.update(cx, |deck, _| {
                    deck.apply_workbench_handoff(&restored);
                });
                applied = true;
            }
            if let Some(scrolls) = env.get_section::<snaildock_domain::TerminalScrollSnapshot>(
                snaildock_domain::SECTION_TERMINAL_SCROLLS,
            ) {
                for s in &self.coordinator.sessions {
                    if let (Some(&off), Some(pty)) =
                        (scrolls.scrolls_by_session.get(&s.id), s.live_pty())
                    {
                        pty.restore_scroll_offset(off);
                    }
                }
                applied = true;
            }
        }
        let route_str = Self::route_to_handoff_str(self.route).to_string();
        let active_session_id = self.coordinator.active_session_id.clone();
        let active_project_path = self
            .coordinator
            .active_session()
            .map(|s| s.project_path.clone());
        let layout = snaildock_domain::WindowLayoutSnapshot {
            window_id: self.window_uid,
            route: route_str,
            active_project_path,
            active_session_id,
            matrix_scope: format!("{:?}", self.matrix_state.live_scope),
            matrix_active_slot: 0,
            sidebar_collapsed: self.sidebar_hidden,
        };
        let (deck_draft, workbench_v2) = self.deck_view.read(cx).export_workbench_handoff();
        let mut scrolls = HashMap::new();
        for s in &self.coordinator.sessions {
            if let Some(pty) = s.live_pty() {
                let off = pty.scroll_offset();
                if off > 0 {
                    scrolls.insert(s.id.clone(), off);
                }
            }
        }
        crate::remote_hooks::update_window_handoff_mirror(
            layout,
            deck_draft,
            workbench_v2,
            scrolls,
        );
        applied
    }

    pub(crate) fn resolve_live_matrix_scope(&self) -> LiveMatrixScopeResolution {
        let c = &self.coordinator;
        let project_path = c
            .active_session()
            .map(|s| s.project_path.clone())
            .or_else(|| c.visible_projects().first().map(|p| p.path.clone()))
            .unwrap_or_default();
        let vis = c.visible_sessions();
        let all = self.matrix_state.live_scope == mcs::MatrixLiveScope::AllSessions;
        let scope_key = sel!(all => mcs::ALL_PROJECTS_SCOPE_KEY.into(); project_path.clone());
        let scoped_ids: Vec<String> = vis
            .into_iter()
            .filter(|s| all || s.project_path == project_path)
            .map(|s| s.id.clone())
            .collect();
        let ww = sel!(self.last_window_width > 100.0 => self.last_window_width; 1440.0);
        let container_w_pt =
            ((ww - self.computed_sidebar_width()) / c.settings.ui_scale.max(0.75)).max(360.0);
        let requested_layout = c
            .settings
            .project_matrix_layouts
            .get(&scope_key)
            .copied()
            .unwrap_or(MatrixLayoutMode::Auto);
        let resolved =
            mcl::resolve_live_matrix_layout(requested_layout, container_w_pt, scoped_ids.len());
        LiveMatrixScopeResolution {
            project_path,
            scope_key,
            scoped_ids,
            requested_layout,
            container_w_pt,
            resolved,
        }
    }
    fn handle_dashboard_single_key(&mut self, key: &str, cx: &mut Ctx) -> bool {
        use DashboardPeriod as DP;
        const PS: [DP; 6] = [
            DP::Overview,
            DP::Today,
            DP::Yesterday,
            DP::Days7,
            DP::Days30,
            DP::Year1,
        ];
        match key {
            "1" | "2" | "3" | "4" | "5" | "6" => {
                seq!(self.dashboard_day_override = None; self.dashboard_period = PS[(key.as_bytes()[0] - b'1') as usize])
            }
            "t" | "T" => self.dashboard_metric = DashboardMetric::Tokens,
            "c" | "C" => self.dashboard_metric = DashboardMetric::Cost,
            "s" | "S" => self.dashboard_metric = DashboardMetric::Sessions,
            "r" | "R" => self.coordinator.refresh_usage_index(),
            "/" => {
                seq!(self.dashboard_search_focused = true; self.focus_input_surface(IS::DashboardSearch); cx.notify(); return true)
            }
            _ => return false,
        }
        seq!(self.refresh_dashboard_cache(); cx.notify());
        true
    }
    pub(crate) fn displayed_pty_version_sum(&self) -> u64 {
        match self.route {
            MR::Workspace | MR::SplitWorkspace => self.active_pty().map_or(0, |p| p.version()),
            MR::MissionControl => {
                let vis = self.coordinator.visible_sessions();
                let sum = |it: Box<dyn Iterator<Item = &ManagedSession> + '_>| {
                    it.filter_map(|s| s.live_pty())
                        .fold(0u64, |a, p| a.wrapping_add(p.version()))
                };
                ret!(self.matrix_state.view_mode == mcs::MatrixViewMode::AllOverview => sum(Box::new(vis.into_iter())));
                let (sc, mut tmp) = (self.resolve_live_matrix_scope(), self.matrix_state.clone());
                let (ids, _) = tmp.resolve_slots_for_project(
                    &sc.scope_key,
                    &sc.scoped_ids,
                    self.coordinator.active_session_id.as_deref(),
                    sc.resolved.max_visible_panes,
                );
                sum(Box::new(
                    ids.iter()
                        .filter_map(|id| vis.iter().find(|s| &s.id == id))
                        .copied(),
                ))
            }
            _ => 0,
        }
    }
    fns! {
        fn active_display_key(&self) -> Option<String> { self.win_track.cached_display_key.clone().or_else(plat::current_key_window_display_key) }
    }
    pub fn effective_palette(&self) -> ThemePalette {
        resolve_palette_for_settings(
            self.cfg(),
            self.theme_preview_override,
            self.win_track.cached_display_key.as_deref(),
        )
    }
    pub fn apply_theme(&mut self, theme: ThemeId) {
        self.theme_preview_override = None;
        let cfg = self.cfg_mut();
        cfg.theme = theme;
        when!(theme.is_light() => { cfg.light_theme = theme; when!(cfg.appearance_mode == AppearanceMode::Dark => cfg.appearance_mode = AppearanceMode::Light); }
              else { cfg.dark_theme = theme; when!(cfg.appearance_mode == AppearanceMode::Light => cfg.appearance_mode = AppearanceMode::Dark); });
        self.save();
    }
    pub fn apply_appearance_mode(&mut self, mode: AppearanceMode) {
        self.theme_preview_override = None;
        let dk = self.active_display_key();
        let cfg = self.cfg_mut();
        seq!(cfg.appearance_mode = mode; cfg.theme = cfg.effective_theme(plat::is_macos_dark_mode(), dk.as_deref()));
        self.save();
    }
    pub fn effective_ui_scale(&self) -> f32 {
        self.cfg()
            .effective_ui_scale(self.win_track.cached_display_key.as_deref())
    }
    pub fn set_current_display_ui_scale(&mut self, scale: f32) {
        if_some!(k = self.active_display_key() => { let s = scale.clamp(0.75, 1.5); self.cfg_mut().ui_scale_by_display.insert(k, s); self.cfg_mut().ui_scale = s; self.save(); });
    }
    pub fn reset_current_display_ui_scale(&mut self) {
        if_some!(k = self.active_display_key() => { self.cfg_mut().ui_scale_by_display.remove(&k); self.save(); });
    }
    pub fn refresh_dashboard_cache(&mut self) {
        seq!(self.bg_ops.dashboard_due = Some(now()); self.bg_ops.dashboard_totals_dirty = true);
    }
    fn poll_dashboard(&mut self, cx: &mut Ctx) {
        ret!(self.bg_ops.dashboard_running || self.bg_ops.dashboard_due.is_none_or(|d| d > now()));
        seq!(self.bg_ops.dashboard_due = None; self.bg_ops.dashboard_running = true);
        let (dirty, st, per) = (
            self.bg_ops.dashboard_totals_dirty,
            self.coordinator.storage.clone(),
            self.dashboard_period,
        );
        let (day, ag, acc, pr, q) = (
            self.dashboard_day_override.clone(),
            self.dashboard_agent_filter.clone(),
            self.dashboard_account_filter.clone(),
            self.dashboard_project_filter.clone(),
            self.dashboard_search_buf.as_str().to_owned(),
        );
        bg!(cx, move || (
            st.query_dashboard_filtered(per, day.as_deref(), ag.as_deref(), acc.as_deref(), pr.as_deref(), &q),
            dirty.then(|| snaildock_adapters::discover_recent_native_sessions(&st, 120)),
        ) => |v, (snap, rec), _| {
            v.bg_ops.dashboard_running = false;
            ret!(v.bg_ops.dashboard_due.is_some());
            if_some!(r = rec => seq!(v.cached_recent_native_sessions = r; v.recent_sessions_rev = v.recent_sessions_rev.wrapping_add(1).max(1); v.bg_ops.dashboard_totals_dirty = false));
            seq!(*v.dashboard_rows.borrow_mut() = None; v.dashboard_snapshot = snap);
        });
    }
    pub fn refresh_recent_sessions_cache(&mut self) {
        self.cached_recent_native_sessions = self.coordinator.all_recent_native_sessions(120);
        self.recent_sessions_rev = self.recent_sessions_rev.wrapping_add(1).max(1);
    }
    pub fn prompt_folder_async<F>(&self, prompt_msg: &str, cx: &mut Context<Self>, on_picked: F)
    where
        F: FnOnce(&mut Self, PathBuf, &mut Context<Self>) + 'static,
    {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(SharedString::from(prompt_msg.to_string())),
        });
        spawn_cx!(cx => |wk, cx| {
            if let Ok(Ok(Some(ps))) = rx.await {
                if_some!(dir = ps.into_iter().next() => { let _ = wk.update(cx, |v, cx| { on_picked(v, dir, cx); cx.notify(); }); });
            }
        });
    }

    pub fn is_deck_dirty(&self, cx: &App) -> bool {
        self.deck_view.read(cx).deck_dirty
    }
    pub fn dirty_deck_draft_summary(&self, cx: &App) -> Option<(PathBuf, bool)> {
        let d = self.deck_view.read(cx);
        d.deck_dirty
            .then(|| {
                d.deck_draft_path
                    .clone()
                    .or_else(|| d.deck_selected_full_path.clone())
                    .map(|p| (p, d.deck_external_conflict))
            })
            .flatten()
    }
    pub fn current_deck_root(&self, cx: &App) -> Option<PathBuf> {
        self.deck_view.read(cx).current_deck_root()
    }
    pub fn set_deck_project_override(&self, path: String, cx: &mut App) {
        self.deck_view.update(cx, |d, cx| {
            d.deck_project_override = Some(path);
            d.deck_focus_dir = None;
            d.deck_last_dir_click = None;
            d.refresh_deck_files();
            cx.notify();
        });
    }
    pub fn refresh_deck_files(&self, cx: &mut App) {
        self.deck_view.update(cx, |d, cx| {
            d.refresh_deck_files();
            cx.notify();
        });
    }
    pub fn open_file_in_deck(&self, full_path: PathBuf, cx: &mut App) {
        self.deck_view.update(cx, |d, cx| {
            d.open_file_in_deck(full_path);
            cx.notify();
        });
    }
    pub fn is_split_files_focused(&self) -> bool {
        self.route == MR::SplitWorkspace && self.split_focused_pane == SplitPaneFocus::Files
    }
    pub fn is_deck_visible(&self) -> bool {
        matches!(self.route, MR::ProjectDeck | MR::SplitWorkspace)
    }
    fn split_stage_geometry(
        &self,
        win_w: f32,
        win_h: f32,
        sidebar_w: f32,
        s: f32,
    ) -> spw::SplitPaneGeometry {
        let top_h = (36.0 * s).round();
        let stage_x = sidebar_w;
        let stage_y = top_h;
        let stage_w = (win_w - sidebar_w).max(1.0);
        let stage_h = (win_h - top_h).max(1.0);
        let cfg = self.cfg();
        spw::compute_split_geometry(
            stage_x,
            stage_y,
            stage_w,
            stage_h,
            cfg.split_workspace_layout,
            cfg.split_workspace_ratio_h,
            cfg.split_workspace_ratio_v,
            SPLIT_SPLITTER_THICKNESS_BASE * s,
            s,
        )
    }
    /// Sync split-pane focus indicator after `ProjectDeckView` already focused its own handle,
    /// without redundantly calling back into `self.deck_view.update(...)`.
    pub fn mark_split_files_pane_focused_from_deck(&mut self, cx: &mut Context<Self>) {
        let changed = self.split_focused_pane != SplitPaneFocus::Files;
        self.split_focused_pane = SplitPaneFocus::Files;
        let cleared_find = self.active_input_surface == Some(IS::TerminalFind);
        if cleared_find {
            self.active_input_surface = None;
        }
        if changed || cleared_find {
            cx.notify();
        }
    }
    pub fn focus_split_pane(
        &mut self,
        pane: SplitPaneFocus,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        let changed = self.split_focused_pane != pane;
        let had_window = window.is_some();
        self.split_focused_pane = pane;
        match pane {
            SplitPaneFocus::Agent => {
                self.deck_view.update(cx, |d, cx| {
                    if d.active_input_surface.is_some() || !d.ime_marked_text.is_empty() {
                        d.clear_input_focus();
                        cx.notify();
                    }
                });
                if let Some(w) = window {
                    w.focus(&self.focus_handle);
                } else {
                    self.needs_focus = true;
                }
            }
            SplitPaneFocus::Files => {
                if self.active_input_surface == Some(IS::TerminalFind) {
                    self.active_input_surface = None;
                }
                if !had_window {
                    self.deck_view.update(cx, |d, cx| {
                        d.needs_focus = true;
                        cx.notify();
                    });
                }
            }
        }
        if changed || !had_window {
            cx.notify();
        }
    }
    pub(crate) fn sync_split_deck_root_to_active_session(&mut self, cx: &mut Context<Self>) {
        ret!(self.route != MR::SplitWorkspace);
        let Some(target) = self.coordinator.active_work_root() else {
            return;
        };
        let cur = self
            .current_deck_root(cx)
            .map(|p| p.to_string_lossy().into_owned());
        let same = cur
            .as_deref()
            .is_some_and(|c| c.trim_end_matches('/') == target.trim_end_matches('/'));
        ret!(same);
        if self.is_deck_dirty(cx) {
            return;
        }
        self.deck_view.update(cx, |d, cx| {
            d.prepare_for_project_open(Some(target), None);
            d.needs_focus = false;
            cx.notify();
        });
    }
    pub fn open_split_workspace(
        &mut self,
        project_path: Option<String>,
        preferred_mode: Option<DeckMode>,
        cx: &mut Context<Self>,
    ) {
        let cur_deck = self
            .current_deck_root(cx)
            .map(|p| p.to_string_lossy().into_owned());
        let target = if let Some(p) = project_path {
            if let Some(sid) = self.coordinator.preferred_visible_session_for_project(&p) {
                self.coordinator.select_session(&sid);
            }
            Some(p)
        } else if self.route == MR::ProjectDeck {
            if let Some(ref root) = cur_deck {
                if let Some(sid) = self.coordinator.preferred_visible_session_for_project(root) {
                    self.coordinator.select_session(&sid);
                }
            }
            cur_deck.or_else(|| self.coordinator.active_work_root())
        } else {
            self.coordinator.active_work_root()
        };
        self.deck_view.update(cx, |d, cx| {
            d.prepare_for_project_open(target, preferred_mode);
            d.needs_focus = false;
            cx.notify();
        });
        let ms_ = &mut self.cfg_mut().onboarding_milestones;
        when!(!ms_.iter().any(|m| m == "open_deck") => ms_.push("open_deck".into()); self.save());
        self.route = MR::SplitWorkspace;
        self.split_focused_pane = SplitPaneFocus::Agent;
        self.needs_focus = true;
        self.win_track.last_pty_resize_key = None;
        cx.notify();
    }
    pub fn toggle_split_workspace(&mut self, project_path: Option<String>, cx: &mut Context<Self>) {
        let cur = self
            .current_deck_root(cx)
            .map(|p| p.to_string_lossy().into_owned());
        let same_target = match (&project_path, &cur) {
            (None, _) => true,
            (Some(a), Some(b)) => a.trim_end_matches('/') == b.trim_end_matches('/'),
            _ => false,
        };
        if self.route == MR::SplitWorkspace {
            if self.is_deck_dirty(cx) {
                self.deck_view.update(cx, |d, cx| {
                    d.pending_unsaved_md_action = Some(PendingUnsavedMdAction::CloseDeck);
                    cx.notify();
                });
                cx.notify();
                return;
            }
            if same_target {
                self.return_to_workspace();
                self.needs_focus = true;
                self.win_track.last_pty_resize_key = None;
                cx.notify();
                return;
            }
        }
        self.open_split_workspace(project_path, None, cx);
    }
    pub fn toggle_split_or_expand_files_from_deck(&mut self, cx: &mut Context<Self>) {
        if self.route == MR::SplitWorkspace {
            self.route = MR::ProjectDeck;
            self.deck_view.update(cx, |d, cx| {
                d.needs_focus = true;
                cx.notify();
            });
            cx.notify();
        } else {
            self.open_split_workspace(None, None, cx);
        }
    }
    pub fn toggle_split_workspace_orientation(&mut self, cx: &mut Context<Self>) {
        let next = self.cfg().split_workspace_layout.toggle_orientation();
        self.cfg_mut().split_workspace_layout = next;
        self.save();
        if self.route != MR::SplitWorkspace {
            self.open_split_workspace(None, None, cx);
            return;
        }
        self.win_track.last_pty_resize_key = None;
        self.deck_view.update(cx, |d, cx| {
            d.reset_deck_markdown_list_layout();
            cx.notify();
        });
        cx.notify();
    }
    pub fn swap_split_workspace_panes(&mut self, cx: &mut Context<Self>) {
        let next = self.cfg().split_workspace_layout.swap_panes();
        self.cfg_mut().split_workspace_layout = next;
        self.save();
        if self.route != MR::SplitWorkspace {
            self.open_split_workspace(None, None, cx);
            return;
        }
        cx.notify();
    }
    pub fn handle_zoom_action(&mut self, direction: i8, cx: &mut Context<Self>) {
        if self.deck_view.read(cx).has_lightbox()
            || self.route == MR::ProjectDeck
            || self.is_split_files_focused()
        {
            self.deck_view.update(cx, |d, cx| {
                d.handle_zoom_action(direction);
                cx.notify();
            });
            return;
        }
        let fs = &mut self.cfg_mut().font_size;
        *fs = if direction > 0 {
            (*fs + 1.0).min(30.0)
        } else if direction < 0 {
            (*fs - 1.0).max(10.0)
        } else {
            14.0
        };
        self.save();
    }
    pub fn request_open_file_in_deck(&mut self, full_path: PathBuf, cx: &mut Context<Self>) {
        self.deck_view
            .update(cx, |d, cx| d.request_open_file_in_deck(full_path, cx));
        cx.notify();
    }
    pub fn open_file_in_deck_preview(
        &mut self,
        full_path: PathBuf,
        line_range: Option<(usize, usize)>,
        cx: &mut Context<Self>,
    ) {
        self.deck_view.update(cx, |d, cx| {
            d.open_file_in_deck_preview(full_path, line_range, cx);
            d.needs_focus = true;
        });
        if self.route == MR::SplitWorkspace {
            self.split_focused_pane = SplitPaneFocus::Files;
            seq!(self.term_cmd_hover_link = false; self.term_hover_link_cache = None; cx.notify());
        } else {
            seq!(self.term_cmd_hover_link = false; self.term_hover_link_cache = None; self.route = MR::ProjectDeck; cx.notify());
        }
    }
    pub fn open_live_url_in_deck(&mut self, url: String, cx: &mut Context<Self>) {
        self.deck_view.update(cx, |d, cx| {
            d.open_live_url_in_deck(url);
            d.needs_focus = true;
            cx.notify();
        });
        if self.route == MR::SplitWorkspace {
            self.split_focused_pane = SplitPaneFocus::Files;
            cx.notify();
        } else {
            seq!(self.route = MR::ProjectDeck; cx.notify());
        }
    }
    pub fn return_to_workspace_from_deck(
        &mut self,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        self.return_to_workspace();
        if let Some(w) = window {
            w.focus(&self.focus_handle);
        } else {
            self.needs_focus = true;
        }
        cx.notify();
    }
    pub fn switch_to_agent_workspace(&mut self, session_id: Option<&str>, cx: &mut Context<Self>) {
        when!(self.route == MR::ProjectDeck && self.is_deck_dirty(cx) => {
            let sid = session_id.map(str::to_string);
            self.deck_view.update(cx, |d, cx| {
                d.pending_unsaved_md_action = Some(PendingUnsavedMdAction::SwitchToSession(sid));
                cx.notify();
            });
            cx.notify();
            return;
        });
        if let Some(sid) = session_id {
            when!(self.coordinator.active_session_id.as_deref() != Some(sid) => self.can_jump_back_attention = false);
            self.coordinator.select_session(sid);
        } else if let Some(sid) = self.coordinator.active_session_id.clone() {
            when!(self.coordinator.mark_session_done_reviewed(&sid) => self.coordinator.sync_workspace_to_hub());
        }
        if self.route == MR::SplitWorkspace {
            self.sync_split_deck_root_to_active_session(cx);
            self.focus_split_pane(SplitPaneFocus::Agent, None, cx);
            return;
        }
        seq!(self.return_to_workspace(); self.needs_focus = true; cx.notify());
    }
    pub fn switch_project_session_by_index(&mut self, index: usize, cx: &mut Context<Self>) {
        ret!(self.active_modal.is_some());
        if self.route == MR::MissionControl {
            when!(index < 4 => self.focus_matrix_slot(index, None, cx));
            return;
        }
        let proj = if self.route == MR::ProjectDeck {
            self.current_deck_root(cx)
                .map(|p| p.to_string_lossy().into_owned())
                .or_else(|| self.coordinator.active_project_path())
        } else {
            self.coordinator.active_project_path()
        };
        let Some(proj) = proj else {
            return;
        };
        let sids = self
            .coordinator
            .ordered_visible_session_ids_for_project(&proj);
        let Some(target_sid) = sids.get(index) else {
            return;
        };
        self.dismiss_transient_popovers();
        self.switch_to_agent_workspace(Some(target_sid), cx);
    }
    pub fn open_project_deck(
        &mut self,
        project_path: Option<String>,
        preferred_mode: Option<DeckMode>,
        cx: &mut Context<Self>,
    ) {
        let target = project_path.or_else(|| self.coordinator.active_work_root());
        self.deck_view.update(cx, |d, cx| {
            d.prepare_for_project_open(target, preferred_mode);
            d.needs_focus = true;
            cx.notify();
        });
        let ms_ = &mut self.cfg_mut().onboarding_milestones;
        when!(!ms_.iter().any(|m| m == "open_deck") => ms_.push("open_deck".into()); self.save());
        seq!(self.route = MR::ProjectDeck; cx.notify());
    }
    pub fn toggle_project_deck(
        &mut self,
        project_path: Option<String>,
        preferred_mode: Option<DeckMode>,
        cx: &mut Context<Self>,
    ) {
        let cur = self
            .current_deck_root(cx)
            .map(|p| p.to_string_lossy().into_owned());
        let same_target = match (&project_path, &cur) {
            (None, _) => true,
            (Some(a), Some(b)) => a.trim_end_matches('/') == b.trim_end_matches('/'),
            _ => false,
        };
        when!(self.route == MR::ProjectDeck && same_target => {
            if let Some(ref root) = cur {
                if let Some(sid) = self.coordinator.preferred_visible_session_for_project(root) {
                    self.switch_to_agent_workspace(Some(&sid), cx);
                } else {
                    let msg = sel!(
                        self.cfg().language == Language::En =>
                        "No active sessions in this project; staying in Files view";
                        "当前项目下暂无会话，已保持在文件视图"
                    );
                    self.toast_n(msg, cx);
                }
                return;
            }
            if self.is_deck_dirty(cx) {
                self.deck_view.update(cx, |d, cx| {
                    d.pending_unsaved_md_action = Some(PendingUnsavedMdAction::CloseDeck);
                    cx.notify();
                });
            } else {
                self.return_to_workspace();
                self.needs_focus = true;
            }
            return cx.notify()
        });
        when!(self.route == MR::ProjectDeck && self.is_deck_dirty(cx) => {
            self.deck_view.update(cx, |d, cx| {
                d.pending_unsaved_md_action = Some(PendingUnsavedMdAction::CloseDeck);
                cx.notify();
            });
            cx.notify();
            return;
        });
        self.open_project_deck(project_path, preferred_mode, cx);
    }
    pub fn toggle_drawer(&mut self, target: ActiveDrawer, cx: &mut Context<Self>) {
        when!(self.active_drawer == Some(target) => self.active_drawer = None; else => self.active_drawer = Some(target); self.route = MR::Workspace);
        cx.notify();
    }
    pub(crate) fn close_radial_launcher(&mut self) {
        seq!(self.radial_launcher_project = None; self.radial_launcher_anchor = None);
    }
    pub(crate) fn toggle_radial_launcher(
        &mut self,
        project_path: String,
        anchor: Option<(f32, f32)>,
    ) {
        when!(self.radial_launcher_project.as_deref() == Some(project_path.as_str()) => self.close_radial_launcher(); else => {
            seq!(self.sidebar_project_menu = None; self.sidebar_session_menu = None; self.sidebar_splitter_menu = None; self.radial_launcher_project = Some(project_path); self.radial_launcher_anchor = anchor);
        });
    }
    fns! {
        fn resolve_matrix_visible(&mut self) -> (LiveMatrixScopeResolution, Vec<String>) {
            let sc = self.resolve_live_matrix_scope();
            let (vis, _) = self.matrix_state.resolve_slots_for_project(&sc.scope_key, &sc.scoped_ids, self.coordinator.active_session_id.as_deref(), sc.resolved.max_visible_panes);
            (sc, vis)
        }
    }
    pub fn focus_matrix_slot(
        &mut self,
        slot_idx: usize,
        explicit_session_id: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        let (_, vis) = self.resolve_matrix_visible();
        ret!(vis.is_empty());
        let slot = slot_idx.min(vis.len() - 1);
        seq!(self.matrix_state.active_slot = slot; self.active_input_surface = Some(IS::Terminal); self.reset_cursor_blink());
        if_some!(sid = explicit_session_id.map(str::to_string).or_else(|| vis.get(slot).cloned()) => self.coordinator.select_session(&sid));
        cx.notify();
    }
    pub fn focus_matrix_neighbor(
        &mut self,
        dir: mcl::MatrixFocusDirection,
        cx: &mut Context<Self>,
    ) {
        ret!(
            self.route != MR::MissionControl
                || self.matrix_state.view_mode != mcs::MatrixViewMode::ProjectLive
        );
        let (sc, vis) = self.resolve_matrix_visible();
        self.focus_matrix_slot(
            mcl::matrix_neighbor_slot(
                sc.resolved.effective_mode,
                vis.len(),
                self.matrix_state.active_slot,
                dir,
            ),
            None,
            cx,
        );
    }
    pub fn open_review_child_side_by_side(
        &mut self,
        parent_id: &str,
        child_id: &str,
        cx: &mut Context<Self>,
    ) {
        let proj = some_or!(self
            .coordinator
            .sessions
            .iter()
            .find(|s| s.id == child_id)
            .map(|s| s.project_path.clone()));
        let lm = self
            .matrix_state
            .set_side_by_side_pair(&proj, parent_id, child_id);
        seq!(self.cfg_mut().project_matrix_layouts.insert(proj, lm); self.coordinator.select_session(child_id); self.route = MR::MissionControl; cx.notify());
    }
    pub fn tile_orchestration_in_live_matrix(&mut self, run_id: &str, cx: &mut Context<Self>) {
        let run = some_or!(self
            .coordinator
            .orchestration_store
            .runs
            .iter()
            .find(|r| r.run_id == run_id)
            .cloned());
        let has = |id: &str| self.coordinator.sessions.iter().any(|s| s.id == id);
        let mut slots: Vec<String> = has(&run.lead_session_id)
            .then(|| run.lead_session_id.clone())
            .into_iter()
            .collect();
        for step in &run.steps {
            if slots.len() >= 4 {
                break;
            }
            if_some!(ref w = step.worker_session_id => when!(!slots.contains(w) && has(w) => slots.push(w.clone())));
        }
        when!(slots.is_empty() => return self.toast_n("当前编排尚无可铺开的活跃会话", cx));
        let n = slots.len();
        const LM: [MatrixLayoutMode; 4] = [
            MatrixLayoutMode::Auto,
            MatrixLayoutMode::SplitHorizontal,
            MatrixLayoutMode::MainLeftTwoRight,
            MatrixLayoutMode::Grid2x2,
        ];
        seq!(self.matrix_state.view_mode = mcs::MatrixViewMode::ProjectLive; self.matrix_state.active_slot = 0);
        self.matrix_state
            .pane_slots_by_project
            .insert(run.repo_root.clone(), slots.clone());
        self.cfg_mut()
            .project_matrix_layouts
            .insert(run.repo_root, LM[(n - 1).min(3)]);
        seq!(self.coordinator.select_session(&slots[0]); self.route = MR::MissionControl);
        self.toast_n(format!("✓ 已将本次编排的 {n} 个会话铺开至多终端矩阵"), cx);
    }
    pub fn refresh_global_prompt_search(&mut self, cx: &mut Context<Self>) {
        let gen = self.bg_ops.prompt_generation.clone();
        let id = gen.fetch_add(1, Relaxed) + 1;
        seq!(self.prompt_search_selected_idx = 0; self.prompt_search_result = Default::default(); self.prompt_search_scroll_handle.scroll_to_item(0, ScrollStrategy::Top));
        spawn_cx!(cx => |wk, cx| {
            Timer::after(ms(80)).await;
            ret!(gen.load(Relaxed) != id);
            let Ok(Some(job)) = wk.update(cx, |v, _| {
                (v.active_modal == Some(AM::GlobalPromptSearch)).then(|| {
                    let sc = v.prompt_search_scope_current_project.then(|| v.coordinator.active_session().map(|s| s.project_path.clone())).flatten();
                    v.coordinator.prompt_search_job(v.prompt_search_buf.as_str().to_owned(), sc, 200)
                })
            }) else { return; };
            let res = cx.background_executor().spawn(async move { job(Box::new(move || gen.load(Relaxed) != id)) }).await;
            let _ = wk.update(cx, |v, cx| when!(v.bg_ops.prompt_generation.load(Relaxed) == id => {
                seq!(v.prompt_search_result = res; v.prompt_search_selected_idx = 0; v.prompt_search_scroll_handle.scroll_to_item(0, ScrollStrategy::Top); v.load_selected_prompt(cx); cx.notify());
            }));
        });
    }
    pub fn load_selected_prompt(&mut self, cx: &mut Context<Self>) {
        let idx = self.prompt_search_selected_idx;
        let loc = some_or!(self
            .prompt_search_result
            .hits
            .get(idx)
            .and_then(|h| h.entry.locator.clone()));
        let id = self.bg_ops.prompt_generation.load(Relaxed);
        bg!(cx, move || snaildock_adapters::read_prompt_history_locator(&loc) => |v, txt, _| {
            ret!(v.bg_ops.prompt_generation.load(Relaxed) != id);
            if_some!(h = v.prompt_search_result.hits.get_mut(idx) => { if_some!(full = txt => h.entry.prompt_text = full); h.entry.locator = None; });
        });
    }
    fns! {
        fn open_modal_surface(&mut self, m: ActiveModal, surf: InputSurfaceId, cx: &mut Ctx) { self.active_modal = Some(m); self.focus_input_surface(surf); cx.notify(); }
        fn session_agent_kind(&self, sid: &str) -> AgentKind { self.coordinator.sessions.iter().find(|s| s.id == sid).map_or(AK::Claude, |s| s.effective_agent_kind()) }
    }
    pub fn open_global_prompt_search(&mut self, cx: &mut Context<Self>) {
        seq!(self.prompt_search_selected_idx = 0; self.refresh_global_prompt_search(cx); self.open_modal_surface(AM::GlobalPromptSearch, IS::GlobalPromptSearch, cx));
    }
    fn reset_palette_scroll(&self) {
        self.palette_scroll_handle.scroll_to_item(0);
        self.palette_scroll_handle.set_offset(Point::default());
    }
    fn sync_palette_scroll(&self, items: &[modals::PaletteCommandItem]) {
        if items.is_empty() || self.palette_selected_idx == 0 {
            self.reset_palette_scroll();
        } else {
            let empty_q = self.palette_buf.as_str().trim().is_empty();
            let ix =
                modals::palette_child_index_for_item(items, empty_q, self.palette_selected_idx);
            self.palette_scroll_handle.scroll_to_item(ix);
        }
    }
    pub fn open_command_palette(&mut self, cx: &mut Context<Self>) {
        seq!(self.palette_buf.clear(); self.palette_selected_idx = 0; self.theme_preview_override = None; self.reset_palette_scroll(); self.open_modal_surface(AM::CommandPalette, IS::CommandPalette, cx));
    }
    pub fn open_new_project_modal(&mut self, cx: &mut Context<Self>) {
        seq!(self.modal_primary_buf.clear(); self.new_project_open_existing_mode = false; self.modal_selected_agent = self.default_preferred_ai_agent(); self.open_modal_surface(AM::NewProject, IS::ModalPrimary, cx));
    }
    pub fn confirm_new_project_modal(&mut self, cx: &mut Context<Self>) {
        let (name, par) = (
            self.modal_primary_buf.as_str().trim().to_string(),
            self.new_project_parent_buf.as_str().trim().to_string(),
        );
        let dir = ok_or!(resolve_new_project_target(&par, &name, self.new_project_open_existing_mode) => |k| { let m = self.tr(k); self.toast(m); });
        when!(!par.is_empty() => self.cfg_mut().new_project_parent_dir = Some(par); self.save());
        when!(dir.is_file() => { let m = self.tr("newProject.statusFileConflict"); self.toast(m); return; });
        when!(!self.is_agent_installed(self.modal_selected_agent) => {
            let m = self.trf("toast.workspace.agentNotInstalled", &[self.modal_selected_agent.display_name()]);
            self.toast(m); return;
        });
        let () = ok_or!(std::fs::create_dir_all(&dir) => |e| { let m = self.trf("newProject.createFailed", &[&e.to_string()]); self.toast(m); });
        let s = dir.to_string_lossy().into_owned();
        let _ = self
            .coordinator
            .spawn_session(&s, self.modal_selected_agent, None);
        self.set_deck_project_override(s, cx);
        seq!(self.active_modal = None; self.return_to_workspace());
    }
    pub fn open_handoff_modal(&mut self, from_session_id: &str, cx: &mut Context<Self>) {
        seq!(self.modal_target_session_id = Some(from_session_id.into()); self.modal_selected_agent = self.session_agent_kind(from_session_id); self.modal_primary_buf.clear(); self.open_modal_surface(AM::Handoff, IS::ModalPrimary, cx));
    }
    pub fn open_review_modal(&mut self, from_session_id: &str, cx: &mut Context<Self>) {
        let rev =
            sel!(self.session_agent_kind(from_session_id) == AK::Claude => AK::Codex; AK::Claude);
        seq!(self.modal_target_session_id = Some(from_session_id.into()); self.modal_selected_agent = rev; self.modal_primary_buf.clear(); self.open_modal_surface(AM::CrossReview, IS::ModalPrimary, cx));
    }

    pub fn selected_terminal_text(&self) -> Option<String> {
        let (a, b) = (self.term_selection_anchor?, self.term_selection_end?);
        ret!(a == b => None);
        let txt = self.active_pty()?.extract_text_abs_range(a, b);
        (!txt.is_empty()).then_some(txt)
    }
    pub fn select_all_terminal_or_input(&mut self, cx: &mut Context<Self>) {
        let surf = self.effective_input_surface();
        when!(surf != IS::Terminal => {
            if let Some(b) = self.input_buffer_mut(surf) { seq!(b.select_all(); cx.notify()); }
            return
        });
        when!((self.route == MR::ProjectDeck || self.is_split_files_focused()) && self.active_modal.is_none() => {
            self.deck_view.update(cx, |d, cx| d.select_all(cx));
            return
        });
        if_some!((a, b) = self.active_pty().and_then(|p| p.select_all_abs_range()) => seq!(self.term_selection_anchor = Some(a); self.term_selection_end = Some(b); cx.notify()));
    }
    fn refresh_terminal_matches(&mut self, cx: &mut Ctx) {
        let q = self.terminal_find_buf.as_str().trim();
        when!(!self.terminal_find_open || q.is_empty() => seq!(self.bg_ops.find_source = None; self.terminal_matches = Default::default(); self.bg_ops.find_jump = false; return));
        let sess = some_or!(self.coordinator.active_session());
        let pty = some_or!(sess.live_pty());
        let ver = pty.version();
        if_some!((sid, sq, sv) = &self.bg_ops.find_source => when!(sid == &sess.id && sq == q => ret!(*sv == ver); else => self.terminal_matches = Default::default()));
        ret!(self.bg_ops.find_pending);
        let (sid, query, pty) = (sess.id.clone(), q.to_owned(), pty.clone());
        let (w_pty, needle) = (pty.clone(), query.clone());
        self.bg_ops.find_pending = true;
        bg!(cx, move || w_pty.search_matches(&needle) => |v, matches, _| {
            v.bg_ops.find_pending = false;
            ret!(!v.terminal_find_open || v.terminal_find_buf.as_str().trim() != query || !v.active_pty().is_some_and(|a| Arc::ptr_eq(a, &pty)));
            when!(take(&mut v.bg_ops.find_jump) => {
                v.terminal_find_match_idx = matches.len().saturating_sub(1);
                if_some!(last = matches.last() => pty.scroll_to_abs_line(last.abs_line));
            });
            seq!(v.bg_ops.find_source = Some((sid, query, ver)); v.terminal_matches = Arc::new(matches));
        });
    }
    pub fn step_terminal_find_match(&mut self, delta: isize, cx: &mut Context<Self>) {
        when!(!self.terminal_find_open => self.terminal_find_open = true; self.focus_input_surface(IS::TerminalFind));
        self.refresh_terminal_matches(cx);
        if_some!(pty = self.active_pty().cloned() => when!(!self.terminal_matches.is_empty() => {
            let (n, cur) = (self.terminal_matches.len(), self.terminal_find_match_idx % self.terminal_matches.len());
            let next = sel!(delta >= 0 => (cur + 1) % n; sel!(cur == 0 => n - 1; cur - 1));
            seq!(self.terminal_find_match_idx = next; pty.scroll_to_abs_line(self.terminal_matches[next].abs_line));
        }));
        cx.notify();
    }
    pub fn copy_terminal_selection_or_screen(&mut self, cx: &mut Context<Self>) {
        let surf = self.effective_input_surface();
        when!(surf != IS::Terminal => {
            if_some!(s = self.input_buffer_mut(surf).and_then(|b| b.selected_text()) => cx.write_to_clipboard(ClipboardItem::new_string(s)); return);
        });
        when!((self.route == MR::ProjectDeck || self.is_split_files_focused()) && self.active_modal.is_none() => {
            self.deck_view.update(cx, |d, cx| d.copy_selection(cx));
            return
        });
        if_some!(s = self.selected_terminal_text() => {
            seq!(cx.write_to_clipboard(ClipboardItem::new_string(s)); self.term_selection_anchor = None; self.term_selection_end = None);
            return self.toast_n("✓ 已复制终端选区文本", cx);
        });
        if_some!(p = self.active_pty() => {
            cx.write_to_clipboard(ClipboardItem::new_string(p.shared_snapshot().plain_lines.join("\n")));
            self.toast_n("✓ 已复制当前终端屏幕文本", cx);
        });
    }
    pub fn active_pinned_composer_status(&self) -> Option<snaildock_terminal::PinnedComposerStatus> {
        let s = self.coordinator.active_session()?;
        s.live_pty()?
            .pinned_composer_status(s.effective_agent_kind() != AK::Shell)
    }
    fns! {
        fn insert_into_input_surface(&mut self, surf: InputSurfaceId, text: &str, cx: &mut Ctx) {
            let (chg, lim) = self.input_buffer_mut(surf).map_or((false, false), |b| (b.insert_str(text), b.take_limit_exceeded()));
            if lim { let m = self.tr("deck.editor.limitExceeded"); self.toast_n(m, cx); } else if chg { seq!(self.on_input_surface_mutated(surf, cx); cx.notify()); }
        }
        fn send_to_active_pty(&mut self, bytes: &[u8], keep_scroll: bool) { when!(keep_scroll => self.coordinator.send_input_to_active_keep_scroll(bytes); else => self.coordinator.send_input_to_active(bytes)); }
        fn dismiss_transient_popovers(&mut self) -> bool {
            clear_any!(b: [self.show_telemetry_popover, self.show_system_popover, self.show_app_menu_popover, self.show_checklist_popover];
                o: [self.active_drawer, self.dashboard_open_dropdown, self.dashboard_pricing_popover_model, self.term_context_menu, self.sidebar_splitter_menu, self.sidebar_project_menu, self.sidebar_session_menu, self.clear_history_confirm_project])
        }
    }
    pub fn smart_paste_to_terminal(&mut self, cx: &mut Context<Self>) {
        let clip = |cx: &App| {
            cx.read_from_clipboard()
                .and_then(|i| i.text())
                .filter(|t| !t.is_empty())
        };
        let surf = self.effective_input_surface();
        when!(surf != IS::Terminal => { if_some!(t = clip(cx) => self.insert_into_input_surface(surf, &t, cx)); return });
        when!((self.route == MR::ProjectDeck || self.is_split_files_focused()) && self.active_modal.is_none() => {
            self.deck_view.update(cx, |d, cx| d.paste_into_input(cx));
            return
        });
        let keep = self.active_pinned_composer_status().is_some();
        if_some!(img = plat::stage_clipboard_image_to_temp() => {
            self.coordinator.paste_text_to_active(&format!("{} ", img.display()), keep);
            return self.toast_n(format!("✓ 已暂存剪贴板图片并填入路径 {}", img.display()), cx);
        });
        let txt = some_or!(clip(cx));
        let (multi, brk) = (
            txt.trim_end_matches(['\r', '\n']).contains('\n'),
            self.active_pty().is_some_and(|p| p.is_bracketed_paste()),
        );
        when!(multi && !brk => self.pending_multiline_paste = Some(txt); else => self.coordinator.paste_text_to_active(&txt, keep));
        cx.notify();
    }
    pub fn commit_text_input(&mut self, text: &str, cx: &mut Context<Self>) {
        ret!(text.is_empty());
        self.reset_cursor_blink();
        let surf = self.effective_input_surface();
        when!(surf != IS::Terminal => self.insert_into_input_surface(surf, text, cx); return);
        when!(self.route == MR::Dashboard => self.handle_dashboard_single_key(text, cx); return);
        ret!(
            self.route == MR::ProjectDeck
                || self.is_split_files_focused()
                || (self.route == MR::MissionControl
                    && self.matrix_state.view_mode != mcs::MatrixViewMode::ProjectLive)
        );
        seq!(self.term_selection_anchor = None; self.term_selection_end = None);
        let keep = self.active_pinned_composer_status().is_some();
        seq!(self.send_to_active_pty(text.as_bytes(), keep); cx.notify());
    }
    fn handle_modal_enter(&mut self, modal: ActiveModal, cx: &mut Ctx) {
        let (text, sid) = (
            self.modal_primary_buf.as_str().to_string(),
            self.modal_target_session_id.clone(),
        );
        match modal {
            AM::RenameSession => {
                seq!(if_some!(s = sid => self.coordinator.rename_session(&s, &text)); self.active_modal = None)
            }
            AM::NewProject => self.confirm_new_project_modal(cx),
            AM::Handoff => {
                if_some!(s = sid => if let Err(e) = self.coordinator.request_handoff_with_scope(&s, self.modal_selected_agent, &text, self.modal_handoff_scope) {
                    let m = self.trf("handoff.toast.launchFailed", &[&e.to_string()]);
                    self.toast(m);
                });
                self.active_modal = None;
            }
            AM::CrossReview => {
                if_some!(s = sid => if let Ok(cid) = self.coordinator.start_cross_review_with_scope(&s, self.modal_selected_agent, &text, self.modal_handoff_scope) {
                    self.open_review_child_side_by_side(&s, &cid, cx);
                });
                self.active_modal = None;
            }
            _ => {}
        }
        seq!(self.active_input_surface = None; Self::stop_n(cx));
    }
    fn handle_surface_key(
        &mut self,
        surf: InputSurfaceId,
        key: &str,
        ev: &KeyDownEvent,
        w: &Window,
        cx: &mut Ctx,
    ) {
        let mods = &ev.keystroke.modifiers;
        when!(key == "escape" => {
            if self.active_modal.is_some() {
                when!(self.active_modal == Some(AM::Onboarding) => self.cfg_mut().welcome_completed = true; self.save());
                seq!(self.theme_preview_override = None; self.active_modal = None);
            } else {
                match surf {
                    IS::DashboardSearch => self.dashboard_search_focused = false,
                    IS::TerminalFind => self.terminal_find_open = false,
                    _ => {}
                }
            }
            seq!(self.active_input_surface = None; return Self::stop_n(cx));
        });
        when!(surf == IS::GlobalPromptSearch && matches!(key, "up" | "down" | "enter") => {
            when!(key == "enter" => {
                if_some!(h = self.prompt_search_result.hits.get(self.prompt_search_selected_idx).cloned() => crate::prompt_search::execute_prompt_search_hit(self, &h, mods.shift, cx));
            } else {
                let n = self.prompt_search_result.hits.len();
                when!(n > 0 => seq!(self.prompt_search_selected_idx = step_idx(self.prompt_search_selected_idx, n, key == "up"); self.prompt_search_scroll_handle.scroll_to_item(self.prompt_search_selected_idx, ScrollStrategy::Center)));
                seq!(self.load_selected_prompt(cx); cx.notify());
            });
            return cx.stop_propagation()
        });
        when!(surf == IS::CommandPalette && matches!(key, "up" | "down" | "enter") => {
            let items = modals::cached_palette_items(self);
            when!(key == "enter" => if_some!(it = items.get(self.palette_selected_idx) => modals::execute_palette_command(self, &it.id.clone(), cx));
                  else => when!(!items.is_empty() => seq!(self.palette_selected_idx = step_idx(self.palette_selected_idx, items.len(), key == "up"); self.theme_preview_override = items[self.palette_selected_idx].preview_theme; self.sync_palette_scroll(&items); cx.notify())));
            return cx.stop_propagation()
        });
        when!(surf == IS::TerminalFind && key == "enter" => self.step_terminal_find_match(sel!(mods.shift => -1; 1), cx); cx.stop_propagation(); return);
        when!(key == "tab" => when!(self.active_modal == Some(AM::NewProject) => seq!(self.focus_input_surface(sel!(surf == IS::NewProjectParentDir => IS::ModalPrimary; IS::NewProjectParentDir)); return Self::stop_n(cx))));
        when!(key == "enter" => if_some!(m = self.active_modal => self.handle_modal_enter(m, cx); return));
        if_some!((true, mut_, lim) = self.input_buffer_mut(surf).map(|b| { let (c, m) = b.handle_key_down(ev, cx); (c, m, c && b.take_limit_exceeded()) }) => {
            self.sync_surface_single_line_scroll(surf, w);
            if lim { let m = self.tr("deck.editor.limitExceeded"); self.toast(m); } else if mut_ { self.on_input_surface_mutated(surf, cx); }
            Self::stop_n(cx);
        });
    }
    fn handle_global_key_down(&mut self, ev: &KeyDownEvent, w: &mut Window, cx: &mut Ctx) {
        self.reset_cursor_blink();
        let (key, mods) = (ev.keystroke.key.as_str(), &ev.keystroke.modifiers);
        let cmd = mods.platform;
        when!(self.deck_view.read(cx).has_lightbox() => {
            when!(self.deck_view.update(cx, |d, cx| d.handle_lightbox_key(key, cmd, w, cx)) => {
                cx.stop_propagation();
                cx.notify();
                return;
            });
        });
        let surf = self.effective_input_surface();
        when!(cmd && mods.shift && !mods.alt && !mods.control && surf == IS::Terminal && (self.route == MR::Workspace || (self.route == MR::SplitWorkspace && !self.is_split_files_focused())) && matches!(key, "up" | "down") => {
            let moved = self.active_pty().is_some_and(|p| sel!(key == "up" => p.jump_to_prev_prompt(); p.jump_to_next_prompt()));
            when!(moved => Self::stop_n(cx); return);
        });
        when!(cmd && key.eq_ignore_ascii_case("s") && self.is_deck_visible() => {
            when!(self.deck_view.update(cx, |d, cx| d.try_cmd_s(cx)) => {
                cx.stop_propagation();
                cx.notify();
                return;
            });
        });
        when!(surf != IS::Terminal => self.handle_surface_key(surf, key, ev, w, cx); return);
        when!(key == "escape" && self.dismiss_transient_popovers() => Self::stop_n(cx); return);
        when!(self.active_modal.is_some() => {
            when!(key == "escape" => {
                when!(matches!(self.active_modal, Some(AM::Settings | AM::AddAccount)) => {
                    self.close_settings_modal(Some(w), cx);
                    cx.stop_propagation();
                    return;
                });
                when!(self.active_modal == Some(AM::OrchestrationPlanApproval) => {
                    if_some!((rid, rev) = self.shown_pending_plan_identity.clone() => match self.coordinator.cancel_pending_plan_checked(&rid, rev) {
                        Ok(_) => self.toast("已取消本次编排派单"), Err(e) => self.toast(e)
                    });
                    when!(self.coordinator.pending_plan_approval_count() > 0 => Self::stop_n(cx); return);
                });
                seq!(self.shown_pending_plan_identity = None; self.theme_preview_override = None; self.active_modal = None; Self::stop_n(cx));
            });
            return
        });
        when!(self.radial_launcher_project.is_some() && key == "escape" => self.close_radial_launcher(); Self::stop_n(cx); return);
        match self.route {
            MR::ProjectDeck => {
                when!(key == "escape" => {
                    if self.is_deck_dirty(cx) {
                        self.deck_view.update(cx, |d, cx| {
                            d.pending_unsaved_md_action = Some(PendingUnsavedMdAction::CloseDeck);
                            cx.notify();
                        });
                    } else {
                        self.return_to_workspace();
                    }
                    Self::stop_n(cx);
                });
                return;
            }
            MR::SplitWorkspace if self.is_split_files_focused() => {
                return;
            }
            MR::Dashboard => {
                if key == "escape" {
                    if self.dashboard_day_override.take().is_some() {
                        self.refresh_dashboard_cache();
                    } else if self.dashboard_model_filter.take().is_none() {
                        self.route = MR::Workspace;
                    }
                    Self::stop_n(cx);
                } else if !cmd
                    && !mods.control
                    && !mods.alt
                    && self.handle_dashboard_single_key(key, cx)
                {
                    cx.stop_propagation();
                }
                return;
            }
            MR::MissionControl
                if self.matrix_state.view_mode == mcs::MatrixViewMode::AllOverview =>
            {
                when!(key == "escape" => self.route = MR::Workspace; Self::stop_n(cx));
                return;
            }
            _ => {}
        }
        when!(mods.control && !cmd => {
            when!(key.eq_ignore_ascii_case("c") && self.selected_terminal_text().is_some() => self.copy_terminal_selection_or_screen(cx); cx.stop_propagation(); return);
            when!(key.eq_ignore_ascii_case("v") => self.smart_paste_to_terminal(cx); cx.stop_propagation(); return);
        });
        let mut app_cur = false;
        if let Some(s) = self.coordinator.active_session() {
            let (dorm, exited, sid) = (
                s.is_dormant(),
                s.live_pty().is_some_and(|p| p.is_exited()),
                s.id.clone(),
            );
            if_some!(p = s.live_pty() => app_cur = p.app_cursor_keys());
            when!(dorm || (exited && key == "enter") => {
                when!(key == "enter" => {
                    if let Err(e) = self.coordinator.wake_dormant_session(&sid) {
                        let pfx = sel!(dorm => "唤醒会话失败"; "恢复会话失败");
                        self.toast(format!("{pfx}：{e}"));
                    }
                    Self::stop_n(cx);
                });
                return
            });
        }
        if_some!(bytes = terminal::encode_special_terminal_key_event(ev, app_cur) => {
            seq!(self.term_selection_anchor = None; self.term_selection_end = None);
            let plain_ent = key == "enter" && !mods.shift && !mods.alt && !mods.control;
            let keep = self.active_pinned_composer_status().is_some_and(|st| !plain_ent || st.footer_rows >= 3);
            seq!(self.send_to_active_pty(&bytes, keep); Self::stop_n(cx));
        });
    }
    pub fn current_workspace_ui_state(&self, cx: &App) -> WorkspaceUiRestoreState {
        let mut st = WorkspaceUiRestoreState {
            route: match self.route { MR::Workspace => "workspace", MR::ProjectDeck => "project-deck", MR::SplitWorkspace => "split-workspace", MR::MissionControl => "mission-control", MR::Dashboard => "dashboard" }.into(),
            sidebar_hidden: self.sidebar_hidden,
            recent_sidebar_tab: sel!(self.recent_sidebar_tab == RecentSidebarTab::Tasks => "tasks"; "projects").into(),
            matrix_view_mode: sel!(self.matrix_state.view_mode == mcs::MatrixViewMode::AllOverview => "all-overview"; "project-live").into(),
            matrix_live_scope: sel!(self.matrix_state.live_scope == mcs::MatrixLiveScope::CurrentProject => "current-project"; "all-sessions").into(),
            ..Default::default()
        };
        self.deck_view.read(cx).fill_ui_restore_state(&mut st);
        st
    }
    pub fn apply_restored_workspace_ui_state(
        &mut self,
        ui: &WorkspaceUiRestoreState,
        cx: &mut Context<Self>,
    ) {
        seq!(
            self.sidebar_hidden = ui.sidebar_hidden;
            self.snap_sidebar_transition_to_model();
            self.recent_sidebar_tab = sel!(ui.recent_sidebar_tab == "tasks" => RecentSidebarTab::Tasks; RecentSidebarTab::Projects);
            self.matrix_state.view_mode = sel!(ui.matrix_view_mode == "all-overview" => mcs::MatrixViewMode::AllOverview; mcs::MatrixViewMode::ProjectLive);
            self.matrix_state.live_scope = sel!(ui.matrix_live_scope == "current-project" => mcs::MatrixLiveScope::CurrentProject; mcs::MatrixLiveScope::AllSessions);
        );
        self.deck_view.update(cx, |d, cx| {
            d.apply_ui_restore_state(ui);
            when!(ui.route == "project-deck" => d.needs_focus = true);
            cx.notify();
        });
        self.route = match ui.route.as_str() {
            "project-deck" => MR::ProjectDeck,
            "split-workspace" => MR::SplitWorkspace,
            "mission-control" => MR::MissionControl,
            "dashboard" => {
                self.refresh_dashboard_cache();
                MR::Dashboard
            }
            _ => MR::Workspace,
        };
        self.last_workspace_ui_restore = self.current_workspace_ui_state(cx);
    }
    fns! {
        fn is_primary_geometry_owner(&self) -> bool { self.coordinator.window_slot_id == 1 || reg_lock().workspace_wins.iter().map(|x| x.0).min().is_none_or(|m| m == self.coordinator.window_slot_id) }
    }
    pub fn sync_workspace_ui_state(&mut self, flush_immediately: bool, cx: &App) {
        ret!(!self.is_primary_geometry_owner());
        let cur = self.current_workspace_ui_state(cx);
        self.last_workspace_ui_restore = cur.clone();
        if cur != self.cfg().workspace_ui {
            when!(self.coordinator.pull_from_hub_if_newer() => self.win_track.last_captured_bounds_key = None);
            self.cfg_mut().workspace_ui = cur;
            when!(flush_immediately => self.bg_ops.pending_settings_save_at = None; self.save(); else => self.bg_ops.pending_settings_save_at = Some(now()));
        } else if flush_immediately && self.bg_ops.pending_settings_save_at.take().is_some() {
            self.save();
        }
    }
    pub fn capture_window_geometry_from_window(
        &mut self,
        window: &Window,
        cx: &App,
        flush_immediately: bool,
    ) {
        self.refresh_cached_display_and_occlusion();
        let fb_sw = {
            let s = plat::cached_window_display_snapshot(self.window_uid);
            sel!(s.screen_width > 200.0 => s.screen_width as f64; 0.0)
        };
        let (nfs, sp, wb) = window_split_fs(window, fb_sw, cx);
        seq!(self.is_window_fullscreen = nfs; self.is_window_split_view_fullscreen = sp);
        if nfs {
            self.win_track.shell_deferred_fullscreen_guard = false;
        }
        let prim = self.is_primary_geometry_owner();
        let def_pend = !flush_immediately
            && (self.win_track.deferred_fullscreen_until_active
                || self.win_track.shell_deferred_fullscreen_guard
                || self.win_track.deferred_maximize_until_active);
        ret!(!prim || is_app_shutting_down() || self.win_track.closing_window || def_pend);
        let (is_fs, is_max, [bx, by, bw, bh]) = (nfs && !sp, !nfs && window.is_maximized(), br(wb));
        if is_fs {
            seq!(self.win_track.fullscreen_restore_degraded = false; self.win_track.degraded_windowed_bounds = None);
        } else if self.win_track.fullscreen_restore_degraded {
            let cur_b = [
                bx.round() as i32,
                by.round() as i32,
                bw.round() as i32,
                bh.round() as i32,
            ];
            let moved = self.win_track.degraded_windowed_bounds.is_some_and(|ref0| {
                (cur_b[0] - ref0[0]).abs() > 4
                    || (cur_b[1] - ref0[1]).abs() > 4
                    || (cur_b[2] - ref0[2]).abs() > 4
                    || (cur_b[3] - ref0[3]).abs() > 4
            });
            if moved {
                seq!(self.win_track.fullscreen_restore_degraded = false; self.win_track.degraded_windowed_bounds = None);
            } else {
                when!(self.win_track.degraded_windowed_bounds.is_none() => self.win_track.degraded_windowed_bounds = Some(cur_b));
                return;
            }
        }
        let key = (
            nfs,
            is_fs,
            is_max,
            bx.round() as i32,
            by.round() as i32,
            bw.round() as i32,
            bh.round() as i32,
        );
        let fl = (nfs, is_max, flush_immediately);
        ret!(skip_bounds_capture(
            &mut self.win_track.last_captured_bounds_key,
            key,
            &mut self.win_track.pending_restore_window_mode,
            fl
        ));
        let fs_rb = is_fs
            .then(|| match window.window_bounds() {
                WindowBounds::Fullscreen(b) => Some(b),
                _ => None,
            })
            .flatten();
        let mut geom = self.cfg().window_geometry.clone();
        let du = window
            .display(cx)
            .and_then(|d| d.uuid().ok())
            .filter(|u| !u.is_nil())
            .map(|u| u.to_string())
            .or_else(|| self.win_track.cached_display_uuid.clone());
        if du.is_some() {
            self.win_track.cached_display_uuid = du.clone();
        }
        let (chg, urg) = apply_live_window_bounds_to_geometry(
            &mut geom, is_fs, is_max, wb, fs_rb, du, 1100.0, 600.0,
        );
        when!(chg || flush_immediately => {
            self.coordinator.pull_from_hub_if_newer();
            self.cfg_mut().window_geometry = geom;
            when!(flush_immediately || urg => self.bg_ops.pending_settings_save_at = None; self.save(); else => self.bg_ops.pending_settings_save_at = Some(now()));
        });
    }
    pub fn flush_persisted_state_with_window(&mut self, window: &Window, cx: &App) {
        seq!(self.capture_window_geometry_from_window(window, cx, false); self.sync_workspace_ui_state(false, cx));
        when!(self.bg_ops.pending_settings_save_at.take().is_some() || self.is_primary_geometry_owner() => self.save());
    }
    pub fn flush_persisted_state_without_window(&mut self) {
        when!(self.bg_ops.pending_settings_save_at.take().is_some() => self.save());
        let await_fs = matches!(
            self.win_track.pending_restore_window_mode,
            Some((true, _, _))
        ) || self.win_track.deferred_fullscreen_until_active
            || self.win_track.shell_deferred_fullscreen_guard
            || self.win_track.fullscreen_restore_degraded;
        if self.is_primary_geometry_owner() {
            let cur = self.last_workspace_ui_restore.clone();
            let mut geom = self.cfg().window_geometry.clone();
            if !await_fs {
                if let Some(l) = plat::query_live_macos_window_geometry(self.window_uid) {
                    self.is_window_fullscreen = l.is_native_fullscreen;
                    self.is_window_split_view_fullscreen = l.is_split_view_fullscreen;
                    apply_live_window_bounds_to_geometry(
                        &mut geom,
                        l.is_native_fullscreen && !l.is_split_view_fullscreen,
                        !l.is_native_fullscreen && l.is_maximized,
                        bnds(l.x, l.y, l.width, l.height),
                        None,
                        l.display_uuid,
                        1100.0,
                        600.0,
                    );
                } else {
                    geom.fullscreen =
                        self.is_window_fullscreen && !self.is_window_split_view_fullscreen;
                    if geom.fullscreen {
                        geom.maximized = false;
                    }
                }
            }
            seq!(self.coordinator.pull_from_hub_if_newer(); self.cfg_mut().window_geometry = geom; self.cfg_mut().workspace_ui = cur; self.bg_ops.pending_settings_save_at = None; self.save());
        }
    }
}

pub(crate) type BoundsCaptureKey = (bool, bool, bool, i32, i32, i32, i32);

pub(crate) fn window_split_fs(w: &Window, fb_sw: f64, cx: &App) -> (bool, bool, Bounds<Pixels>) {
    let (nfs, b) = (w.is_fullscreen(), w.bounds());
    let sw = w
        .display(cx)
        .map_or(fb_sw, |d| f32::from(d.bounds().size.width) as f64);
    (
        nfs,
        plat::is_split_view_tiled_fullscreen(nfs, f32::from(b.size.width) as f64, sw),
        b,
    )
}

pub(crate) fn skip_bounds_capture(
    lk: &mut Option<BoundsCaptureKey>,
    k: BoundsCaptureKey,
    pend: &mut Option<(bool, bool, Instant)>,
    fl: (bool, bool, bool),
) -> bool {
    let (nfs, max, flush) = fl;
    ret!(!flush && pend.is_none() && *lk == Some(k) => true);
    if_some!((efs, emax, st) = *pend => {
        let done = sel!(efs => Some(nfs || st.elapsed() >= secs(6)); sel!(emax => Some(max || st.elapsed() >= secs(3)); None));
        if_some!(d = done => when!(d => *pend = None; else => ret!(!flush => true)));
    });
    *lk = Some(k);
    false
}
#[allow(clippy::too_many_arguments)]
pub fn apply_live_window_bounds_to_geometry(
    geom: &mut WindowGeometry,
    is_fullscreen: bool,
    is_maximized: bool,
    bounds: Bounds<Pixels>,
    fullscreen_restore: Option<Bounds<Pixels>>,
    display_uuid: Option<String>,
    min_w: f32,
    min_h: f32,
) -> (bool, bool) {
    let (mut chg, mut urg, eff_max) = (
        !replace(&mut geom.has_saved_bounds, true),
        false,
        !is_fullscreen && is_maximized,
    );
    when!(geom.fullscreen != is_fullscreen => seq!(geom.fullscreen = is_fullscreen; chg = true; urg = true));
    when!(geom.maximized != eff_max => seq!(geom.maximized = eff_max; chg = true; urg = true));
    when!(display_uuid.is_some() && geom.display_uuid != display_uuid => seq!(geom.display_uuid = display_uuid; chg = true; urg = true));
    let rect = sel!(is_fullscreen => fullscreen_restore; sel!(!eff_max => Some(bounds); None));
    if_some!(b = rect => {
        let [x, y, w, h] = br(b);
        when!(w >= min_w && h >= min_h && x.is_finite() && y.is_finite() && ((geom.width - w).abs() > 1.5 || (geom.height - h).abs() > 1.5 || (geom.x - x).abs() > 2.0 || (geom.y - y).abs() > 2.0) =>
            seq!(geom.x = x; geom.y = y; geom.width = w; geom.height = h; chg = true)
        );
    });
    (chg, urg)
}

fns! {
    fn restored_opts(saved: &WindowGeometry, cx: &mut App, min: (f32, f32), def: (f32, f32), allow: bool) -> (WindowBounds, Option<DisplayId>, bool, bool) {
        let disps = cx.displays();
        let by_uuid = |w: &str| disps.iter().find(|d| d.uuid().ok().is_some_and(|u| u.to_string().eq_ignore_ascii_case(w))).cloned();
        let disp = allow.then(|| saved.display_uuid.as_deref().and_then(by_uuid)).flatten().or_else(|| cx.primary_display()).or_else(|| disps.first().cloned());
        let did = disp.as_ref().map(|d| d.id());
        let uuid = disp.as_ref().and_then(|d| d.uuid().ok().map(|u| u.to_string()));
        let (dw, dh) = disp.as_ref().map_or((1920.0, 1200.0), |d| { let [_, _, w, h] = br(d.bounds()); (w as f64, h as f64) });
        let vis = plat::macos_display_local_visible_rect_for_uuid(uuid.as_deref()).unwrap_or((0.0, 0.0, dw.max(min.0 as f64), dh.max(min.1 as f64)));
        when!(allow && saved.should_restore_bounds() => {
            let (x, y, w, h) = plat::clamp_window_to_local_visible_rect(saved.x as f64, saved.y as f64, saved.width as f64, saved.height as f64, vis, min.0 as f64, min.1 as f64);
            let (wb_r, dfs) = (bnds(x as f32, y as f32, w as f32, h as f32), cfg!(target_os = "macos") && saved.fullscreen);
            let wb = restore_wb(saved, wb_r, vis, dfs);
            return (wb, did, dfs, !saved.fullscreen && matches!(wb, WindowBounds::Maximized(_)));
        });
        let cw = (def.0 as f64).min(vis.2).max((min.0 as f64).min(vis.2)) as f32;
        let ch = (def.1 as f64).min(vis.3).max((min.1 as f64).min(vis.3)) as f32;
        (WindowBounds::Windowed(Bounds::centered(did, size(px(cw), px(ch)), cx)), did, false, false)
    }
    fn restore_wb(saved: &WindowGeometry, b: Bounds<Pixels>, vis: (f64, f64, f64, f64), dfs: bool) -> WindowBounds {
        if saved.fullscreen { sel!(dfs => WindowBounds::Windowed(b); WindowBounds::Fullscreen(b)) }
        else if saved.maximized { let [_, _, w, h] = br(b); sel!((w as f64) < vis.2 - 8.0 || (h as f64) < vis.3 - 8.0 => WindowBounds::Maximized(b); WindowBounds::Windowed(bnds(vis.0 as f32, vis.1 as f32, vis.2 as f32, vis.3 as f32))) }
        else { WindowBounds::Windowed(b) }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FullscreenWaitDecision {
    KeepWaiting,
    EscalateActivateAndEnter,
    RetryActivatedEnter,
    DeferToBackground,
    DegradeToWindowed,
}
#[allow(clippy::too_many_arguments)]
pub(crate) fn decide_fullscreen_wait_step(
    elapsed_ms: u64,
    since_last_req_ms: u64,
    since_fail_ms: Option<u64>,
    activated_sent: bool,
    retries_done: u8,
    transitioning: bool,
    check_frontmost: bool,
    frontmost_this_app: bool,
) -> FullscreenWaitDecision {
    use FullscreenWaitDecision as D;
    const RETRY_GAPS: [u64; 4] = [450, 650, 850, 1000];
    if check_frontmost && !frontmost_this_app {
        return D::DeferToBackground;
    }
    if transitioning {
        return sel!(elapsed_ms >= 5500 => D::DegradeToWindowed; D::KeepWaiting);
    }
    if elapsed_ms >= 3800 {
        return D::DegradeToWindowed;
    }
    if !activated_sent {
        return sel!(since_fail_ms.is_some() || elapsed_ms >= 220 => D::EscalateActivateAndEnter; D::KeepWaiting);
    }
    if (retries_done as usize) < RETRY_GAPS.len() {
        let ready = match since_fail_ms {
            Some(d) => d >= 260,
            None => since_last_req_ms >= RETRY_GAPS[retries_done as usize],
        };
        if ready {
            return D::RetryActivatedEnter;
        }
    }
    D::KeepWaiting
}
fn request_fs_enter_for_window(uid: u64, activate: bool, w: &Window) {
    when!(plat::macos_request_window_enter_fullscreen(uid, activate) == 0 => {
        when!(activate => plat::macos_prepare_app_for_fullscreen_restore(); w.activate_window());
        w.toggle_fullscreen();
    });
}
async fn wait_fs_enter(
    h: WinH,
    respect_cancel: bool,
    check_frontmost: bool,
    activated_initially: bool,
    cx: &mut AsyncApp,
) -> u8 {
    use FullscreenWaitDecision as D;
    let (start, mut last_req_at, mut failed_at, mut entered_at) =
        (now(), now(), None::<Instant>, None::<Instant>);
    let (mut activated_sent, mut retries_done) = (activated_initially, 0u8);
    loop {
        Timer::after(ms(30)).await;
        let el = start.elapsed().as_millis() as u64;
        let hid = plat::macos_has_pending_hidden_fullscreen_windows();
        let out = h.update(cx, |v, w, cx| {
            ret!(is_app_shutting_down() || v.win_track.closing_window => 2u8);
            let uid = v.window_uid;
            let transitioning = plat::macos_is_window_fullscreen_transition_in_progress(uid);
            when!(plat::macos_take_window_fullscreen_failed(uid) => failed_at = Some(now()));
            let frontmost = plat::macos_is_frontmost_this_app_bundle();
            when!(w.is_fullscreen() => {
                let t = *entered_at.get_or_insert_with(now);
                ret!(hid && (transitioning || t.elapsed() < ms(200)) && t.elapsed() < ms(950) => 0u8);
                when!(hid => plat::macos_reveal_hidden_fullscreen_windows_active(!check_frontmost || frontmost));
                seq!(
                    v.is_window_fullscreen = true;
                    v.win_track.fullscreen_restore_done = true;
                    v.win_track.fullscreen_restore_degraded = false;
                    v.win_track.degraded_windowed_bounds = None;
                    v.win_track.pending_restore_window_mode = None;
                    v.win_track.deferred_fullscreen_until_active = false;
                    cx.notify();
                    return 1u8
                );
            });
            when!(respect_cancel && !matches!(v.win_track.pending_restore_window_mode, Some((true, _, _))) => v.win_track.fullscreen_restore_done = true; return 2u8);
            let since_req = last_req_at.elapsed().as_millis() as u64;
            let since_fail = failed_at.map(|t| t.elapsed().as_millis() as u64);
            match decide_fullscreen_wait_step(
                el,
                since_req,
                since_fail,
                activated_sent,
                retries_done,
                transitioning,
                check_frontmost,
                frontmost,
            ) {
                D::KeepWaiting => 0u8,
                D::EscalateActivateAndEnter => {
                    seq!(activated_sent = true; failed_at = None; last_req_at = now());
                    request_fs_enter_for_window(uid, true, w);
                    0u8
                }
                D::RetryActivatedEnter => {
                    seq!(retries_done += 1; failed_at = None; last_req_at = now());
                    request_fs_enter_for_window(uid, true, w);
                    0u8
                }
                D::DeferToBackground => {
                    plat::macos_reveal_hidden_fullscreen_windows_background();
                    seq!(
                        v.win_track.deferred_fullscreen_until_active = true;
                        v.win_track.pending_restore_window_mode = None;
                        v.win_track.fullscreen_restore_done = true;
                        v.win_track.fullscreen_restore_degraded = false;
                        v.win_track.degraded_windowed_bounds = None;
                        cx.notify();
                        4u8
                    )
                }
                D::DegradeToWindowed => {
                    plat::macos_reveal_hidden_fullscreen_windows_active(!check_frontmost || frontmost);
                    let [bx, by, bw, bh] = br(w.bounds());
                    let msg = sel!(
                        v.cfg().language == Language::En =>
                        "macOS temporarily blocked fullscreen; opened in windowed mode (press ⌃⌘F to enter fullscreen)";
                        "系统暂时拒绝进入全屏，已先以窗口模式显示（按 ⌃⌘F 可恢复全屏）"
                    );
                    seq!(
                        v.win_track.fullscreen_restore_done = true;
                        v.win_track.fullscreen_restore_degraded = true;
                        v.win_track.degraded_windowed_bounds = Some([bx.round() as i32, by.round() as i32, bw.round() as i32, bh.round() as i32]);
                        v.win_track.pending_restore_window_mode = None;
                        v.toast_n(msg, cx);
                        3u8
                    )
                }
            }
        }).unwrap_or(2u8);
        when!(out != 0 => {
            when!(out != 4 && plat::macos_has_pending_hidden_fullscreen_windows() => plat::macos_reveal_hidden_fullscreen_windows());
            return out;
        });
    }
}
fn sched_win_restore(h: WinH, defer_fs: bool, exp_max: bool, act: bool, cx: &mut App) {
    ret!(!defer_fs && !exp_max);
    when!(defer_fs => {
        plat::macos_begin_hidden_fullscreen_launch();
        let _ = h.update(cx, |v, w, _| request_fs_enter_for_window(v.window_uid, act, w));
    });
    spawn_cx!(cx => |cx| {
        if defer_fs {
            let _ = wait_fs_enter(h, true, !act, act, cx).await;
        } else if exp_max {
            Timer::after(ms(250)).await;
            let _ = h.update(cx, |v, w, _| when!(!is_app_shutting_down() && !v.win_track.closing_window && matches!(v.win_track.pending_restore_window_mode, Some((false, true, _))) && !w.is_fullscreen() && !w.is_maximized() => when!(act => w.activate_window()); w.zoom_window()));
        }
    });
}
fn sched_deferred_fs_restore(h: WinH, cx: &mut App) {
    spawn_cx!(cx => |cx| {
        Timer::after(ms(60)).await;
        let go = h
            .update(cx, |v, w, _| {
                ret!(is_app_shutting_down() || v.win_track.closing_window => false);
                ret!(!matches!(v.win_track.pending_restore_window_mode, Some((true, _, _))) => false);
                if w.is_fullscreen() {
                    seq!(v.is_window_fullscreen = true; v.win_track.fullscreen_restore_done = true; v.win_track.pending_restore_window_mode = None);
                    return false;
                }
                if !plat::macos_is_frontmost_this_app_bundle() {
                    seq!(v.win_track.deferred_fullscreen_until_active = true; v.win_track.pending_restore_window_mode = None; v.win_track.fullscreen_restore_done = true);
                    return false;
                }
                request_fs_enter_for_window(v.window_uid, true, w);
                true
            })
            .unwrap_or(false);
        when!(go => { let _ = wait_fs_enter(h, true, true, true, cx).await; });
    });
}

static APP_SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);

pub fn mark_app_shutting_down() {
    APP_SHUTTING_DOWN.store(true, SeqCst);
}
pub(crate) fn is_app_shutting_down() -> bool {
    APP_SHUTTING_DOWN.load(SeqCst)
}
fns! {
    fn workspace_handle_for_uid(uid: u64) -> Option<WinH> { reg_lock().workspace_wins.iter().find(|(_, u, _)| *u == uid).map(|x| x.2) }
    fn other_workspace_handles(skip_slot: u64, skip_uid: u64) -> Vec<(u64, u64, WinH)> { reg_lock().workspace_wins.iter().filter(|(s, u, _)| *s != skip_slot && *u != skip_uid).copied().collect() }
    fn any_other_window_has_dirty_draft(skip_slot: u64, skip_uid: u64, cx: &mut App) -> bool {
        let fws: Vec<WindowHandle<FilesWindowView>> = reg_lock().files_wins.iter().filter(|(u, _)| *u != skip_uid).map(|x| x.1).collect();
        other_workspace_handles(skip_slot, skip_uid).into_iter().any(|(_, _, h)| h.update(cx, |v, _, cx| v.window_uid != skip_uid && v.is_deck_dirty(cx)).unwrap_or(false))
            || fws.into_iter().any(|h| h.update(cx, |v, _, cx| v.is_dirty(cx)).unwrap_or(false))
    }
}
pub fn flush_all_window_states_on_quit(cx: &mut App) {
    flush_other_window_states(0, cx);
}
pub fn flush_other_window_states(skip_window_uid: u64, cx: &mut App) {
    let fws: Vec<WindowHandle<FilesWindowView>> = reg_lock()
        .files_wins
        .iter()
        .filter(|(u, _)| *u != skip_window_uid)
        .map(|x| x.1)
        .collect();
    for h in other_workspace_handles(0, skip_window_uid)
        .into_iter()
        .map(|x| x.2)
    {
        let _ = h.update(cx, |v, w, cx| v.flush_persisted_state_with_window(w, cx));
    }
    for h in fws {
        let _ = h.update(cx, |v, w, cx| v.flush_persisted_state_with_window(w, cx));
    }
}

fns! {
    fn load_saved_settings() -> Option<Settings> { SnailDockStorage::open_default().ok().map(|s| s.load_settings()) }
    fn centered_b(w: f32, h: f32, cx: &App) -> Bounds<Pixels> { Bounds::centered(None, size(px(w), px(h)), cx) }
    fn win_opts(t: impl Into<SharedString>, b: WindowBounds, d: Option<DisplayId>, m: (f32, f32), fl: (bool, bool)) -> WindowOptions {
        let tb = TitlebarOptions { title: Some(t.into()), appears_transparent: true, traffic_light_position: Some(point(px(14.0), px(12.0))) };
        WindowOptions { window_bounds: Some(b), display_id: d, focus: fl.0, show: fl.1, titlebar: Some(tb), window_min_size: Some(size(px(m.0), px(m.1))), ..Default::default() }
    }
    fn ws_opts(b: WindowBounds, d: Option<DisplayId>, fl: (bool, bool)) -> WindowOptions { win_opts("SnailDock", b, d, (1100.0, 600.0), fl) }
    fn centered_opts(t: impl Into<SharedString>, s: (f32, f32), m: (f32, f32), cx: &App) -> WindowOptions { win_opts(t, WindowBounds::Windowed(centered_b(s.0, s.1, cx)), None, m, (true, true)) }
    fn open_ws_win(cx: &mut App, opts: WindowOptions, bg: bool, f: impl FnOnce(&mut Window, &mut Ctx) -> Ws + 'static) -> Option<WinH> {
        let h = cx.open_window(opts, move |w, cx| {
            let e = cx.new(|cx| f(w, cx));
            when!(bg => { let need = !replace(&mut reg_lock().background_fallbacks_installed, true); when!(need => register_background_menu_fallbacks(cx, e.downgrade())); });
            e
        }).ok()?;
        let (slot, uid) = h.read_with(cx, |v, _| (v.coordinator.window_slot_id, v.window_uid)).unwrap_or((0, 0));
        when!(slot > 0 => { let mut r = reg_lock(); r.workspace_wins.retain(|(s, u, _)| *s != slot && *u != uid); r.workspace_wins.push((slot, uid, h)); });
        Some(h)
    }
}
fn take_initial_silent_shell_relaunch() -> bool {
    static CONSUMED: AtomicBool = AtomicBool::new(false);
    if !crate::remote_hooks::is_remote_worker_mode() || !plat::is_silent_relaunch_env() {
        return false;
    }
    !CONSUMED.swap(true, AcqRel)
}

pub fn open_workspace_window(cx: &mut App) {
    let saved = load_saved_settings()
        .map(|s| s.window_geometry)
        .unwrap_or_default();
    let has_sec = !reg_lock().workspace_wins.is_empty();
    let silent_relaunch = !has_sec && take_initial_silent_shell_relaunch();
    let (wb, disp, dfs, emax) =
        restored_opts(&saved, cx, (1100.0, 600.0), (1440.0, 920.0), !has_sec);
    if silent_relaunch {
        let opts = ws_opts(wb, disp, (false, true));
        let h = some_or!(open_ws_win(cx, opts, true, Ws::new));
        let _ = h.update(cx, |v, _, _| {
            v.win_track.shell_deferred_fullscreen_guard = saved.fullscreen;
            v.win_track.deferred_fullscreen_until_active = false;
            v.win_track.deferred_maximize_until_active = !saved.fullscreen && saved.maximized;
            v.win_track.pending_restore_window_mode = None;
            v.win_track.fullscreen_restore_done = true;
        });
        return;
    }
    let imm_fs = !has_sec && dfs;
    let imm_mx = !has_sec && !dfs && emax;
    let opts = ws_opts(wb, disp, (true, !imm_fs));
    let h = some_or!(open_ws_win(cx, opts, true, Ws::new));
    when!(imm_fs || imm_mx => sched_win_restore(h, imm_fs, imm_mx, true, cx));
}
pub fn open_detached_session_window(
    cx: &mut App,
    session_id: String,
    title_hint: Option<String>,
    parent_bounds: Option<Bounds<Pixels>>,
) {
    let saved = load_saved_settings()
        .map(|s| s.window_geometry)
        .unwrap_or_default();
    let (dw, dh) = cx.primary_display().map_or((1920.0, 1200.0), |d| {
        let [_, _, w, h] = br(d.bounds());
        (w, h)
    });
    let pb = parent_bounds.map(br);
    let w = pb
        .map_or(saved.width, |b| b[2])
        .clamp(1100.0, dw.max(1100.0));
    let h = pb
        .map_or(saved.height, |b| b[3])
        .clamp(600.0, dh.max(600.0));
    let b = pb
        .filter(|b| b[0] + 276.0 < dw && b[1] + 196.0 < dh)
        .map_or_else(
            || centered_b(w, h, cx),
            |b| bnds(b[0] + 36.0, b[1] + 36.0, w, h),
        );
    let title: SharedString = title_hint
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or_else(|| "SnailDock".into(), |t| format!("{t} — SnailDock").into());
    let (wb, min, fl) = (WindowBounds::Windowed(b), (1100.0, 600.0), (true, true));
    let opts = win_opts(title, wb, None, min, fl);
    let _ = open_ws_win(cx, opts, true, move |w, cx| {
        Ws::new_with_detached_session(&session_id, w, cx)
    });
}
pub fn focus_window_for_session(cx: &mut App, session_id: &str) -> bool {
    reg_lock().workspace_wins.clone().into_iter().any(|(_, _, h)| {
        h.update(cx, |v, w, cx| {
            when!(v.coordinator.pull_from_hub_if_newer() => v.win_track.last_captured_bounds_key = None);
            ret!(!v.coordinator.is_session_visible(session_id) => false);
            seq!(v.coordinator.select_session(session_id); v.route = MR::Workspace; w.activate_window(); cx.notify(); true)
        }).unwrap_or(false)
    })
}
pub fn open_settings_window(cx: &mut App, initial_tab: SettingsTab) {
    let ws: Vec<_> = reg_lock().workspace_wins.iter().map(|x| x.2).collect();
    for h in ws.into_iter().rev() {
        ret!(h
            .update(
                cx,
                |v, w, cx| seq!(v.open_settings_modal(initial_tab, cx); w.activate_window())
            )
            .is_ok());
    }
    if_some!((_, h) = reg_lock().settings_win => ret!(h.update(cx, |v, w, cx| {
        v.reconfigure_for_open(initial_tab, false, cx);
        w.activate_window();
    }).is_ok()));
    let opts = centered_opts("SnailDock 设置", (1050.0, 735.0), (860.0, 600.0), cx);
    if_some!(h = cx.open_window(opts, move |w, cx| cx.new(|cx| SettingsWindowView::new_standalone(initial_tab, w, cx))).ok() => {
        let uid = h.read_with(cx, |v, _| v.window_uid).unwrap_or(0);
        reg_lock().settings_win = Some((uid, h));
    });
}
pub fn open_about_window(cx: &mut App) {
    open_about_window_with_parent(cx, None);
}
pub fn open_about_window_with_parent(cx: &mut App, parent_bounds: Option<Bounds<Pixels>>) {
    if_some!((_, h) = reg_lock().about_win => ret!(h.update(cx, |v, w, cx| seq!(v.reload_settings(); w.activate_window(); cx.notify())).is_ok()));
    let par = parent_bounds.or_else(|| {
        reg_lock()
            .workspace_wins
            .last()
            .map(|x| x.2)?
            .update(cx, |_, w, _| w.bounds())
            .ok()
    });
    let (aw, ah) = ABOUT_WINDOW_SIZE;
    let b = par.map(br).map_or_else(
        || centered_b(aw, ah, cx),
        |[x, y, w, h]| {
            bnds(
                (x + (w - aw) * 0.5).max(0.0),
                (y + (h - ah) * 0.5).max(24.0),
                aw,
                ah,
            )
        },
    );
    let wb = WindowBounds::Windowed(b);
    let mut opts = win_opts("关于 SnailDock", wb, None, (aw, ah), (true, true));
    opts.is_resizable = false;
    opts.is_minimizable = false;
    opts.kind = gpui::WindowKind::Floating;
    if_some!(h = cx.open_window(opts, |w, cx| cx.new(|cx| AboutWindowView::new(w, cx))).ok() => {
        let uid = h.read_with(cx, |v, _| v.window_uid).unwrap_or(0);
        reg_lock().about_win = Some((uid, h));
    });
}
pub fn open_persistent_files_window(
    cx: &mut App,
    root_dir: Option<String>,
    initial_file: Option<PathBuf>,
    initial_mode: DeckMode,
    follow_active: bool,
) {
    let folder = root_dir
        .as_deref()
        .and_then(|r| Path::new(r).file_name())
        .map_or_else(|| "项目文件".into(), |s| s.to_string_lossy().into_owned());
    let saved = load_saved_settings().and_then(|s| s.files_window_geometry);
    let has_ex = !reg_lock().files_wins.is_empty();
    let (wb, disp, dfs, emax) = if let Some(fg) = saved.as_ref() {
        restored_opts(fg, cx, (640.0, 460.0), (980.0, 720.0), !has_ex)
    } else {
        (
            WindowBounds::Windowed(centered_b(980.0, 720.0, cx)),
            None,
            false,
            false,
        )
    };
    let t = format!("{folder} — SnailDock 文件窗");
    let opts = win_opts(t, wb, disp, (640.0, 460.0), (true, !dfs));
    if_some!(h = cx.open_window(opts, move |w, cx| {
        cx.new(|cx| FilesWindowView::new(root_dir, initial_file, initial_mode, follow_active, w, cx))
    }).ok() => {
        let uid = h.read_with(cx, |v, _| v.window_uid).unwrap_or(0);
        when!(uid != 0 => reg_lock().files_wins.push((uid, h)));
        when!(!has_ex && (dfs || emax) => fw::schedule_files_window_restore(h, dfs, emax, cx));
    });
}
pub fn dock_files_window_to_main_workspace(
    cx: &mut App,
    root_dir: Option<String>,
    selected_file: Option<PathBuf>,
    mode: DeckMode,
) {
    if_some!(h = reg_lock().workspace_wins.first().map(|x| x.2) => {
        let _ = h.update(cx, |v, w, cx| {
            v.deck_view.update(cx, |d, cx| {
                d.apply_deck_state(root_dir, selected_file, mode);
                d.needs_focus = true;
                cx.notify();
            });
            v.route = MR::ProjectDeck;
            w.activate_window();
            cx.notify();
        });
    });
}
pub fn open_file_preview_window(
    cx: &mut App,
    full_path: PathBuf,
    owner_session_id: Option<String>,
) {
    let title = full_path.file_name().map_or_else(
        || "文件预览 — SnailDock".into(),
        |s| format!("{} — SnailDock 预览", s.to_string_lossy()),
    );
    let opts = centered_opts(title, (760.0, 680.0), (520.0, 420.0), cx);
    let _ = cx.open_window(opts, move |w, cx| {
        cx.new(|cx| FilePreviewWindowView::new(full_path, owner_session_id, w, cx))
    });
}

fns! {
    fn settings_tab_from_u8(tab: u8) -> SettingsTab { match tab { 1 => ST::General, 2 => ST::Agents, _ => ST::Appearance } }
}
fn register_background_menu_fallbacks(cx: &mut App, entity: WeakEntity<Ws>) {
    macro_rules! bg_acts {
        ($( $act:ty => |$t:ident, $a:ident, $c:ident| $body:expr ),* $(,)?) => {{
            $(
                let weak = entity.clone();
                cx.on_action(move |act: &$act, cx: &mut App| {
                    let ($a, weak) = (act.clone(), weak.clone());
                    cx.defer(move |cx| {
                        if let Some(e) = weak.upgrade() {
                            e.update(cx, |$t, $c| { $body });
                        } else if let Some(h) = reg_lock().workspace_wins.last().map(|x| x.2) {
                            let _ = h.update(cx, |$t, _, $c| { $body });
                        }
                    });
                });
            )*
        }};
    }
    bg_acts!(
        PreviousSession => |t, _a, cx| t.cycle_session_and_show(-1, cx),
        NextSession => |t, _a, cx| t.cycle_session_and_show(1, cx),
        TogglePromptHistory => |t, _a, cx| t.toggle_drawer(ActiveDrawer::Prompts, cx),
        ToggleProjectDeck => |t, _a, cx| t.toggle_project_deck(None, None, cx),
        ToggleSplitWorkspace => |t, _a, cx| t.toggle_split_workspace(None, cx),
        ToggleSplitWorkspaceOrientation => |t, _a, cx| t.toggle_split_workspace_orientation(cx),
        SwapSplitWorkspacePanes => |t, _a, cx| t.swap_split_workspace_panes(cx),
        ZoomIn => |t, _a, cx| t.zoom_and_notify(1, cx),
        ZoomOut => |t, _a, cx| t.zoom_and_notify(-1, cx),
        ZoomReset => |t, _a, cx| t.zoom_and_notify(0, cx),
        ToggleMissionControl => |t, _a, cx| t.toggle_mission_control(cx),
        OpenDashboard => |t, _a, cx| t.open_dashboard_route(cx),
        ToggleCommandPalette => |t, _a, cx| t.toggle_palette(cx),
        SetTheme => |t, a, cx| seq!(t.apply_theme(a.theme); t.sync_native_menus(cx); cx.notify()),
        SetLanguage => |t, a, cx| t.set_lang_and_sync(a.lang, cx),
        SetUiScale => |t, a, cx| t.set_scale_pct_and_sync(a.scale_pct, cx),
    );
    cx.on_action(|_: &OpenSettings, cx: &mut App| {
        cx.defer(|cx| open_settings_window(cx, ST::Appearance))
    });
    cx.on_action(|a: &OpenSettingsTab, cx: &mut App| {
        let t = settings_tab_from_u8(a.tab);
        cx.defer(move |cx| open_settings_window(cx, t));
    });
    cx.on_action(|_: &ShowAbout, cx: &mut App| cx.defer(open_about_window));
    cx.on_action(|_: &NewWindow, cx: &mut App| cx.defer(open_workspace_window));
}

macro_rules! on_act {
    ($cx:expr, $act:ident => |$t:pat_param, $c:pat_param| $body:expr) => {
        $cx.listener(|$t, _: &$act, _, $c| $body)
    };
    ($cx:expr, $act:ident ($a:pat_param) => |$t:pat_param, $c:pat_param| $body:expr) => {
        $cx.listener(|$t, $a: &$act, _, $c| $body)
    };
    ($cx:expr, $act:ident [$w:pat_param] => |$t:pat_param, $c:pat_param| $body:expr) => {
        $cx.listener(|$t, _: &$act, $w, $c| $body)
    };
}
macro_rules! on_ws_actions {
    ($el:expr, $cx:expr, $( $act:ident $(($a:pat_param))? $([$w:pat_param])? => |$t:pat_param, $c:pat_param| $body:expr ),* $(,)?) => {
        $el $( .on_action(on_act!($cx, $act $(($a))? $([$w])? => |$t, $c| $body)) )*
    };
}
fn cached_chrome<V: Render + 'static>(v: Entity<V>, cache: bool, mut d: Div) -> gpui::AnyElement {
    sel!(cache => AnyView::from(v).cached(d.style().clone()).into_any_element(); v.into_any_element())
}
impl Ws {
    fns! {
        fn cycle_session_and_show(&mut self, delta: isize, cx: &mut Ctx) { self.coordinator.cycle_session(delta); if self.route == MR::SplitWorkspace { self.sync_split_deck_root_to_active_session(cx); } else if !(self.route == MR::ProjectDeck && self.is_deck_dirty(cx)) { self.route = MR::Workspace; } cx.notify(); }
        fn zoom_and_notify(&mut self, dir: i8, cx: &mut Ctx) { self.handle_zoom_action(dir, cx); cx.notify(); }
        fn toggle_mission_control(&mut self, cx: &mut Ctx) { self.route = sel!(self.route == MR::MissionControl => MR::Workspace; MR::MissionControl); cx.notify(); }
        fn open_dashboard_route(&mut self, cx: &mut Ctx) {
            if self.route == MR::Dashboard {
                self.dashboard_search_focused = false;
                if self.active_input_surface == Some(IS::DashboardSearch) {
                    self.active_input_surface = None;
                }
                self.route = MR::Workspace;
            } else {
                self.refresh_dashboard_cache();
                self.route = MR::Dashboard;
            }
            cx.notify();
        }
        fn toggle_palette(&mut self, cx: &mut Ctx) { when!(self.active_modal == Some(AM::CommandPalette) => seq!(self.theme_preview_override = None; self.active_modal = None; self.active_input_surface = None; cx.notify()); else => self.open_command_palette(cx)); }
        fn set_lang_and_sync(&mut self, lang: Language, cx: &mut Ctx) { self.cfg_mut().language = lang; self.save(); self.sync_native_menus(cx); cx.notify(); }
        fn set_scale_pct_and_sync(&mut self, pct: u16, cx: &mut Ctx) { self.cfg_mut().ui_scale = (pct as f32 / 100.0).clamp(0.8, 1.5); self.save(); self.sync_native_menus(cx); cx.notify(); }
        fn scroll_pty(&self, f: impl FnOnce(&snaildock_terminal::PtyTerminal), cx: &mut Ctx) { if_some!(p = self.active_pty() => f(p); cx.notify()); }
        fn nav_session_history(&mut self, back: bool, cx: &mut Ctx) { when!(back => self.coordinator.navigate_focus_back(); else => self.coordinator.navigate_focus_forward()); self.can_jump_back_attention = false; if self.route == MR::SplitWorkspace { self.sync_split_deck_root_to_active_session(cx); } else if !(self.route == MR::ProjectDeck && self.is_deck_dirty(cx)) { self.route = MR::Workspace; } cx.notify(); }
    }
    fn sync_font_metrics_and_list(&mut self, w: &Window) -> (f32, f32) {
        let ts = w.text_system();
        let cfg = self.cfg();
        let fsz = cfg.font_size.clamp(10.0, 32.0);
        let mw = ts
            .advance(
                ts.resolve_font(&font(SharedString::from(cfg.font_family.clone()))),
                px(fsz),
                'M',
            )
            .map_or(fsz * 0.602, |s| f32::from(s.width));
        let cw = sel!(mw > 4.0 && mw < 40.0 => mw; (fsz * 0.602).max(6.0));
        self.measured_char_width = cw;
        (fsz, cw)
    }
    fn sync_workspace_pty_sizes(&mut self, w: f32, cur_h: f32, s: f32, fsz: f32, cw: f32) {
        // `computed_sidebar_width()` is already the settled model target width and
        // `last_pty_resize_key` deduplicates resizes to a single TIOCSWINSZ per toggle, so
        // firing immediately on toggle lets the Agent reflow once during the slide instead of
        // flashing after the sidebar animation settles.
        let skip = !matches!(self.route, MR::Workspace | MR::SplitWorkspace)
            || self.win_track.pending_restore_window_mode.is_some();
        ret!(skip);
        let (sb_w, top_h) = (self.computed_sidebar_width(), (36.0 * s).round());
        let (pane_w, pane_h) = if self.route == MR::SplitWorkspace {
            let g = self.split_stage_geometry(w, cur_h, sb_w, s);
            (g.agent.w, (g.agent.h - 2.0).max(80.0))
        } else {
            ((w - sb_w).max(120.0), (cur_h - top_h).max(100.0))
        };
        let (ban_h, lh) = ((32.0 * s).round(), (fsz * 1.42).round().max(14.0));
        let cols = (((pane_w - 28.0).max(120.0) / cw).floor() as u16).clamp(16, 420);
        let glob_b = usize::from(self.coordinator.pending_handoff_distill.is_some());
        let vis = self.coordinator.visible_sessions();
        let extra = |s: &ManagedSession| {
            let ctx = s.effective_agent_kind() != AK::Shell
                && !s.snoozed_handoff_banner
                && s.context_fill_pct() >= s.context_banner_thresholds().0;
            let lnk = s.review_parent_id.is_some()
                || s.handoff_doc_path.is_some()
                || s.review_report_doc_path.is_some();
            let wt = self.coordinator.worktree_for_session(&s.id).is_some();
            let orch = self
                .coordinator
                .orchestration_run_for_session(&s.id)
                .is_some();
            (
                ctx,
                lnk,
                matches!(s.state, SessionState::Stopped(_)),
                wt,
                orch,
            )
        };
        let mut h = DefaultHasher::new();
        hm!(h; &self.coordinator.active_session_id, self.terminal_find_open, self.pending_multiline_paste.is_some());
        for s in &vis {
            let (cb, lb, sb, wt, orch) = extra(s);
            let oth = self
                .coordinator
                .other_window_owning_session(&s.id)
                .is_some();
            hm!(h; &s.id, cb, lb, sb, wt, orch, oth, s.live_pty().is_some());
        }
        let key = (
            cols,
            pane_h.round() as i32,
            lh.to_bits(),
            ban_h as usize,
            glob_b,
            h.finish(),
        );
        ret!(self.win_track.last_pty_resize_key == Some(key));
        self.win_track.last_pty_resize_key = Some(key);
        let act = self.coordinator.active_session_id.as_deref();
        for s in vis {
            if self
                .coordinator
                .other_window_owning_session(&s.id)
                .is_some()
            {
                continue;
            }
            if_some!(p = s.live_pty() => {
                let (cb, lb, sb, wt, orch) = extra(s);
                let mut b = glob_b + usize::from(cb) + usize::from(lb) + usize::from(sb) + usize::from(wt) + usize::from(orch);
                when!(act == Some(s.id.as_str()) => b += usize::from(self.terminal_find_open) + usize::from(self.pending_multiline_paste.is_some()));
                p.resize((((pane_h - 20.0 - b as f32 * ban_h).max(80.0) / lh).floor() as u16).clamp(6, 180), cols);
            });
        }
    }
    fn handle_root_mouse_move(&mut self, ev: &MouseMoveEvent, w: &Window, cx: &mut Ctx) {
        let (ex, ey) = (f32::from(ev.position.x), f32::from(ev.position.y));
        let ww = f32::from(w.bounds().size.width);
        if self.dragging_sidebar_splitter {
            let mw = ww.max(1100.0);
            when!(ex < 120.0 => self.sidebar_snap_preview = true; else => seq!(self.sidebar_snap_preview = false; self.cfg_mut().sidebar_compact = false; self.cfg_mut().sidebar_width_ratio = (ex.clamp(220.0, 560.0f32.min((mw - 360.0).max(220.0))) / mw).clamp(0.12, 0.45)));
            self.snap_sidebar_transition_to_model();
            cx.notify();
        } else if self.dragging_split_workspace_splitter {
            if !ev.dragging() {
                self.dragging_split_workspace_splitter = false;
                self.save();
                self.deck_view
                    .update(cx, |d, _| d.reset_deck_markdown_list_layout());
            } else {
                let [bx, by, sw, sh] = br(self.split_stage_bounds);
                let s = self.cfg().ui_scale.max(0.75);
                let (sx, sy, sw, sh) = if sw > 40.0 && sh > 40.0 {
                    (bx, by, sw, sh)
                } else {
                    let sb = self.computed_sidebar_width();
                    let th = (36.0 * s).round();
                    let wh = f32::from(w.bounds().size.height);
                    (sb, th, (ww - sb).max(1.0), (wh - th).max(1.0))
                };
                let layout = self.cfg().split_workspace_layout;
                let ratio = spw::compute_dragged_files_ratio(
                    sx,
                    sy,
                    sw,
                    sh,
                    layout,
                    SPLIT_SPLITTER_THICKNESS_BASE * s,
                    s,
                    ex,
                    ey,
                );
                self.cfg_mut().set_split_workspace_files_ratio(ratio);
            }
            cx.notify();
        } else if let Some(d) = self.dragging_matrix_splitter.clone() {
            when!(!ev.dragging() => self.dragging_matrix_splitter = None; self.save(); else => {
                let [bx, by, sw, sh] = br(self.matrix_stage_bounds);
                when!(sw > 40.0 && sh > 40.0 => {
                    let s = self.cfg().ui_scale.max(0.75);
                    let e = self.cfg_mut().project_matrix_splits.entry(d.scope_key).or_default();
                    mcl::apply_matrix_splitter_drag(e, d.axis, d.three_col_count, bx, by, sw, sh, mcl::MATRIX_SPLITTER_THICKNESS_BASE * s, ex, ey);
                });
            });
            cx.notify();
        } else if self.dragging_text_input.is_some() {
            when!(ev.dragging() => self.extend_text_input_drag_selection(ev.position.x, w); cx.notify(); else => self.dragging_text_input = None);
        }
    }
    fn handle_root_mouse_up(&mut self, cx: &mut Ctx) {
        let mut dirty = false;
        when!(take(&mut self.dragging_sidebar_splitter) => {
            when!(take(&mut self.sidebar_snap_preview) => self.cfg_mut().sidebar_compact = true);
            seq!(self.snap_sidebar_transition_to_model(); self.save(); dirty = true);
            self.deck_view.update(cx, |d, _| d.reset_deck_markdown_list_layout());
        });
        when!(take(&mut self.dragging_split_workspace_splitter) => {
            seq!(self.save(); dirty = true);
            self.deck_view.update(cx, |d, _| d.reset_deck_markdown_list_layout());
        });
        when!(self.dragging_matrix_splitter.take().is_some() => self.save(); dirty = true);
        dirty |= self.dragging_sidebar_project.take().is_some()
            | self.dragging_text_input.take().is_some();
        when!(dirty => cx.notify());
    }
    fn root_div(&self, id: &'static str, bg: u32, cx: &mut Ctx) -> gpui::Stateful<Div> {
        let on_k = cx.listener(Self::handle_global_key_down);
        let el = div()
            .id(id)
            .track_focus(&self.focus_handle)
            .key_context("SnailDockWorkspace");
        el.size_full()
            .relative()
            .bg(rgb(bg))
            .clip()
            .col(0.0)
            .on_key_down(on_k)
    }
    fn render_splitter_menu(
        &self,
        pos: (f32, f32),
        s: f32,
        p: &Pal,
        cx: &mut Ctx,
    ) -> impl IntoElement {
        let u = Ui::new(s, p);
        let (p1, p2) = (p.text_primary, p.text_secondary);
        let tog = |v: &mut Ws| seq!(v.cfg_mut().sidebar_compact = !v.cfg().sidebar_compact; v.snap_sidebar_transition_to_model(); v.save());
        type SplitterMenuRow<'a> = (&'static str, &'a str, u32, fn(&mut Ws));
        let rows: [SplitterMenuRow<'_>; 3] = [
            (
                "splitter-reset-1-5",
                "workspace.splitter.resetWidth",
                p1,
                Ws::reset_sidebar_width_one_fifth,
            ),
            (
                "splitter-expand-full",
                "workspace.splitter.expandSidebar",
                p1,
                Ws::expand_sidebar_full_width,
            ),
            (
                "splitter-toggle-compact",
                "workspace.splitter.compactRail",
                p2,
                tog,
            ),
        ];
        let items = rows
            .into_iter()
            .map(|(id, k, c, f)| {
                let (t, cb) = (
                    self.tr(k),
                    move |v: &mut Ws| seq!(v.sidebar_splitter_menu = None; f(v)),
                );
                u.menu_row(id, t, c, cx, cb).into_any_element()
            })
            .collect();
        let (x, y, cl) = (pos.0, pos.1.max(36.0), |v: &mut Ws| {
            v.sidebar_splitter_menu = None
        });
        u.ctx_menu(
            "sidebar-splitter-menu-scrim",
            "sidebar-splitter-menu-card",
            x,
            y,
            196.0,
            items,
            cx,
            cl,
        )
    }
    fn render_clear_hist(&self, proj: String, s: f32, p: &Pal, cx: &mut Ctx) -> impl IntoElement {
        let name = Path::new(&proj)
            .file_name()
            .map_or_else(|| proj.clone(), |n| n.to_string_lossy().into_owned());
        let title = self.trf("sidebar.clearProjectHistoryTitle", &[&name]);
        let (ct, kt) = (
            self.tr("common.cancel"),
            self.tr("sidebar.clearProjectHistoryConfirm"),
        );
        let dt = self.tr("sidebar.clearProjectHistoryDetail");
        let cl = on_click(cx, |v| v.clear_history_confirm_project = None);
        let cancel = btn_flat(
            "clear-hist-cancel",
            ct,
            12.0,
            p.text_secondary,
            p.card_bg,
            s,
        )
        .on_click(cl);
        let ok = on_click(cx, move |v| {
            seq!(v.dismissed_recent_projects.insert(proj.clone()); v.expanded_recent_projects.remove(&proj); v.coordinator.recent_projects.retain(|p| p != &proj); v.clear_history_confirm_project = None);
        });
        let confirm = btn_flat(
            "clear-hist-confirm",
            kt,
            12.0,
            p.on_solid(p.danger),
            p.danger,
            s,
        )
        .on_click(ok);
        let body = lbl(dt, 12.0 * s, p.text_secondary).line_height(px(18.0 * s));
        let btns = hstack(8.0 * s).justify_end().ch2(cancel, confirm);
        let card = modal_box("clear-history-card", 400.0, p.border_subtle, s, p)
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .ch3(lbl(title, 15.0 * s, p.text_primary), body, btns);
        let dn = on_down(cx, |v| v.clear_history_confirm_project = None);
        scrim("clear-history-confirm-scrim", 0.56)
            .on_mouse_down(MouseButton::Left, dn)
            .child(card)
    }
    fn render_split_workspace_stage(
        &self,
        pal: &Pal,
        s: f32,
        cur_w: f32,
        cur_h: f32,
        presented_sb_w: f32,
        cx: &mut Ctx,
    ) -> gpui::AnyElement {
        let layout = self.cfg().split_workspace_layout;
        let geom = self.split_stage_geometry(cur_w, cur_h, presented_sb_w, s);
        let horiz = layout.is_horizontal();
        let sp_px = SPLIT_SPLITTER_THICKNESS_BASE * s;
        let drag = self.dragging_split_workspace_splitter;
        let files_foc = self.split_focused_pane == SplitPaneFocus::Files;
        let agent_foc = self.split_focused_pane == SplitPaneFocus::Agent;

        let make_pane =
            |id: &'static str, focused: bool, child: gpui::AnyElement| -> gpui::Stateful<Div> {
                let bar_col = sel!(
                    focused => crate::theme::hex_with_alpha(pal.accent, 0.85);
                    gpui::transparent_black()
                );
                let top_bar = div().w_full().h(px(2.0)).flex_shrink_0().bg(bar_col);
                div()
                    .id(id)
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w(px(0.0))
                    .min_h(px(0.0))
                    .size_full()
                    .overflow_hidden()
                    .child(top_bar)
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w(px(0.0))
                            .min_h(px(0.0))
                            .size_full()
                            .overflow_hidden()
                            .child(child),
                    )
            };

        let files_pane = make_pane(
            "split-pane-files",
            files_foc,
            self.deck_view.clone().into_any_element(),
        );
        let agent_pane = make_pane(
            "split-pane-agent",
            agent_foc,
            self.terminal_stage_view.clone().into_any_element(),
        )
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|t, _, w, cx| t.focus_split_pane(SplitPaneFocus::Agent, Some(w), cx)),
        );

        let slot = |weight: f32, el: gpui::AnyElement| -> Div {
            let mut d = if horiz {
                div().h_full()
            } else {
                div().w_full()
            };
            d = d.min_w(px(0.0)).min_h(px(0.0)).flex().overflow_hidden();
            let st = d.style();
            (st.flex_grow, st.flex_shrink, st.flex_basis) =
                (Some(weight.max(0.05)), Some(1.0), Some(px(0.0).into()));
            d.child(el)
        };

        let (gw, gh) = sel!(drag => (3.0, 56.0); (2.0, 36.0));
        let (w_g, h_g) = sel!(horiz => (gw, gh); (gh, gw));
        let grip_col = sel!(
            drag => crate::theme::hex_with_alpha(pal.accent, 0.95);
            crate::theme::hex_with_alpha(pal.border_subtle, 0.72)
        );
        let grip = div()
            .w(px(w_g * s))
            .h(px(h_g * s))
            .rounded(px(2.0 * s))
            .bg(grip_col);
        let line_col = crate::theme::hex_with_alpha(pal.border_subtle, 0.52);
        let hov_bg = crate::theme::hex_with_alpha(pal.accent, 0.22);
        let divider_base = div()
            .id("workspace-split-divider")
            .flex_shrink_0()
            .relative()
            .flex()
            .items_center()
            .justify_center()
            .bg(rgb(pal.topbar_bg))
            .when(horiz, |el| {
                el.w(px(sp_px))
                    .h_full()
                    .border_l_1()
                    .border_r_1()
                    .border_color(line_col)
                    .cursor_col_resize()
            })
            .when(!horiz, |el| {
                el.h(px(sp_px))
                    .w_full()
                    .border_t_1()
                    .border_b_1()
                    .border_color(line_col)
                    .cursor_row_resize()
            })
            .when(drag, |el| {
                el.bg(crate::theme::hex_with_alpha(pal.accent, 0.20))
            })
            .hover(move |st| st.bg(hov_bg))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|t, ev: &gpui::MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    if ev.click_count >= 2 {
                        t.cfg_mut().set_split_workspace_files_ratio(0.5);
                        t.dragging_split_workspace_splitter = false;
                        t.save();
                        t.deck_view
                            .update(cx, |d, _| d.reset_deck_markdown_list_layout());
                    } else {
                        t.dragging_split_workspace_splitter = true;
                    }
                    cx.notify();
                }),
            )
            .child(grip);

        let (first_el, second_el) = if layout.files_first() {
            (
                slot(geom.first_ratio, files_pane.into_any_element()),
                slot(1.0 - geom.first_ratio, agent_pane.into_any_element()),
            )
        } else {
            (
                slot(geom.first_ratio, agent_pane.into_any_element()),
                slot(1.0 - geom.first_ratio, files_pane.into_any_element()),
            )
        };

        let ent = cx.entity().clone();
        let tracker = gpui::canvas(
            move |b, _, cx| {
                if f32::from(b.size.width) > 40.0 && f32::from(b.size.height) > 40.0 {
                    ent.update(cx, |t, _| t.split_stage_bounds = b);
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .inset_0()
        .size_full();

        let panes = div()
            .flex()
            .flex_1()
            .min_w(px(0.0))
            .min_h(px(0.0))
            .size_full()
            .overflow_hidden()
            .when(horiz, |el| el.flex_row())
            .when(!horiz, |el| el.flex_col())
            .child(first_el)
            .child(divider_base)
            .child(second_el);

        div()
            .id("workspace-split-stage")
            .relative()
            .flex()
            .flex_1()
            .min_w(px(0.0))
            .min_h(px(0.0))
            .size_full()
            .overflow_hidden()
            .child(tracker)
            .child(panes)
            .into_any_element()
    }
}

impl Render for Ws {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sidebar_anim_tick_only = false;
        when!(take(&mut self.needs_focus) => window.focus(&self.focus_handle));
        if self.route == MR::SplitWorkspace && !self.deck_view.read(cx).needs_focus {
            let deck_foc = self
                .deck_view
                .read(cx)
                .focus_handle
                .contains_focused(window, cx);
            let next_pane = sel!(deck_foc => SplitPaneFocus::Files; SplitPaneFocus::Agent);
            if self.split_focused_pane != next_pane {
                self.split_focused_pane = next_pane;
                if next_pane == SplitPaneFocus::Agent {
                    self.deck_view.update(cx, |d, _| d.clear_input_focus());
                } else if self.active_input_surface == Some(IS::TerminalFind) {
                    self.active_input_surface = None;
                }
            }
        }
        self.shown_pending_plan_identity = (self.active_modal
            == Some(AM::OrchestrationPlanApproval))
        .then(|| {
            self.coordinator
                .front_pending_plan_snapshot_with_version()
                .map(|(r, v)| (r.run_id, v))
        })
        .flatten();
        self.active_orchestration_pr_for_comment = (self.active_modal
            == Some(AM::OrchestrationBoard))
        .then(|| self.resolve_orch_pr_id())
        .flatten();
        let (fsz, cw) = self.sync_font_metrics_and_list(window);
        self.refresh_cached_display_and_occlusion();
        let pal = self.effective_palette();
        let toast = match (
            self.coordinator.active_toast(),
            self.deck_view.read(cx).active_toast(),
        ) {
            (Some((m1, t1)), Some((m2, t2))) => Some(if t2 > t1 { m2 } else { m1.to_string() }),
            (Some((m, _)), None) => Some(m.to_string()),
            (None, Some((m, _))) => Some(m),
            (None, None) => None,
        };

        let fb_sw = {
            let s = plat::cached_window_display_snapshot(self.window_uid);
            sel!(s.screen_width > 200.0 => s.screen_width as f64; 0.0)
        };
        let (is_fs, sp_fs, wb) = window_split_fs(window, fb_sw, cx);
        let fs_chg = replace(&mut self.is_window_fullscreen, is_fs) != is_fs;
        let [_, _, cur_w, cur_h] = br(wb);
        self.is_window_split_view_fullscreen = sp_fs;
        when!(cur_w > 100.0 => self.last_window_width = cur_w);
        when!(cur_h > 100.0 => self.last_window_height = cur_h);
        seq!(self.capture_window_geometry_from_window(window, cx, false); self.sync_workspace_ui_state(false, cx));
        let expanded_sb_w = self.expanded_sidebar_width();
        let target_sb_w = self.computed_sidebar_width();
        let reduced_motion = self.prefers_reduced_motion();
        let sb_step = if self.dragging_sidebar_splitter {
            self.sidebar_transition.snap_to(target_sb_w);
            SidebarTransitionStep {
                width: target_sb_w,
                active: false,
                just_settled: false,
            }
        } else {
            self.sidebar_transition
                .step(target_sb_w, expanded_sb_w, reduced_motion, now())
        };
        let sb_live_resizing = sb_step.active;
        let presented_sb_w = sb_step.width;
        if sb_step.active {
            let ws_ent = cx.entity().downgrade();
            window.on_next_frame(move |_, cx| {
                let _ = ws_ent.update(cx, |ws, cx| {
                    if ws.sidebar_transition.is_active() {
                        ws.sidebar_anim_tick_only = true;
                        cx.notify();
                    }
                });
            });
        } else if sb_step.just_settled {
            self.sidebar_chrome.update(cx, |_, cx| cx.notify());
            self.statusline_chrome.update(cx, |_, cx| cx.notify());
            if matches!(
                self.route,
                MR::Workspace | MR::SplitWorkspace | MR::MissionControl
            ) {
                self.notify_terminal_only(cx);
            }
        }
        let s = self.cfg().ui_scale.max(0.75);
        self.sync_workspace_pty_sizes(cur_w, cur_h, s, fsz, cw);
        let split_live_resizing = sb_live_resizing || self.dragging_split_workspace_splitter;
        let in_split = self.route == MR::SplitWorkspace;
        let split_layout = self.cfg().split_workspace_layout;
        let split_stage_rect = in_split.then(|| {
            let g = self.split_stage_geometry(cur_w, cur_h, target_sb_w, s);
            [
                g.files.x,
                g.files.y + 2.0,
                g.files.w,
                (g.files.h - 2.0).max(1.0),
            ]
        });
        let webview_allowed =
            self.is_deck_visible() && !self.is_stage_covered_by_overlay(cx) && !split_live_resizing;
        self.deck_view.update(cx, |d, cx| {
            d.set_embedded_viewport(
                target_sb_w,
                cur_w,
                cur_h,
                split_stage_rect,
                in_split,
                split_layout,
                webview_allowed,
                split_live_resizing,
            );
            if sb_step.just_settled && self.is_deck_visible() {
                cx.notify();
            }
        });
        if split_live_resizing && self.is_deck_visible() {
            if crate::remote_hooks::is_remote_worker_mode() {
                crate::remote_hooks::sync_preview_webview_bridged(
                    self.window_uid,
                    false,
                    0.0,
                    0.0,
                    0.0,
                    0.0,
                    None,
                    !pal.is_light(),
                );
            } else {
                plat::suspend_preview_webview_for_transition(self.window_uid);
            }
        } else if !webview_allowed {
            crate::remote_hooks::sync_preview_webview_bridged(
                self.window_uid,
                false,
                0.0,
                0.0,
                0.0,
                0.0,
                None,
                !pal.is_light(),
            );
        }

        let root = self.root_div("snaildock-root-workspace", pal.window_bg, cx)
            .when(self.dragging_split_workspace_splitter, |el| {
                sel!(split_layout.is_horizontal() => el.cursor_col_resize(); el.cursor_row_resize())
            })
            .when_some(self.dragging_matrix_splitter.as_ref(), |el, d| {
                use mcs::MatrixSplitterAxis as A;
                sel!(matches!(d.axis, A::SplitVertical | A::MainLeftRightRow | A::GridRow) => el.cursor_row_resize(); el.cursor_col_resize())
            })
            .on_mouse_move(cx.listener(|t, ev: &MouseMoveEvent, w, cx| t.handle_root_mouse_move(ev, w, cx)))
            .on_mouse_up(MouseButton::Left, cx.listener(|t, _: &MouseUpEvent, _, cx| t.handle_root_mouse_up(cx)))
            .on_drop(cx.listener(|t, ext: &ExternalPaths, _, cx| t.handle_external_drop(ext.paths(), None, cx)));

        let root = on_ws_actions!(root, cx,
            QuitApp[w] => |t, cx| seq!(t.flush_persisted_state_with_window(w, cx); t.request_quit_app(cx)),
            NewWindow => |_, cx| open_workspace_window(cx),
            MoveWindowToNextDisplay => |t, cx| { let (Ok(m) | Err(m)) = plat::move_key_window_to_next_display(); t.toast_n(m, cx); },
            BringAllWindowsToFront => |_, _| plat::bring_all_windows_to_front(),
            MinimizeWindow[w] => |_, _| w.minimize_window(),
            ZoomWindow[w] => |t, _| seq!(t.win_track.pending_restore_window_mode = None; t.win_track.deferred_maximize_until_active = false; t.win_track.fullscreen_restore_degraded = false; t.win_track.degraded_windowed_bounds = None; w.zoom_window()),
            OpenFilesWindow => |t, cx| {
                let (root, fp, mode) = {
                    let d = t.deck_view.read(cx);
                    (
                        d.current_deck_root().map(|p| p.to_string_lossy().into_owned()),
                        d.deck_selected_full_path.clone(),
                        d.deck_mode,
                    )
                };
                open_persistent_files_window(cx, root, fp, mode, true);
            },
            NewTask => |t, cx| if_some!(p = t.coordinator.active_project_path() => { let _ = t.coordinator.spawn_session(&p, AK::Shell, None); seq!(t.route = MR::Workspace; cx.notify()); }),
            CloseTerminal[w] => |t, cx| {
                if matches!(t.active_modal, Some(AM::Settings | AM::AddAccount)) { t.close_settings_modal(Some(w), cx); }
                else if let Some(sid) = t.coordinator.active_session_id.clone() { t.request_close_session(&sid, cx); }
                else if t.coordinator.window_slot_id > 1 { w.remove_window(); }
            },
            ToggleWindowFullscreen[w] => |t, _| seq!(t.win_track.pending_restore_window_mode = None; t.win_track.deferred_fullscreen_until_active = false; t.win_track.fullscreen_restore_degraded = false; t.win_track.degraded_windowed_bounds = None; w.toggle_fullscreen()),
            ToggleSidebar => |t, cx| t.toggle_sidebar(cx),
            ToggleProjectDeck => |t, cx| t.toggle_project_deck(None, None, cx),
            ToggleSplitWorkspace => |t, cx| t.toggle_split_workspace(None, cx),
            ToggleSplitWorkspaceOrientation => |t, cx| t.toggle_split_workspace_orientation(cx),
            SwapSplitWorkspacePanes => |t, cx| t.swap_split_workspace_panes(cx),
            OpenDashboard => |t, cx| t.open_dashboard_route(cx),
            ToggleMissionControl => |t, cx| t.toggle_mission_control(cx),
            SwitchProjectSession(a) => |t, cx| t.switch_project_session_by_index(a.index, cx),
            MatrixFocusLeft => |t, cx| t.focus_matrix_neighbor(mcl::MatrixFocusDirection::Left, cx),
            MatrixFocusRight => |t, cx| t.focus_matrix_neighbor(mcl::MatrixFocusDirection::Right, cx),
            MatrixFocusUp => |t, cx| t.focus_matrix_neighbor(mcl::MatrixFocusDirection::Up, cx),
            MatrixFocusDown => |t, cx| t.focus_matrix_neighbor(mcl::MatrixFocusDirection::Down, cx),
            ToggleCommandPalette => |t, cx| t.toggle_palette(cx),
            ToggleGlobalPromptSearch => |t, cx| when!(t.active_modal == Some(AM::GlobalPromptSearch) => t.active_modal = None; cx.notify(); else => t.open_global_prompt_search(cx)),
            TogglePromptHistory => |t, cx| t.toggle_drawer(ActiveDrawer::Prompts, cx),
            ToggleTerminalFind => |t, cx| {
                if t.route == MR::ProjectDeck || t.is_split_files_focused() {
                    t.deck_view.update(cx, |d, cx| d.toggle_md_find(cx));
                } else {
                    t.terminal_find_open = !t.terminal_find_open;
                    when!(t.terminal_find_open => t.focus_input_surface(IS::TerminalFind); else => t.active_input_surface = None);
                    cx.notify();
                }
            },
            MenuTerminalFind => |t, cx| seq!(if t.route != MR::SplitWorkspace { t.route = MR::Workspace; } else { t.split_focused_pane = SplitPaneFocus::Agent; }; t.terminal_find_open = true; t.focus_input_surface(IS::TerminalFind); cx.notify()),
            JumpNextAttention => |t, cx| { when!(t.coordinator.jump_next_attention() => { t.can_jump_back_attention = true; if t.route == MR::SplitWorkspace { t.sync_split_deck_root_to_active_session(cx); t.split_focused_pane = SplitPaneFocus::Agent; } else { t.route = MR::Workspace; } } ; else => t.toast("当前没有等待处理的 Agent 会话")); cx.notify(); },
            NavigateBackSession => |t, cx| {
                let deck_nav = (t.route == MR::ProjectDeck || t.is_split_files_focused())
                    && t.deck_view.read(cx).workbench.navigation_history.can_go_back();
                if deck_nav {
                    t.deck_view.update(cx, |d, cx| d.navigate_workbench_history(true, cx));
                } else {
                    t.nav_session_history(true, cx);
                }
            },
            NavigateForwardSession => |t, cx| {
                let deck_nav = (t.route == MR::ProjectDeck || t.is_split_files_focused())
                    && t.deck_view.read(cx).workbench.navigation_history.can_go_forward();
                if deck_nav {
                    t.deck_view.update(cx, |d, cx| d.navigate_workbench_history(false, cx));
                } else {
                    t.nav_session_history(false, cx);
                }
            },
            MarkSessionUnread => |t, cx| if_some!(sid = t.coordinator.active_session_id.clone() => t.coordinator.mark_session_manual_unread(&sid); cx.notify()),
            RenameActiveSession => |t, cx| when!(t.active_modal.is_none() && !t.terminal_find_open && t.route != MR::ProjectDeck && !t.is_split_files_focused() && t.effective_input_surface() == IS::Terminal => if_some!(s = t.coordinator.active_session() => {
                let (sid, title) = (s.id.clone(), s.display_title());
                seq!(t.modal_primary_buf.set_text(title); t.modal_primary_buf.select_all(); t.modal_target_session_id = Some(sid); t.open_modal_surface(AM::RenameSession, IS::ModalPrimary, cx));
            })),
            PreviousSession => |t, cx| t.cycle_session_and_show(-1, cx),
            NextSession => |t, cx| t.cycle_session_and_show(1, cx),
            OpenSettings => |t, cx| t.open_settings_modal(ST::Appearance, cx),
            OpenSettingsTab(a) => |t, cx| t.open_settings_modal(settings_tab_from_u8(a.tab), cx),
            OpenAddAgentAccount => |t, cx| t.open_add_account_modal(cx),
            ZoomIn => |t, cx| t.zoom_and_notify(1, cx), ZoomOut => |t, cx| t.zoom_and_notify(-1, cx), ZoomReset => |t, cx| t.zoom_and_notify(0, cx),
            ShowAbout[w] => |_, cx| open_about_window_with_parent(cx, Some(w.bounds())),
            RecheckConnections => |t, cx| seq!(t.recheck_agents_async(cx); cx.notify()),
            OpenDataDir => |t, cx| { plat::reveal_in_finder(&plat::app_data_dir()); let m = t.tr("toast.workspace.revealedDataDir"); t.toast_n(m, cx); },
            SetAppearanceMode(a) => |t, cx| seq!(t.apply_appearance_mode(a.mode); t.sync_native_menus(cx); cx.notify()),
            SetTheme(a) => |t, cx| seq!(t.apply_theme(a.theme); t.sync_native_menus(cx); cx.notify()),
            SetLanguage(a) => |t, cx| t.set_lang_and_sync(a.lang, cx),
            SetUiScale(a) => |t, cx| t.set_scale_pct_and_sync(a.scale_pct, cx),
            InspectAgent(a) => |t, cx| {
                when!(t.is_agent_installed(a.agent) => { if_some!(p = t.coordinator.active_project_path() => { let _ = t.coordinator.spawn_session(&p, a.agent, None); t.route = MR::Workspace; }); }
                      else { seq!(t.onboarding_selected_agent = a.agent; t.onboarding_step = 1; t.active_modal = Some(AM::Onboarding)); });
                cx.notify();
            },
            LaunchAgentAccount(a) => |t, cx| if_some!(p = t.coordinator.active_project_path() => { let _ = t.coordinator.spawn_session(&p, a.agent, a.account_id.clone()); seq!(t.route = MR::Workspace; cx.notify()); }),
            PasteToTerminal => |t, cx| t.smart_paste_to_terminal(cx),
            CopyFromTerminal => |t, cx| t.copy_terminal_selection_or_screen(cx),
            TerminalSelectAll => |t, cx| t.select_all_terminal_or_input(cx),
            ReopenClosedSession => |t, cx| { when!(t.coordinator.reopen_last_closed_session().is_some() => t.route = MR::Workspace); cx.notify(); },
            TerminalFindNext => |t, cx| {
                if t.route == MR::ProjectDeck || t.is_split_files_focused() {
                    t.deck_view.update(cx, |d, cx| d.step_workbench_find(true, cx));
                } else {
                    t.step_terminal_find_match(1, cx);
                }
            },
            TerminalFindPrevious => |t, cx| {
                if t.route == MR::ProjectDeck || t.is_split_files_focused() {
                    t.deck_view.update(cx, |d, cx| d.step_workbench_find(false, cx));
                } else {
                    t.step_terminal_find_match(-1, cx);
                }
            },
            TerminalFindSelection => |t, cx| if_some!(sel = t.selected_terminal_text() => {
                let first = sel.lines().next().unwrap_or("").trim().to_string();
                when!(!first.is_empty() => t.terminal_find_buf.set_text(first); t.terminal_find_open = true; t.on_input_surface_mutated(IS::TerminalFind, cx); cx.notify());
            }),
            TerminalScrollPageUp => |t, cx| t.scroll_pty(|p| p.scroll_page_up(), cx),
            TerminalScrollPageDown => |t, cx| t.scroll_pty(|p| p.scroll_page_down(), cx),
            TerminalScrollTop => |t, cx| t.scroll_pty(|p| p.scroll_to_top(), cx),
            TerminalScrollBottom => |t, cx| t.scroll_pty(|p| p.scroll_to_bottom(), cx),
        );

        let flag = Arc::clone(&self.hot_update.first_frame_painted);
        let sentinel = gpui::canvas(
            |_, _, _| {},
            move |_, _, _, _| {
                flag.store(true, SeqCst);
            },
        )
        .absolute()
        .wh(0.0, 0.0);

        let sb_el: gpui::AnyElement = if self.should_render_sidebar() {
            let cache_sb = !self.dragging_sidebar_splitter
                && self.sidebar_project_menu.is_none()
                && self.sidebar_session_menu.is_none();
            let sb_div = div().w(px(expanded_sb_w)).h_full().flex_shrink_0();
            let inner = cached_chrome(self.sidebar_chrome.clone(), cache_sb, sb_div);
            if sb_live_resizing || (presented_sb_w - expanded_sb_w).abs() > 0.5 {
                let offset_x = self.sidebar_transition.slide_offset_x(expanded_sb_w);
                let opacity = self.sidebar_transition.visual_opacity(expanded_sb_w);
                let sliding = div()
                    .absolute()
                    .top_0()
                    .left(px(offset_x))
                    .w(px(expanded_sb_w))
                    .h_full()
                    .opacity(opacity)
                    .child(inner);
                div()
                    .w(px(presented_sb_w))
                    .h_full()
                    .flex_shrink_0()
                    .relative()
                    .overflow_hidden()
                    .child(sliding)
                    .when(self.sidebar_hidden, |el| {
                        el.child(div().absolute().inset_0().occlude())
                    })
                    .into_any_element()
            } else {
                inner
            }
        } else {
            div().w(px(0.0)).h_full().flex_shrink_0().into_any_element()
        };
        let tb_div = div().w_full().h(px((36.0 * s).round())).flex_shrink_0();
        let topbar = cached_chrome(self.statusline_chrome.clone(), !fs_chg, tb_div);
        let stage_el = match self.route {
            MR::Workspace | MR::MissionControl => {
                self.terminal_stage_view.clone().into_any_element()
            }
            MR::ProjectDeck => self.deck_view.clone().into_any_element(),
            MR::SplitWorkspace => {
                self.render_split_workspace_stage(&pal, s, cur_w, cur_h, presented_sb_w, cx)
            }
            MR::Dashboard => dashboard::render_dashboard(self, &pal, cx).into_any_element(),
        };
        let has_lb = self.deck_view.read(cx).has_lightbox();
        let body = hstack(0.0).fill().w_full().clip().ch2(sb_el, stage_el);
        let mut el = root
            .ch2(sentinel, topbar)
            .ch2(body, drawers::render_active_drawer(self, &pal, cx));
        when!(self.show_app_menu_popover => el = el.child(app_menu::render_app_menu_popover(self, &pal, cx)));
        when!(self.show_telemetry_popover => el = el.child(statusline::render_telemetry_popover(self, &pal, cx)));
        when!(self.show_system_popover => el = el.child(statusline::render_system_metrics_popover(self, &pal, cx)));
        el = el.ch2(
            radial::render_radial_launcher_overlay(self, &pal, cx),
            app_menu::render_exploration_checklist(self, &pal, cx),
        );
        if_some!(pos = self.sidebar_splitter_menu => el = el.child(self.render_splitter_menu(pos, s, &pal, cx)));
        if_some!(p = self.clear_history_confirm_project.clone() => el = el.child(self.render_clear_hist(p, s, &pal, cx)));
        when!(self.sidebar_snap_preview => {
            let b = lbl(self.tr("workspace.splitter.snapBadge"), 11.5 * s, pal.accent).absolute().top(px(52.0 * s)).left(px(64.0));
            el = el.child(b.pad(10.0 * s, 5.0 * s).surface(pal.modal_bg, pal.accent, 7.0 * s));
        });
        when!(has_lb => el = el.child(self.deck_lightbox_overlay.clone()));
        if_some!(m = toast => el = el.child(render_toast_pill(m, pal.modal_bg, s, false, &pal)));
        el = el.child(modals::render_active_modal(self, &pal, cx));
        el.into_any_element()
    }
}

pub(crate) fn filter_monospace_font_names(system_names: &[String]) -> Vec<String> {
    let mut mono: Vec<String> = ["MesloLGS NF", "JetBrains Mono", "Menlo", "Monaco"]
        .into_iter()
        .map(String::from)
        .collect();
    const TOKS: &[&str] = &[
        "mono",
        "code",
        "console",
        "courier",
        "menlo",
        "monaco",
        "meslo",
        "jetbrains",
        "fira",
        "iosevka",
        "cascadia",
        "inconsolata",
        "andale",
        "hack",
        "nerd font",
    ];
    for name in system_names {
        if name.starts_with('.')
            || snaildock_domain::is_excluded_font_family(name)
            || mono.iter().any(|m| m.eq_ignore_ascii_case(name))
        {
            continue;
        }
        let lo = name.to_ascii_lowercase();
        let match_src = lo.replace("unicode", "");
        if !lo.contains("emoji")
            && !lo.contains("bitmap")
            && !lo.contains("braille")
            && TOKS.iter().any(|t| match_src.contains(t))
        {
            mono.push(name.clone());
        }
    }
    mono
}

pub(crate) fn available_system_monospace_fonts(w: &Window) -> Vec<String> {
    let ts = w.text_system();
    let names = AVAILABLE_SYSTEM_FONT_NAMES.get_or_init(|| ts.all_font_names());
    filter_monospace_font_names(names)
}
pub(crate) fn available_newer_hot_update_for(
    coordinator: &SnailDockCoordinator,
) -> Option<AvailableHotUpdate> {
    let (cached, remote) = {
        let st = upd_lock();
        let loc = st
            .cached_local_hot_update
            .as_ref()
            .filter(|(t, _)| t.elapsed() < secs(5))
            .map(|(_, v)| v.clone());
        (
            loc,
            st.available_remote_update.clone().filter(|u| u.is_newer),
        )
    };
    let local = cached.unwrap_or_else(|| {
        let d = coordinator
            .discover_local_hot_update()
            .filter(|u| u.is_newer);
        upd_lock().cached_local_hot_update = Some((now(), d.clone()));
        d
    });
    rt::select_preferred_hot_update(local, remote)
}
/// Compatibility bridge for Tier 1 Shells that do not advertise `shell_bundle_sync_v1`
/// (`sync_shell_bundle_on_disk` on commit): once the new Tier 2 Worker is active & committed in
/// `active_release.json`, atomically swap the staged `<slot_dir>/SnailDock.app` into the parent
/// `.app` bundle on disk so the very next restart launches the upgraded Tier 1 Shell.
fn maybe_sync_legacy_shell_bundle_in_background(data_dir: PathBuf) {
    static ATTEMPTED: AtomicBool = AtomicBool::new(false);
    if !crate::remote_hooks::is_remote_worker_mode()
        || crate::remote_hooks::shell_supports_bundle_sync()
        || crate::remote_hooks::remote_ui_callbacks().is_some_and(|c| c.is_shadow_role())
    {
        return;
    }
    let Some(shell_ver) = crate::remote_hooks::remote_shell_version() else {
        return;
    };
    if rt::compare_semver(snaildock_domain::APP_VERSION, &shell_ver) != std::cmp::Ordering::Greater
    {
        return;
    }
    let store = rt::ReleaseSlotStore::new(&data_dir);
    let active = store.load_active_state();
    if active.active_version.as_deref() != Some(snaildock_domain::APP_VERSION) {
        return;
    }
    let Some(slot_name) = active.active_slot else {
        return;
    };
    let slot_app = store.root_dir().join(&slot_name).join("SnailDock.app");
    if !slot_app.is_dir() {
        return;
    }
    let Some(target_app) = plat::parent_app_bundle_path().filter(|p| p.is_dir()) else {
        return;
    };
    if ATTEMPTED.swap(true, AcqRel) {
        return;
    }
    let lock_path = data_dir.join("releases/shell-bundle-sync.lock");
    spawn_thread("snaildock-legacy-shell-sync", move || {
        let res = plat::with_advisory_lock(&lock_path, || {
            if !slot_app.is_dir() {
                return Ok(None);
            }
            rt::sync_staged_app_bundle_atomic(&slot_app, &target_app).map(Some)
        });
        match res {
            Ok(Some(changed)) => {
                let _ = store.record_hot_upgrade_result_with_shell(
                    snaildock_domain::APP_VERSION,
                    "committed",
                    None,
                    true,
                    changed,
                );
                with_upd(|_| {});
            }
            Ok(None) => {}
            Err(err) => {
                eprintln!(
                    "[snaildock-ui-worker] legacy Tier 1 bundle sync failed for {}: {err}",
                    target_app.display()
                );
            }
        }
    });
}

fn detect_shell_restart_ready(coordinator: &SnailDockCoordinator) -> Option<(String, String)> {
    if !crate::remote_hooks::is_remote_worker_mode() {
        return None;
    }
    let shell_ver = crate::remote_hooks::remote_shell_version()?;
    let store = rt::ReleaseSlotStore::new(&coordinator.storage_data_dir());
    if let Some(rec) = store.load_hot_upgrade_result() {
        if rec.status == "committed"
            && rec.shell_bundle_updated
            && rec.shell_relaunch_recommended
            && rt::compare_semver(&rec.version, &shell_ver) == std::cmp::Ordering::Greater
        {
            return Some((shell_ver, rec.version));
        }
    }
    let disk_ver = plat::parent_app_bundle_path().and_then(|p| rt::read_app_bundle_version(&p))?;
    if rt::compare_semver(&disk_ver, &shell_ver) == std::cmp::Ordering::Greater {
        return Some((shell_ver, disk_ver));
    }
    None
}

fn take_shell_restart_ready_toast(coordinator: &SnailDockCoordinator) -> Option<(String, String)> {
    static SHOWN: AtomicBool = AtomicBool::new(false);
    if SHOWN.load(Acquire) {
        return None;
    }
    let pair = detect_shell_restart_ready(coordinator)?;
    if SHOWN.swap(true, AcqRel) {
        return None;
    }
    Some(pair)
}

fn should_trigger_silent_shell_relaunch(
    auto_install_updates: bool,
    app_active: bool,
    background_elapsed_secs: Option<u64>,
    has_pending_shell_restart: bool,
    busy: bool,
    blocked_by_ui: bool,
    already_attempted_for_target: bool,
) -> bool {
    auto_install_updates
        && !app_active
        && background_elapsed_secs.is_some_and(|s| s >= SILENT_SHELL_RELAUNCH_IDLE_SECS)
        && has_pending_shell_restart
        && !busy
        && !blocked_by_ui
        && !already_attempted_for_target
}

fn any_app_window_active(
    skip_slot: u64,
    skip_uid: u64,
    primary_active: bool,
    cx: &App,
) -> bool {
    if crate::remote_hooks::is_remote_worker_mode()
        && crate::remote_hooks::any_remote_window_active()
    {
        return true;
    }
    if primary_active {
        return true;
    }
    other_workspace_handles(skip_slot, skip_uid)
        .into_iter()
        .any(|(_, _, h)| {
            h.read_with(cx, |v, _| v.win_track.window_active)
                .unwrap_or(false)
        })
}

pub(crate) fn relaunch_updated_shell_app() -> Result<(), String> {
    relaunch_updated_shell_app_with_mode(false, None, None, false, None)
}

pub(crate) fn relaunch_updated_shell_app_with_mode(
    silent: bool,
    data_dir: Option<&Path>,
    target_version: Option<&str>,
    was_fullscreen: bool,
    display_uuid: Option<&str>,
) -> Result<(), String> {
    let app_bundle = plat::parent_app_bundle_path()
        .or_else(plat::current_app_bundle_path)
        .or_else(|| {
            let def = PathBuf::from("/Applications/SnailDock.app");
            (crate::remote_hooks::is_remote_worker_mode()
                && def.join("Contents/MacOS/snaildock").is_file())
            .then_some(def)
        })
        .filter(|p| p.is_dir())
        .ok_or_else(|| "未检测到可重启的 .app 应用包路径".to_string())?;
    rt::prepare_hot_detach_all("shell-restart", 300);
    if crate::remote_hooks::shell_supports_hot_update_v2()
        && (!silent || crate::remote_hooks::shell_supports_silent_relaunch())
    {
        let tx_id = format!(
            "restart-{}-{}-{}",
            if silent { "silent" } else { "manual" },
            std::process::id(),
            plat::monotonic_ms()
        );
        if crate::remote_hooks::request_remote_app_restart_with_mode(
            tx_id,
            Some(app_bundle.to_string_lossy().into_owned()),
            silent,
        ) {
            return Ok(());
        }
    }
    // Compatibility fallback when the currently running Tier 1 Shell predates
    // `silent_relaunch_v1` (or `hot_update_v2`), while the newly swapped `.app` on disk
    // already understands `shell_relaunch_state.json` + `SNAILDOCK_SILENT_RELAUNCH=1`.
    if silent {
        let dir = data_dir
            .map(Path::to_path_buf)
            .unwrap_or_else(plat::app_data_dir);
        let store = rt::ReleaseSlotStore::new(&dir);
        let _ = store.save_shell_relaunch_state(&rt::ShellRelaunchState {
            silent: true,
            target_version: target_version.map(str::to_string),
            created_at_epoch: chrono::Utc::now().timestamp(),
            frame: None,
            display_uuid: display_uuid.map(str::to_string),
            was_fullscreen,
            was_borderless_fullscreen: false,
            was_minimized: false,
        });
    }
    plat::spawn_detached_parent_shell_relaunch_with_options(&app_bundle, silent)
        .map_err(|e| e.to_string())?;
    if !crate::remote_hooks::request_remote_shell_quit() {
        std::process::exit(0);
    }
    Ok(())
}

pub(crate) fn shared_update_ui_snapshot(coordinator: &SnailDockCoordinator) -> UpdateUiSnapshot {
    let mut snap = {
        let s = upd_lock();
        UpdateUiSnapshot {
            available_update: None,
            checking: s.checking,
            downloading: s.downloading,
            preparing: s.preparing || s.tier2_upgrade_inflight.is_some(),
            has_checked: s.has_checked,
            last_error: s.last_error.clone(),
            recovery_required: s.recovery_required.clone(),
            active_version: s.active_version.clone(),
            download_progress: s.download_progress,
            shell_restart_ready: None,
        }
    };
    snap.available_update = available_newer_hot_update_for(coordinator);
    snap.shell_restart_ready = detect_shell_restart_ready(coordinator);
    snap
}
pub(crate) fn trigger_workspace_or_standalone_update_check(cx: &mut App) {
    if let Some(h) = reg_lock().workspace_wins.last().map(|x| x.2) {
        if h.update(cx, |v, _, cx| v.trigger_background_update_check(true, cx))
            .is_ok()
        {
            return;
        }
    }
    let saved = load_saved_settings();
    let repo = saved.as_ref().and_then(|s| s.update_repo.clone());
    let proxy = saved
        .as_ref()
        .map(|s| rt::UpdateProxy::from_config(&s.proxy))
        .unwrap_or_default();
    {
        let mut s = upd_lock();
        if s.checking || s.downloading || s.preparing || s.tier2_upgrade_inflight.is_some() {
            return;
        }
        s.checking = true;
        s.last_error = None;
        s.cached_local_hot_update = None;
        s.bump_rev();
    }
    spawn_thread("snaildock-standalone-update-check", move || {
        let res = rt::check_remote_hot_update_with_proxy(repo.as_deref(), &proxy)
            .map_err(|e| e.to_string());
        with_upd(|s| {
            s.checking = false;
            s.has_checked = true;
            match res {
                Ok(upd) => {
                    s.available_remote_update = upd.is_newer.then_some(upd);
                    s.last_error = None;
                }
                Err(e) => {
                    s.last_error = Some(e);
                }
            }
        });
    });
}
pub(crate) fn apply_workspace_hot_update_if_open(cx: &mut App) -> bool {
    let wins: Vec<WinH> = reg_lock().workspace_wins.iter().map(|x| x.2).collect();
    let target = wins
        .iter()
        .copied()
        .find(|h| {
            h.update(cx, |_, w, _| w.is_window_active())
                .unwrap_or(false)
        })
        .or_else(|| wins.first().copied());
    if let Some(h) = target {
        return h
            .update(cx, |v, _, cx| v.apply_available_hot_update(cx))
            .is_ok();
    }
    false
}
pub(crate) fn resolve_palette_for_settings(
    cfg: &Settings,
    preview_override: Option<ThemeId>,
    display_key: Option<&str>,
) -> ThemePalette {
    let th = preview_override
        .unwrap_or_else(|| cfg.effective_theme(plat::is_macos_dark_mode(), display_key));
    ThemePalette::for_theme(th).with_terminal_readability(
        cfg.improve_terminal_contrast,
        cfg.force_terminal_theme_palette,
    )
}
pub(crate) fn render_toast_pill(msg: String, bg: u32, s: f32, compact: bool, pal: &Pal) -> Div {
    let (bot, right, px_v, py_v, r, fs) = sel!(compact => (12.0, 14.0, 10.0, 5.0, 7.0, 11.0); (20.0 * s, 24.0 * s, 14.0 * s, 8.0 * s, 9.0 * s, 12.0 * s));
    lbl(msg, fs, pal.text_primary)
        .absolute()
        .bottom(px(bot))
        .right(px(right))
        .pad(px_v, py_v)
        .surface(bg, pal.accent, r)
}

impl EntityInputHandler for Ws {
    fns! {
        fn text_for_range(&mut self, r: Range<usize>, adj: &mut Option<Range<usize>>, _: &mut Window, _: &mut Ctx) -> Option<String> {
            ti::ime_text_for_range(&self.ime_marked_text, r, adj)
        }
        fn selected_text_range(&mut self, _: bool, _: &mut Window, _: &mut Ctx) -> Option<UTF16Selection> {
            ti::ime_selected_text_range(&self.ime_marked_text, self.ime_marked_selection_utf16.as_ref())
        }
        fn marked_text_range(&self, _: &mut Window, _: &mut Ctx) -> Option<Range<usize>> {
            ti::ime_marked_text_range(&self.ime_marked_text)
        }
        fn unmark_text(&mut self, _: &mut Window, cx: &mut Ctx) {
            self.coordinator.set_active_session_ime_composing(false);
            when!(!self.ime_marked_text.is_empty() || self.ime_marked_selection_utf16.is_some() => seq!(self.ime_marked_text.clear(); self.ime_marked_selection_utf16 = None; self.reset_cursor_blink(); self.notify_terminal_or_all(cx)));
        }
        fn replace_text_in_range(&mut self, _: Option<Range<usize>>, txt: &str, w: &mut Window, cx: &mut Ctx) {
            seq!(self.ime_marked_text.clear(); self.ime_marked_selection_utf16 = None; self.coordinator.set_active_session_ime_composing(false); self.reset_cursor_blink(); self.commit_text_input(txt, cx));
            let surf = self.effective_input_surface();
            when!(surf != IS::Terminal => self.sync_surface_single_line_scroll(surf, w));
        }
        fn replace_and_mark_text_in_range(&mut self, _: Option<Range<usize>>, txt: &str, sel: Option<Range<usize>>, _: &mut Window, cx: &mut Ctx) {
            self.ime_marked_text = txt.to_string();
            let comp = self.effective_input_surface() == IS::Terminal && !self.ime_marked_text.is_empty();
            self.coordinator.set_active_session_ime_composing(comp);
            let len = self.ime_marked_text.encode_utf16().count();
            seq!(self.ime_marked_selection_utf16 = sel.map(|r| ti::clamp_utf16_range(r, len)); self.reset_cursor_blink(); self.notify_terminal_or_all(cx));
        }
        fn bounds_for_range(&mut self, _: Range<usize>, eb: Bounds<Pixels>, _: &mut Window, _: &mut Ctx) -> Option<Bounds<Pixels>> {
            let (surf, fsz, [ox, oy, ew, _]) = (self.effective_input_surface(), self.cfg().font_size.clamp(10.0, 32.0), br(eb));
            let cw = sel!(self.measured_char_width > 4.0 && self.measured_char_width < 40.0 => self.measured_char_width; (fsz * 0.602).max(6.0));
            let lh = (fsz * 1.42).round().max(14.0);
            let (dx, dy, bw, bh) = match surf {
                IS::Terminal => {
                    let (r, c) = self.active_pinned_composer_status().map_or_else(
                        || self.active_pty().map_or((0, 0), |p| { let s = p.shared_snapshot(); (s.ime_cursor_row, s.ime_cursor_col) }),
                        |st| st.ime_cursor.map_or((st.dock_start_vis_row, 0), |(dr, dc)| (st.dock_start_vis_row + dr, dc)),
                    );
                    (14.0 + c as f32 * cw, 10.0 + r as f32 * lh, cw, lh)
                }
                _ => ((10.0 + self.input_buffer_mut(surf).map_or(0, |b| b.cursor) as f32 * 7.8).min(ew - 16.0), 4.0, 8.0, 22.0),
            };
            Some(bnds(ox + dx, oy + dy, bw, bh))
        }
        fn character_index_for_point(&mut self, _: Point<Pixels>, _: &mut Window, _: &mut Ctx) -> Option<usize> { Some(0) }
    }
}

pub fn resolve_new_project_target(
    parent_raw: &str,
    name_raw: &str,
    open_existing_mode: bool,
) -> Result<PathBuf, &'static str> {
    let (pt, name) = (parent_raw.trim(), name_raw.trim());
    let exp = snaildock_adapters::expand_tilde(sel!(pt.is_empty() => "~/projects"; pt));
    ret!(open_existing_mode || name.is_empty() || name == "." => Ok(exp));
    ret!(name == ".." || name.chars().any(|c| matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')) => Err("newProject.errorInvalidName"));
    Ok(exp.join(name))
}
pub fn step_preview_font_scale(current: f32, delta: f32) -> f32 {
    (((current + delta) * 10.0).round() / 10.0).clamp(0.80, 1.50)
}
pub fn file_mtime_ns(path: &Path) -> i64 {
    std::fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos().min(i64::MAX as u128) as i64)
}
pub const CURSOR_BLINK_INTERVAL_MS: u128 = 530;
#[inline]
pub fn cursor_blink_visible_at(elapsed: Duration) -> bool {
    (elapsed.as_millis() / CURSOR_BLINK_INTERVAL_MS).is_multiple_of(2)
}

#[cfg(test)]
mod tests {
    use super::*;
    macro_rules! chk { ($($e:expr);+ $(;)?) => { $(assert!($e);)+ }; }
    macro_rules! chk_eq { ($($a:expr => $b:expr);+ $(;)?) => { $(assert_eq!($a, $b);)+ }; }

    #[test]
    fn workspace_pure_helpers_and_update_rev() {
        let cb = |m| cursor_blink_visible_at(ms(m));
        chk_eq!(cb(0) => true; cb(529) => true; cb(530) => false; cb(1059) => false; cb(1060) => true);
        let (p, err) = ("/tmp/demo-parent", Err("newProject.errorInvalidName"));
        let ok = |s: &str| Ok::<_, &str>(PathBuf::from(s));
        let rn = |n| resolve_new_project_target(p, n, false);
        chk_eq!(rn("") => ok(p); rn("   ") => ok(p); rn(".") => ok(p); rn("my-app") => ok("/tmp/demo-parent/my-app"); rn("..") => err; rn("a/b") => err);
        let sp = step_preview_font_scale;
        chk_eq!(sp(1.0, 0.1) => 1.1; sp(1.4, 0.1) => 1.5; sp(1.5, 0.1) => 1.5; sp(1.5, -0.1) => 1.4; sp(0.8, -0.1) => 0.8);
        let mut st = SharedUpdateState::default();
        let r0 = st.rev;
        st.bump_rev();
        assert_eq!(st.rev, r0.wrapping_add(1));
    }

    #[test]
    fn window_geometry_and_handoff_freeze_restore_invariants() {
        let mut g = WindowGeometry::default();
        let da = Some("aaaaaaaa-1111-2222-3333-444444444444".to_string());
        let (wb, vf) = (
            bnds(240.0, 64.0, 1380.0, 820.0),
            (0.0, 25.0, 2560.0, 1415.0),
        );
        let ap = |g: &mut WindowGeometry, fs, mx, b, fr, d| {
            apply_live_window_bounds_to_geometry(g, fs, mx, b, fr, d, 1100.0, 600.0)
        };
        let rb = |g: &WindowGeometry, b, df| restore_wb(g, b, vf, df);
        chk_eq!(ap(&mut g, false, false, wb, None, da.clone()) => (true, true); (g.x, g.y, g.width, g.height) => (240.0, 64.0, 1380.0, 820.0));
        chk!(g.has_saved_bounds; !g.fullscreen; !g.maximized; g.display_uuid == da);
        let fb = bnds(0.0, 0.0, 2560.0, 1440.0);
        chk_eq!(ap(&mut g, true, false, fb, Some(wb), da.clone()) => (true, true); (g.x, g.y, g.width, g.height) => (240.0, 64.0, 1380.0, 820.0));
        chk!(g.fullscreen; !g.maximized; matches!(rb(&g, wb, false), WindowBounds::Fullscreen(_)); matches!(rb(&g, wb, true), WindowBounds::Windowed(b) if b == wb));
        let fv = bnds(0.0, 25.0, 2560.0, 1415.0);
        chk_eq!(ap(&mut g, false, true, fv, None, da) => (true, true));
        chk!(!g.fullscreen; g.maximized; matches!(rb(&g, wb, false), WindowBounds::Maximized(_)); matches!(rb(&g, fv, false), WindowBounds::Windowed(_)));

        let du = Some("82611ced-97b2-48a6-b868-df84da6086d6".to_string());
        let mut sf = WindowGeometry::default();
        seq!(sf.x = 1922.0; sf.y = 31.0; sf.width = 1920.0; sf.height = 2130.0; sf.fullscreen = true; sf.display_uuid = du.clone(); sf.has_saved_bounds = true);
        let (chg, urg) = apply_live_window_bounds_to_geometry(
            &mut sf,
            false,
            false,
            bnds(1922.0, 31.0, 1920.0, 2130.0),
            None,
            du.clone(),
            1100.0,
            600.0,
        );
        chk!(chg; urg; !sf.fullscreen; !sf.maximized; (sf.x, sf.y, sf.width, sf.height) == (1922.0, 31.0, 1920.0, 2130.0));
        let (chg_fs, urg_fs) = apply_live_window_bounds_to_geometry(
            &mut sf,
            true,
            false,
            bnds(0.0, 0.0, 3840.0, 2160.0),
            None,
            du,
            1100.0,
            600.0,
        );
        chk!(chg_fs; urg_fs; sf.fullscreen; !sf.maximized; (sf.x, sf.y, sf.width, sf.height) == (1922.0, 31.0, 1920.0, 2130.0));

        let (mut lk, mut pend): (Option<BoundsCaptureKey>, _) = (None, Some((true, false, now())));
        let key: BoundsCaptureKey = (false, false, false, 1922, 31, 1920, 2130);
        chk!(skip_bounds_capture(&mut lk, key, &mut pend, (false, false, false)); lk.is_none());
        pend = None;
        chk!(!skip_bounds_capture(&mut lk, key, &mut pend, (false, false, false)); lk == Some(key); skip_bounds_capture(&mut lk, key, &mut pend, (false, false, false)));

        // Regression test: poll_rx must clear slot and report Err(()) when sender panics/drops.
        let (tx, rx) = std::sync::mpsc::channel::<u32>();
        let mut slot = Some(rx);
        assert!(Ws::poll_rx(&mut slot).is_none() && slot.is_some());
        drop(tx);
        assert_eq!(Ws::poll_rx(&mut slot), Some(Err(())));
        assert!(slot.is_none());

        use FullscreenWaitDecision as Fwd;
        let dec = decide_fullscreen_wait_step;
        chk_eq!(
            dec(100, 100, None, false, 0, false, true, true) => Fwd::KeepWaiting;
            dec(80, 80, Some(0), false, 0, false, true, true) => Fwd::EscalateActivateAndEnter;
            dec(220, 220, None, false, 0, false, true, true) => Fwd::EscalateActivateAndEnter;
            dec(600, 200, Some(200), true, 0, false, true, true) => Fwd::KeepWaiting;
            dec(660, 260, Some(260), true, 0, false, true, true) => Fwd::RetryActivatedEnter;
            dec(700, 449, None, true, 0, false, true, true) => Fwd::KeepWaiting;
            dec(700, 450, None, true, 0, false, true, true) => Fwd::RetryActivatedEnter;
            dec(4000, 1500, None, true, 2, true, true, true) => Fwd::KeepWaiting;
            dec(5500, 2000, None, true, 2, true, true, true) => Fwd::DegradeToWindowed;
            dec(3800, 1200, None, true, 4, false, true, true) => Fwd::DegradeToWindowed;
            dec(300, 100, None, true, 0, true, true, false) => Fwd::DeferToBackground;
            dec(300, 100, None, true, 0, false, false, false) => Fwd::KeepWaiting
        );

        let filtered = filter_monospace_font_names(
            &[
                "SF Mono",
                "SFMono-Regular",
                "Arial Unicode MS",
                "Andale Mono",
                "Courier New",
                "EnvyCodeR Nerd Font",
                "Fira Code",
                "Hack Nerd Font",
            ]
            .map(String::from),
        );
        chk!(
            !filtered.iter().any(|f| f.eq_ignore_ascii_case("SF Mono"));
            !filtered.iter().any(|f| f.eq_ignore_ascii_case("SFMono-Regular"));
            !filtered.iter().any(|f| f.eq_ignore_ascii_case("Arial Unicode MS"));
            filtered.iter().any(|f| f == "MesloLGS NF");
            filtered.iter().any(|f| f == "JetBrains Mono");
            filtered.iter().any(|f| f == "Andale Mono");
            filtered.iter().any(|f| f == "Courier New");
            filtered.iter().any(|f| f == "EnvyCodeR Nerd Font");
            filtered.iter().any(|f| f == "Fira Code");
            filtered.iter().any(|f| f == "Hack Nerd Font")
        );

        // Silent background Tier 1 Shell relaunch guard matrix (15s idle + circuit breaker).
        chk!(
            !should_trigger_silent_shell_relaunch(true, true, Some(30), true, false, false, false);
            !should_trigger_silent_shell_relaunch(true, false, Some(14), true, false, false, false);
            should_trigger_silent_shell_relaunch(true, false, Some(15), true, false, false, false);
            !should_trigger_silent_shell_relaunch(false, false, Some(30), true, false, false, false);
            !should_trigger_silent_shell_relaunch(true, false, Some(30), false, false, false, false);
            !should_trigger_silent_shell_relaunch(true, false, Some(30), true, true, false, false);
            !should_trigger_silent_shell_relaunch(true, false, Some(30), true, false, true, false);
            !should_trigger_silent_shell_relaunch(true, false, Some(30), true, false, false, true)
        );
    }
}
