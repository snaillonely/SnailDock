use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{AgentKind, WorktreeMergeMode};

pub const CTL_PROTOCOL_VERSION: u32 = 1;
pub const DEFAULT_MAX_CONCURRENT_WORKERS: usize = 3;
pub const HARD_MAX_CONCURRENT_WORKERS: usize = 5;
pub const ORCHESTRATION_STORE_SCHEMA_VERSION: u32 = 1;

serde_enum! {
    #[derive(Default)] #[serde(rename_all = "snake_case")]
    pub enum OrchestrationWorkspaceMode { #[default] SharedWorktree, InheritReadOnly }
    #[derive(Default)] #[serde(rename_all = "snake_case")]
    pub enum OrchestrationRunState { #[default] AwaitingApproval, Running, Finished, Cancelled }
    #[derive(Default)] #[serde(rename_all = "snake_case")]
    pub enum OrchestrationStepState {
        #[default] Pending, Running, StandingBy, PrOpen, ChangesRequested,
        Merged, Completed, Failed, Disabled,
    }
    #[derive(Default)] #[serde(rename_all = "snake_case")]
    pub enum LocalPrState { #[default] Open, ChangesRequested, ApprovedMerged, ApprovedCompleted }
    #[derive(Default)] #[serde(rename_all = "snake_case")]
    pub enum BoardEntryKind { #[default] Status, Note, Warning }
    #[derive(Default)] #[serde(rename_all = "snake_case")]
    pub enum WaitMode { #[default] AnyEvent, AnyPr, All }
}

fn default_agent_id() -> String {
    "codex".into()
}

fn default_concurrency() -> usize {
    DEFAULT_MAX_CONCURRENT_WORKERS
}

fn paths_overlap(a: &str, b: &str) -> bool {
    a == b
        || a.strip_prefix(b).is_some_and(|r| r.starts_with('/'))
        || b.strip_prefix(a).is_some_and(|r| r.starts_with('/'))
}

pub fn parse_orchestration_agent_kind(raw: &str) -> Result<AgentKind, String> {
    match AgentKind::from_id(raw) {
        AgentKind::Shell => Err(format!(
            "不支持的编排 Agent `{}`（仅允许现有 5 个 AI Agent：agy, codex, claude, codebuddy, grok）",
            raw.trim().to_ascii_lowercase()
        )),
        k => Ok(k),
    }
}

def_struct! {
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)] #[serde(default)]
    pub struct LocalPrReviewComment { String: author = "lead".into(), decision = "comment".into(), comment; i64: created_at; }
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)] #[serde(default)]
    pub struct LocalPr {
        String: pr_id, run_id, step_id, title, summary;
        u64: revision = 1;
        String: head_commit, base_head, branch_name;
        Vec<String>: changed_files;
        String: diff_stat;
        #[serde(default, skip_serializing_if = "String::is_empty")] String: diff_text;
        #[serde(default, skip_serializing_if = "Option::is_none")] Option<String>: diff_artifact_path;
        bool: verification_passed;
        LocalPrState: state;
        Vec<LocalPrReviewComment>: comments;
        i64: created_at, updated_at;
    }
    plain #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)] #[serde(default)]
    pub struct BoardEntry { String: id, author; BoardEntryKind: kind; String: message; i64: created_at; }
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)] #[serde(default)]
    pub struct OrchestrationStep {
        String: step_id, title, objective;
        AgentKind = [AgentKind::Codex]: recommended_agent, final_agent;
        Option<String>: final_account_id;
        bool: enabled = true;
        OrchestrationWorkspaceMode: workspace_mode;
        Vec<String>: depends_on, owned_paths, verify_commands;
        Option<String>: worker_session_id, worktree_id;
        #[serde(default)] Option<String>: readonly_snapshot_path;
        OrchestrationStepState: state;
        Option<String>: last_note;
    }
    plain #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)] #[serde(default)]
    pub struct OrchestrationRun {
        String: run_id, lead_session_id, repo_root, base_branch, base_head, summary;
        usize: max_concurrent_workers;
        bool: approved;
        OrchestrationRunState: state;
        Vec<OrchestrationStep>: steps;
        Vec<LocalPr>: prs;
        Vec<BoardEntry>: board_entries;
        i64: created_at, updated_at;
        Option<String>: finish_summary;
    }
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)] #[serde(default)]
    pub struct OrchestrationStoreFile { u32: schema_version = ORCHESTRATION_STORE_SCHEMA_VERSION; Vec<OrchestrationRun>: runs; }
    plain #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct DispatchStepInput {
        String: step_id, title, objective;
        #[serde(default = "default_agent_id")] String: recommended_agent;
        #[serde(default)] OrchestrationWorkspaceMode: workspace_mode;
        #[serde(default)] Vec<String>: depends_on, owned_paths, verify_commands;
    }
    plain #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct DispatchPlanInput { String: summary; #[serde(default = "default_concurrency")] usize: max_concurrent_workers; Vec<DispatchStepInput>: steps; }
    plain #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct CtlRequest {
        u32: protocol_version;
        #[serde(default)] Option<String>: caller_token;
        Option<String>: caller_session_id;
        u32: caller_depth;
        Option<String>: caller_run_id, caller_step_id;
        CtlCommand: command;
    }
    plain #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct CtlResponse { bool: ok; Option<String>: error; Value: data; }
}

def_data_enum! {
    #[derive(Debug, Clone, Serialize, Deserialize)]
    #[serde(tag = "cmd", rename_all = "snake_case")]
    pub enum CtlCommand {
        Guide, Ping, Context,
        PlanSubmit { DispatchPlanInput: plan; },
        Spawn { String: run_id, step_id; },
        Wait { String: run_id; WaitMode: mode; Option<u64>: timeout_secs; },
        PrSubmit { String: run_id, step_id, summary; bool: verification_passed; },
        PrReview {
            String: pr_id, decision, comment;
            Option<WorktreeMergeMode>: strategy;
            #[serde(default)] Option<String>: expected_head_commit;
            #[serde(default)] Option<u64>: expected_revision;
        },
        Send { String: run_id, step_id, message; },
        Board { String: run_id; Option<String>: post; Option<BoardEntryKind>: kind; },
        Status { Option<String>: run_id; },
        Finish { String: run_id, summary; }
    }
}

pub fn detect_owned_paths_conflicts(steps: &[OrchestrationStep]) -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    let shared = |s: &OrchestrationStep| {
        s.enabled && s.workspace_mode == OrchestrationWorkspaceMode::SharedWorktree
    };
    for (i, a) in steps.iter().enumerate().filter(|(_, s)| shared(s)) {
        for b in steps[i + 1..].iter().filter(|s| shared(s)) {
            if a.depends_on.contains(&b.step_id) || b.depends_on.contains(&a.step_id) {
                continue;
            }
            for pa in &a.owned_paths {
                let na = pa.trim().trim_matches('/');
                for pb in &b.owned_paths {
                    let nb = pb.trim().trim_matches('/');
                    if !na.is_empty() && !nb.is_empty() && paths_overlap(na, nb) {
                        out.push((
                            a.step_id.clone(),
                            b.step_id.clone(),
                            format!("{pa} <-> {pb}"),
                        ));
                    }
                }
            }
        }
    }
    out
}

pub fn validate_dispatch_plan(
    plan: &DispatchPlanInput,
) -> Result<(usize, Vec<OrchestrationStep>), String> {
    checks! { !plan.summary.trim().is_empty() => "编排计划 summary 不能为空"; !plan.steps.is_empty() => "编排计划至少需要 1 个步骤"; }
    let conc = plan
        .max_concurrent_workers
        .clamp(1, HARD_MAX_CONCURRENT_WORKERS);
    let (mut seen, mut steps) = (HashSet::new(), Vec::with_capacity(plan.steps.len()));
    for r in &plan.steps {
        let sid = r.step_id.trim();
        checks! { !sid.is_empty() => "存在空的 step_id"; seen.insert(sid) => "重复的 step_id: {sid}"; }
        let kind = parse_orchestration_agent_kind(&r.recommended_agent)?;
        steps.push(OrchestrationStep {
            step_id: sid.into(),
            title: r.title.trim().into(),
            objective: r.objective.trim().into(),
            recommended_agent: kind,
            final_agent: kind,
            workspace_mode: r.workspace_mode,
            depends_on: r.depends_on.clone(),
            owned_paths: r.owned_paths.clone(),
            verify_commands: r.verify_commands.clone(),
            ..Default::default()
        });
    }
    let map: HashMap<&str, &OrchestrationStep> =
        steps.iter().map(|s| (s.step_id.as_str(), s)).collect();
    for s in &steps {
        if let Some(d) = s.depends_on.iter().find(|d| !map.contains_key(d.as_str())) {
            return Err(format!("步骤 {} 依赖不存在的步骤 {d}", s.step_id));
        }
    }
    fn dfs<'a>(
        id: &'a str,
        m: &HashMap<&'a str, &'a OrchestrationStep>,
        ing: &mut HashSet<&'a str>,
        ed: &mut HashSet<&'a str>,
    ) -> Result<(), String> {
        if ed.contains(id) {
            return Ok(());
        }
        checks! { ing.insert(id) => "编排步骤存在循环依赖：{id}"; }
        for d in &m[id].depends_on {
            dfs(d, m, ing, ed)?;
        }
        ing.remove(id);
        ed.insert(id);
        Ok(())
    }
    let (mut ing, mut ed) = (HashSet::new(), HashSet::new());
    for s in &steps {
        dfs(&s.step_id, &map, &mut ing, &mut ed)?;
    }
    Ok((conc, steps))
}

impl CtlResponse {
    pub fn success(data: Value) -> Self {
        Self {
            ok: true,
            error: None,
            data,
        }
    }
    pub fn err(msg: impl Into<String>) -> Self {
        Self {
            ok: false,
            error: Some(msg.into()),
            data: Value::Null,
        }
    }
}

pub fn build_ctl_guide_json() -> Value {
    serde_json::json!({
        "protocol_version": CTL_PROTOCOL_VERSION,
        "agent_kinds": ["agy", "codex", "claude", "codebuddy", "grok"],
        "hard_rules": [
            "Only Lead sessions (SNAILDOCK_ORCH_DEPTH=0) may call `plan submit` and `spawn`.",
            "Every `spawn` requires user-approved plan (`approved: true`) and `enabled: true` step.",
            "Maximum concurrency defaults to 3 and is hard-capped at 5.",
            "Strictly local workflow: NEVER run `git push`; deliver work via Local PRs.",
            "Parallel `shared_worktree` steps should declare non-overlapping `owned_paths`."
        ],
        "workflow": [
            "1. Call `ctl context` to inspect repo_root, base_branch, and ready 5-agent accounts.",
            "2. Submit a DispatchPlan via `ctl plan submit --stdin` and wait for user approval.",
            "3. Spawn approved steps via `ctl spawn --run <id> --step <id>`.",
            "4. Block without polling via `ctl wait --run <id> --any-pr`.",
            "5. Workers deliver via `ctl pr submit`; Lead reviews via `ctl pr review --pr <id> --head <sha> --revision <n> --decision approve|request_changes`.",
            "6. Archive the run via `ctl finish --run <id> --summary ...`."
        ],
        "subcommands": ["guide", "ping", "context", "plan submit", "spawn", "wait", "pr submit", "pr review", "send", "board", "status", "finish"]
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orchestration_plan_validation_conflicts_and_protocol_defaults() {
        assert_eq!(
            build_ctl_guide_json()["protocol_version"],
            CTL_PROTOCOL_VERSION
        );
        assert!(CtlResponse::success(Value::Bool(true)).ok && !CtlResponse::err("denied").ok);
        let plan: DispatchPlanInput = serde_json::from_str(
            r#"{"summary":"Ship feature","steps":[{"step_id":"s1","title":"Core","objective":"Impl","owned_paths":["crates/a"]},{"step_id":"s2","title":"Audit","objective":"Read","recommended_agent":"agy","workspace_mode":"inherit_read_only","depends_on":["s1"]}]}"#,
        ).unwrap();
        assert_eq!(plan.max_concurrent_workers, DEFAULT_MAX_CONCURRENT_WORKERS);
        let (_, steps) = validate_dispatch_plan(&plan).unwrap();
        assert_eq!(
            (steps[0].final_agent, steps[1].final_agent),
            (AgentKind::Codex, AgentKind::Agy)
        );
        let st: OrchestrationStoreFile =
            serde_json::from_str(r#"{"runs":[{"prs":[{"comments":[{}]}]}]}"#).unwrap();
        assert_eq!(
            (
                st.schema_version,
                st.runs[0].prs[0].revision,
                st.runs[0].prs[0].comments[0].author.as_str()
            ),
            (ORCHESTRATION_STORE_SCHEMA_VERSION, 1, "lead")
        );
        assert!(["claude", "codex", "codebuddy", "grok", "agy"]
            .into_iter()
            .all(|a| parse_orchestration_agent_kind(a).is_ok()));
        let muts: [fn(&mut DispatchPlanInput); 7] = [
            |p| p.summary.clear(),
            |p| p.steps.clear(),
            |p| p.steps[0].step_id.clear(),
            |p| p.steps[1].step_id = "s1".into(),
            |p| p.steps[0].recommended_agent = "opencode".into(),
            |p| p.steps[0].depends_on = vec!["missing".into()],
            |p| p.steps[0].depends_on = vec!["s2".into()],
        ];
        for m in muts {
            let mut bad = plan.clone();
            m(&mut bad);
            assert!(validate_dispatch_plan(&bad).is_err());
        }
        let mk = |id: &str, p: &[&str]| OrchestrationStep {
            step_id: id.into(),
            owned_paths: p.iter().map(|s| (*s).into()).collect(),
            ..Default::default()
        };
        let (s1, s2) = (
            mk("a", &["", "crates/ui/src"]),
            mk("b", &["crates/ui/src/modals.rs"]),
        );
        assert_eq!(
            detect_owned_paths_conflicts(&[
                s1.clone(),
                s2.clone(),
                OrchestrationStep {
                    enabled: false,
                    ..s2.clone()
                }
            ])
            .len(),
            1
        );
        assert!(detect_owned_paths_conflicts(&[
            s1,
            OrchestrationStep {
                depends_on: vec!["a".into()],
                ..s2
            }
        ])
        .is_empty());
    }
}
