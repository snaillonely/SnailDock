use anyhow::Result;
use gpui::{App, AssetSource, SharedString};
use std::borrow::Cow;

pub fn register_embedded_fonts(cx: &App) {
    let fonts: Vec<Cow<'static, [u8]>> = vec![
        Cow::Borrowed(include_bytes!(
            "../../../assets/fonts/MesloLGS-NF-Regular.ttf"
        )),
        Cow::Borrowed(include_bytes!("../../../assets/fonts/MesloLGS-NF-Bold.ttf")),
        Cow::Borrowed(include_bytes!(
            "../../../assets/fonts/MesloLGS-NF-Italic.ttf"
        )),
        Cow::Borrowed(include_bytes!(
            "../../../assets/fonts/MesloLGS-NF-BoldItalic.ttf"
        )),
        Cow::Borrowed(include_bytes!(
            "../../../assets/fonts/JetBrainsMono-Regular.ttf"
        )),
        Cow::Borrowed(include_bytes!(
            "../../../assets/fonts/JetBrainsMono-Bold.ttf"
        )),
        Cow::Borrowed(include_bytes!(
            "../../../assets/fonts/JetBrainsMono-Italic.ttf"
        )),
        Cow::Borrowed(include_bytes!(
            "../../../assets/fonts/JetBrainsMono-BoldItalic.ttf"
        )),
        Cow::Borrowed(include_bytes!(
            "../../../assets/fonts/SymbolsNerdFontMono-Regular.ttf"
        )),
    ];
    let _ = cx.text_system().add_fonts(fonts);
}

pub struct EmbeddedAssets;

impl AssetSource for EmbeddedAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        if let Some(shared) = snaildock_platform::embedded_agent_icon_bytes(path) {
            return Ok(Some(Cow::Borrowed(shared)));
        }
        let bytes: Option<&'static [u8]> = match path {
            "icons/snaildock-icon.png" => {
                Some(include_bytes!("../../../assets/icons/snaildock-icon.png"))
            }
            "icons/shell-chevron.svg" => {
                Some(include_bytes!("../../../assets/icons/shell-chevron.svg"))
            }
            "icons/shell-cursor.svg" => {
                Some(include_bytes!("../../../assets/icons/shell-cursor.svg"))
            }
            "icons/ui/alert.svg" => Some(include_bytes!("../../../assets/icons/ui/alert.svg")),
            "icons/ui/bell.svg" => Some(include_bytes!("../../../assets/icons/ui/bell.svg")),
            "icons/ui/check.svg" => Some(include_bytes!("../../../assets/icons/ui/check.svg")),
            "icons/ui/chevron-down.svg" => {
                Some(include_bytes!("../../../assets/icons/ui/chevron-down.svg"))
            }
            "icons/ui/chevron-left.svg" => {
                Some(include_bytes!("../../../assets/icons/ui/chevron-left.svg"))
            }
            "icons/ui/chevron-right.svg" => {
                Some(include_bytes!("../../../assets/icons/ui/chevron-right.svg"))
            }
            "icons/ui/code.svg" => Some(include_bytes!("../../../assets/icons/ui/code.svg")),
            "icons/ui/coins.svg" => Some(include_bytes!("../../../assets/icons/ui/coins.svg")),
            "icons/ui/command.svg" => Some(include_bytes!("../../../assets/icons/ui/command.svg")),
            "icons/ui/copy.svg" => Some(include_bytes!("../../../assets/icons/ui/copy.svg")),
            "icons/ui/corner-down-left.svg" => Some(include_bytes!(
                "../../../assets/icons/ui/corner-down-left.svg"
            )),
            "icons/ui/doc-text.svg" => {
                Some(include_bytes!("../../../assets/icons/ui/doc-text.svg"))
            }
            "icons/ui/eye-off.svg" => Some(include_bytes!("../../../assets/icons/ui/eye-off.svg")),
            "icons/ui/eye.svg" => Some(include_bytes!("../../../assets/icons/ui/eye.svg")),
            "icons/ui/file-archive.svg" => {
                Some(include_bytes!("../../../assets/icons/ui/file-archive.svg"))
            }
            "icons/ui/file-audio.svg" => {
                Some(include_bytes!("../../../assets/icons/ui/file-audio.svg"))
            }
            "icons/ui/file-config.svg" => {
                Some(include_bytes!("../../../assets/icons/ui/file-config.svg"))
            }
            "icons/ui/file-database.svg" => {
                Some(include_bytes!("../../../assets/icons/ui/file-database.svg"))
            }
            "icons/ui/file-font.svg" => {
                Some(include_bytes!("../../../assets/icons/ui/file-font.svg"))
            }
            "icons/ui/file-json.svg" => {
                Some(include_bytes!("../../../assets/icons/ui/file-json.svg"))
            }
            "icons/ui/file-lock.svg" => {
                Some(include_bytes!("../../../assets/icons/ui/file-lock.svg"))
            }
            "icons/ui/file-markdown.svg" => {
                Some(include_bytes!("../../../assets/icons/ui/file-markdown.svg"))
            }
            "icons/ui/file-pdf.svg" => {
                Some(include_bytes!("../../../assets/icons/ui/file-pdf.svg"))
            }
            "icons/ui/file-slides.svg" => {
                Some(include_bytes!("../../../assets/icons/ui/file-slides.svg"))
            }
            "icons/ui/file-style.svg" => {
                Some(include_bytes!("../../../assets/icons/ui/file-style.svg"))
            }
            "icons/ui/file-table.svg" => {
                Some(include_bytes!("../../../assets/icons/ui/file-table.svg"))
            }
            "icons/ui/file-vector.svg" => {
                Some(include_bytes!("../../../assets/icons/ui/file-vector.svg"))
            }
            "icons/ui/file-video.svg" => {
                Some(include_bytes!("../../../assets/icons/ui/file-video.svg"))
            }
            "icons/ui/folder-open.svg" => {
                Some(include_bytes!("../../../assets/icons/ui/folder-open.svg"))
            }
            "icons/ui/folder.svg" => Some(include_bytes!("../../../assets/icons/ui/folder.svg")),
            "icons/ui/gauge.svg" => Some(include_bytes!("../../../assets/icons/ui/gauge.svg")),
            "icons/ui/git-branch.svg" => {
                Some(include_bytes!("../../../assets/icons/ui/git-branch.svg"))
            }
            "icons/ui/globe.svg" => Some(include_bytes!("../../../assets/icons/ui/globe.svg")),
            "icons/ui/grid-2x2.svg" => {
                Some(include_bytes!("../../../assets/icons/ui/grid-2x2.svg"))
            }
            "icons/ui/history.svg" => Some(include_bytes!("../../../assets/icons/ui/history.svg")),
            "icons/ui/info.svg" => Some(include_bytes!("../../../assets/icons/ui/info.svg")),
            "icons/ui/layers.svg" => Some(include_bytes!("../../../assets/icons/ui/layers.svg")),
            "icons/ui/photo.svg" => Some(include_bytes!("../../../assets/icons/ui/photo.svg")),
            "icons/ui/pin-fill.svg" => {
                Some(include_bytes!("../../../assets/icons/ui/pin-fill.svg"))
            }
            "icons/ui/pin.svg" => Some(include_bytes!("../../../assets/icons/ui/pin.svg")),
            "icons/ui/plus.svg" => Some(include_bytes!("../../../assets/icons/ui/plus.svg")),
            "icons/ui/refresh.svg" => Some(include_bytes!("../../../assets/icons/ui/refresh.svg")),
            "icons/ui/review-deck.svg" => {
                Some(include_bytes!("../../../assets/icons/ui/review-deck.svg"))
            }
            "icons/ui/search.svg" => Some(include_bytes!("../../../assets/icons/ui/search.svg")),
            "icons/ui/sidebar-left.svg" => {
                Some(include_bytes!("../../../assets/icons/ui/sidebar-left.svg"))
            }
            "icons/ui/sliders.svg" => Some(include_bytes!("../../../assets/icons/ui/sliders.svg")),
            "icons/ui/sparkles.svg" => {
                Some(include_bytes!("../../../assets/icons/ui/sparkles.svg"))
            }
            "icons/ui/split-cols.svg" => {
                Some(include_bytes!("../../../assets/icons/ui/split-cols.svg"))
            }
            "icons/ui/split-files-bottom.svg" => Some(include_bytes!(
                "../../../assets/icons/ui/split-files-bottom.svg"
            )),
            "icons/ui/split-files-left.svg" => Some(include_bytes!(
                "../../../assets/icons/ui/split-files-left.svg"
            )),
            "icons/ui/split-files-right.svg" => Some(include_bytes!(
                "../../../assets/icons/ui/split-files-right.svg"
            )),
            "icons/ui/split-files-top.svg" => Some(include_bytes!(
                "../../../assets/icons/ui/split-files-top.svg"
            )),
            "icons/ui/split-rows.svg" => {
                Some(include_bytes!("../../../assets/icons/ui/split-rows.svg"))
            }
            "icons/ui/swap-horizontal.svg" => Some(include_bytes!(
                "../../../assets/icons/ui/swap-horizontal.svg"
            )),
            "icons/ui/swap-vertical.svg" => Some(include_bytes!(
                "../../../assets/icons/ui/swap-vertical.svg"
            )),
            "icons/ui/xmark.svg" => Some(include_bytes!("../../../assets/icons/ui/xmark.svg")),
            _ => None,
        };
        Ok(bytes.map(Cow::Borrowed))
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let all = [
            "icons/agy.svg",
            "icons/snaildock-icon.png",
            "icons/claude.svg",
            "icons/codebuddy.svg",
            "icons/codex.svg",
            "icons/grok.svg",
            "icons/shell-chevron.svg",
            "icons/shell-cursor.svg",
            "icons/ui/alert.svg",
            "icons/ui/bell.svg",
            "icons/ui/check.svg",
            "icons/ui/chevron-down.svg",
            "icons/ui/chevron-left.svg",
            "icons/ui/chevron-right.svg",
            "icons/ui/code.svg",
            "icons/ui/coins.svg",
            "icons/ui/command.svg",
            "icons/ui/copy.svg",
            "icons/ui/corner-down-left.svg",
            "icons/ui/doc-text.svg",
            "icons/ui/eye-off.svg",
            "icons/ui/eye.svg",
            "icons/ui/file-archive.svg",
            "icons/ui/file-audio.svg",
            "icons/ui/file-config.svg",
            "icons/ui/file-database.svg",
            "icons/ui/file-font.svg",
            "icons/ui/file-json.svg",
            "icons/ui/file-lock.svg",
            "icons/ui/file-markdown.svg",
            "icons/ui/file-pdf.svg",
            "icons/ui/file-slides.svg",
            "icons/ui/file-style.svg",
            "icons/ui/file-table.svg",
            "icons/ui/file-vector.svg",
            "icons/ui/file-video.svg",
            "icons/ui/folder-open.svg",
            "icons/ui/folder.svg",
            "icons/ui/gauge.svg",
            "icons/ui/git-branch.svg",
            "icons/ui/globe.svg",
            "icons/ui/grid-2x2.svg",
            "icons/ui/history.svg",
            "icons/ui/info.svg",
            "icons/ui/layers.svg",
            "icons/ui/photo.svg",
            "icons/ui/pin-fill.svg",
            "icons/ui/pin.svg",
            "icons/ui/plus.svg",
            "icons/ui/refresh.svg",
            "icons/ui/review-deck.svg",
            "icons/ui/search.svg",
            "icons/ui/sidebar-left.svg",
            "icons/ui/sliders.svg",
            "icons/ui/sparkles.svg",
            "icons/ui/split-cols.svg",
            "icons/ui/split-files-bottom.svg",
            "icons/ui/split-files-left.svg",
            "icons/ui/split-files-right.svg",
            "icons/ui/split-files-top.svg",
            "icons/ui/split-rows.svg",
            "icons/ui/swap-horizontal.svg",
            "icons/ui/swap-vertical.svg",
            "icons/ui/xmark.svg",
        ];
        Ok(all
            .iter()
            .filter(|p| p.starts_with(path))
            .map(|p| SharedString::from(*p))
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_ui_svg_assets_load_cleanly() {
        let ui_icons = EmbeddedAssets.list("icons/ui/").unwrap();
        assert!(ui_icons.iter().any(|p| p.as_ref() == "icons/ui/eye.svg"));
        assert!(ui_icons
            .iter()
            .any(|p| p.as_ref() == "icons/ui/eye-off.svg"));
        for required in [
            "icons/ui/split-files-left.svg",
            "icons/ui/split-files-right.svg",
            "icons/ui/split-files-top.svg",
            "icons/ui/split-files-bottom.svg",
            "icons/ui/split-cols.svg",
            "icons/ui/split-rows.svg",
            "icons/ui/swap-horizontal.svg",
            "icons/ui/swap-vertical.svg",
        ] {
            assert!(
                ui_icons.iter().any(|p| p.as_ref() == required),
                "missing split icon: {required}"
            );
        }
        for path in ui_icons {
            let bytes = EmbeddedAssets
                .load(path.as_ref())
                .unwrap()
                .expect("listed ui icon must load");
            let text = std::str::from_utf8(&bytes).expect("svg icon must be valid utf-8");
            assert!(
                text.contains("<svg") && text.contains("</svg>"),
                "invalid svg asset: {path}"
            );
        }
    }
}
