use std::collections::HashMap;

use snaildock_domain::MatrixLayoutMode;

pub const ALL_PROJECTS_SCOPE_KEY: &str = "__all_projects__";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MatrixLiveScope {
    #[default]
    AllSessions,
    CurrentProject,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MatrixViewMode {
    #[default]
    ProjectLive,
    AllOverview,
}
#[derive(Clone)]
pub struct DraggedMatrixSession {
    pub session_id: String,
    pub title: String,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatrixSplitterAxis {
    SplitHorizontal,
    SplitVertical,
    MainLeftCol,
    MainLeftRightRow,
    ThreeColFirst,
    ThreeColSecond,
    GridRow,
    GridTopCol,
    GridBottomCol,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatrixSplitterDrag {
    pub scope_key: String,
    pub axis: MatrixSplitterAxis,
    pub three_col_count: usize,
}
#[derive(Debug, Clone, Default)]
pub struct ProjectMatrixState {
    pub view_mode: MatrixViewMode,
    pub live_scope: MatrixLiveScope,
    pub pane_slots_by_project: HashMap<String, Vec<String>>,
    pub active_slot: usize,
    pub pane_font_delta: HashMap<String, f32>,
}

impl ProjectMatrixState {
    pub fn resolve_slots_for_project(
        &mut self,
        p: &str,
        ids: &[String],
        active: Option<&str>,
        max_panes: usize,
    ) -> (Vec<String>, Vec<String>) {
        let cap = max_panes.clamp(1, 4);
        let e = self.pane_slots_by_project.entry(p.into()).or_default();
        let mut keep = Vec::new();
        for id in e.drain(..) {
            if ids.contains(&id) && !keep.contains(&id) {
                keep.push(id);
            }
        }
        let act = active.filter(|a| keep.is_empty() && ids.iter().any(|x| x == a));
        keep.extend(act.map(str::to_owned));
        for id in ids {
            if keep.len() < cap && !keep.contains(id) {
                keep.push(id.clone());
            }
        }
        *e = keep;
        let vis: Vec<String> = e.iter().take(cap).cloned().collect();
        let ov = ids.iter().filter(|id| !vis.contains(id)).cloned().collect();
        self.active_slot = self.active_slot.min(vis.len().saturating_sub(1));
        (vis, ov)
    }
    pub fn assign_session_to_slot(&mut self, p: &str, slot: usize, sid: &str) {
        let e = self.pane_slots_by_project.entry(p.into()).or_default();
        match e.iter().position(|id| id == sid) {
            Some(i) if i != slot && slot < e.len() => e.swap(i, slot),
            Some(_) => {}
            None if slot < e.len() => e[slot] = sid.into(),
            None => e.push(sid.into()),
        }
        self.active_slot = slot.min(e.len().saturating_sub(1));
    }
    pub fn set_side_by_side_pair(&mut self, p: &str, l: &str, r: &str) -> MatrixLayoutMode {
        self.view_mode = MatrixViewMode::ProjectLive;
        self.live_scope = MatrixLiveScope::CurrentProject;
        self.pane_slots_by_project
            .insert(p.into(), vec![l.into(), r.into()]);
        self.active_slot = 1;
        MatrixLayoutMode::SplitHorizontal
    }
    pub fn font_size_for(&self, sid: &str, global: f32) -> f32 {
        (global + self.pane_font_delta.get(sid).copied().unwrap_or(0.0)).clamp(9.0, 32.0)
    }
    pub fn step_font_size(&mut self, sid: &str, delta: f32) {
        let m = &mut self.pane_font_delta;
        let next = (m.get(sid).copied().unwrap_or(0.0) + delta).clamp(-4.0, 6.0);
        m.remove(sid);
        if next.abs() >= 0.01 {
            m.insert(sid.into(), next);
        }
    }
    pub fn reset_font_size(&mut self, sid: &str) {
        self.pane_font_delta.remove(sid);
    }
}
