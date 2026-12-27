use snaildock_domain::SplitWorkspaceLayout;

pub const SPLIT_SPLITTER_THICKNESS_BASE: f32 = 8.0;
pub const MIN_FILES_W_PT: f32 = 280.0;
pub const MIN_AGENT_W_PT: f32 = 280.0;
pub const MIN_FILES_H_PT: f32 = 180.0;
pub const MIN_AGENT_H_PT: f32 = 160.0;
const CENTER_SNAP_EPS: f32 = 0.010;

/// Which pane currently owns keyboard/action focus in `MainRoute::SplitWorkspace`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SplitPaneFocus {
    #[default]
    Agent,
    Files,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SplitRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SplitPaneGeometry {
    pub files: SplitRect,
    pub agent: SplitRect,
    pub splitter: SplitRect,
    pub files_ratio: f32,
    pub first_ratio: f32,
}

pub fn split_layout_icon_path(layout: SplitWorkspaceLayout) -> &'static str {
    match layout {
        SplitWorkspaceLayout::FilesLeftAgentRight => "icons/ui/split-files-left.svg",
        SplitWorkspaceLayout::AgentLeftFilesRight => "icons/ui/split-files-right.svg",
        SplitWorkspaceLayout::FilesTopAgentBottom => "icons/ui/split-files-top.svg",
        SplitWorkspaceLayout::AgentTopFilesBottom => "icons/ui/split-files-bottom.svg",
    }
}

pub fn split_orientation_toggle_icon_path(layout: SplitWorkspaceLayout) -> &'static str {
    if layout.is_horizontal() {
        "icons/ui/split-rows.svg"
    } else {
        "icons/ui/split-cols.svg"
    }
}

pub fn split_swap_icon_path(layout: SplitWorkspaceLayout) -> &'static str {
    if layout.is_horizontal() {
        "icons/ui/swap-horizontal.svg"
    } else {
        "icons/ui/swap-vertical.svg"
    }
}

pub fn clamp_files_ratio(
    layout: SplitWorkspaceLayout,
    stage_w: f32,
    stage_h: f32,
    splitter_px: f32,
    ui_scale: f32,
    raw_ratio: f32,
) -> f32 {
    let s = ui_scale.max(0.75);
    let sp = splitter_px.max(0.0);
    let (avail, min_files_px, min_agent_px) = if layout.is_horizontal() {
        (
            (stage_w - sp).max(1.0),
            MIN_FILES_W_PT * s,
            MIN_AGENT_W_PT * s,
        )
    } else {
        (
            (stage_h - sp).max(1.0),
            MIN_FILES_H_PT * s,
            MIN_AGENT_H_PT * s,
        )
    };
    let (lo, hi) = if avail > min_files_px + min_agent_px {
        let lo = (min_files_px / avail).clamp(SplitWorkspaceLayout::MIN_RATIO, 0.5);
        let hi = (1.0 - min_agent_px / avail).clamp(0.5, SplitWorkspaceLayout::MAX_RATIO);
        if lo <= hi {
            (lo, hi)
        } else {
            (SplitWorkspaceLayout::MIN_RATIO, SplitWorkspaceLayout::MAX_RATIO)
        }
    } else {
        (SplitWorkspaceLayout::MIN_RATIO, SplitWorkspaceLayout::MAX_RATIO)
    };
    let clean = SplitWorkspaceLayout::sanitize_ratio(raw_ratio);
    clean.clamp(lo, hi)
}

#[allow(clippy::too_many_arguments)]
pub fn compute_split_geometry(
    stage_x: f32,
    stage_y: f32,
    stage_w: f32,
    stage_h: f32,
    layout: SplitWorkspaceLayout,
    ratio_h: f32,
    ratio_v: f32,
    splitter_px: f32,
    ui_scale: f32,
) -> SplitPaneGeometry {
    let sp = splitter_px.max(0.0);
    let raw = if layout.is_horizontal() {
        ratio_h
    } else {
        ratio_v
    };
    let files_ratio = clamp_files_ratio(layout, stage_w, stage_h, sp, ui_scale, raw);
    let first_ratio = if layout.files_first() {
        files_ratio
    } else {
        1.0 - files_ratio
    };

    if layout.is_horizontal() {
        let avail = (stage_w - sp).max(1.0);
        let first_w = (avail * first_ratio).round();
        let second_w = (avail - first_w).max(1.0);
        let first = SplitRect {
            x: stage_x,
            y: stage_y,
            w: first_w,
            h: stage_h.max(1.0),
        };
        let splitter = SplitRect {
            x: stage_x + first_w,
            y: stage_y,
            w: sp,
            h: stage_h.max(1.0),
        };
        let second = SplitRect {
            x: stage_x + first_w + sp,
            y: stage_y,
            w: second_w,
            h: stage_h.max(1.0),
        };
        let (files, agent) = if layout.files_first() {
            (first, second)
        } else {
            (second, first)
        };
        SplitPaneGeometry {
            files,
            agent,
            splitter,
            files_ratio,
            first_ratio,
        }
    } else {
        let avail = (stage_h - sp).max(1.0);
        let first_h = (avail * first_ratio).round();
        let second_h = (avail - first_h).max(1.0);
        let first = SplitRect {
            x: stage_x,
            y: stage_y,
            w: stage_w.max(1.0),
            h: first_h,
        };
        let splitter = SplitRect {
            x: stage_x,
            y: stage_y + first_h,
            w: stage_w.max(1.0),
            h: sp,
        };
        let second = SplitRect {
            x: stage_x,
            y: stage_y + first_h + sp,
            w: stage_w.max(1.0),
            h: second_h,
        };
        let (files, agent) = if layout.files_first() {
            (first, second)
        } else {
            (second, first)
        };
        SplitPaneGeometry {
            files,
            agent,
            splitter,
            files_ratio,
            first_ratio,
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn compute_dragged_files_ratio(
    stage_x: f32,
    stage_y: f32,
    stage_w: f32,
    stage_h: f32,
    layout: SplitWorkspaceLayout,
    splitter_px: f32,
    ui_scale: f32,
    mouse_x: f32,
    mouse_y: f32,
) -> f32 {
    let sp = splitter_px.max(0.0);
    let mut first_ratio = if layout.is_horizontal() {
        let avail = (stage_w - sp).max(1.0);
        (mouse_x - stage_x - sp * 0.5) / avail
    } else {
        let avail = (stage_h - sp).max(1.0);
        (mouse_y - stage_y - sp * 0.5) / avail
    };
    if (first_ratio - 0.5).abs() <= CENTER_SNAP_EPS {
        first_ratio = 0.5;
    }
    let files_ratio = if layout.files_first() {
        first_ratio
    } else {
        1.0 - first_ratio
    };
    clamp_files_ratio(layout, stage_w, stage_h, sp, ui_scale, files_ratio)
}

#[cfg(test)]
mod tests {
    use super::*;
    use SplitWorkspaceLayout as L;

    #[test]
    fn split_geometry_handles_all_four_orientations_and_preserves_pane_size_on_swap() {
        let g_fl = compute_split_geometry(240.0, 36.0, 1008.0, 800.0, L::FilesLeftAgentRight, 0.4, 0.6, 8.0, 1.0);
        assert_eq!((g_fl.files.x, g_fl.files.w), (240.0, 400.0));
        assert_eq!((g_fl.splitter.x, g_fl.splitter.w), (640.0, 8.0));
        assert_eq!((g_fl.agent.x, g_fl.agent.w), (648.0, 600.0));

        // Swapping FilesLeft <-> AgentLeft keeps Files at 400px width and Agent at 600px width.
        let g_al = compute_split_geometry(240.0, 36.0, 1008.0, 800.0, L::AgentLeftFilesRight, 0.4, 0.6, 8.0, 1.0);
        assert_eq!((g_al.agent.x, g_al.agent.w), (240.0, 600.0));
        assert_eq!((g_al.files.x, g_al.files.w), (848.0, 400.0));

        // Top / Bottom uses vertical ratio (0.6) cleanly.
        let g_ft = compute_split_geometry(240.0, 36.0, 1000.0, 808.0, L::FilesTopAgentBottom, 0.4, 0.6, 8.0, 1.0);
        assert_eq!((g_ft.files.y, g_ft.files.h), (36.0, 480.0));
        assert_eq!((g_ft.agent.y, g_ft.agent.h), (524.0, 320.0));

        let g_at = compute_split_geometry(240.0, 36.0, 1000.0, 808.0, L::AgentTopFilesBottom, 0.4, 0.6, 8.0, 1.0);
        assert_eq!((g_at.agent.y, g_at.agent.h), (36.0, 320.0));
        assert_eq!((g_at.files.y, g_at.files.h), (364.0, 480.0));
    }

    #[test]
    fn splitter_drag_tracks_cursor_clamps_minimums_and_snaps_center() {
        // Horizontal FilesLeft: cursor at 35% of 1000px avail -> 0.35
        let r = compute_dragged_files_ratio(100.0, 36.0, 1008.0, 800.0, L::FilesLeftAgentRight, 8.0, 1.0, 454.0, 200.0);
        assert!((r - 0.35).abs() < 0.002);

        // Horizontal AgentLeft: cursor at 35% means Agent=35%, Files=65%
        let r_inv = compute_dragged_files_ratio(100.0, 36.0, 1008.0, 800.0, L::AgentLeftFilesRight, 8.0, 1.0, 454.0, 200.0);
        assert!((r_inv - 0.65).abs() < 0.002);

        // Center snap within epsilon
        let r_mid = compute_dragged_files_ratio(100.0, 36.0, 1008.0, 800.0, L::FilesLeftAgentRight, 8.0, 1.0, 608.0, 200.0);
        assert_eq!(r_mid, 0.5);

        // Minimum pixel width protection (280px out of 1000px = 0.28)
        let r_min = compute_dragged_files_ratio(100.0, 36.0, 1008.0, 800.0, L::FilesLeftAgentRight, 8.0, 1.0, 110.0, 200.0);
        assert!((r_min - 0.28).abs() < 0.002);

        // Icon mappings
        assert_eq!(split_layout_icon_path(L::FilesLeftAgentRight), "icons/ui/split-files-left.svg");
        assert_eq!(split_layout_icon_path(L::AgentTopFilesBottom), "icons/ui/split-files-bottom.svg");
        assert_eq!(split_orientation_toggle_icon_path(L::FilesLeftAgentRight), "icons/ui/split-rows.svg");
        assert_eq!(split_orientation_toggle_icon_path(L::FilesTopAgentBottom), "icons/ui/split-cols.svg");
        assert_eq!(split_swap_icon_path(L::FilesLeftAgentRight), "icons/ui/swap-horizontal.svg");
        assert_eq!(split_swap_icon_path(L::FilesTopAgentBottom), "icons/ui/swap-vertical.svg");
    }
}
