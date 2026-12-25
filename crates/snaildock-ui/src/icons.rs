use std::path::Path;

use gpui::{
    div, img, px, rgb, svg, AnyElement, ImageSource, IntoElement, ParentElement, Resource, Styled,
};
use snaildock_domain::AgentKind;

pub use crate::theme::ThemeIconSet;
use crate::theme::ThemePalette;

/// Resolve theme-appropriate brand color for an [`AgentKind`] from the active theme JSON config.
pub fn agent_brand_hex(kind: AgentKind, palette: &ThemePalette) -> u32 {
    palette.icons.agent_brand_hex(kind)
}

/// Render the cartoon snail `SnailDock` application icon (`icons/snaildock-icon.png`).
pub fn render_app_icon(size_px: f32) -> AnyElement {
    img(ImageSource::Resource(Resource::Embedded(
        "icons/snaildock-icon.png".into(),
    )))
    .w(px(size_px))
    .h(px(size_px))
    .flex_shrink_0()
    .into_any_element()
}

/// Render authentic Agent brand marks using the active theme's [`ThemeIconSet`]:
/// - `AgentKind::Shell`: 2-layer stacked prompt mark (`shell-chevron.svg` + `shell-cursor.svg` `>_`)
/// - `Antigravity` / `Claude` / `Codex` / `CodeBuddy` / `Grok`: theme-contrast-tuned vector marks
pub fn render_agent_mark(kind: AgentKind, size_px: f32, palette: &ThemePalette) -> AnyElement {
    let icons = palette.icons;
    match kind {
        AgentKind::Shell => div()
            .relative()
            .w(px(size_px))
            .h(px(size_px))
            .flex_shrink_0()
            .child(
                svg()
                    .path("icons/shell-chevron.svg")
                    .absolute()
                    .inset_0()
                    .size(px(size_px))
                    .text_color(rgb(icons.shell_chevron)),
            )
            .child(
                svg()
                    .path("icons/shell-cursor.svg")
                    .absolute()
                    .inset_0()
                    .size(px(size_px))
                    .text_color(rgb(icons.shell_cursor)),
            )
            .into_any_element(),

        _ => svg()
            .path(kind.icon_path())
            .size(px(size_px))
            .flex_shrink_0()
            .text_color(rgb(icons.agent_brand_hex(kind)))
            .into_any_element(),
    }
}

fn project_hash_index(project_name: &str) -> usize {
    let mut hash: u32 = 2166136261;
    for b in project_name.bytes() {
        hash ^= b as u32;
        hash = hash.wrapping_mul(16777619);
    }
    (hash as usize) % 6
}

/// Deterministic per-project accent color tuned for the active Dark or Light theme JSON config.
pub fn project_accent_color_for_theme(project_name: &str, palette: &ThemePalette) -> u32 {
    palette.icons.project_accents[project_hash_index(project_name)]
}

/// Map all 14 `icons/ui/file-*.svg` assets and theme-configured semantic colors for Project Deck items.
pub fn file_icon_and_color(
    path: &Path,
    is_dir: bool,
    expanded: bool,
    palette: &ThemePalette,
) -> (&'static str, u32) {
    let fi = palette.file_icons;
    if is_dir {
        let icon = if expanded {
            "icons/ui/folder-open.svg"
        } else {
            "icons/ui/folder.svg"
        };
        return (icon, fi.folder);
    }
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if matches!(
        file_name.as_str(),
        "cargo.lock" | "package-lock.json" | "pnpm-lock.yaml" | "yarn.lock" | "uv.lock"
    ) {
        return ("icons/ui/file-lock.svg", fi.json);
    }
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "md" | "markdown" | "mdx" => ("icons/ui/file-markdown.svg", fi.markdown),
        "json" | "jsonl" => ("icons/ui/file-json.svg", fi.json),
        "toml" | "yaml" | "yml" | "ini" | "conf" | "env" | "plist" => {
            ("icons/ui/file-config.svg", fi.config)
        }
        "lock" => ("icons/ui/file-lock.svg", fi.json),
        "db" | "sqlite" | "sqlite3" | "sql" => ("icons/ui/file-database.svg", fi.database),
        "css" | "scss" | "sass" | "less" => ("icons/ui/file-style.svg", fi.style),
        "csv" | "tsv" | "xlsx" | "xls" => ("icons/ui/file-table.svg", fi.table),
        "svg" | "ai" | "eps" => ("icons/ui/file-vector.svg", fi.code_warm),
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "icns" | "ico" => {
            ("icons/ui/photo.svg", fi.database)
        }
        "mp4" | "mov" | "webm" | "m4v" | "mkv" => ("icons/ui/file-video.svg", fi.media_danger),
        "mp3" | "wav" | "m4a" | "ogg" | "flac" | "aac" => ("icons/ui/file-audio.svg", fi.code_warm),
        "pdf" => ("icons/ui/file-pdf.svg", fi.media_danger),
        "ttf" | "otf" | "woff" | "woff2" => ("icons/ui/file-font.svg", fi.font),
        "pptx" | "ppt" | "key" => ("icons/ui/file-slides.svg", fi.code_warm),
        "zip" | "tar" | "gz" | "xz" | "zst" | "dmg" | "pkg" => {
            ("icons/ui/file-archive.svg", fi.archive)
        }
        "html" | "htm" => ("icons/ui/globe.svg", fi.table),
        "rs" => ("icons/ui/code.svg", fi.code_warm),
        "py" => ("icons/ui/code.svg", fi.markdown),
        "ts" | "tsx" | "js" | "jsx" => ("icons/ui/code.svg", fi.json),
        "txt" | "log" => ("icons/ui/doc-text.svg", palette.text_secondary),
        _ => ("icons/ui/code.svg", palette.accent),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::wcag_contrast_ratio;
    use snaildock_domain::ThemeId;

    #[test]
    fn dual_theme_icon_sets_maintain_high_contrast_on_both_light_and_dark_themes() {
        for tid in [ThemeId::PaperLight, ThemeId::TokyoDay] {
            let pal = ThemePalette::for_theme(tid);
            let icons = ThemeIconSet::for_palette(&pal);
            assert!(
                wcag_contrast_ratio(icons.action_btn_fg, icons.action_btn_bg.0) >= 4.5,
                "light action button contrast too low for {tid:?}"
            );
            assert!(
                wcag_contrast_ratio(icons.pin_idle_fg, icons.pin_idle_bg.0) >= 4.5,
                "light unpinned button contrast too low for {tid:?}"
            );
            for kind in [AgentKind::Codex, AgentKind::Grok] {
                let fg = icons.agent_brand_hex(kind);
                assert!(
                    wcag_contrast_ratio(fg, pal.capsule_bg) >= 7.0,
                    "light {kind:?} mark contrast too low for {tid:?}"
                );
            }
            assert!(wcag_contrast_ratio(icons.shell_chevron, pal.capsule_bg) >= 5.0);
            assert!(wcag_contrast_ratio(icons.git_branch_fg, pal.card_bg) >= 4.5);
            assert!(wcag_contrast_ratio(icons.new_project_fg, pal.sidebar_bg) >= 4.5);
            assert!(wcag_contrast_ratio(icons.pin_active_fg, pal.card_bg) >= 4.5);
        }

        let dark = ThemePalette::for_theme(ThemeId::TokyoNight);
        let dark_icons = ThemeIconSet::for_palette(&dark);
        for kind in [AgentKind::Codex, AgentKind::Grok] {
            let fg = dark_icons.agent_brand_hex(kind);
            assert!(wcag_contrast_ratio(fg, dark.capsule_bg) >= 9.0);
        }
        assert!(wcag_contrast_ratio(dark_icons.action_btn_fg, dark_icons.action_btn_bg.0) >= 5.0);
    }
}
