use gpui::{actions, Action};
use snaildock_domain::{AgentKind, AppearanceMode, Language, ThemeId};

actions!(
    snaildock,
    [
        QuitApp,
        NewWindow,
        OpenFilesWindow,
        MoveWindowToNextDisplay,
        BringAllWindowsToFront,
        MinimizeWindow,
        ZoomWindow,
        NewTask,
        CloseTerminal,
        ReopenClosedSession,
        ToggleWindowFullscreen,
        ToggleSidebar,
        ToggleProjectDeck,
        ToggleSplitWorkspace,
        ToggleSplitWorkspaceOrientation,
        SwapSplitWorkspacePanes,
        OpenDashboard,
        ToggleMissionControl,
        MatrixFocusLeft,
        MatrixFocusRight,
        MatrixFocusUp,
        MatrixFocusDown,
        ToggleCommandPalette,
        TogglePromptHistory,
        ToggleTerminalFind,
        MenuTerminalFind,
        JumpNextAttention,
        NavigateBackSession,
        NavigateForwardSession,
        MarkSessionUnread,
        RenameActiveSession,
        ToggleGlobalPromptSearch,
        PreviousSession,
        NextSession,
        OpenSettings,
        OpenAddAgentAccount,
        ZoomIn,
        ZoomOut,
        ZoomReset,
        ShowAbout,
        RecheckConnections,
        OpenDataDir,
        PasteToTerminal,
        CopyFromTerminal,
        TerminalSelectAll,
        TerminalFindNext,
        TerminalFindPrevious,
        TerminalFindSelection,
        TerminalScrollPageUp,
        TerminalScrollPageDown,
        TerminalScrollTop,
        TerminalScrollBottom,
    ]
);

#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = snaildock, no_json)]
pub struct SetAppearanceMode {
    pub mode: AppearanceMode,
}

#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = snaildock, no_json)]
pub struct SetTheme {
    pub theme: ThemeId,
}

#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = snaildock, no_json)]
pub struct SetLanguage {
    pub lang: Language,
}

#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = snaildock, no_json)]
pub struct SetUiScale {
    pub scale_pct: u16,
}

#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = snaildock, no_json)]
pub struct OpenSettingsTab {
    pub tab: u8, // 0 = Appearance, 1 = General, 2 = Agents
}

#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = snaildock, no_json)]
pub struct InspectAgent {
    pub agent: AgentKind,
}

#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = snaildock, no_json)]
pub struct SwitchProjectSession {
    pub index: usize,
}

#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = snaildock, no_json)]
pub struct LaunchAgentAccount {
    pub agent: AgentKind,
    pub account_id: Option<String>,
}
