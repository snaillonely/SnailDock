use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use anyhow::Result;
use snaildock_adapters::{
    extract_handoff_fallback_context, extract_native_session_id,
    probe_session_telemetry_for_live_session_with_submit, resolve_session_transcript_path,
    scan_and_sync_usage_index, SessionTouchedFiles,
};
use snaildock_domain::{
    AgentAccount, AgentKind, HandoffScope, HookEnvelope, Language, OrchestrationWorkspaceMode,
    SessionState, SessionWorktreeRecord, TrustedWorktreeConfigs, WorktreeConfigManifest,
};
use snaildock_platform::sample_pty_process_trees;
use snaildock_storage::SnailDockStorage;
use parking_lot::Mutex;
use uuid::Uuid;

use crate::ctl_runtime::{PrApproveBgJob, PrApproveBgOutcome, PrApproveCleanupTask};
use crate::handoff::HandoffBgContext;
use crate::orchestration::{
    collect_local_pr_git_evidence, spawn_unix_ipc_server, spawn_unix_ipc_server_with_listener,
    IpcServerHandle,
};
use crate::session::{last_session_user_submit_epoch, BgProbeInput, BgProbeOutput};
use crate::worktree::{
    create_managed_worktree, execute_local_worktree_merge_with_options, git_current_branch,
    git_dirty_file_count, git_head_oid, git_repo_root, git_tree_oid, prepare_worktree_merge_plan,
    remove_managed_worktree, remove_readonly_snapshot_worktree, run_worktree_setup_commands,
    sync_worktree_rebase,
};
use crate::{broadcast_hub_wake, runtime_hub, SnailDockCoordinator};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilePreviewKind {
    Markdown,
    Json,
    Csv,
    Html,
    Code,
    Image,
    Svg,
    Video,
    Audio,
    Pdf,
    Binary,
}

#[derive(Debug, Clone)]
pub struct ProjectFileItem {
    pub rel_path: String,
    pub full_path: PathBuf,
    pub name: String,
    pub is_dir: bool,
    pub depth: usize,
    pub size_bytes: u64,
    pub kind: FilePreviewKind,
}

#[derive(Debug, Clone)]
pub struct GitChangeItem {
    pub status: String,
    pub rel_path: String,
    pub full_path: PathBuf,
}

type GitWinMap = HashMap<u64, (bool, bool)>;

fn git_win_pair() -> &'static (std::sync::Mutex<GitWinMap>, std::sync::Condvar) {
    static CELL: OnceLock<(std::sync::Mutex<GitWinMap>, std::sync::Condvar)> = OnceLock::new();
    CELL.get_or_init(|| {
        (
            std::sync::Mutex::new(HashMap::new()),
            std::sync::Condvar::new(),
        )
    })
}

pub(crate) fn update_git_window_activity(slot_id: u64, focused: bool, visible: bool) {
    let (lock, cv) = git_win_pair();
    if let Ok(mut map) = lock.lock() {
        let prev = map.insert(slot_id, (focused, visible));
        if prev.map_or(visible || focused, |(pf, pv)| {
            (!pv && visible) || (!pf && focused)
        }) {
            cv.notify_all();
        }
    }
}

pub(crate) fn remove_git_window_activity(slot_id: u64) {
    if let Ok(mut map) = git_win_pair().0.lock() {
        map.remove(&slot_id);
    }
}

pub(crate) fn current_git_window_activity() -> (bool, bool) {
    let Ok(m) = git_win_pair().0.lock() else {
        return (true, true);
    };
    if m.is_empty() {
        return (true, true);
    }
    (
        m.values().any(|&(f, v)| f && v),
        m.values().any(|&(_, v)| v),
    )
}

const ZSH_AUTOSUGGEST: &str = "# Bundled by SnailDock (snaildock-autosuggestions.zsh)\ntypeset -g _SNAILDOCK_AUTOSUGGEST_ACTIVE=1\n__snaildock_autosuggest_refresh() {\n  if [[ -z \"$BUFFER\" ]]; then POSTDISPLAY=\"\"; return; fi\n  local match; match=\"${history[(r)${BUFFER}*}\"\n  if [[ -n \"$match\" && \"$match\" != \"$BUFFER\" && \"$match\" == \"${BUFFER}\"* ]]; then\n    POSTDISPLAY=\"${match#${BUFFER}}\"; region_highlight=(\"${(@)region_highlight:#*fg=242*}\")\n    local s=${#BUFFER}; local e=$(( s + ${#POSTDISPLAY} )); region_highlight+=(\"$s $e fg=242\")\n  else POSTDISPLAY=\"\"; fi\n}\n__snaildock_autosuggest_self_insert() { zle .self-insert; __snaildock_autosuggest_refresh; }\n__snaildock_autosuggest_backward_delete() { zle .backward-delete-char; __snaildock_autosuggest_refresh; }\n__snaildock_autosuggest_forward_char() { if [[ -n \"$POSTDISPLAY\" && $CURSOR -eq ${#BUFFER} ]]; then BUFFER=\"${BUFFER}${POSTDISPLAY}\"; POSTDISPLAY=\"\"; CURSOR=${#BUFFER}; else zle .forward-char; fi; }\n__snaildock_autosuggest_end_of_line() { if [[ -n \"$POSTDISPLAY\" ]]; then BUFFER=\"${BUFFER}${POSTDISPLAY}\"; POSTDISPLAY=\"\"; CURSOR=${#BUFFER}; else zle .end-of-line; fi; }\n__snaildock_autosuggest_accept_line() { POSTDISPLAY=\"\"; zle .accept-line; }\nzle -N self-insert __snaildock_autosuggest_self_insert; zle -N backward-delete-char __snaildock_autosuggest_backward_delete; zle -N forward-char __snaildock_autosuggest_forward_char; zle -N end-of-line __snaildock_autosuggest_end_of_line; zle -N accept-line __snaildock_autosuggest_accept_line\n";
const ZSH_HIGHLIGHT: &str = "# Bundled by SnailDock (snaildock-syntax-highlighting.zsh)\ntypeset -g ZSH_HIGHLIGHT_VERSION=\"snaildock-bundled-1.0\"\n__snaildock_syntax_highlight() {\n  region_highlight=(\"${(@)region_highlight:#*fg=242}\"); local ghost_hl=()\n  if [[ -n \"$POSTDISPLAY\" ]]; then local gs=${#BUFFER}; local ge=$(( gs + ${#POSTDISPLAY} )); ghost_hl=(\"$gs $ge fg=242\"); fi\n  region_highlight=()\n  if [[ -n \"$BUFFER\" ]]; then\n    local first_word=\"${${(z)BUFFER}[1]}\"\n    if [[ -n \"$first_word\" ]]; then\n      local idx=${BUFFER[(i)$first_word]}; local s=$(( idx - 1 )); local e=$(( s + ${#first_word} ))\n      if whence -w \"$first_word\" >/dev/null 2>&1 || [[ -x \"$first_word\" ]]; then region_highlight+=(\"$s $e fg=114,bold\"); else region_highlight+=(\"$s $e fg=203\"); fi\n    fi\n  fi\n  region_highlight+=(\"${ghost_hl[@]}\")\n}\nautoload -Uz add-zle-hook-widget 2>/dev/null && { add-zle-hook-widget line-pre-redraw __snaildock_syntax_highlight 2>/dev/null || true; }\n";
const Z_FN: &str = "  z() {\n    if [ $# -eq 0 ]; then cd ~ || return; return; fi\n    if [ -d \"$1\" ]; then cd \"$1\" || return; return; fi\n    if [ -n \"$SNAILDOCK_HOOK_BIN\" ] && [ -x \"$SNAILDOCK_HOOK_BIN\" ]; then\n      local target; target=$(\"$SNAILDOCK_HOOK_BIN\" --frecency-query \"$*\")\n      if [ -n \"$target\" ] && [ -d \"$target\" ]; then cd \"$target\" || return; return; fi\n    fi\n    cd \"$1\" 2>/dev/null || printf \"z: no matching directory for '%s'\\n\" \"$*\" >&2\n  }";

pub(crate) fn prepare_shell_integration_dir(data_dir: &Path) -> Result<(PathBuf, PathBuf)> {
    let (zdir, bdir, pdir) = (
        data_dir.join("shell/zsh"),
        data_dir.join("shell/bash"),
        data_dir.join("shell/plugins"),
    );
    for d in [&zdir, &bdir, &pdir] {
        fs::create_dir_all(d)?;
    }
    let (as_p, hl_p) = (
        pdir.join("snaildock-autosuggestions.zsh"),
        pdir.join("snaildock-syntax-highlighting.zsh"),
    );
    fs::write(&as_p, ZSH_AUTOSUGGEST)?;
    fs::write(&hl_p, ZSH_HIGHLIGHT)?;
    let shim = |rc: &str| {
        format!(
            "# Managed by SnailDock (snaildock-runtime integration)\nif [ -n \"$SNAILDOCK_ORIG_ZDOTDIR\" ] && [ -f \"$SNAILDOCK_ORIG_ZDOTDIR/{rc}\" ]; then\n  ZDOTDIR=\"$SNAILDOCK_ORIG_ZDOTDIR\" source \"$SNAILDOCK_ORIG_ZDOTDIR/{rc}\"\nelif [ -f \"$HOME/{rc}\" ]; then\n  source \"$HOME/{rc}\"\nfi\n"
        )
    };
    let sh_q = |p: &Path| format!("'{}'", p.to_string_lossy().replace('\'', "'\\''"));
    let (sh_rc, as_d, hl_d) = (shim(".zshrc"), sh_q(&as_p), sh_q(&hl_p));
    let zshrc = format!(
        "{sh_rc}\nif [ -n \"$SNAILDOCK_ORIG_ZDOTDIR\" ]; then export ZDOTDIR=\"$SNAILDOCK_ORIG_ZDOTDIR\"; else unset ZDOTDIR; fi\n__snaildock_osc7_pwd() {{ printf '\\033]7;file://%s%s\\007' \"${{HOST:-localhost}}\" \"$PWD\"; }}\n__snaildock_precmd() {{ local ec=$?; printf '\\033]133;D;%s\\007\\033]133;A\\007' \"$ec\"; __snaildock_osc7_pwd; }}\n__snaildock_preexec() {{ printf '\\033]133;C\\007'; }}\nautoload -Uz add-zsh-hook 2>/dev/null && {{ add-zsh-hook precmd __snaildock_precmd; add-zsh-hook preexec __snaildock_preexec; }}\nif [ \"$SNAILDOCK_SHELL_JUMP_ENABLED\" = \"1\" ] && ! typeset -f z >/dev/null 2>&1; then\n{Z_FN}\nfi\nif [ \"$SNAILDOCK_SHELL_EZA_ENABLED\" = \"1\" ] && command -v eza >/dev/null 2>&1; then alias ls='eza --icons=auto'; alias ll='eza -lh --icons=auto --git'; fi\nif [ \"${{SNAILDOCK_SHELL_PLUGINS_ENABLED:-1}}\" = \"1\" ]; then\n  case \",${{SNAILDOCK_DISABLED_ZSH_PLUGINS:-}},\" in *,autosuggestions,*) ;; *) if ! typeset -f _zsh_autosuggest_start >/dev/null 2>&1; then for _p in /opt/homebrew/share/zsh-autosuggestions/zsh-autosuggestions.zsh /usr/local/share/zsh-autosuggestions/zsh-autosuggestions.zsh {as_d}; do [ -f \"$_p\" ] && source \"$_p\" && break; done; fi ;; esac\n  case \",${{SNAILDOCK_DISABLED_ZSH_PLUGINS:-}},\" in *,syntax-highlighting,*) ;; *) if [ -z \"${{ZSH_HIGHLIGHT_VERSION:-}}\" ]; then for _p in /opt/homebrew/share/zsh-syntax-highlighting/zsh-syntax-highlighting.zsh /usr/local/share/zsh-syntax-highlighting/zsh-syntax-highlighting.zsh {hl_d}; do [ -f \"$_p\" ] && source \"$_p\" && break; done; fi ;; esac\nfi\n"
    );
    let bashrc = format!(
        "# Managed by SnailDock (Bash OSC 7 + OSC 133 + z integration)\n[ -f /etc/profile ] && source /etc/profile\nif [ -f \"$HOME/.bash_profile\" ]; then source \"$HOME/.bash_profile\"; elif [ -f \"$HOME/.bashrc\" ]; then source \"$HOME/.bashrc\"; fi\n__snaildock_bash_prompt_cmd() {{ local ec=$?; printf '\\033]133;D;%s\\007\\033]133;A\\007\\033]7;file://%s%s\\007' \"$ec\" \"${{HOSTNAME:-localhost}}\" \"$PWD\"; }}\nPROMPT_COMMAND=\"__snaildock_bash_prompt_cmd${{PROMPT_COMMAND:+;$PROMPT_COMMAND}}\"\nPS0='\\[\\e]133;C\\a\\]'\nif [ \"$SNAILDOCK_SHELL_JUMP_ENABLED\" = \"1\" ] && ! declare -F z >/dev/null 2>&1; then\n{Z_FN}\nfi\n"
    );
    let bashrc_path = bdir.join("bash.rc");
    fs::write(zdir.join(".zshenv"), shim(".zshenv"))?;
    fs::write(zdir.join(".zprofile"), shim(".zprofile"))?;
    fs::write(zdir.join(".zshrc"), zshrc)?;
    fs::write(&bashrc_path, bashrc)?;
    Ok((zdir, bashrc_path))
}

fn handle_hook_ipc_stream(stream: std::os::unix::net::UnixStream, queue: &Mutex<Vec<HookEnvelope>>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut pushed = false;
    let reader = BufReader::new(stream.take(1024 * 1024 + 1));
    for line in reader.lines().take(8).map_while(Result::ok) {
        if line.len() > 1024 * 1024 {
            break;
        }
        if let Ok(env) = serde_json::from_str::<HookEnvelope>(&line) {
            queue.lock().push(env);
            pushed = true;
        }
    }
    if pushed {
        let wakers = runtime_hub().lock().window_wakers.clone();
        broadcast_hub_wake(&wakers, None);
    }
}

pub(crate) fn start_hook_socket_server(
    sock: &Path,
    queue: Arc<Mutex<Vec<HookEnvelope>>>,
) -> std::io::Result<IpcServerHandle> {
    spawn_unix_ipc_server(
        "snaildock-hook-ipc-server",
        sock.to_path_buf(),
        48,
        move |stream| handle_hook_ipc_stream(stream, &queue),
    )
}

pub(crate) fn start_hook_socket_server_with_listener(
    listener: std::os::unix::net::UnixListener,
    sock: &Path,
    start_paused: bool,
    queue: Arc<Mutex<Vec<HookEnvelope>>>,
) -> std::io::Result<IpcServerHandle> {
    spawn_unix_ipc_server_with_listener(
        "snaildock-hook-ipc-server",
        listener,
        sock.to_path_buf(),
        48,
        start_paused,
        move |stream| handle_hook_ipc_stream(stream, &queue),
    )
}

fn poll_git_projects(
    projects: Vec<String>,
) -> HashMap<String, (Option<String>, usize, usize, usize)> {
    let (mut roots, mut by_proj) = (HashMap::<PathBuf, Vec<String>>::new(), HashMap::new());
    for proj in projects {
        if let Some(root) = Path::new(&proj)
            .ancestors()
            .find(|p| p.join(".git").exists())
        {
            roots.entry(root.to_path_buf()).or_default().push(proj);
        } else {
            by_proj.insert(proj, Default::default());
        }
    }
    let paths: Vec<_> = roots.into_iter().collect();
    for batch in paths.chunks(4) {
        std::thread::scope(|sc| {
            let jobs: Vec<_> = batch
                .iter()
                .map(|(r, ps)| sc.spawn(move || (ps, inspect_git_summary_full(r))))
                .collect();
            for j in jobs {
                if let Ok((ps, st)) = j.join() {
                    for p in ps {
                        by_proj.insert(p.clone(), st.clone());
                    }
                }
            }
        });
    }
    by_proj
}

pub(crate) fn sample_bg_telemetry(req: &BgProbeInput) -> BgProbeOutput {
    let pids: Vec<i32> = req
        .sessions
        .iter()
        .filter(|s| !s.pty_exited && s.pty_pid > 0)
        .map(|s| s.pty_pid)
        .collect();
    let proc_trees = sample_pty_process_trees(&pids);
    let mut telemetry_by_session = HashMap::new();
    let mut invalidated_session_ids = HashSet::new();
    let mut claimed: HashSet<String> = HashSet::new();
    let mut subagent_ids: HashSet<String> = HashSet::new();
    let mut bound_specs = Vec::new();
    let mut unbound_specs = Vec::new();
    for s in req.sessions.iter().filter(|s| !s.pty_exited) {
        let pt = proc_trees.get(&s.pty_pid);
        let Some(kind) = s.eff_kind.or_else(|| pt.and_then(|p| p.detected_agent)) else {
            continue;
        };
        let proj = pt
            .and_then(|p| p.agent_cwd.as_deref())
            .unwrap_or(&s.project_path);
        let resume_id = pt.and_then(|p| p.agent_resume_id.as_deref());
        let bound = s.bound_native_id.as_deref().or(resume_id);
        let sub_ep = s
            .last_user_submit_epoch
            .max(last_session_user_submit_epoch(&s.session_id));
        if let Some(tgt) = bound.filter(|x| !x.is_empty()) {
            bound_specs.push((s, pt, kind, proj, tgt, resume_id.is_some(), sub_ep));
        } else {
            unbound_specs.push((s, pt, kind, proj, sub_ep));
        }
    }
    // Sort bound sessions so explicit `--resume` or sessions with prior prompts/submits claim
    // ownership before any promptless duplicate binding.
    bound_specs.sort_by_key(|(s, _, _, _, _, has_res, sub_ep)| {
        std::cmp::Reverse((
            *has_res || s.explicit_resume,
            s.has_prior_prompts,
            *sub_ep > 0,
            -s.created_at,
        ))
    });
    let mut owner_by_nid: HashMap<String, String> = HashMap::new();
    let mut bound_results = Vec::with_capacity(bound_specs.len());
    let mut extra_excluded: HashMap<String, String> = HashMap::new();
    for (s, pt, kind, proj, tgt, has_res, sub_ep) in bound_specs {
        let explicit = s.explicit_resume || (s.is_shell_origin && has_res);
        if owner_by_nid.contains_key(tgt) && !explicit && !s.has_prior_prompts && sub_ep <= 0 {
            invalidated_session_ids.insert(s.session_id.clone());
            continue;
        }
        claimed.insert(tgt.to_string());
        owner_by_nid
            .entry(tgt.to_string())
            .or_insert_with(|| s.session_id.clone());
        let min_mod = if s.is_shell_origin {
            pt.and_then(|p| p.agent_started_epoch)
                .unwrap_or(s.created_at)
                .saturating_sub(5)
        } else {
            s.created_at - 3
        };
        let unbound_sib = unbound_specs.iter().any(|(o, _, ok, op, o_sub)| {
            o.session_id != s.session_id
                && *ok == kind
                && *op == proj
                && (o.can_auto_bind_transcript || o.is_shell_origin || *o_sub > 0)
        });
        let (excl, bases) = match s.pending_baseline {
            Some(ref pend) => {
                let (mut e, b) = pend.resolve();
                if !s.excluded_native_ids.is_empty() {
                    let mut m = (*e).clone();
                    m.extend(s.excluded_native_ids.iter().cloned());
                    e = Arc::new(m);
                }
                (e, s.shell_baseline_mtimes.clone().or(b))
            }
            None => (
                Arc::clone(&s.excluded_native_ids),
                s.shell_baseline_mtimes.clone(),
            ),
        };
        let active_hint = s.pty_active_hint && !unbound_sib;
        if let Some(t) = probe_session_telemetry_for_live_session_with_submit(
            kind,
            proj,
            s.account_config_dir.as_deref(),
            Some(tgt),
            &excl,
            &claimed,
            bases.as_deref(),
            min_mod,
            active_hint,
            sub_ep,
        ) {
            if !t.native_session_id.is_empty() {
                claimed.insert(t.native_session_id.clone());
            }
            for sub in &t.subagent_session_ids {
                claimed.insert(sub.clone());
                subagent_ids.insert(sub.clone());
            }
            bound_results.push((s, pt, kind, proj, explicit, sub_ep, t));
        }
    }
    for (s, pt, kind, proj, explicit, sub_ep, t) in bound_results {
        let poisoned_sub =
            !explicit && (t.is_subagent_transcript || subagent_ids.contains(&t.native_session_id));
        if poisoned_sub {
            extra_excluded.insert(s.session_id.clone(), t.native_session_id);
            invalidated_session_ids.insert(s.session_id.clone());
            unbound_specs.push((s, pt, kind, proj, sub_ep));
        } else {
            telemetry_by_session.insert(s.session_id.clone(), t);
        }
    }
    // Sort unbound sessions by most recent submit first so the session where the user actually
    // pressed Enter claims its new transcript before any older unbound sibling.
    unbound_specs.sort_by_key(|(s, _, _, _, sub_ep)| std::cmp::Reverse((*sub_ep, s.created_at)));
    for (s, pt, kind, proj, sub_ep) in unbound_specs {
        let (mut excl, bases) = match s.pending_baseline {
            Some(ref pend) => {
                let (mut e, b) = pend.resolve();
                if !s.excluded_native_ids.is_empty() {
                    let mut m = (*e).clone();
                    m.extend(s.excluded_native_ids.iter().cloned());
                    e = Arc::new(m);
                }
                (e, s.shell_baseline_mtimes.clone().or(b))
            }
            None => (
                Arc::clone(&s.excluded_native_ids),
                s.shell_baseline_mtimes.clone(),
            ),
        };
        if let Some(bad) = extra_excluded.get(&s.session_id) {
            let mut m = (*excl).clone();
            m.insert(bad.clone());
            excl = Arc::new(m);
        }
        let can_bind = s.can_auto_bind_transcript || s.is_shell_origin || sub_ep > 0;
        if !can_bind {
            continue;
        }
        let min_mod = if s.is_shell_origin {
            pt.and_then(|p| p.agent_started_epoch)
                .unwrap_or(s.created_at)
                .saturating_sub(5)
        } else {
            s.created_at.max(sub_ep).saturating_sub(3)
        };
        if let Some(t) = probe_session_telemetry_for_live_session_with_submit(
            kind,
            proj,
            s.account_config_dir.as_deref(),
            None,
            &excl,
            &claimed,
            bases.as_deref(),
            min_mod,
            false,
            sub_ep,
        ) {
            if !t.native_session_id.is_empty() {
                claimed.insert(t.native_session_id.clone());
            }
            for sub in &t.subagent_session_ids {
                claimed.insert(sub.clone());
            }
            invalidated_session_ids.remove(&s.session_id);
            telemetry_by_session.insert(s.session_id.clone(), t);
        }
    }
    BgProbeOutput {
        proc_trees,
        telemetry_by_session,
        invalidated_session_ids,
        ..Default::default()
    }
}

pub(crate) fn start_background_telemetry_worker(
    bg_in: Arc<Mutex<BgProbeInput>>,
    bg_out: Arc<Mutex<Option<BgProbeOutput>>>,
) {
    let (gi, go) = (Arc::clone(&bg_in), Arc::clone(&bg_out));
    let _ = std::thread::Builder::new()
        .name("snaildock-git-status".into())
        .spawn(move || {
            std::thread::sleep(Duration::from_millis(250));
            loop {
                let (lock, cv) = git_win_pair();
                if let Ok(mut m) = lock.lock() {
                    while !m.is_empty() && !m.values().any(|&(_, v)| v) {
                        m = cv.wait(m).unwrap_or_else(|e| e.into_inner());
                    }
                }
                let by_proj = poll_git_projects(gi.lock().project_paths.clone());
                if !by_proj.is_empty() {
                    go.lock()
                        .get_or_insert_with(Default::default)
                        .git_by_project = by_proj;
                }
                let (foc, vis) = current_git_window_activity();
                let iv = Duration::from_secs(if !vis {
                    60
                } else if foc {
                    5
                } else {
                    20
                });
                if let Ok(m) = lock.lock() {
                    let _ =
                        cv.wait_timeout_while(m, iv, |x| foc || !x.values().any(|&(f, v)| f && v));
                } else {
                    std::thread::sleep(iv);
                }
            }
        });
    let _ = std::thread::Builder::new()
        .name("snaildock-bg-telemetry".into())
        .spawn(move || {
            std::thread::sleep(Duration::from_millis(250));
            loop {
                let req = bg_in.lock().clone();
                let sampled = sample_bg_telemetry(&req);
                {
                    let mut out = bg_out.lock();
                    let b = out.get_or_insert_with(Default::default);
                    b.proc_trees = sampled.proc_trees;
                    b.telemetry_by_session = sampled.telemetry_by_session;
                    b.invalidated_session_ids = sampled.invalidated_session_ids;
                }
                let wakers = runtime_hub().lock().window_wakers.clone();
                broadcast_hub_wake(&wakers, None);
                std::thread::sleep(Duration::from_millis(1500));
            }
        });
}

pub(crate) fn trigger_background_usage_scan(
    storage: Arc<SnailDockStorage>,
    accounts: Vec<AgentAccount>,
    extra_roots: Vec<String>,
    syncing: Arc<AtomicBool>,
) {
    let guard = crate::BoolGuard(syncing, Ordering::SeqCst);
    let _ = std::thread::Builder::new()
        .name("snaildock-usage-indexer".into())
        .spawn(move || {
            let _guard = guard;
            let _ = scan_and_sync_usage_index(&storage, &accounts, &extra_roots);
        });
}

pub fn inspect_git_summary(dir: &Path) -> (Option<String>, usize) {
    let (b, d, _, _) = inspect_git_summary_full(dir);
    (b, d)
}

fn resolve_rel(base: &Path, raw: &str) -> PathBuf {
    let rp = PathBuf::from(raw);
    if rp.is_absolute() {
        rp
    } else {
        base.join(rp)
    }
}

fn read_trim(p: PathBuf) -> Option<String> {
    fs::read_to_string(p)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub(crate) fn inspect_git_repo_branch_head_fast(dir: &Path) -> Option<(String, String, String)> {
    let (root, gdir) = dir.ancestors().take(32).find_map(|p| {
        let dot = p.join(".git");
        if dot.is_dir() {
            return Some((p.to_path_buf(), dot));
        }
        let raw = dot
            .is_file()
            .then(|| read_trim(dot))??
            .strip_prefix("gitdir:")?
            .trim()
            .to_string();
        let res = resolve_rel(p, &raw);
        res.is_dir().then(|| (p.to_path_buf(), res))
    })?;
    let cdir =
        read_trim(gdir.join("commondir")).map_or_else(|| gdir.clone(), |r| resolve_rel(&gdir, &r));
    let head = read_trim(gdir.join("HEAD"))?;
    let canon = || {
        fs::canonicalize(&root)
            .unwrap_or_else(|_| root.clone())
            .to_string_lossy()
            .into_owned()
    };
    let (branch, oid) = if let Some(rname) = head.strip_prefix("ref:").map(str::trim) {
        let br = rname
            .strip_prefix("refs/heads/")
            .unwrap_or("HEAD")
            .to_string();
        let oid = read_trim(gdir.join(rname))
            .or_else(|| read_trim(cdir.join(rname)))
            .or_else(|| {
                fs::read_to_string(cdir.join("packed-refs"))
                    .ok()?
                    .lines()
                    .find_map(|l| {
                        let l = l.trim();
                        if l.is_empty() || l.starts_with(['#', '^']) {
                            return None;
                        }
                        let mut p = l.split_whitespace();
                        let o = p.next()?;
                        (p.next()? == rname).then(|| o.to_string())
                    })
            });
        match oid {
            Some(o) => (br, o),
            None => {
                return (!cdir.join("reftable").is_dir() && !gdir.join("reftable").is_dir())
                    .then(|| (canon(), br, String::new()));
            }
        }
    } else {
        ("HEAD".into(), head)
    };
    (oid.len() >= 12 && oid.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| (canon(), branch, oid.to_ascii_lowercase()))
}

pub(crate) fn inspect_git_head_oid_fast(dir: &Path) -> Option<String> {
    inspect_git_repo_branch_head_fast(dir)
        .and_then(|(_, _, o)| (o.len() >= 12).then(|| o[..12].to_string()))
}

pub(crate) fn collect_handoff_bg_context(
    agent: AgentKind,
    root: &str,
    acct_dir: Option<&str>,
    nid: Option<&str>,
    base_oid: Option<&str>,
    scope: HandoffScope,
    need_fb: bool,
) -> HandoffBgContext {
    let (mp, mpc, mrc) = match scope {
        HandoffScope::RecentRecommended => (6, 400, 1000),
        HandoffScope::FullSession => (16, 700, 1800),
    };
    let transcript_path =
        nid.and_then(|id| resolve_session_transcript_path(agent, root, acct_dir, id));
    let fallback_ctx = need_fb
        .then(|| {
            nid.map(|id| extract_handoff_fallback_context(agent, root, acct_dir, id, mp, mpc, mrc))
        })
        .flatten()
        .unwrap_or_default();
    let wp = Path::new(root);
    HandoffBgContext {
        transcript_path,
        fallback_ctx,
        changes: list_git_changes(wp),
        branch_disp: inspect_git_summary(wp)
            .0
            .unwrap_or_else(|| "detached".into()),
        stage_commits: list_stage_commits(wp, base_oid),
    }
}

pub fn load_local_pr_diff_from_data_dir_checked(
    data_dir: &Path,
    inline_diff: &str,
    artifact_path: Option<&str>,
) -> std::io::Result<String> {
    if !inline_diff.is_empty() {
        return Ok(inline_diff.into());
    }
    match artifact_path {
        Some(rel) => SnailDockStorage::read_orchestration_pr_diff_from_data_dir(data_dir, rel)
            .map(|o| o.unwrap_or_default()),
        None => Ok(String::new()),
    }
}

pub fn prepare_new_worktree_in_background(
    data_dir: &Path,
    repo_path: &str,
    slug: &str,
    base_branch: Option<&str>,
    trusted: &TrustedWorktreeConfigs,
) -> Result<
    (
        String,
        SessionWorktreeRecord,
        Option<WorktreeConfigManifest>,
        usize,
    ),
    String,
> {
    let root = git_repo_root(Path::new(repo_path))?;
    let dirty = git_dirty_file_count(&root);
    let sid = format!("sess_{}", Uuid::new_v4().simple());
    let rec = create_managed_worktree(data_dir, &root, slug, base_branch, &sid)?;
    let untrusted = snaildock_domain::discover_worktree_config_manifest(&root).and_then(|m| {
        if trusted.is_trusted(&rec.repo_root, &m.sha256_hex) {
            let _ = run_worktree_setup_commands(Path::new(&rec.worktree_path), &m.setup_commands);
            None
        } else {
            (!m.setup_commands.is_empty()).then_some(m)
        }
    });
    Ok((sid, rec, untrusted, dirty))
}

fn execute_pr_approve_inner(job: &PrApproveBgJob) -> Result<PrApproveBgOutcome, String> {
    if job.workspace_mode == OrchestrationWorkspaceMode::InheritReadOnly {
        return Ok(PrApproveBgOutcome::Merged {
            merged_head: String::new(),
            updated_wt: None,
        });
    }
    let mut wt = job
        .wt_record
        .clone()
        .ok_or_else(|| format!("步骤 {} 缺少关联 Worktree 记录", job.step_id))?;
    let wtp = PathBuf::from(&wt.worktree_path);
    let br = git_current_branch(&wtp)?;
    if br != job.pr_branch_name {
        return Err(format!(
            "Worktree 当前分支 `{br}` 与审查分支 `{}` 不一致，已中止合入",
            job.pr_branch_name
        ));
    }
    let head = git_head_oid(&wtp)?;
    let drift = |err_msg: String, board_msg: String| {
        Ok(match collect_local_pr_git_evidence(&wtp, &job.base_head) {
            Ok((new_head, files, stat, diff)) => PrApproveBgOutcome::DriftRefreshed {
                err_msg,
                board_msg,
                new_head,
                files,
                stat,
                diff,
            },
            Err(_) => PrApproveBgOutcome::Failed(err_msg),
        })
    };
    if head != job.pr_head_commit {
        let (so, sn) = (
            &job.pr_head_commit[..job.pr_head_commit.len().min(7)],
            &head[..head.len().min(7)],
        );
        return drift(
            format!(
                "版本漂移：审批版本 `{so}` 与当前 Worktree HEAD `{sn}` 不一致，已刷新 PR 证据，请复审后再批准"
            ),
            format!(
                "PR {} 审批时检测到新提交（{so} -> {sn}），已自动刷新 Diff 证据，请复审后再批准",
                job.pr_id
            ),
        );
    }
    let check_plan = |w: &SessionWorktreeRecord, stage: &str| {
        let p = prepare_worktree_merge_plan(
            w,
            job.running_companions.clone(),
            job.listening_ports.clone(),
            job.unsaved_drafts.clone(),
        )?;
        if let Some(m) = SnailDockCoordinator::format_hard_merge_blockers_inner(&p.blockers) {
            return Err(format!("{stage}未通过，已中止合入：{m}"));
        }
        Ok(p)
    };
    let plan = check_plan(&wt, "合入预检")?;
    if plan.ahead_commits == 0 {
        return Err("当前 PR 分支相对目标分支没有可合入的新提交".into());
    }
    let rev_tree = git_tree_oid(&wtp, &job.pr_head_commit)?;
    let mut mhead = job.pr_head_commit.clone();
    if plan.behind_commits > 0 {
        let rb = sync_worktree_rebase(&mut wt)?;
        if git_tree_oid(&wtp, &rb)? != rev_tree {
            return drift(
                "变基同步上游后最终代码树发生变化，已刷新 PR Diff 证据，请复审后再批准".into(),
                format!(
                    "PR {} 变基同步上游后最终代码树发生变化，已刷新 Diff 证据，请复审后再批准",
                    job.pr_id
                ),
            );
        }
        mhead = rb;
    }
    let fresh = check_plan(&wt, "合入前复检")?;
    let mode = job.strategy.unwrap_or(fresh.recommended_mode);
    let msg = format!("feat(pr): {} — {}", job.pr_title, job.comment.trim());
    let (merged_head, _) =
        execute_local_worktree_merge_with_options(&mut wt, mode, &msg, Some(&mhead), false)?;
    Ok(PrApproveBgOutcome::Merged {
        merged_head,
        updated_wt: Some(Box::new(wt)),
    })
}

pub fn execute_pr_approve_git_bg(job: &PrApproveBgJob) -> PrApproveBgOutcome {
    execute_pr_approve_inner(job).unwrap_or_else(PrApproveBgOutcome::Failed)
}

pub fn run_pr_approve_cleanup_bg(task: PrApproveCleanupTask) -> Result<(), String> {
    match task {
        PrApproveCleanupTask::None => Ok(()),
        PrApproveCleanupTask::RemoveWorktree { mut wt } => remove_managed_worktree(&mut wt, true),
        PrApproveCleanupTask::RemoveReadOnlySnapshot { repo_root, ro_path } => {
            remove_readonly_snapshot_worktree(Path::new(&repo_root), Path::new(&ro_path))
        }
    }
}

pub fn inspect_git_head_oid(dir: &Path) -> Option<String> {
    if let Some(oid) = inspect_git_head_oid_fast(dir) {
        return Some(oid);
    }
    let reftable = dir
        .ancestors()
        .take(32)
        .find(|p| p.join(".git").exists())
        .is_some_and(|p| p.join(".git/reftable").is_dir());
    reftable.then(|| {
        git_ro_str(dir, &["rev-parse", "--short=12", "HEAD"])
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    })?
}

pub(crate) fn git_probe_output(cmd: &mut Command) -> std::io::Result<Output> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    std::thread::scope(|sc| {
        let mut pipe = child.stdout.take().unwrap();
        let rdr = sc.spawn(move || {
            let mut b = Vec::new();
            pipe.read_to_end(&mut b).map(|_| b)
        });
        let deadline = Instant::now() + Duration::from_secs(4);
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    return Ok(Output {
                        status,
                        stdout: rdr.join().unwrap()?,
                        stderr: Vec::new(),
                    });
                }
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(15))
                }
                res => {
                    let _ = child.kill();
                    let _ = child.wait();
                    res?;
                    return Err(std::io::ErrorKind::TimedOut.into());
                }
            }
        }
    })
}

pub(crate) fn git_readonly_cmd(dir: &Path) -> Command {
    let mut cmd = Command::new("/usr/bin/git");
    cmd.arg("-C")
        .arg(dir)
        .args(["--no-optional-locks", "-c", "core.fsmonitor=false"]);
    cmd
}

fn git_ro_str(dir: &Path, args: &[&str]) -> Option<String> {
    let o = git_probe_output(git_readonly_cmd(dir).args(args)).ok()?;
    o.status
        .success()
        .then(|| String::from_utf8_lossy(&o.stdout).into_owned())
}

fn extract_v2_path(rec: &[u8]) -> Option<&[u8]> {
    if let Some(p) = rec.strip_prefix(b"? ") {
        return Some(p);
    }
    let skip = match rec.get(..2) {
        Some(b"1 ") => 8,
        Some(b"2 ") => 9,
        Some(b"u ") => 10,
        _ => return None,
    };
    let mut rem = rec;
    for _ in 0..skip {
        rem = &rem[rem.iter().position(|&b| b == b' ')? + 1..];
    }
    (!rem.is_empty()).then_some(rem)
}

pub fn inspect_git_summary_full(dir: &Path) -> (Option<String>, usize, usize, usize) {
    let Some(root) = dir.ancestors().find(|p| p.join(".git").exists()) else {
        return (None, 0, 0, 0);
    };
    let args = [
        "status",
        "--porcelain=v2",
        "--branch",
        "--no-ahead-behind",
        "--no-renames",
        "-unormal",
        "-z",
    ];
    let Ok(out) = git_probe_output(git_readonly_cmd(root).args(args)) else {
        return (None, 0, 0, 0);
    };
    let (mut branch, mut dirty, mut parsed) = (None, 0usize, true);
    let (mut untracked, mut paths) = (Vec::new(), Vec::new());
    for rec in out.stdout.split(|&b| b == 0).filter(|r| !r.is_empty()) {
        if let Some(h) = rec.strip_prefix(b"# branch.head ") {
            branch = Some(if h == b"(detached)" {
                "HEAD".into()
            } else {
                String::from_utf8_lossy(h).into_owned()
            });
        } else if !rec.starts_with(b"#") {
            dirty += 1;
            if let Some(p) = rec.strip_prefix(b"? ").filter(|_| untracked.len() < 12) {
                untracked.push(std::ffi::OsStr::from_bytes(p));
            }
            if dirty <= 256 {
                if let Some(rel) = extract_v2_path(rec) {
                    paths.push(std::ffi::OsStr::from_bytes(rel));
                } else {
                    parsed = false;
                }
            } else {
                parsed = false;
            }
        }
    }
    type GitDiffStatCache = HashMap<PathBuf, (u64, usize, usize)>;
    static CACHE: OnceLock<Mutex<GitDiffStatCache>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    if dirty == 0 {
        cache.lock().remove(root);
        return (branch, 0, 0, 0);
    }
    let sig = parsed.then(|| {
        let mix = |h: &mut u64, bs: &[u8]| {
            for &b in bs {
                *h = (*h ^ b as u64).wrapping_mul(0x100000001b3);
            }
        };
        let mut h = 0xcbf29ce484222325u64;
        if let Some(oid) = inspect_git_head_oid_fast(root) {
            mix(&mut h, oid.as_bytes());
        }
        mix(&mut h, &out.stdout);
        for rel in &paths {
            if let Ok(m) = fs::symlink_metadata(root.join(rel)) {
                for v in [1u64, m.len(), m.mtime() as u64, m.mtime_nsec() as u64] {
                    mix(&mut h, &v.to_le_bytes());
                }
            } else {
                mix(&mut h, &0u64.to_le_bytes());
            }
        }
        h
    });
    if let Some(h) = sig {
        if let Some(&(ch, ca, cd)) = cache.lock().get(root) {
            if ch == h {
                return (branch, dirty, ca, cd);
            }
        }
    }
    let (mut added, mut deleted) = (0usize, 0usize);
    let ns = git_ro_str(root, &["diff", "HEAD", "--no-renames", "--numstat"])
        .or_else(|| git_ro_str(root, &["diff", "--no-renames", "--numstat"]));
    if let Some(ns) = ns {
        for line in ns.lines() {
            let mut p = line.split_whitespace();
            if let (Some(a), Some(d)) = (p.next(), p.next()) {
                added += a.parse::<usize>().unwrap_or(0);
                deleted += d.parse::<usize>().unwrap_or(0);
            }
        }
    }
    for rel in untracked {
        let fp = root.join(rel);
        if fs::symlink_metadata(&fp).is_ok_and(|m| m.is_file() && m.len() <= 256 * 1024) {
            if let Ok(txt) = fs::read_to_string(&fp) {
                added += txt.lines().count();
            }
        }
    }
    if let Some(h) = sig {
        let mut g = cache.lock();
        if g.len() > 128 {
            g.clear();
        }
        g.insert(root.to_path_buf(), (h, added, deleted));
    }
    (branch, dirty, added, deleted)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewAttributionMode {
    SessionScoped { excluded_unrelated: usize },
    ShellHeuristic { excluded_unrelated: usize },
    WorkspaceFallback { reason: String },
}

#[derive(Debug, Clone)]
pub struct ReviewAttributionSummary {
    pub mode: ReviewAttributionMode,
    pub changes: Vec<GitChangeItem>,
    pub truncated_8mb: bool,
}

impl ReviewAttributionSummary {
    pub fn heading(&self) -> String {
        let n = self.changes.len();
        let (title, scope) = match &self.mode {
            ReviewAttributionMode::SessionScoped { .. } => {
                ("本会话触达的未提交变更", format!("共 {n} 个文件"))
            }
            ReviewAttributionMode::ShellHeuristic { .. } => {
                ("Shell 线索归属的未提交变更候选", format!("共 {n} 个文件"))
            }
            ReviewAttributionMode::WorkspaceFallback { .. } => {
                ("当前工作区未提交变更", format!("整仓回退覆盖 {n} 个文件"))
            }
        };
        format!("{title}（{scope}，请结合 `git diff` 逐行核验）")
    }

    pub fn disclosure_note(&self) -> Option<String> {
        let mut parts = Vec::new();
        match &self.mode {
            ReviewAttributionMode::SessionScoped { excluded_unrelated: n } if *n > 0 => parts.push(format!("> Note: Automatically scoped to this session's activity; **{n}** unrelated working-tree change(s) in the same repo were excluded.")),
            ReviewAttributionMode::ShellHeuristic { excluded_unrelated: n } => parts.push(format!("> Note: Shell-attributed working-tree candidates (no structured file-edit tool calls; filtered by command path hints; **{n}** unrelated change(s) excluded).")),
            ReviewAttributionMode::WorkspaceFallback { reason } => parts.push(format!("> Note: Working-tree fallback ({reason}); inspect diffs carefully for unrelated local edits.")),
            _ => {}
        }
        if self.truncated_8mb {
            parts.push("> Note: Source transcript exceeded 8 MiB; attribution scanned the most recent 8 MiB tail window.".into());
        }
        (!parts.is_empty()).then(|| parts.join("\n"))
    }

    pub fn fallback_reason(&self) -> Option<String> {
        match &self.mode {
            ReviewAttributionMode::WorkspaceFallback { reason } => Some(reason.clone()),
            _ => None,
        }
    }
}

pub fn attribute_review_git_changes(
    all: &[GitChangeItem],
    touched: &SessionTouchedFiles,
) -> ReviewAttributionSummary {
    use ReviewAttributionMode as M;
    let mk = |mode, changes| ReviewAttributionSummary {
        mode,
        changes,
        truncated_8mb: touched.truncated_8mb,
    };
    if all.is_empty() {
        return mk(
            M::SessionScoped {
                excluded_unrelated: 0,
            },
            Vec::new(),
        );
    }
    for (set, is_shell) in [
        (&touched.structured_paths, false),
        (&touched.shell_hint_paths, true),
    ] {
        if set.is_empty() {
            continue;
        }
        let scoped: Vec<_> = all
            .iter()
            .filter(|c| {
                let rel = c.rel_path.trim_start_matches("./");
                set.contains(rel) || set.iter().any(|p| rel.ends_with(p) || p.ends_with(rel))
            })
            .cloned()
            .collect();
        if !scoped.is_empty() {
            let ex = all.len().saturating_sub(scoped.len());
            let mode = if is_shell {
                M::ShellHeuristic {
                    excluded_unrelated: ex,
                }
            } else {
                M::SessionScoped {
                    excluded_unrelated: ex,
                }
            };
            return mk(mode, scoped);
        }
    }
    let pre = if !touched.transcript_available {
        "source transcript unavailable"
    } else {
        "no direct file-edit overlap with git status"
    };
    let reason = format!("{pre}; workspace fallback covering {} file(s)", all.len());
    mk(M::WorkspaceFallback { reason }, all.to_vec())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewParentDeliveryGuard {
    ReadyToInject,
    Busy,
    NotReady,
}

pub fn is_review_state_terminal(state: &SessionState) -> bool {
    matches!(state, SessionState::Done | SessionState::WaitingInput)
}

pub fn is_review_report_finalized(state: &SessionState, findings: Option<&str>) -> bool {
    is_review_state_terminal(state) && findings.is_some_and(|s| !s.trim().is_empty())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewSendBackOutcome {
    InjectedToParent {
        parent_id: String,
        in_other_window: bool,
    },
    ParentBusyCopied {
        parent_id: String,
        prompt: String,
    },
    ParentNotReadyCopied {
        parent_id: String,
        in_other_window: bool,
        prompt: String,
    },
    ParentDeletedCopied {
        prompt: String,
    },
    ReviewInProgress,
    ParentNotFound,
}

pub fn evaluate_review_send_back_guard(state: &SessionState) -> ReviewParentDeliveryGuard {
    use ReviewParentDeliveryGuard as G;
    use SessionState as S;
    match state {
        S::Initializing
        | S::Thinking
        | S::ToolUse(_)
        | S::WaitingApproval(_)
        | S::SubagentRunning(_)
        | S::BackgroundRunning(_)
        | S::Reviewing => G::Busy,
        S::Stopped(_) | S::Error(_) | S::AuthRequired => G::NotReady,
        _ => G::ReadyToInject,
    }
}

pub fn build_review_send_back_prompt(
    reviewer: &str,
    report_path: Option<&str>,
    findings: Option<&str>,
    lang: Language,
) -> String {
    let header = if lang == Language::En {
        let src = report_path.map_or(String::new(), |rp| format!(" from `{rp}`"));
        format!(
            "Reviewer {reviewer} completed a review{src}. Verify each finding against the code first (do NOT edit files or Git yet): list valid items with minimal fix plans and disagreements/false positives with evidence, then wait for my approval."
        )
    } else {
        let src = report_path.map_or(String::new(), |rp| format!("基于交接缓存 `{rp}` "));
        format!(
            "独立审查者 {reviewer} 已{src}完成审查。请结合刚刚审出的审查意见，以真实代码为准逐条核查，本轮严禁直接修改任何项目代码或执行 Git 变更。请列出确认成立的问题及最小修复方案、有异议／误报的依据，等待我确认后再执行修复。"
        )
    };
    match findings.map(str::trim).filter(|s| !s.is_empty()) {
        Some(t) => format!("{header}\n\n{}", t.chars().take(600).collect::<String>()),
        None => header,
    }
}

pub fn list_git_changes(dir: &Path) -> Vec<GitChangeItem> {
    let Some(out) = git_ro_str(dir, &["status", "--porcelain"]) else {
        return Vec::new();
    };
    out.lines()
        .filter(|l| l.len() >= 4)
        .map(|line| {
            let st = line[..2].trim();
            let raw = line[3..].trim();
            let rel = raw
                .rsplit_once(" -> ")
                .map_or(raw, |(_, d)| d)
                .trim_matches('"')
                .to_string();
            let status = if st.is_empty() { "M" } else { st }.to_string();
            GitChangeItem {
                status,
                full_path: dir.join(&rel),
                rel_path: rel,
            }
        })
        .collect()
}

pub(crate) fn list_stage_commits(dir: &Path, base_oid: Option<&str>) -> Vec<String> {
    let Some(base) = base_oid
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.starts_with('-') && !s.contains('\0'))
    else {
        return Vec::new();
    };
    let range = format!("{base}..HEAD");
    let Some(out) = git_ro_str(dir, &["log", "--oneline", "-n", "12", &range, "--"]) else {
        return Vec::new();
    };
    out.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(Into::into)
        .collect()
}

pub fn read_git_diff(dir: &Path, rel_path: &str) -> String {
    if let Some(s) =
        git_ro_str(dir, &["diff", "HEAD", "--", rel_path]).filter(|s| !s.trim().is_empty())
    {
        return s;
    }
    const MAX: usize = 1024 * 1024;
    let rel = Path::new(rel_path);
    if rel.is_absolute()
        || rel.components().any(|c| {
            matches!(
                c,
                std::path::Component::ParentDir | std::path::Component::RootDir
            )
        })
    {
        return String::new();
    }
    let target = dir.join(rel);
    if let (Ok(cd), Ok(ct)) = (fs::canonicalize(dir), fs::canonicalize(&target)) {
        if !ct.starts_with(&cd) {
            return String::new();
        }
    }
    if let Ok(file) = fs::File::open(&target) {
        let mut bytes = Vec::new();
        if file.take((MAX + 1) as u64).read_to_end(&mut bytes).is_ok() {
            let utf16 = matches!(bytes.get(..2), Some([0xFF, 0xFE] | [0xFE, 0xFF]));
            if !utf16 && bytes[..bytes.len().min(8192)].contains(&0) {
                return "(Binary file — no textual diff available)".into();
            }
            if bytes.len() > MAX {
                let mut end = MAX;
                while end > 0 && (bytes[end] & 0xC0) == 0x80 {
                    end -= 1;
                }
                let mut st = end.saturating_sub(4);
                while st < end && (bytes[st] & 0xC0) == 0x80 {
                    st += 1;
                }
                if let Err(e) = std::str::from_utf8(&bytes[st..end]) {
                    if e.error_len().is_none() {
                        end = st + e.valid_up_to();
                    }
                }
                bytes.truncate(end);
            }
            let mut out = format!("--- /dev/null\n+++ b/{rel_path}\n");
            for l in String::from_utf8_lossy(&bytes).lines().take(600) {
                out.push('+');
                out.push_str(l);
                out.push('\n');
            }
            return out;
        }
    }
    "(No textual diff available)".into()
}

pub fn inspect_git_line_gutter_marks(dir: &Path, rel_path: &str) -> HashMap<usize, char> {
    let mut marks = HashMap::new();
    let Some(out) = git_ro_str(dir, &["diff", "-U0", "HEAD", "--", rel_path]) else {
        return marks;
    };
    for line in out.lines() {
        let Some((hunk, _)) = line.strip_prefix("@@ ").and_then(|r| r.split_once(" @@")) else {
            continue;
        };
        let mut p = hunk.split_whitespace();
        let old_cnt = p
            .next()
            .unwrap_or("")
            .split_once(',')
            .and_then(|(_, c)| c.parse::<usize>().ok())
            .unwrap_or(1);
        let Some(ns) = p.next().and_then(|s| s.strip_prefix('+')) else {
            continue;
        };
        let (start, cnt) = match ns.split_once(',') {
            Some((s, c)) => (s.parse().unwrap_or(1), c.parse().unwrap_or(1)),
            None => (ns.parse().unwrap_or(1), 1),
        };
        if cnt == 0 && old_cnt > 0 {
            marks.insert(start.max(1), '-');
        } else if cnt > 0 {
            let ch = if old_cnt == 0 { '+' } else { '~' };
            for ln in start..start + cnt {
                marks.insert(ln, ch);
            }
        }
    }
    marks
}

pub fn list_project_files_in_subdir(
    project_root: &Path,
    subdir_rel: Option<&str>,
    expanded_dirs: &[String],
    show_hidden: bool,
) -> Vec<ProjectFileItem> {
    let start = subdir_rel
        .and_then(|raw| {
            let mut clean = PathBuf::new();
            for c in Path::new(raw.trim().trim_matches('/')).components() {
                match c {
                    std::path::Component::Normal(s) => clean.push(s),
                    std::path::Component::CurDir => {}
                    _ => return None,
                }
            }
            (!clean.as_os_str().is_empty())
                .then(|| project_root.join(&clean))
                .filter(|p| p.is_dir())
        })
        .unwrap_or_else(|| project_root.to_path_buf());
    let mut out = Vec::new();
    walk_dir_tree(
        project_root,
        &start,
        0,
        expanded_dirs,
        show_hidden,
        &mut out,
    );
    out
}

fn walk_dir_tree(
    root: &Path,
    cur: &Path,
    depth: usize,
    expanded: &[String],
    hidden: bool,
    out: &mut Vec<ProjectFileItem>,
) {
    if depth > 6 || out.len() > 1500 {
        return;
    }
    let Ok(rd) = fs::read_dir(cur) else {
        return;
    };
    let mut entries: Vec<_> = rd
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            if matches!(
                name.as_str(),
                ".git" | "target" | "node_modules" | ".DS_Store" | "dist"
            ) || (!hidden && name.starts_with('.'))
            {
                return None;
            }
            let is_dir = e.file_type().map_or_else(
                |_| e.path().is_dir(),
                |t| t.is_dir() || (t.is_symlink() && e.path().is_dir()),
            );
            Some((e, name, is_dir))
        })
        .collect();
    entries.sort_by(|a, b| (!a.2).cmp(&!b.2).then_with(|| a.1.cmp(&b.1)));
    for (e, name, is_dir) in entries {
        if out.len() > 1500 {
            break;
        }
        let full_path = e.path();
        let rel_path = full_path
            .strip_prefix(root)
            .unwrap_or(&full_path)
            .to_string_lossy()
            .into_owned();
        let size_bytes = if is_dir {
            0
        } else {
            e.metadata().map_or(0, |m| m.len())
        };
        let kind = classify_file_with_is_dir(&full_path, is_dir);
        let expand = is_dir && expanded.iter().any(|x| x == &rel_path);
        out.push(ProjectFileItem {
            rel_path,
            full_path: full_path.clone(),
            name,
            is_dir,
            depth,
            size_bytes,
            kind,
        });
        if expand {
            walk_dir_tree(root, &full_path, depth + 1, expanded, hidden, out);
        }
    }
}

pub fn classify_file(path: &Path) -> FilePreviewKind {
    classify_file_with_is_dir(path, path.is_dir())
}

pub fn classify_file_with_is_dir(path: &Path, is_dir: bool) -> FilePreviewKind {
    use FilePreviewKind as K;
    if is_dir {
        return K::Code;
    }
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "md" | "markdown" | "mdx" => K::Markdown,
        "json" => K::Json,
        "csv" | "tsv" => K::Csv,
        "html" | "htm" => K::Html,
        "svg" => K::Svg,
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "icns" => K::Image,
        "mp4" | "mov" | "webm" | "m4v" => K::Video,
        "mp3" | "wav" | "m4a" | "ogg" | "flac" | "aac" => K::Audio,
        "pdf" => K::Pdf,
        "dylib" | "so" | "a" | "o" | "car" | "db" | "sqlite" | "zip" | "zst" => K::Binary,
        _ => K::Code,
    }
}

pub use classify_file as classify_file_kind;

pub(crate) fn parse_agent_kind_label(raw: &str) -> Option<AgentKind> {
    use AgentKind as A;
    let lc = raw.trim().to_ascii_lowercase();
    if lc == "agy" {
        return Some(A::Agy);
    }
    [
        ("antigravity", A::Agy),
        ("claude", A::Claude),
        ("codex", A::Codex),
        ("codebuddy", A::CodeBuddy),
        ("grok", A::Grok),
        ("shell", A::Shell),
    ]
    .into_iter()
    .find_map(|(p, k)| lc.starts_with(p).then_some(k))
}

pub(crate) fn parse_parent_info_from_handoff_markdown(
    content: &str,
) -> (Option<String>, Option<AgentKind>, Option<String>) {
    let (mut title, mut kind, mut nid, mut tp) = (None, None, None, None);
    let backtick = |l: &str| {
        let v = l.split_once('`')?.1.split_once('`')?.0.trim();
        (!v.is_empty()).then(|| v.to_string())
    };
    for line in content.lines().map(str::trim) {
        if title.is_none() {
            title = [
                ("# 阶段交接单 · ", " (第 "),
                ("# Phase Handoff · ", " (Leg #"),
            ]
            .into_iter()
            .find_map(|(pre, suf)| {
                let r = line.strip_prefix(pre)?;
                let t = r.rsplit_once(suf).map_or(r, |(h, _)| h).trim();
                (!t.is_empty()).then(|| t.to_string())
            });
        }
        if kind.is_none() {
            if let Some(r) = line
                .strip_prefix("- 来源：")
                .or_else(|| line.strip_prefix("- Source:"))
            {
                kind = parse_agent_kind_label(r.split(['（', '(', '|']).next().unwrap_or(r));
            }
        }
        if nid.is_none()
            && (line.starts_with("- 原会话 Session ID") || line.starts_with("- Source Session ID"))
        {
            nid = backtick(line);
        }
        if tp.is_none()
            && (line.starts_with("- 原会话日志") || line.starts_with("- Source transcript"))
        {
            tp = backtick(line);
        }
    }
    if kind.is_none() {
        if let Some(ref p) = tp {
            kind = [
                ("antigravity", AgentKind::Agy),
                ("/brain/", AgentKind::Agy),
                ("/.claude/", AgentKind::Claude),
                ("/.codex/", AgentKind::Codex),
                ("/.codebuddy/", AgentKind::CodeBuddy),
            ]
            .into_iter()
            .find_map(|(pat, k)| p.contains(pat).then_some(k));
        }
    }
    let parent_nid = nid.or_else(|| {
        let ex = extract_native_session_id(Path::new(&tp?), kind?);
        (!ex.is_empty() && !matches!(ex.as_str(), "session" | "transcript")).then_some(ex)
    });
    (parent_nid, kind, title)
}

pub(crate) fn parse_parent_info_from_handoff_doc(
    doc_path: &str,
) -> (Option<String>, Option<AgentKind>, Option<String>) {
    if Path::new(doc_path)
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with("compact-"))
    {
        return (None, None, None);
    }
    fs::read_to_string(doc_path)
        .map(|raw| parse_parent_info_from_handoff_markdown(&raw))
        .unwrap_or((None, None, None))
}
