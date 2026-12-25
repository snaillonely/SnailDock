use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{anyhow, Context, Result};
use gpui::{rgb, rgba, Hsla, Rgba};
use snaildock_domain::{AgentKind, ThemeId};
use parking_lot::RwLock;
use serde::Deserialize;
use snaildock_terminal::TermColor;

/// Telemetry & statusline semantic color tokens loaded from `assets/themes/<id>.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TelemetryColors {
    pub model: u32,
    pub effort_fg: u32,
    pub effort_bg: u32,
    pub popover_effort: u32,
    pub cost: u32,
    pub tokens: u32,
    pub speed: u32,
    pub speed_kpi: u32,
    pub cache: u32,
    pub prompts: u32,
    pub window: u32,
    pub context_bar: u32,
    pub context_pct: u32,
    pub quota_ok: u32,
    pub progress_track: u32,
    pub progress_marker: u32,
    pub ring_track: u32,
    pub capsule_border: u32,
    pub popover_border: u32,
    pub net_down: u32,
    pub net_up: u32,
    pub mem_value: u32,
    pub project_badge: u32,
}

/// Dashboard chart, heatmap, and token-composition colors loaded from theme JSON.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DashboardColors {
    pub teal: u32,
    pub coral: u32,
    pub mint: u32,
    pub sessions: u32,
    pub heatmap_empty: u32,
    pub heatmap_highlight: u32,
    pub comp_input: u32,
    pub comp_cache_read: u32,
    pub series: [u32; 6],
}

/// Dual-theme icon & badge color palette loaded directly from each theme JSON config.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ThemeIconSet {
    pub agent_claude: u32,
    pub agent_codex: u32,
    pub agent_codebuddy: u32,
    pub agent_grok: u32,
    pub agent_agy: u32,
    pub agent_shell: u32,
    pub shell_chevron: u32,
    pub shell_cursor: u32,
    /// Sidebar radial launcher button `(bg_hex, bg_alpha)`, `(border_hex, border_alpha)`, `fg_hex`.
    pub action_btn_bg: (u32, f32),
    pub action_btn_border: (u32, f32),
    pub action_btn_fg: u32,
    pub action_btn_hover_bg: (u32, f32),
    pub action_btn_active_bg: (u32, f32),
    pub action_btn_active_border: (u32, f32),
    pub action_btn_active_fg: u32,
    /// Sidebar project pin button (idle vs pinned).
    pub pin_idle_bg: (u32, f32),
    pub pin_idle_border: (u32, f32),
    pub pin_idle_fg: u32,
    pub pin_active_bg: (u32, f32),
    pub pin_active_border: (u32, f32),
    pub pin_active_fg: u32,
    /// Git branch pill & primary action accents in sidebar.
    pub git_branch_fg: u32,
    pub git_branch_bg: (u32, f32),
    pub new_project_fg: u32,
    pub dock_icon_fg: u32,
    pub project_accents: [u32; 6],
}

impl ThemeIconSet {
    pub fn for_palette(palette: &ThemePalette) -> Self {
        palette.icons
    }

    pub fn agent_brand_hex(&self, kind: AgentKind) -> u32 {
        match kind {
            AgentKind::Claude => self.agent_claude,
            AgentKind::Codex => self.agent_codex,
            AgentKind::CodeBuddy => self.agent_codebuddy,
            AgentKind::Grok => self.agent_grok,
            AgentKind::Agy => self.agent_agy,
            AgentKind::Shell => self.agent_shell,
        }
    }
}

/// File-tree icon colors loaded from theme JSON.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileIconColors {
    pub folder: u32,
    pub root_folder: u32,
    pub markdown: u32,
    pub json: u32,
    pub config: u32,
    pub database: u32,
    pub style: u32,
    pub table: u32,
    pub code_warm: u32,
    pub media_danger: u32,
    pub font: u32,
    pub archive: u32,
}

/// Image lightbox backdrop swatches loaded from theme JSON.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LightboxColors {
    pub canvas_dark: u32,
    pub canvas_light: u32,
    pub canvas_checker: u32,
}

#[derive(Debug, Clone, Copy)]
pub struct ThemePalette {
    pub id: ThemeId,
    pub window_bg: u32,
    pub topbar_bg: u32,
    pub capsule_bg: u32,
    pub sidebar_bg: u32,
    pub sidebar_dock_bg: u32,
    pub card_bg: u32,
    pub row_active_bg: u32,
    pub row_hover_bg: u32,
    pub drawer_bg: u32,
    pub modal_bg: u32,
    pub border_subtle: u32,
    pub border_active: u32,
    pub text_primary: u32,
    pub text_secondary: u32,
    pub text_muted: u32,
    pub scrim: u32,
    pub accent: u32,
    pub accent_hover: u32,
    pub on_accent: u32,
    pub on_solid_dark: u32,
    pub on_solid_light: u32,
    pub switch_knob: u32,
    pub running: u32,
    pub ready: u32,
    pub warning: u32,
    pub danger: u32,
    pub purple: u32,
    pub cyan: u32,
    pub info: u32,
    pub telemetry: TelemetryColors,
    pub dashboard: DashboardColors,
    pub icons: ThemeIconSet,
    pub file_icons: FileIconColors,
    pub lightbox: LightboxColors,
    pub term_bg: u32,
    pub term_fg: u32,
    pub term_cursor: u32,
    pub ansi: [u32; 16],
    pub improve_terminal_contrast: bool,
    pub force_terminal_theme_palette: bool,
}

const THEME_COUNT: usize = 9;
const OVERRIDE_POLL_INTERVAL: Duration = Duration::from_secs(2);

fn theme_index(theme: ThemeId) -> usize {
    match theme {
        ThemeId::TokyoNight => 0,
        ThemeId::CatppuccinMocha => 1,
        ThemeId::Dracula => 2,
        ThemeId::Nord => 3,
        ThemeId::GruvboxDark => 4,
        ThemeId::RosePine => 5,
        ThemeId::KanagawaWave => 6,
        ThemeId::PaperLight => 7,
        ThemeId::TokyoDay => 8,
    }
}

fn theme_at_index(idx: usize) -> ThemeId {
    match idx {
        0 => ThemeId::TokyoNight,
        1 => ThemeId::CatppuccinMocha,
        2 => ThemeId::Dracula,
        3 => ThemeId::Nord,
        4 => ThemeId::GruvboxDark,
        5 => ThemeId::RosePine,
        6 => ThemeId::KanagawaWave,
        7 => ThemeId::PaperLight,
        _ => ThemeId::TokyoDay,
    }
}

/// Embedded default JSON source for each built-in theme (`assets/themes/<id>.json`).
pub fn embedded_theme_json(theme: ThemeId) -> &'static str {
    match theme {
        ThemeId::TokyoNight => include_str!("../../../assets/themes/tokyo-night.json"),
        ThemeId::CatppuccinMocha => include_str!("../../../assets/themes/mocha.json"),
        ThemeId::Dracula => include_str!("../../../assets/themes/dracula.json"),
        ThemeId::Nord => include_str!("../../../assets/themes/nord.json"),
        ThemeId::GruvboxDark => include_str!("../../../assets/themes/gruvbox-dark.json"),
        ThemeId::RosePine => include_str!("../../../assets/themes/rose-pine.json"),
        ThemeId::KanagawaWave => include_str!("../../../assets/themes/kanagawa-wave.json"),
        ThemeId::PaperLight => include_str!("../../../assets/themes/paper-light.json"),
        ThemeId::TokyoDay => include_str!("../../../assets/themes/tokyo-day.json"),
    }
}

/// Directory where users can drop `<theme-id>.json` partial or full overrides without recompiling.
pub fn user_themes_dir() -> PathBuf {
    snaildock_platform::app_data_dir().join("themes")
}

fn candidate_override_paths(dir: &Path, theme: ThemeId) -> Vec<PathBuf> {
    let mut paths = vec![dir.join(format!("{}.json", theme.id()))];
    if theme == ThemeId::CatppuccinMocha {
        paths.push(dir.join("catppuccin-mocha.json"));
    }
    paths
}

fn find_override_file(dir: &Path, theme: ThemeId) -> Option<(PathBuf, Option<SystemTime>)> {
    for p in candidate_override_paths(dir, theme) {
        if let Ok(md) = std::fs::metadata(&p) {
            if md.is_file() {
                return Some((p, md.modified().ok()));
            }
        }
    }
    None
}

#[derive(Deserialize)]
struct RawAlphaColor {
    color: String,
    alpha: f32,
}

#[derive(Deserialize)]
struct RawUiColors {
    window_bg: String,
    topbar_bg: String,
    capsule_bg: String,
    sidebar_bg: String,
    sidebar_dock_bg: String,
    card_bg: String,
    row_active_bg: String,
    row_hover_bg: String,
    drawer_bg: String,
    modal_bg: String,
    border_subtle: String,
    border_active: String,
    text_primary: String,
    text_secondary: String,
    text_muted: String,
    scrim: String,
}

#[derive(Deserialize)]
struct RawSemanticColors {
    accent: String,
    accent_hover: String,
    on_accent: String,
    on_solid_dark: String,
    on_solid_light: String,
    switch_knob: String,
    running: String,
    ready: String,
    warning: String,
    danger: String,
    purple: String,
    cyan: String,
    info: String,
}

#[derive(Deserialize)]
struct RawTelemetryColors {
    model: String,
    effort_fg: String,
    effort_bg: String,
    popover_effort: String,
    cost: String,
    tokens: String,
    speed: String,
    speed_kpi: String,
    cache: String,
    prompts: String,
    window: String,
    context_bar: String,
    context_pct: String,
    quota_ok: String,
    progress_track: String,
    progress_marker: String,
    ring_track: String,
    capsule_border: String,
    popover_border: String,
    net_down: String,
    net_up: String,
    mem_value: String,
    project_badge: String,
}

#[derive(Deserialize)]
struct RawDashboardColors {
    teal: String,
    coral: String,
    mint: String,
    sessions: String,
    heatmap_empty: String,
    heatmap_highlight: String,
    comp_input: String,
    comp_cache_read: String,
    series: [String; 6],
}

#[derive(Deserialize)]
struct RawIconColors {
    agent_claude: String,
    agent_codex: String,
    agent_codebuddy: String,
    agent_grok: String,
    agent_agy: String,
    agent_shell: String,
    shell_chevron: String,
    shell_cursor: String,
    action_btn_bg: RawAlphaColor,
    action_btn_border: RawAlphaColor,
    action_btn_fg: String,
    action_btn_hover_bg: RawAlphaColor,
    action_btn_active_bg: RawAlphaColor,
    action_btn_active_border: RawAlphaColor,
    action_btn_active_fg: String,
    pin_idle_bg: RawAlphaColor,
    pin_idle_border: RawAlphaColor,
    pin_idle_fg: String,
    pin_active_bg: RawAlphaColor,
    pin_active_border: RawAlphaColor,
    pin_active_fg: String,
    git_branch_fg: String,
    git_branch_bg: RawAlphaColor,
    new_project_fg: String,
    dock_icon_fg: String,
    project_accents: [String; 6],
}

#[derive(Deserialize)]
struct RawFileIconColors {
    folder: String,
    root_folder: String,
    markdown: String,
    json: String,
    config: String,
    database: String,
    style: String,
    table: String,
    code_warm: String,
    media_danger: String,
    font: String,
    archive: String,
}

#[derive(Deserialize)]
struct RawLightboxColors {
    canvas_dark: String,
    canvas_light: String,
    canvas_checker: String,
}

#[derive(Deserialize)]
struct RawTerminalColors {
    bg: String,
    fg: String,
    cursor: String,
    ansi: [String; 16],
}

#[derive(Deserialize)]
struct RawThemeConfig {
    ui: RawUiColors,
    semantic: RawSemanticColors,
    telemetry: RawTelemetryColors,
    dashboard: RawDashboardColors,
    icons: RawIconColors,
    file_icons: RawFileIconColors,
    lightbox: RawLightboxColors,
    terminal: RawTerminalColors,
}

pub fn parse_hex_color(raw: &str) -> Result<u32> {
    let s = raw.trim().strip_prefix('#').unwrap_or(raw.trim());
    if s.len() != 6 {
        return Err(anyhow!("expected 6-digit hex color, got `{raw}`"));
    }
    u32::from_str_radix(s, 16).with_context(|| format!("invalid hex color `{raw}`"))
}

fn parse_alpha(raw: &RawAlphaColor) -> Result<(u32, f32)> {
    Ok((parse_hex_color(&raw.color)?, raw.alpha.clamp(0.0, 1.0)))
}

fn parse_hex_arr<const N: usize>(raw: &[String; N]) -> Result<[u32; N]> {
    let mut out = [0u32; N];
    for (slot, s) in out.iter_mut().zip(raw.iter()) {
        *slot = parse_hex_color(s)?;
    }
    Ok(out)
}

fn merge_json_value(base: &mut serde_json::Value, overlay: serde_json::Value) {
    match (base, overlay) {
        (serde_json::Value::Object(b), serde_json::Value::Object(o)) => {
            for (k, v) in o {
                if let Some(existing) = b.get_mut(&k) {
                    merge_json_value(existing, v);
                } else {
                    b.insert(k, v);
                }
            }
        }
        (b, o) => *b = o,
    }
}

fn build_palette_from_raw(id: ThemeId, raw: RawThemeConfig) -> Result<ThemePalette> {
    let px = parse_hex_color;
    let pa = parse_alpha;
    Ok(ThemePalette {
        id,
        window_bg: px(&raw.ui.window_bg)?,
        topbar_bg: px(&raw.ui.topbar_bg)?,
        capsule_bg: px(&raw.ui.capsule_bg)?,
        sidebar_bg: px(&raw.ui.sidebar_bg)?,
        sidebar_dock_bg: px(&raw.ui.sidebar_dock_bg)?,
        card_bg: px(&raw.ui.card_bg)?,
        row_active_bg: px(&raw.ui.row_active_bg)?,
        row_hover_bg: px(&raw.ui.row_hover_bg)?,
        drawer_bg: px(&raw.ui.drawer_bg)?,
        modal_bg: px(&raw.ui.modal_bg)?,
        border_subtle: px(&raw.ui.border_subtle)?,
        border_active: px(&raw.ui.border_active)?,
        text_primary: px(&raw.ui.text_primary)?,
        text_secondary: px(&raw.ui.text_secondary)?,
        text_muted: px(&raw.ui.text_muted)?,
        scrim: px(&raw.ui.scrim)?,
        accent: px(&raw.semantic.accent)?,
        accent_hover: px(&raw.semantic.accent_hover)?,
        on_accent: px(&raw.semantic.on_accent)?,
        on_solid_dark: px(&raw.semantic.on_solid_dark)?,
        on_solid_light: px(&raw.semantic.on_solid_light)?,
        switch_knob: px(&raw.semantic.switch_knob)?,
        running: px(&raw.semantic.running)?,
        ready: px(&raw.semantic.ready)?,
        warning: px(&raw.semantic.warning)?,
        danger: px(&raw.semantic.danger)?,
        purple: px(&raw.semantic.purple)?,
        cyan: px(&raw.semantic.cyan)?,
        info: px(&raw.semantic.info)?,
        telemetry: TelemetryColors {
            model: px(&raw.telemetry.model)?,
            effort_fg: px(&raw.telemetry.effort_fg)?,
            effort_bg: px(&raw.telemetry.effort_bg)?,
            popover_effort: px(&raw.telemetry.popover_effort)?,
            cost: px(&raw.telemetry.cost)?,
            tokens: px(&raw.telemetry.tokens)?,
            speed: px(&raw.telemetry.speed)?,
            speed_kpi: px(&raw.telemetry.speed_kpi)?,
            cache: px(&raw.telemetry.cache)?,
            prompts: px(&raw.telemetry.prompts)?,
            window: px(&raw.telemetry.window)?,
            context_bar: px(&raw.telemetry.context_bar)?,
            context_pct: px(&raw.telemetry.context_pct)?,
            quota_ok: px(&raw.telemetry.quota_ok)?,
            progress_track: px(&raw.telemetry.progress_track)?,
            progress_marker: px(&raw.telemetry.progress_marker)?,
            ring_track: px(&raw.telemetry.ring_track)?,
            capsule_border: px(&raw.telemetry.capsule_border)?,
            popover_border: px(&raw.telemetry.popover_border)?,
            net_down: px(&raw.telemetry.net_down)?,
            net_up: px(&raw.telemetry.net_up)?,
            mem_value: px(&raw.telemetry.mem_value)?,
            project_badge: px(&raw.telemetry.project_badge)?,
        },
        dashboard: DashboardColors {
            teal: px(&raw.dashboard.teal)?,
            coral: px(&raw.dashboard.coral)?,
            mint: px(&raw.dashboard.mint)?,
            sessions: px(&raw.dashboard.sessions)?,
            heatmap_empty: px(&raw.dashboard.heatmap_empty)?,
            heatmap_highlight: px(&raw.dashboard.heatmap_highlight)?,
            comp_input: px(&raw.dashboard.comp_input)?,
            comp_cache_read: px(&raw.dashboard.comp_cache_read)?,
            series: parse_hex_arr(&raw.dashboard.series)?,
        },
        icons: ThemeIconSet {
            agent_claude: px(&raw.icons.agent_claude)?,
            agent_codex: px(&raw.icons.agent_codex)?,
            agent_codebuddy: px(&raw.icons.agent_codebuddy)?,
            agent_grok: px(&raw.icons.agent_grok)?,
            agent_agy: px(&raw.icons.agent_agy)?,
            agent_shell: px(&raw.icons.agent_shell)?,
            shell_chevron: px(&raw.icons.shell_chevron)?,
            shell_cursor: px(&raw.icons.shell_cursor)?,
            action_btn_bg: pa(&raw.icons.action_btn_bg)?,
            action_btn_border: pa(&raw.icons.action_btn_border)?,
            action_btn_fg: px(&raw.icons.action_btn_fg)?,
            action_btn_hover_bg: pa(&raw.icons.action_btn_hover_bg)?,
            action_btn_active_bg: pa(&raw.icons.action_btn_active_bg)?,
            action_btn_active_border: pa(&raw.icons.action_btn_active_border)?,
            action_btn_active_fg: px(&raw.icons.action_btn_active_fg)?,
            pin_idle_bg: pa(&raw.icons.pin_idle_bg)?,
            pin_idle_border: pa(&raw.icons.pin_idle_border)?,
            pin_idle_fg: px(&raw.icons.pin_idle_fg)?,
            pin_active_bg: pa(&raw.icons.pin_active_bg)?,
            pin_active_border: pa(&raw.icons.pin_active_border)?,
            pin_active_fg: px(&raw.icons.pin_active_fg)?,
            git_branch_fg: px(&raw.icons.git_branch_fg)?,
            git_branch_bg: pa(&raw.icons.git_branch_bg)?,
            new_project_fg: px(&raw.icons.new_project_fg)?,
            dock_icon_fg: px(&raw.icons.dock_icon_fg)?,
            project_accents: parse_hex_arr(&raw.icons.project_accents)?,
        },
        file_icons: FileIconColors {
            folder: px(&raw.file_icons.folder)?,
            root_folder: px(&raw.file_icons.root_folder)?,
            markdown: px(&raw.file_icons.markdown)?,
            json: px(&raw.file_icons.json)?,
            config: px(&raw.file_icons.config)?,
            database: px(&raw.file_icons.database)?,
            style: px(&raw.file_icons.style)?,
            table: px(&raw.file_icons.table)?,
            code_warm: px(&raw.file_icons.code_warm)?,
            media_danger: px(&raw.file_icons.media_danger)?,
            font: px(&raw.file_icons.font)?,
            archive: px(&raw.file_icons.archive)?,
        },
        lightbox: LightboxColors {
            canvas_dark: px(&raw.lightbox.canvas_dark)?,
            canvas_light: px(&raw.lightbox.canvas_light)?,
            canvas_checker: px(&raw.lightbox.canvas_checker)?,
        },
        term_bg: px(&raw.terminal.bg)?,
        term_fg: px(&raw.terminal.fg)?,
        term_cursor: px(&raw.terminal.cursor)?,
        ansi: parse_hex_arr(&raw.terminal.ansi)?,
        improve_terminal_contrast: true,
        force_terminal_theme_palette: false,
    })
}

struct ThemeCache {
    embedded: [ThemePalette; THEME_COUNT],
    resolved: [ThemePalette; THEME_COUNT],
    mtimes: [Option<SystemTime>; THEME_COUNT],
    last_check: Instant,
}

static THEME_CACHE: OnceLock<RwLock<ThemeCache>> = OnceLock::new();

fn init_theme_cache() -> RwLock<ThemeCache> {
    let embedded: [ThemePalette; THEME_COUNT] = std::array::from_fn(|idx| {
        let id = theme_at_index(idx);
        ThemePalette::from_json_with_override(id, embedded_theme_json(id), None)
            .unwrap_or_else(|err| panic!("invalid embedded theme config for {id:?}: {err:#}"))
    });
    #[allow(unused_mut)]
    let mut cache = ThemeCache {
        embedded,
        resolved: embedded,
        mtimes: [None; THEME_COUNT],
        last_check: Instant::now()
            .checked_sub(OVERRIDE_POLL_INTERVAL)
            .unwrap_or_else(Instant::now),
    };
    #[cfg(not(test))]
    refresh_cache_from_dir(&mut cache, &user_themes_dir(), true);
    RwLock::new(cache)
}

fn refresh_cache_from_dir(cache: &mut ThemeCache, dir: &Path, force: bool) {
    cache.last_check = Instant::now();
    if !dir.is_dir() {
        for idx in 0..THEME_COUNT {
            if cache.mtimes[idx].is_some() {
                cache.mtimes[idx] = None;
                cache.resolved[idx] = cache.embedded[idx];
            }
        }
        return;
    }
    for idx in 0..THEME_COUNT {
        let id = theme_at_index(idx);
        let found = find_override_file(dir, id);
        let next_mtime = found.as_ref().and_then(|(_, mt)| *mt);
        if !force && next_mtime == cache.mtimes[idx] && found.is_some() == cache.mtimes[idx].is_some()
        {
            continue;
        }
        cache.mtimes[idx] = next_mtime;
        cache.resolved[idx] = match found {
            Some((path, _)) => match std::fs::read_to_string(&path) {
                Ok(text) => ThemePalette::from_json_with_override(
                    id,
                    embedded_theme_json(id),
                    Some(&text),
                )
                .unwrap_or_else(|err| {
                    eprintln!(
                        "[snaildock-ui] invalid theme override {}: {err:#}; using built-in default",
                        path.display()
                    );
                    cache.embedded[idx]
                }),
                Err(_) => cache.embedded[idx],
            },
            None => cache.embedded[idx],
        };
    }
}

/// Force-reload all user theme overrides from `<app_data_dir>/themes/`.
pub fn reload_user_themes() {
    let lock = THEME_CACHE.get_or_init(init_theme_cache);
    let mut cache = lock.write();
    refresh_cache_from_dir(&mut cache, &user_themes_dir(), true);
}

impl ThemePalette {
    /// Parse a theme from its base JSON string and an optional partial JSON override string.
    pub fn from_json_with_override(
        id: ThemeId,
        base_json: &str,
        override_json: Option<&str>,
    ) -> Result<Self> {
        let mut doc: serde_json::Value = serde_json::from_str(base_json)
            .with_context(|| format!("failed to parse base theme JSON for {id:?}"))?;
        if let Some(ov_str) = override_json {
            let ov: serde_json::Value = serde_json::from_str(ov_str)
                .with_context(|| format!("failed to parse theme override JSON for {id:?}"))?;
            merge_json_value(&mut doc, ov);
        }
        let raw: RawThemeConfig = serde_json::from_value(doc)
            .with_context(|| format!("failed to deserialize merged theme config for {id:?}"))?;
        build_palette_from_raw(id, raw)
    }

    /// Load the pure embedded built-in theme without consulting user overrides on disk.
    pub fn for_theme_embedded(theme: ThemeId) -> Self {
        let lock = THEME_CACHE.get_or_init(init_theme_cache);
        lock.read().embedded[theme_index(theme)]
    }

    /// Load a theme applying any valid `<theme-id>.json` override found in `dir` (falls back cleanly).
    pub fn load_with_overrides_dir(theme: ThemeId, dir: &Path) -> Self {
        let fallback = Self::for_theme_embedded(theme);
        let Some((path, _)) = find_override_file(dir, theme) else {
            return fallback;
        };
        let Ok(text) = std::fs::read_to_string(&path) else {
            return fallback;
        };
        Self::from_json_with_override(theme, embedded_theme_json(theme), Some(&text))
            .unwrap_or(fallback)
    }

    /// Resolve the active `ThemePalette` for `theme` (embedded JSON + live `<data_dir>/themes/` override).
    pub fn for_theme(theme: ThemeId) -> Self {
        let idx = theme_index(theme);
        let lock = THEME_CACHE.get_or_init(init_theme_cache);
        #[cfg(test)]
        {
            lock.read().embedded[idx]
        }
        #[cfg(not(test))]
        {
            {
                let guard = lock.read();
                if guard.last_check.elapsed() < OVERRIDE_POLL_INTERVAL {
                    return guard.resolved[idx];
                }
            }
            let mut guard = lock.write();
            if guard.last_check.elapsed() >= OVERRIDE_POLL_INTERVAL {
                refresh_cache_from_dir(&mut guard, &user_themes_dir(), false);
            }
            guard.resolved[idx]
        }
    }

    pub fn with_terminal_readability(
        mut self,
        improve_contrast: bool,
        force_theme_palette: bool,
    ) -> Self {
        self.improve_terminal_contrast = improve_contrast;
        self.force_terminal_theme_palette = force_theme_palette;
        self
    }

    pub fn is_light(&self) -> bool {
        self.id.is_light()
    }

    /// Pick the highest-contrast theme ink (`on_accent` / `on_solid_dark` / `on_solid_light`)
    /// for foreground text/icons rendered over a solid fill like `accent`, `ready`, `warning`, or `danger`.
    pub fn on_solid(&self, bg_hex: u32) -> u32 {
        if wcag_contrast_ratio(self.on_accent, bg_hex) >= 4.5 {
            return self.on_accent;
        }
        let r_dark = wcag_contrast_ratio(self.on_solid_dark, bg_hex);
        let r_light = wcag_contrast_ratio(self.on_solid_light, bg_hex);
        if r_dark >= r_light {
            self.on_solid_dark
        } else {
            self.on_solid_light
        }
    }

    pub fn resolve_term_color_u32(&self, color: TermColor, is_fg: bool) -> u32 {
        match color {
            TermColor::DefaultFg => self.term_fg,
            TermColor::DefaultBg => self.term_bg,
            TermColor::Ansi(idx) => self.ansi[(idx as usize).min(15)],
            TermColor::Rgb(r, g, b) if is_fg && self.force_terminal_theme_palette => {
                remap_rgb_to_theme_ansi(r, g, b, &self.ansi)
            }
            TermColor::Rgb(r, g, b) => ((r as u32) << 16) | ((g as u32) << 8) | (b as u32),
        }
    }

    pub fn resolve_term_color(&self, color: TermColor, is_fg: bool) -> Rgba {
        rgb(self.resolve_term_color_u32(color, is_fg))
    }

    pub fn resolve_readable_fg(&self, fg: TermColor, bg_hex: u32) -> Rgba {
        let mut hex = self.resolve_term_color_u32(fg, true);
        if self.improve_terminal_contrast && fg != TermColor::DefaultFg {
            hex = ensure_readable_fg(hex, bg_hex, 4.2);
        }
        rgb(hex)
    }
}

fn rgb_channels(hex: u32) -> (u8, u8, u8) {
    (
        ((hex >> 16) & 0xFF) as u8,
        ((hex >> 8) & 0xFF) as u8,
        (hex & 0xFF) as u8,
    )
}

pub fn srgb_relative_luminance(hex: u32) -> f32 {
    let lin = |ch: u8| {
        let c = ch as f32 / 255.0;
        if c <= 0.03928 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    let (r, g, b) = rgb_channels(hex);
    0.2126 * lin(r) + 0.7152 * lin(g) + 0.0722 * lin(b)
}

pub fn wcag_contrast_ratio(fg: u32, bg: u32) -> f32 {
    let (l1, l2) = (srgb_relative_luminance(fg), srgb_relative_luminance(bg));
    (l1.max(l2) + 0.05) / (l1.min(l2) + 0.05)
}

pub fn ensure_readable_fg(fg_hex: u32, bg_hex: u32, min_ratio: f32) -> u32 {
    if wcag_contrast_ratio(fg_hex, bg_hex) >= min_ratio {
        return fg_hex;
    }
    let tgt = if srgb_relative_luminance(bg_hex) > 0.5 {
        (16.0, 20.0, 30.0)
    } else {
        (244.0, 247.0, 255.0)
    };
    let (r, g, b) = rgb_channels(fg_hex);
    let (fr, fg, fb) = (r as f32, g as f32, b as f32);
    for step in 1..=16 {
        let t = step as f32 / 16.0;
        let ch = |a: f32, z: f32| (a + (z - a) * t).round().clamp(0.0, 255.0) as u32;
        let cand = (ch(fr, tgt.0) << 16) | (ch(fg, tgt.1) << 8) | ch(fb, tgt.2);
        if wcag_contrast_ratio(cand, bg_hex) >= min_ratio {
            return cand;
        }
    }
    ((tgt.0 as u32) << 16) | ((tgt.1 as u32) << 8) | (tgt.2 as u32)
}

pub fn remap_rgb_to_theme_ansi(r: u8, g: u8, b: u8, ansi: &[u32; 16]) -> u32 {
    ansi.iter()
        .copied()
        .min_by_key(|&cand| {
            let (cr, cg, cb) = rgb_channels(cand);
            let (dr, dg, db) = (
                r as i64 - cr as i64,
                g as i64 - cg as i64,
                b as i64 - cb as i64,
            );
            2 * dr * dr + 4 * dg * dg + 3 * db * db
        })
        .unwrap_or(ansi[7])
}

pub fn hex_with_alpha(hex_rgb: u32, alpha: f32) -> Hsla {
    rgba((hex_rgb << 8) | (alpha.clamp(0.0, 1.0) * 255.0).round() as u32).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_wcag_contrast_and_truecolor_palette_remapping() {
        let light = ThemePalette::for_theme(ThemeId::PaperLight);
        let dark = ThemePalette::for_theme(ThemeId::TokyoNight);
        assert!(
            wcag_contrast_ratio(
                ensure_readable_fg(0xF0F2F5, light.term_bg, 4.2),
                light.term_bg
            ) >= 4.2
        );
        assert!(
            wcag_contrast_ratio(
                ensure_readable_fg(0x181A24, dark.term_bg, 4.2),
                dark.term_bg
            ) >= 4.2
        );
        assert_eq!(ensure_readable_fg(0xFF6464, dark.term_bg, 4.2), 0xFF6464);
        let pal = light.with_terminal_readability(true, true);
        assert!(pal
            .ansi
            .contains(&pal.resolve_term_color_u32(TermColor::Rgb(20, 120, 240), true)));
    }

    #[test]
    fn all_builtin_theme_configs_parse_and_meet_contrast_standards() {
        for tid in ThemeId::ALL {
            let raw_str = embedded_theme_json(tid);
            let doc: serde_json::Value =
                serde_json::from_str(raw_str).expect("embedded theme JSON must be valid");
            assert_eq!(
                doc.get("id").and_then(|v| v.as_str()),
                Some(tid.id()),
                "theme JSON id mismatch for {tid:?}"
            );
            let expected_mode = if tid.is_light() { "light" } else { "dark" };
            assert_eq!(
                doc.get("appearance").and_then(|v| v.as_str()),
                Some(expected_mode),
                "theme JSON appearance mismatch for {tid:?}"
            );

            let pal = ThemePalette::for_theme_embedded(tid);
            for (surface_name, bg) in [
                ("window_bg", pal.window_bg),
                ("card_bg", pal.card_bg),
                ("modal_bg", pal.modal_bg),
                ("capsule_bg", pal.capsule_bg),
                ("sidebar_bg", pal.sidebar_bg),
            ] {
                assert!(
                    wcag_contrast_ratio(pal.text_primary, bg) >= 7.0,
                    "{tid:?} text_primary contrast too low on {surface_name}: {:.2}",
                    wcag_contrast_ratio(pal.text_primary, bg)
                );
            }
            for (fill_name, fill) in [
                ("accent", pal.accent),
                ("ready", pal.ready),
                ("warning", pal.warning),
                ("danger", pal.danger),
            ] {
                let ink = pal.on_solid(fill);
                assert!(
                    wcag_contrast_ratio(ink, fill) >= 4.5,
                    "{tid:?} on_solid({fill_name}) contrast too low: {:.2}",
                    wcag_contrast_ratio(ink, fill)
                );
            }
            assert!(
                wcag_contrast_ratio(pal.telemetry.progress_marker, pal.telemetry.progress_track)
                    >= 4.5,
                "{tid:?} progress_marker vs progress_track contrast too low: {:.2}",
                wcag_contrast_ratio(pal.telemetry.progress_marker, pal.telemetry.progress_track)
            );

            if tid.is_light() || matches!(tid, ThemeId::TokyoNight | ThemeId::CatppuccinMocha) {
                for (tok_name, fg) in [
                    ("telemetry.model", pal.telemetry.model),
                    ("telemetry.effort_fg", pal.telemetry.effort_fg),
                    ("telemetry.cost", pal.telemetry.cost),
                    ("telemetry.tokens", pal.telemetry.tokens),
                    ("telemetry.speed", pal.telemetry.speed),
                    ("telemetry.quota_ok", pal.telemetry.quota_ok),
                    ("running", pal.running),
                    ("ready", pal.ready),
                ] {
                    assert!(
                        wcag_contrast_ratio(fg, pal.capsule_bg) >= 4.5,
                        "{tid:?} {tok_name} contrast too low on capsule_bg: {:.2}",
                        wcag_contrast_ratio(fg, pal.capsule_bg)
                    );
                }
                for (tok_name, fg) in [
                    ("telemetry.cost", pal.telemetry.cost),
                    ("telemetry.tokens", pal.telemetry.tokens),
                    ("telemetry.speed_kpi", pal.telemetry.speed_kpi),
                    ("telemetry.cache", pal.telemetry.cache),
                    ("telemetry.prompts", pal.telemetry.prompts),
                    ("telemetry.window", pal.telemetry.window),
                    ("telemetry.context_pct", pal.telemetry.context_pct),
                    ("telemetry.popover_effort", pal.telemetry.popover_effort),
                ] {
                    assert!(
                        wcag_contrast_ratio(fg, pal.modal_bg) >= 4.5,
                        "{tid:?} {tok_name} contrast too low on modal_bg: {:.2}",
                        wcag_contrast_ratio(fg, pal.modal_bg)
                    );
                }
            }
        }
    }

    #[test]
    fn user_theme_json_partial_override_merges_and_falls_back_safely() {
        let base_light = ThemePalette::for_theme_embedded(ThemeId::PaperLight);
        let dir = std::env::temp_dir().join(format!(
            "snaildock-theme-override-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Partial override: tweak only two nested fields; everything else inherits from base JSON.
        std::fs::write(
            dir.join("paper-light.json"),
            r##"{
                "telemetry": { "cost": "#881337" },
                "icons": { "pin_active_bg": { "alpha": 0.25 } }
            }"##,
        )
        .unwrap();
        let overridden = ThemePalette::load_with_overrides_dir(ThemeId::PaperLight, &dir);
        assert_eq!(overridden.telemetry.cost, 0x881337);
        assert!((overridden.icons.pin_active_bg.1 - 0.25).abs() < 1e-6);
        assert_eq!(
            overridden.icons.pin_active_bg.0,
            base_light.icons.pin_active_bg.0
        );
        assert_eq!(overridden.window_bg, base_light.window_bg);
        assert_eq!(overridden.telemetry.model, base_light.telemetry.model);

        // Alias file support for Catppuccin Mocha (`catppuccin-mocha.json`).
        std::fs::write(
            dir.join("catppuccin-mocha.json"),
            r##"{ "ui": { "window_bg": "#12131A" } }"##,
        )
        .unwrap();
        let mocha_ov = ThemePalette::load_with_overrides_dir(ThemeId::CatppuccinMocha, &dir);
        assert_eq!(mocha_ov.window_bg, 0x12131A);

        // Corrupt user JSON must cleanly fall back to embedded defaults without panicking.
        std::fs::write(dir.join("tokyo-night.json"), "{ invalid json").unwrap();
        let tn_fallback = ThemePalette::load_with_overrides_dir(ThemeId::TokyoNight, &dir);
        assert_eq!(
            tn_fallback.window_bg,
            ThemePalette::for_theme_embedded(ThemeId::TokyoNight).window_bg
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn no_hardcoded_hex_colors_or_static_brand_hex_in_ui_production_source() {
        fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    collect_rs_files(&path, out);
                } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                    out.push(path);
                }
            }
        }
        fn has_hex_color_literal(line: &str) -> bool {
            let bytes = line.as_bytes();
            let mut i = 0;
            while i + 8 <= bytes.len() {
                if bytes[i] == b'0' && (bytes[i + 1] == b'x' || bytes[i + 1] == b'X') {
                    let prev_ok = i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
                    let six_hex = bytes[i + 2..i + 8].iter().all(|b| b.is_ascii_hexdigit());
                    let next_ok =
                        i + 8 == bytes.len() || !(bytes[i + 8].is_ascii_hexdigit() || bytes[i + 8] == b'_');
                    if prev_ok && six_hex && next_ok {
                        return true;
                    }
                }
                i += 1;
            }
            false
        }

        let src_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        collect_rs_files(&src_dir, &mut files);
        let mut violations = Vec::new();

        for file in files {
            let text = std::fs::read_to_string(&file).unwrap();
            let prod = text.split("#[cfg(test)]").next().unwrap_or(&text);
            let rel = file.strip_prefix(&src_dir).unwrap().display().to_string();
            for (idx, raw_line) in prod.lines().enumerate() {
                let code = raw_line.split("//").next().unwrap_or("");
                if has_hex_color_literal(code) {
                    violations.push(format!("{rel}:{}: hardcoded hex color `{}`", idx + 1, code.trim()));
                }
                if code.contains(".brand_hex()") {
                    violations.push(format!(
                        "{rel}:{}: static `.brand_hex()` call bypasses theme JSON `{}`",
                        idx + 1,
                        code.trim()
                    ));
                }
            }
        }

        assert!(
            violations.is_empty(),
            "Found hardcoded UI colors in production source (move to assets/themes/*.json):\n{}",
            violations.join("\n")
        );
    }
}
