use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

def_data_enum! {
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
    #[serde(tag = "kind", rename_all = "snake_case")]
    pub enum WorktreeLifecycleState {
        #[default] Active,
        Syncing,
        SyncVerified { String: verified_head; },
        Merged {
            String: target_branch; i64: merged_at;
            #[serde(default)] Option<WorktreeMergeMode>: merge_mode;
            #[serde(default)] Option<String>: source_head, merged_head;
        },
        Retained,
        PendingCleanup {
            String: last_error; u32: attempts;
            #[serde(default)] Option<String>: merged_target_branch;
            #[serde(default)] Option<WorktreeMergeMode>: merged_mode;
            #[serde(default)] Option<String>: merged_source_head, merged_result_head;
        }
    }
}

def_data_enum! {
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum WorktreeMergeBlocker {
        MainRepoDirty { usize: dirty_count; },
        WorktreeDirty { usize: dirty_count; },
        RunningCompanionSession { String: session_id, title; },
        ActiveListeningPorts { String: session_id; Vec<u16>: ports; },
        UnsavedMarkdownDraft { String: path; },
        TargetBranchDiverged { usize: behind_count, ahead_count; }
    }
}

serde_enum! {
    #[serde(rename_all = "snake_case")]
    pub enum WorktreeMergeMode { FastForward, Squash }
}

def_struct! {
    plain #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)] #[serde(default)]
    pub struct SessionWorktreeRecord {
        String: worktree_id, repo_root, worktree_path, branch_name, base_branch, base_head;
        i64: created_at;
        WorktreeLifecycleState: state;
        Vec<String>: member_session_ids;
        Option<String>: cargo_target_dir;
        String: shell_dir_alias;
    }
    plain #[derive(Debug, Clone, Serialize, Deserialize, Default)] #[serde(default)]
    pub struct WorktreeStoreFile { Vec<SessionWorktreeRecord>: worktrees; }
    plain #[derive(Debug, Clone, Serialize, Deserialize, Default)] #[serde(default)]
    pub struct TrustedWorktreeConfigs { HashMap<String, Vec<String>>: trusted_sha256_by_repo; }
    plain #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct WorktreeConfigManifest { PathBuf: config_path; String: sha256_hex; Vec<String>: setup_commands; }
    plain #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct WorktreeMergePlan {
        String: worktree_id, branch_name, target_branch;
        bool: can_fast_forward;
        WorktreeMergeMode: recommended_mode;
        usize: ahead_commits, behind_commits;
        String: suggested_commit_message;
        Vec<WorktreeMergeBlocker>: blockers;
    }
}

fn push_unique(list: &mut Vec<String>, val: &str) {
    if !list.iter().any(|s| s == val) {
        list.push(val.into());
    }
}

impl SessionWorktreeRecord {
    pub fn add_member(&mut self, id: &str) {
        push_unique(&mut self.member_session_ids, id);
    }
    pub fn remove_member(&mut self, id: &str) {
        self.member_session_ids.retain(|s| s != id);
    }
}

impl TrustedWorktreeConfigs {
    pub fn is_trusted(&self, repo_root: &str, sha256_hex: &str) -> bool {
        self.trusted_sha256_by_repo
            .get(repo_root)
            .is_some_and(|l| l.iter().any(|h| h == sha256_hex))
    }
    pub fn mark_trusted(&mut self, repo_root: &str, sha256_hex: &str) {
        push_unique(
            self.trusted_sha256_by_repo
                .entry(repo_root.into())
                .or_default(),
            sha256_hex,
        );
    }
}

pub fn encode_hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

pub fn decode_hex_32(hex: &str) -> Option<[u8; 32]> {
    let t = hex.trim();
    if t.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, chunk) in t.as_bytes().chunks_exact(2).enumerate() {
        let s = std::str::from_utf8(chunk).ok()?;
        out[i] = u8::from_str_radix(s, 16).ok()?;
    }
    Some(out)
}

pub fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    let digest = Sha256::digest(bytes);
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

pub fn sha256_hex_bytes(bytes: &[u8]) -> String {
    encode_hex_lower(&sha256_bytes(bytes))
}

pub fn sha256_hex(input: &str) -> String {
    sha256_hex_bytes(input.as_bytes())
}

pub fn discover_worktree_config_manifest(repo_root: &Path) -> Option<WorktreeConfigManifest> {
    let config_path = [".snaildock/worktree.toml"]
        .into_iter()
        .map(|r| repo_root.join(r))
        .find(|p| p.is_file())?;
    let bytes = std::fs::read(&config_path).ok()?;
    Some(WorktreeConfigManifest {
        config_path,
        sha256_hex: sha256_hex_bytes(&bytes),
        setup_commands: parse_worktree_toml_setup_commands(&String::from_utf8_lossy(&bytes)),
    })
}

const SETUP_KEYS: [&str; 4] = ["setup", "setup_commands", "init", "commands"];

fn push_toml_cmds(val: &toml::Value, out: &mut Vec<String>) {
    match val {
        toml::Value::String(s) if !s.trim().is_empty() => out.push(s.clone()),
        toml::Value::Array(arr) => arr.iter().for_each(|v| push_toml_cmds(v, out)),
        _ => {}
    }
}

pub fn parse_worktree_toml_setup_commands(raw: &str) -> Vec<String> {
    let mut cmds = Vec::new();
    let parsed = toml::from_str::<toml::Table>(raw).or_else(|_| {
        let (mut buf, mut in_arr) = (String::new(), false);
        for line in raw.lines() {
            let t = line.split('#').next().unwrap_or("").trim();
            if in_arr {
                buf.push_str(line);
                buf.push('\n');
                in_arr = !t.contains(']');
            } else if let Some((_, v)) = t
                .split_once('=')
                .filter(|(k, _)| SETUP_KEYS.contains(&k.trim()))
            {
                buf.push_str(line);
                buf.push('\n');
                in_arr = v.trim().starts_with('[') && !v.contains(']');
            }
        }
        toml::from_str::<toml::Table>(&buf)
    });
    if let Ok(tbl) = parsed {
        let mut seen = Vec::new();
        for key in raw
            .lines()
            .filter_map(|l| l.split('#').next()?.split_once('=').map(|(k, _)| k.trim()))
        {
            if SETUP_KEYS.contains(&key) && !seen.contains(&key) {
                if let Some(val) = tbl.get(key) {
                    push_toml_cmds(val, &mut cmds);
                    seen.push(key);
                }
            }
        }
    }
    cmds
}

pub fn sanitize_worktree_slug(raw: &str) -> String {
    let (mut out, mut dash) = (String::new(), false);
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            dash = false;
        } else if !dash && !out.is_empty() {
            out.push('-');
            dash = true;
        }
        if out.len() >= 24 {
            break;
        }
    }
    match out.trim_matches('-') {
        "" => "task".into(),
        t => t.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worktree_manifest_discovery_toml_parsing_trust_and_slugs() {
        let dir = std::env::temp_dir().join(format!("snaildock-wt-dom-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(discover_worktree_config_manifest(&dir).is_none());
        std::fs::create_dir_all(dir.join(".snaildock")).unwrap();
        std::fs::write(dir.join(".snaildock/worktree.toml"), "# setup\ninit = \"npm ci\"\nsetup = [\n  \"echo \\\"hi\\\"\",\n  'pnpm i',\n]\nignored = unquoted\n").unwrap();
        let m = discover_worktree_config_manifest(&dir).unwrap();
        assert_eq!(
            (m.setup_commands, m.sha256_hex.len()),
            (
                vec!["npm ci".into(), "echo \"hi\"".into(), "pnpm i".into()],
                64
            )
        );
        let mut tr = TrustedWorktreeConfigs::default();
        assert!(!tr.is_trusted("/repo", &m.sha256_hex));
        tr.mark_trusted("/repo", &m.sha256_hex);
        tr.mark_trusted("/repo", &m.sha256_hex);
        assert!(tr.is_trusted("/repo", &m.sha256_hex) && !tr.is_trusted("/repo", "other"));
        assert_cases! { sanitize_worktree_slug;
            "Fix Auth / Bug #42!" => "fix-auth-bug-42";
            "very-long-branch-slug-name-exceeding-limit" => "very-long-branch-slug-na";
            "中文标题" => "task";
        }
        let mut r = SessionWorktreeRecord::default();
        r.add_member("s1");
        r.add_member("s1");
        r.add_member("s2");
        r.remove_member("s1");
        assert_eq!(r.member_session_ids, vec!["s2"]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
