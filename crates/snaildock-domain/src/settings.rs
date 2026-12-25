use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::{AgentKind, Language};

meta_enum! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
    #[serde(rename_all = "kebab-case")]
    pub enum ThemeId [ALL] (id, display_name) {
        #[serde(rename = "mocha", alias = "catppuccin-mocha")]
        CatppuccinMocha => ("mocha", "Catppuccin Mocha"),
        #[default] TokyoNight => ("tokyo-night", "Tokyo Night Night"),
        Dracula => ("dracula", "Dracula"),
        Nord => ("nord", "Nord"),
        GruvboxDark => ("gruvbox-dark", "Gruvbox Dark"),
        RosePine => ("rose-pine", "Rosé Pine"),
        KanagawaWave => ("kanagawa-wave", "Kanagawa Wave"),
        PaperLight => ("paper-light", "Paper Light"),
        TokyoDay => ("tokyo-day", "Tokyo Day"),
    }
}

impl ThemeId {
    pub fn is_light(self) -> bool {
        matches!(self, Self::PaperLight | Self::TokyoDay)
    }
}

serde_enum! {
    #[derive(Hash, Default)] #[serde(rename_all = "lowercase")]
    pub enum AppearanceMode { Auto, #[default] Dark, Light }
    #[derive(Default)] #[serde(rename_all = "lowercase")]
    pub enum ProxyMode { #[default] System, Custom, Off }
    #[derive(Hash, Default)] #[serde(rename_all = "kebab-case")]
    pub enum MatrixLayoutMode {
        #[default] Auto, SplitHorizontal, SplitVertical, MainLeftTwoRight, ThreeColumns, Grid2x2
    }
    #[derive(Hash, Default)] #[serde(rename_all = "kebab-case")]
    pub enum SplitWorkspaceLayout {
        #[default] FilesLeftAgentRight, AgentLeftFilesRight, FilesTopAgentBottom, AgentTopFilesBottom
    }
    #[derive(Default)] #[serde(rename_all = "kebab-case")]
    pub enum HandoffScope { #[default] RecentRecommended, FullSession }
    #[serde(rename_all = "kebab-case")]
    pub enum AccountAuthState { Authorized, NeedsLogin, Initialized }
}

def_struct! {
    #[derive(Debug, Clone, Serialize, Deserialize)] #[serde(default)]
    pub struct ProxyConfig {
        ProxyMode: mode;
        String: custom_url = "http://127.0.0.1:7890".into(), bypass = "localhost, 127.0.0.1, ::1, *.local".into();
        bool: apply_to_shell;
    }
    #[derive(Debug, Clone, Serialize, Deserialize)] #[serde(default)]
    pub struct StatuslineConfig {
        bool = [true]: show_git, show_status, show_model, show_tokens, show_cost, show_quota, show_tps, show_system_metrics;
    }
    #[derive(Debug, Clone, Serialize, Deserialize)] #[serde(default)]
    pub struct ShellConfig {
        bool = [true]: integration_enabled, builtin_plugins_enabled, directory_jump_enabled, eza_alias_enabled = false;
    }
    #[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)] #[serde(default)]
    pub struct MatrixSplitRatios {
        f32 = [0.5]: split_h, split_v, main_left_col, main_left_right_row,
            three_col_first = 1.0 / 3.0, three_col_second = 2.0 / 3.0,
            grid_row, grid_top_col, grid_bottom_col;
    }
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)] #[serde(default)]
    pub struct WindowGeometry {
        f32: x = 120.0, y = 80.0, width = 1440.0, height = 920.0;
        bool: maximized, fullscreen;
        Option<String>: display_uuid;
        bool: has_saved_bounds;
    }
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)] #[serde(default)]
    pub struct WorkspaceUiRestoreState {
        String: route = "workspace".into();
        bool: sidebar_hidden;
        String: recent_sidebar_tab = "projects".into(), deck_mode = "files".into();
        Option<String>: deck_project_override, deck_selected_file;
        String: deck_preview_mode = "rendered".into(), deck_diff_view_mode = "split".into();
        bool: deck_nav_collapsed, deck_show_hidden, deck_show_toc = true, deck_code_wrap;
        String: matrix_view_mode = "project-live".into(), matrix_live_scope = "all-sessions".into();
    }
    plain #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct AgentAccount {
        String: id;
        AgentKind: agent_kind;
        String: label, config_dir;
        Option<String>: command_alias;
        bool: expose_externally;
    }
    #[derive(Debug, Clone, Serialize, Deserialize)] #[serde(default)]
    pub struct Settings {
        ThemeId: theme;
        AppearanceMode: appearance_mode;
        ThemeId: dark_theme, light_theme = ThemeId::PaperLight;
        bool: improve_terminal_contrast = true, force_terminal_theme_palette, follow_display_appearance_on_move;
        HashMap<String, f32>: ui_scale_by_display;
        HashMap<String, AppearanceMode>: display_appearances;
        String: font_family = "MesloLGS NF".into();
        f32: font_size = 14.0, ui_scale = 1.0;
        Language: language;
        bool: welcome_completed = true;
        StatuslineConfig: statusline;
        Vec<String>: pinned_projects, project_order;
        HashMap<String, Vec<String>>: task_order_by_project;
        Vec<String>: collapsed_projects;
        f32: sidebar_width_ratio = 0.2;
        bool: sidebar_compact;
        f32: project_files_width = 256.0, preview_toc_width = 196.0, preview_font_scale = 1.0;
        bool: preview_full_width;
        WindowGeometry: window_geometry;
        Option<WindowGeometry>: files_window_geometry;
        WorkspaceUiRestoreState: workspace_ui;
        bool = [true]: notifications_enabled, copy_on_select, restore_workspace;
        ShellConfig: shell;
        ProxyConfig: proxy;
        Vec<AgentAccount>: agent_accounts;
        bool: onboarding_checklist_dismissed;
        Vec<String>: onboarding_milestones, extra_usage_roots;
        Option<String>: new_project_parent_dir;
        Vec<String>: disabled_zsh_plugins;
        HashMap<String, String>: default_account_by_agent;
        HashMap<String, MatrixLayoutMode>: project_matrix_layouts;
        HashMap<String, MatrixSplitRatios>: project_matrix_splits;
        SplitWorkspaceLayout: split_workspace_layout;
        f32 = [0.5]: split_workspace_ratio_h, split_workspace_ratio_v;
        bool: auto_check_updates = true, auto_install_updates;
        Option<String>: update_repo;
    }
}

impl SplitWorkspaceLayout {
    pub const MIN_RATIO: f32 = 0.20;
    pub const MAX_RATIO: f32 = 0.80;

    pub fn is_horizontal(self) -> bool {
        matches!(self, Self::FilesLeftAgentRight | Self::AgentLeftFilesRight)
    }

    pub fn is_vertical(self) -> bool {
        !self.is_horizontal()
    }

    pub fn files_first(self) -> bool {
        matches!(self, Self::FilesLeftAgentRight | Self::FilesTopAgentBottom)
    }

    pub fn toggle_orientation(self) -> Self {
        match self {
            Self::FilesLeftAgentRight => Self::FilesTopAgentBottom,
            Self::AgentLeftFilesRight => Self::AgentTopFilesBottom,
            Self::FilesTopAgentBottom => Self::FilesLeftAgentRight,
            Self::AgentTopFilesBottom => Self::AgentLeftFilesRight,
        }
    }

    pub fn swap_panes(self) -> Self {
        match self {
            Self::FilesLeftAgentRight => Self::AgentLeftFilesRight,
            Self::AgentLeftFilesRight => Self::FilesLeftAgentRight,
            Self::FilesTopAgentBottom => Self::AgentTopFilesBottom,
            Self::AgentTopFilesBottom => Self::FilesTopAgentBottom,
        }
    }

    pub fn sanitize_ratio(ratio: f32) -> f32 {
        if ratio.is_finite() {
            ratio.clamp(Self::MIN_RATIO, Self::MAX_RATIO)
        } else {
            0.5
        }
    }
}

impl MatrixSplitRatios {
    pub const MIN_RATIO: f32 = 0.15;
    pub const MAX_RATIO: f32 = 0.85;

    pub fn sanitized(mut self) -> Self {
        let (lo, hi) = (Self::MIN_RATIO, Self::MAX_RATIO);
        let c = |v: f32, fb, a, b| if v.is_finite() { v.clamp(a, b) } else { fb };
        for f in [
            &mut self.split_h,
            &mut self.split_v,
            &mut self.main_left_col,
            &mut self.main_left_right_row,
            &mut self.grid_row,
            &mut self.grid_top_col,
            &mut self.grid_bottom_col,
        ] {
            *f = c(*f, 0.5, lo, hi);
        }
        self.three_col_first = c(self.three_col_first, 1.0 / 3.0, lo, hi - lo);
        self.three_col_second = c(
            self.three_col_second,
            2.0 / 3.0,
            self.three_col_first + lo,
            hi,
        );
        self
    }
}

impl WindowGeometry {
    pub fn should_restore_bounds(&self) -> bool {
        let d = Self::default();
        let moved = [
            (self.x, d.x),
            (self.y, d.y),
            (self.width, d.width),
            (self.height, d.height),
        ]
        .into_iter()
        .any(|(a, b)| (a - b).abs() > 0.5);
        self.has_saved_bounds
            || self.fullscreen
            || self.maximized
            || self.display_uuid.is_some()
            || (self.width.is_finite()
                && self.height.is_finite()
                && self.width >= 600.0
                && self.height >= 400.0
                && moved)
    }
}

pub const DEFAULT_FONT_FAMILY: &str = "MesloLGS NF";

/// Fonts intentionally excluded from SnailDock's terminal monospace selector.
pub fn is_excluded_font_family(name: &str) -> bool {
    let lo = name.trim().to_ascii_lowercase();
    lo == "sf mono"
        || lo.starts_with("sf mono ")
        || lo == "sfmono"
        || lo.starts_with("sfmono-")
        || lo == "arial unicode ms"
        || lo.starts_with("arial unicode")
}

/// Normalize a persisted `font_family`, falling back to `DEFAULT_FONT_FAMILY` when empty or excluded.
pub fn sanitize_font_family(name: &str) -> String {
    let trimmed = name.trim();
    if trimmed.is_empty() || is_excluded_font_family(trimmed) {
        DEFAULT_FONT_FAMILY.into()
    } else {
        trimmed.into()
    }
}

impl Settings {
    pub fn sanitize_loaded(&mut self) {
        self.font_family = sanitize_font_family(&self.font_family);
    }

    pub fn effective_theme(&self, system_is_dark: bool, display_key: Option<&str>) -> ThemeId {
        let mode = display_key
            .filter(|_| self.follow_display_appearance_on_move)
            .and_then(|k| self.display_appearances.get(k).copied())
            .unwrap_or(self.appearance_mode);
        let dark = matches!(mode, AppearanceMode::Dark)
            || (matches!(mode, AppearanceMode::Auto) && system_is_dark);
        if dark {
            [self.dark_theme, self.theme]
                .into_iter()
                .find(|t| !t.is_light())
                .unwrap_or(ThemeId::TokyoNight)
        } else if self.light_theme.is_light() {
            self.light_theme
        } else {
            ThemeId::PaperLight
        }
    }

    pub fn effective_ui_scale(&self, display_key: Option<&str>) -> f32 {
        let raw = display_key
            .and_then(|k| self.ui_scale_by_display.get(k).copied())
            .unwrap_or(self.ui_scale);
        if raw.is_finite() {
            raw.clamp(0.75, 1.5)
        } else {
            1.0
        }
    }

    pub fn computed_sidebar_width(&self, win_w: f32, sidebar_hidden: bool) -> f32 {
        if sidebar_hidden {
            return 0.0;
        }
        if self.sidebar_compact {
            return 56.0;
        }
        let r = if (0.05..=0.60).contains(&self.sidebar_width_ratio) {
            self.sidebar_width_ratio
        } else {
            0.20
        };
        let w = if win_w > 400.0 { win_w } else { 1440.0 };
        (w * r)
            .clamp(220.0, 560.0f32.min((w - 360.0).max(220.0)))
            .round()
    }

    pub fn split_workspace_files_ratio(&self) -> f32 {
        let raw = if self.split_workspace_layout.is_horizontal() {
            self.split_workspace_ratio_h
        } else {
            self.split_workspace_ratio_v
        };
        SplitWorkspaceLayout::sanitize_ratio(raw)
    }

    pub fn set_split_workspace_files_ratio(&mut self, ratio: f32) {
        let r = SplitWorkspaceLayout::sanitize_ratio(ratio);
        if self.split_workspace_layout.is_horizontal() {
            self.split_workspace_ratio_h = r;
        } else {
            self.split_workspace_ratio_v = r;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_themes_presets_splits_and_backward_compat() {
        assert_eq!(ThemeId::default(), ThemeId::TokyoNight);
        assert_eq!(ProxyMode::default(), ProxyMode::System);
        assert_eq!(HandoffScope::default(), HandoffScope::RecentRecommended);
        assert!(ThemeId::ALL
            .iter()
            .all(|t| !t.id().is_empty() && !t.display_name().is_empty()));
        let bad = MatrixSplitRatios {
            split_h: f32::NAN,
            three_col_first: 0.9,
            three_col_second: 0.1,
            ..Default::default()
        }
        .sanitized();
        assert!(bad.split_h == 0.5 && bad.three_col_second >= bad.three_col_first + 0.15);

        let mut s = Settings {
            sidebar_width_ratio: 0.21536458,
            ..Default::default()
        };
        assert_cases! { |w, h| s.computed_sidebar_width(w, h); 1200.0, false => 258.0; 3840.0, false => 560.0; 300.0, false => 310.0; 1200.0, true => 0.0; }
        s.sidebar_width_ratio = 9.0;
        assert_eq!(s.computed_sidebar_width(1200.0, false), 240.0);
        s.sidebar_compact = true;
        assert_eq!(s.computed_sidebar_width(1200.0, false), 56.0);

        s.follow_display_appearance_on_move = true;
        s.display_appearances
            .insert("d1".into(), AppearanceMode::Light);
        s.ui_scale_by_display.insert("d1".into(), 2.0);
        assert_eq!(
            (
                s.effective_ui_scale(Some("d1")),
                s.effective_theme(true, Some("d1"))
            ),
            (1.5, ThemeId::PaperLight)
        );
        s.light_theme = ThemeId::Dracula;
        assert_eq!(s.effective_theme(true, Some("d1")), ThemeId::PaperLight);
        (s.dark_theme, s.theme) = (ThemeId::PaperLight, ThemeId::Dracula);
        assert_eq!(s.effective_theme(true, None), ThemeId::Dracula);
        s.theme = ThemeId::TokyoDay;
        assert_eq!(s.effective_theme(true, None), ThemeId::TokyoNight);

        let legacy: Settings = serde_json::from_str(r#"{"window_geometry":{"x":240.0,"y":64.0,"width":1600.0,"height":960.0,"maximized":false}}"#).unwrap();
        assert!(
            legacy.window_geometry.should_restore_bounds()
                && !WindowGeometry::default().should_restore_bounds()
        );
        assert_eq!(
            legacy.split_workspace_layout,
            SplitWorkspaceLayout::FilesLeftAgentRight
        );
        assert_eq!(legacy.split_workspace_files_ratio(), 0.5);
        assert_eq!(
            SplitWorkspaceLayout::FilesLeftAgentRight.toggle_orientation(),
            SplitWorkspaceLayout::FilesTopAgentBottom
        );
        assert_eq!(
            SplitWorkspaceLayout::FilesTopAgentBottom.swap_panes(),
            SplitWorkspaceLayout::AgentTopFilesBottom
        );
        assert_eq!(
            SplitWorkspaceLayout::AgentTopFilesBottom.toggle_orientation(),
            SplitWorkspaceLayout::AgentLeftFilesRight
        );
        assert_eq!(SplitWorkspaceLayout::sanitize_ratio(f32::NAN), 0.5);
        assert_eq!(SplitWorkspaceLayout::sanitize_ratio(0.05), 0.20);
        assert_eq!(SplitWorkspaceLayout::sanitize_ratio(0.95), 0.80);
        assert!(WindowGeometry {
            fullscreen: true,
            ..Default::default()
        }
        .should_restore_bounds());
        assert!(is_excluded_font_family("SF Mono"));
        assert!(is_excluded_font_family("SFMono-Regular"));
        assert!(is_excluded_font_family("Arial Unicode MS"));
        assert!(!is_excluded_font_family("MesloLGS NF"));
        assert!(!is_excluded_font_family("JetBrains Mono"));
        assert_eq!(sanitize_font_family("SF Mono"), DEFAULT_FONT_FAMILY);
        assert_eq!(sanitize_font_family("Arial Unicode MS"), DEFAULT_FONT_FAMILY);
        assert_eq!(sanitize_font_family("JetBrains Mono"), "JetBrains Mono");
    }
}
