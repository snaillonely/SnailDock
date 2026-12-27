use gpui::{Action, App, KeyBinding, Menu, MenuItem, SharedString as Ss};
use snaildock_adapters::AgentConnectionStatus as St;
use snaildock_domain::{
    AgentKind, AppearanceMode, I18n, Language, Settings, ThemeId,
};

use crate::actions::*;
use crate::ui_kit::pick;

const SCALES: &[(u16, &str)] = &[
    (90, "Compact"),
    (100, "Standard"),
    (110, "Comfortable"),
    (120, "Large"),
];
const MODES: &[(AppearanceMode, &str)] = &[
    (AppearanceMode::Auto, "跟随系统 (Auto)"),
    (AppearanceMode::Dark, "深色模式 (Dark)"),
    (AppearanceMode::Light, "浅色模式 (Light)"),
];
const WIN_ZH: [&str; 6] = [
    "窗口",
    "最小化",
    "缩放",
    "将当前窗口移至下一屏幕",
    "新建独立文件窗",
    "前置全部窗口",
];
const WIN_EN: [&str; 6] = [
    "Window",
    "Minimize",
    "Zoom",
    "Move Window to Next Display",
    "Open Persistent Files Window",
    "Bring All to Front",
];

pub fn register_keybindings(cx: &mut App) {
    macro_rules! binds {
        ($($($k:literal)|+ => $a:expr),* $(,)?) => { vec![$($(KeyBinding::new($k, $a, None)),+),*] };
    }
    cx.bind_keys(binds!(
        "cmd-q" => QuitApp, "cmd-k" => ToggleCommandPalette, "cmd-," => OpenSettings, "cmd-." => JumpNextAttention,
        "cmd-[" => NavigateBackSession, "cmd-]" => NavigateForwardSession, "alt-cmd-u" => MarkSessionUnread,
        "cmd-r" => RenameActiveSession, "cmd-up" => PreviousSession, "cmd-down" => NextSession, "cmd-b" => ToggleSidebar,
        "ctrl-cmd-f" => ToggleWindowFullscreen, "cmd-m" => MinimizeWindow, "ctrl-alt-cmd-n" => MoveWindowToNextDisplay,
        "cmd-shift-o" => OpenFilesWindow, "cmd-shift-m" => ToggleMissionControl,
        "cmd-1" => SwitchProjectSession { index: 0 }, "cmd-2" => SwitchProjectSession { index: 1 },
        "cmd-3" => SwitchProjectSession { index: 2 }, "cmd-4" => SwitchProjectSession { index: 3 },
        "cmd-5" => SwitchProjectSession { index: 4 }, "cmd-6" => SwitchProjectSession { index: 5 },
        "cmd-7" => SwitchProjectSession { index: 6 }, "cmd-8" => SwitchProjectSession { index: 7 },
        "cmd-9" => SwitchProjectSession { index: 8 },
        "alt-cmd-left" => MatrixFocusLeft, "alt-cmd-right" => MatrixFocusRight, "alt-cmd-up" => MatrixFocusUp, "alt-cmd-down" => MatrixFocusDown,
        "cmd-shift-d" => OpenDashboard, "cmd-o" => ToggleProjectDeck, "cmd-l" => TogglePromptHistory,
        "cmd-d" => ToggleSplitWorkspace, "alt-cmd-\\" => ToggleSplitWorkspaceOrientation, "shift-cmd-\\" => SwapSplitWorkspacePanes,
        "cmd-n" => NewTask, "cmd-t" => NewWindow, "cmd-shift-t" => ReopenClosedSession, "cmd-w" => CloseTerminal,
        "cmd-0" => ZoomReset, "cmd-shift-f" => ToggleGlobalPromptSearch,
        "shift-pageup" => TerminalScrollPageUp, "shift-pagedown" => TerminalScrollPageDown,
        "cmd-home" => TerminalScrollTop, "cmd-end" => TerminalScrollBottom,
        "cmd-=" | "cmd-+" | "cmd-shift-=" => ZoomIn, "cmd--" | "cmd-_" | "cmd-shift--" => ZoomOut,
        "cmd-c" | "ctrl-shift-c" | "ctrl-insert" => CopyFromTerminal,
        "cmd-v" | "ctrl-shift-v" | "shift-insert" => PasteToTerminal,
        "cmd-a" | "ctrl-shift-a" => TerminalSelectAll, "cmd-f" | "ctrl-shift-f" => ToggleTerminalFind,
        "cmd-e" | "ctrl-shift-e" => TerminalFindSelection,
        "cmd-g" | "f3" => TerminalFindNext, "cmd-shift-g" | "shift-f3" => TerminalFindPrevious,
    ));
}

fn chk(on: bool, s: impl AsRef<str>) -> String {
    pick(on, format!("✓ {}", s.as_ref()), s.as_ref().into())
}

fn sep() -> MenuItem {
    MenuItem::separator()
}

fn menu(n: impl Into<Ss>, items: Vec<MenuItem>) -> Menu {
    Menu {
        name: n.into(),
        items,
    }
}

fn sub(n: impl Into<Ss>, items: Vec<MenuItem>) -> MenuItem {
    MenuItem::submenu(menu(n, items))
}

pub fn install_native_menus(cx: &mut App, settings: &Settings) {
    install_native_menus_with_statuses(cx, settings, &snaildock_adapters::probe_all_agents());
}
fn act<A: Action>(l: impl Into<Ss>, a: A) -> MenuItem {
    MenuItem::action(l, a)
}

macro_rules! mlist {
    ($t:ident; $($tok:tt)*) => {{
        #[allow(clippy::vec_init_then_push)]
        {
            let mut v = Vec::new();
            mlist!(@v, $t; $($tok)*);
            v
        }
    }};
    (@$v:ident, $t:ident;) => {};
    (@$v:ident, $t:ident; - $(, $($r:tt)*)?) => { $v.push(sep()); $(mlist!(@$v, $t; $($r)*);)? };
    (@$v:ident, $t:ident; $k:literal => $a:expr $(, $($r:tt)*)?) => { $v.push(act($t($k), $a)); $(mlist!(@$v, $t; $($r)*);)? };
    (@$v:ident, $t:ident; raw $l:expr => $a:expr $(, $($r:tt)*)?) => { $v.push(act($l, $a)); $(mlist!(@$v, $t; $($r)*);)? };
}

pub fn install_native_menus_with_statuses(cx: &mut App, settings: &Settings, statuses: &[St]) {
    let lang = settings.language;
    let t = |k: &str| I18n::global().get(lang, k).to_string();
    let pct = (settings.ui_scale * 100.0).round() as u16;
    let sc_it = SCALES.iter().map(|&(p, k)| {
        act(
            chk(
                (pct as i32 - p as i32).abs() <= 4,
                format!("{p}% · {}", t(&format!("settings.uiScale{k}"))),
            ),
            SetUiScale { scale_pct: p },
        )
    });
    let md_it = MODES.iter().map(|&(mode, l)| {
        act(
            chk(settings.appearance_mode == mode, l),
            SetAppearanceMode { mode },
        )
    });
    let ths = ThemeId::ALL.into_iter().map(|theme| {
        act(
            chk(theme == settings.theme, theme.display_name()),
            SetTheme { theme },
        )
    });
    let mut app = vec![sub("外观模式", md_it.collect()), sep()];
    app.extend(ths);
    app.extend([
        sep(),
        sub(
            format!("{} · {pct}%", t("settings.uiScale")),
            sc_it.collect(),
        ),
        sep(),
        act(t("menu.appearanceDetails"), OpenSettingsTab { tab: 0 }),
    ]);

    let ln = |agent, account_id| LaunchAgentAccount { agent, account_id };
    let mut agents: Vec<_> = AgentKind::AI_AGENTS
        .into_iter()
        .map(|k| {
            let inst = statuses
                .iter()
                .find(|s| s.kind == k)
                .is_none_or(|s| s.installed);
            let accts: Vec<_> = settings
                .agent_accounts
                .iter()
                .filter(|a| a.agent_kind == k)
                .collect();
            if !inst {
                act(
                    format!("{} · {}", k.display_name(), t("menu.agent.install")),
                    InspectAgent { agent: k },
                )
            } else if accts.is_empty() {
                act(k.display_name(), ln(k, None))
            } else {
                let mut it = vec![act(t("menu.agent.defaultAccount"), ln(k, None))];
                it.extend(
                    accts
                        .into_iter()
                        .map(|a| act(a.label.clone(), ln(k, Some(a.id.clone())))),
                );
                it.extend([sep(), act(t("menu.agent.addAccount"), OpenAddAgentAccount)]);
                sub(k.display_name(), it)
            }
        })
        .collect();
    agents.extend(mlist!(t; -, "palette.accounts.addTitle" => OpenAddAgentAccount, "menu.recheckConnections" => RecheckConnections, "menu.manageAccounts" => OpenSettingsTab { tab: 2 }));
    let langs = Language::ALL
        .into_iter()
        .map(|l| act(chk(l == lang, l.display_name()), SetLanguage { lang: l }));
    let w = pick(lang == Language::ZhHans, WIN_ZH, WIN_EN);
    let find_l = format!("{}  (⌘C / V / F)", t("menu.shortcuts.terminalFind"));
    cx.set_menus(vec![
        menu("SnailDock", mlist!(t;
            "menu.aboutSnailDock" => ShowAbout, -, "menu.allSettings" => OpenSettings,
            "menu.quickCommands" => ToggleCommandPalette, "menu.newWindow" => NewWindow, -,
            "menu.openDataDir" => OpenDataDir, -, "menu.quitSnailDock" => QuitApp
        )),
        menu(t("menu.appearance"), app),
        menu("Agents", agents),
        menu(t("menu.language"), langs.collect()),
        menu(w[0], mlist!(t;
            raw w[1] => MinimizeWindow, raw w[2] => ZoomWindow, -,
            raw w[3] => MoveWindowToNextDisplay, raw w[4] => OpenFilesWindow, "menu.newWindow" => NewWindow, -,
            raw w[5] => BringAllWindowsToFront
        )),
        menu(t("menu.shortcuts"), mlist!(t;
            "menu.shortcuts.quickCommands" => ToggleCommandPalette, "menu.shortcuts.allSettings" => OpenSettings,
            "menu.shortcuts.jumpWaiting" => JumpNextAttention, "menu.shortcuts.returnPrev" => NavigateBackSession,
            "menu.shortcuts.prevSession" => PreviousSession, "menu.shortcuts.nextSession" => NextSession, -,
            "menu.shortcuts.toggleSidebar" => ToggleSidebar, "menu.missionOverview" => ToggleMissionControl,
            "menu.usageStats" => OpenDashboard, "menu.projectFilesChanges" => ToggleProjectDeck,
            "menu.splitWorkspace" => ToggleSplitWorkspace,
            "menu.splitWorkspaceOrientation" => ToggleSplitWorkspaceOrientation,
            "menu.splitWorkspaceSwap" => SwapSplitWorkspacePanes,
            "menu.promptHistory" => TogglePromptHistory, -,
            "menu.shortcuts.newTerminal" => NewTask, "menu.newWindow" => NewWindow,
            "menu.shortcuts.closeSession" => CloseTerminal, "menu.terminalZoomIn" => ZoomIn,
            "menu.terminalZoomOut" => ZoomOut, "menu.terminalZoomReset" => ZoomReset,
            raw find_l => MenuTerminalFind, "menu.quitSnailDock" => QuitApp
        )),
    ]);
    snaildock_platform::apply_macos_native_menu_polish();
}
