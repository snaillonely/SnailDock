use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaViewerMode {
    Image,
    Video,
    Audio,
    RawDocument,
}

pub type CoredMediaMode = MediaViewerMode;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PreviewThemeColors {
    pub bg: u32,
    pub fg: u32,
    pub card_bg: u32,
    pub accent: u32,
    pub muted: u32,
}

pub type CoredMediaColors = PreviewThemeColors;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SerializedMediaGrant {
    pub window_id: u64,
    pub grant_id: usize,
    pub url: String,
    pub target_path: String,
    pub is_project_root: bool,
    pub project_root: Option<String>,
    pub file_path: String,
    pub mode: MediaViewerMode,
    pub colors: PreviewThemeColors,
}
