use std::collections::hash_map::DefaultHasher;
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use chrono::Utc;
use snaildock_domain::{
    sanitize_worktree_slug, SessionWorktreeRecord, WorktreeLifecycleState, WorktreeMergeBlocker,
    WorktreeMergeMode, WorktreeMergePlan, WorktreeStoreFile,
};
use uuid::Uuid;

use WorktreeLifecycleState as WSt;
use WorktreeMergeBlocker as WBlk;
use WorktreeMergeMode as WMode;

macro_rules! ensure {
    ($cond:expr, $($arg:tt)*) => {
        if !$cond {
            return Err(format!($($arg)*));
        }
    };
}

fn trim(b: &[u8]) -> String {
    String::from_utf8_lossy(b).trim().into()
}

fn short(s: &str) -> &str {
    &s[..s.len().min(7)]
}

fn uid(n: usize) -> String {
    Uuid::new_v4().simple().to_string()[..n].into()
}

fn canon(p: &Path) -> PathBuf {
    fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

pub(crate) fn git_output(dir: &Path, args: &[&str]) -> Result<Output, String> {
    Command::new("/usr/bin/git")
        .current_dir(dir)
        .args(args)
        .output()
        .map_err(|e| format!("无法执行 git {args:?}: {e}"))
}

pub(crate) fn git_cmd(dir: &Path, args: &[&str]) -> Result<String, String> {
    let o = git_output(dir, args)?;
    if o.status.success() {
        return Ok(trim(&o.stdout));
    }
    let e = trim(&o.stderr);
    Err(if e.is_empty() { trim(&o.stdout) } else { e })
}

pub fn git_repo_root(path: &Path) -> Result<PathBuf, String> {
    Ok(canon(Path::new(&git_cmd(
        path,
        &["rev-parse", "--show-toplevel"],
    )?)))
}

pub fn git_current_branch(repo: &Path) -> Result<String, String> {
    let b = git_cmd(repo, &["rev-parse", "--abbrev-ref", "HEAD"])?;
    Ok(if b.is_empty() || b == "HEAD" {
        "HEAD".into()
    } else {
        b
    })
}

pub fn git_head_oid(repo: &Path) -> Result<String, String> {
    git_cmd(repo, &["rev-parse", "HEAD"])
}

pub fn git_tree_oid(repo: &Path, rev: &str) -> Result<String, String> {
    let spec = format!("{}^{{tree}}", rev.trim());
    git_cmd(repo, &["rev-parse", &spec])
}

pub fn git_is_ancestor_checked(repo: &Path, anc: &str, desc: &str) -> Result<bool, String> {
    let o = git_output(repo, &["merge-base", "--is-ancestor", anc, desc])?;
    match o.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        c => {
            let s = trim(&o.stderr);
            let m = if s.is_empty() {
                format!("exit {c:?}")
            } else {
                s
            };
            Err(format!("git merge-base --is-ancestor 校验失败：{m}"))
        }
    }
}

fn git_branch_head_oid(repo: &Path, branch: &str) -> Result<Option<String>, String> {
    let r = format!("refs/heads/{}", branch.trim());
    let o = git_output(repo, &["rev-parse", "--verify", "--quiet", &r])?;
    if o.status.success() {
        Ok(Some(trim(&o.stdout)))
    } else if o.status.code() == Some(1) {
        Ok(None)
    } else {
        Err(format!("查询分支 `{branch}` 失败：{}", trim(&o.stderr)))
    }
}

pub fn git_dirty_file_count_checked(dir: &Path) -> Result<usize, String> {
    let out = git_cmd(dir, &["status", "--porcelain"])
        .map_err(|e| format!("Git 工作区状态检查失败（{}）：{e}", dir.display()))?;
    Ok(out.lines().filter(|l| !l.trim().is_empty()).count())
}

pub fn git_dirty_file_count(dir: &Path) -> usize {
    git_dirty_file_count_checked(dir).unwrap_or(0)
}

pub fn git_ahead_behind_checked(
    repo: &Path,
    target: &str,
    wt: &str,
) -> Result<(usize, usize), String> {
    let range = format!("{target}...{wt}");
    let out = git_cmd(repo, &["rev-list", "--left-right", "--count", &range])
        .map_err(|e| format!("Git 分支领先/落后统计失败（{range}）：{e}"))?;
    let mut it = out.split_whitespace();
    let mut p = |k| -> Result<usize, String> {
        let tok = it
            .next()
            .ok_or_else(|| format!("无法解析 git rev-list 输出：`{out}`"))?;
        tok.parse()
            .map_err(|e| format!("无法解析 {k} 提交数（`{out}`）：{e}"))
    };
    let behind = p("behind")?;
    Ok((p("ahead")?, behind))
}

pub fn managed_worktree_base_dir(data_dir: &Path, repo_root: &Path) -> PathBuf {
    let mut h = DefaultHasher::new();
    repo_root.to_string_lossy().hash(&mut h);
    let name = repo_root.file_name().map_or_else(
        || "repo".to_string(),
        |s| sanitize_worktree_slug(&s.to_string_lossy()),
    );
    let tag = format!("{name}-{:012x}", h.finish() & 0xFFFF_FFFF_FFFF);
    data_dir.join("worktrees").join(tag)
}

pub fn detect_rust_shared_cargo_target(repo_root: &Path) -> Option<String> {
    repo_root
        .join("Cargo.toml")
        .is_file()
        .then(|| repo_root.join("target").to_string_lossy().into_owned())
}

pub(crate) fn validate_git_ref_arg(label: &str, value: &str) -> Result<String, String> {
    let t = value.trim();
    ensure!(!t.is_empty(), "无效的 Git {label}：不能为空");
    ensure!(
        !t.starts_with('-') && !t.chars().any(|c| c.is_control() || c.is_whitespace()),
        "无效的 Git {label}（不允许以 `-` 开头或包含空白/控制字符）：`{t}`"
    );
    Ok(t.to_string())
}

pub fn create_managed_worktree(
    data_dir: &Path,
    repo_or_subdir: &Path,
    slug: &str,
    base_opt: Option<&str>,
    sid: &str,
) -> Result<SessionWorktreeRecord, String> {
    let repo = git_repo_root(repo_or_subdir)?;
    let base_branch = match base_opt.map(str::trim).filter(|s| !s.is_empty()) {
        Some(b) => validate_git_ref_arg("基础分支", b)?,
        None => validate_git_ref_arg("当前分支", &git_current_branch(&repo)?)?,
    };
    let base_head = git_head_oid(&repo)?;
    let u = uid(6);
    let clean = sanitize_worktree_slug(slug);
    let worktree_id = format!("wt-{clean}-{u}");
    let branch_name = format!("wt/{clean}-{u}");
    let base_dir = managed_worktree_base_dir(data_dir, &repo);
    fs::create_dir_all(&base_dir).map_err(|e| format!("无法创建 worktree 宿主目录：{e}"))?;
    let worktree_path = base_dir.join(&worktree_id).to_string_lossy().into_owned();
    git_cmd(
        &repo,
        &[
            "worktree",
            "add",
            "-b",
            &branch_name,
            "--",
            &worktree_path,
            &base_branch,
        ],
    )?;
    Ok(SessionWorktreeRecord {
        worktree_id,
        repo_root: repo.to_string_lossy().into(),
        worktree_path,
        branch_name,
        base_branch,
        base_head,
        created_at: Utc::now().timestamp(),
        state: WSt::Active,
        member_session_ids: vec![sid.into()],
        cargo_target_dir: detect_rust_shared_cargo_target(&repo),
        shell_dir_alias: format!("wt-{u}"),
    })
}

pub fn run_worktree_setup_commands(wt: &Path, cmds: &[String]) -> Result<Vec<String>, String> {
    cmds.iter()
        .map(|c| {
            let o = Command::new("/bin/zsh")
                .current_dir(wt)
                .args(["-lc", c])
                .output()
                .map_err(|e| format!("执行初始化命令失败 `{c}`: {e}"))?;
            if !o.status.success() {
                return Err(format!("初始化命令 `{c}` 退出失败：{}", trim(&o.stderr)));
            }
            Ok(trim(&o.stdout))
        })
        .collect()
}

pub fn prepare_worktree_merge_plan(
    rec: &SessionWorktreeRecord,
    comps: Vec<(String, String)>,
    ports: Vec<(String, Vec<u16>)>,
    drafts: Vec<String>,
) -> Result<WorktreeMergePlan, String> {
    let (repo, wt) = (Path::new(&rec.repo_root), Path::new(&rec.worktree_path));
    ensure!(repo.exists(), "主仓库目录不存在");
    ensure!(wt.exists(), "Worktree 目录不存在：{}", rec.worktree_path);
    let (md, wd) = (
        git_dirty_file_count_checked(repo)?,
        git_dirty_file_count_checked(wt)?,
    );
    let mut b = Vec::new();
    if md > 0 {
        b.push(WBlk::MainRepoDirty { dirty_count: md });
    }
    if wd > 0 {
        b.push(WBlk::WorktreeDirty { dirty_count: wd });
    }
    b.extend(
        comps
            .into_iter()
            .map(|(session_id, title)| WBlk::RunningCompanionSession { session_id, title }),
    );
    b.extend(
        ports
            .into_iter()
            .filter(|(_, p)| !p.is_empty())
            .map(|(session_id, ports)| WBlk::ActiveListeningPorts { session_id, ports }),
    );
    b.extend(
        drafts
            .into_iter()
            .map(|path| WBlk::UnsavedMarkdownDraft { path }),
    );
    let (ahead, behind) = git_ahead_behind_checked(repo, &rec.base_branch, &rec.branch_name)?;
    let can_ff = behind == 0 && ahead > 0;
    if behind > 0 {
        b.push(WBlk::TargetBranchDiverged {
            behind_count: behind,
            ahead_count: ahead,
        });
    }
    Ok(WorktreeMergePlan {
        worktree_id: rec.worktree_id.clone(),
        branch_name: rec.branch_name.clone(),
        target_branch: rec.base_branch.clone(),
        can_fast_forward: can_ff,
        recommended_mode: if can_ff {
            WMode::FastForward
        } else {
            WMode::Squash
        },
        ahead_commits: ahead,
        behind_commits: behind,
        suggested_commit_message: format!("merge(worktree): {}", rec.branch_name),
        blockers: b,
    })
}

pub fn sync_worktree_rebase(rec: &mut SessionWorktreeRecord) -> Result<String, String> {
    let wt = Path::new(&rec.worktree_path);
    ensure!(wt.exists(), "Worktree 目录已不存在");
    let base_branch = validate_git_ref_arg("目标分支", &rec.base_branch)?;
    ensure!(
        git_dirty_file_count_checked(wt)? == 0,
        "请先在 Worktree 中提交或暂存未提交改动后再同步变基"
    );
    rec.state = WSt::Syncing;
    match git_cmd(wt, &["rebase", &base_branch]) {
        Ok(_) => match git_head_oid(wt) {
            Ok(head) => {
                rec.state = WSt::SyncVerified {
                    verified_head: head.clone(),
                };
                Ok(head)
            }
            Err(e) => {
                rec.state = WSt::Active;
                Err(e)
            }
        },
        Err(e) => {
            let _ = git_cmd(wt, &["rebase", "--abort"]);
            rec.state = WSt::Active;
            Err(format!("变基冲突，已自动回滚 rebase：{e}"))
        }
    }
}

#[cfg(test)]
pub fn execute_local_worktree_merge(
    r: &mut SessionWorktreeRecord,
    m: WorktreeMergeMode,
    msg: &str,
) -> Result<String, String> {
    execute_local_worktree_merge_verified(r, m, msg, None)
}

#[cfg(test)]
pub fn execute_local_worktree_merge_verified(
    r: &mut SessionWorktreeRecord,
    m: WorktreeMergeMode,
    msg: &str,
    exp: Option<&str>,
) -> Result<String, String> {
    execute_local_worktree_merge_with_options(r, m, msg, exp, false).map(|(h, _)| h)
}

pub fn execute_local_worktree_merge_with_options(
    rec: &mut SessionWorktreeRecord,
    mode: WorktreeMergeMode,
    msg: &str,
    exp_head: Option<&str>,
    auto_stash: bool,
) -> Result<(String, Option<String>), String> {
    let (repo, wt) = (Path::new(&rec.repo_root), Path::new(&rec.worktree_path));
    ensure!(
        wt.exists(),
        "Worktree 目录不存在，已中止合入：{}",
        rec.worktree_path
    );
    ensure!(
        git_dirty_file_count_checked(wt)? == 0,
        "Worktree 存在未提交改动，请先提交后再合入"
    );
    let md = git_dirty_file_count_checked(repo)?;
    ensure!(
        md == 0 || auto_stash,
        "主仓库存在未提交改动，已中止合入以防覆盖主工作区"
    );
    let br = git_current_branch(wt)?;
    ensure!(
        br == rec.branch_name,
        "Worktree 分支不匹配（期望 `{}`，实际 `{br}`），已中止合入",
        rec.branch_name
    );
    let head = git_head_oid(wt)?;
    if let Some(exp) = exp_head.map(str::trim) {
        ensure!(
            exp == head,
            "版本漂移：Worktree HEAD (`{head}`) 与审查提交 (`{exp}`) 不一致，已中止合入"
        );
    }
    let (ahead, behind) = git_ahead_behind_checked(repo, &rec.base_branch, &rec.branch_name)?;
    ensure!(
        ahead > 0,
        "当前 Worktree 分支相对目标分支没有可合入的新提交"
    );
    ensure!(
        mode != WMode::FastForward || behind == 0,
        "目标分支 `{}` 已领先 {behind} 个提交，无法直接 Fast-Forward，请先变基同步",
        rec.base_branch
    );

    let mut stashed = false;
    if md > 0 && auto_stash {
        let sref = || git_cmd(repo, &["rev-parse", "-q", "--verify", "refs/stash"]).ok();
        let prev = sref();
        let smsg = format!("snaildock-auto-stash before merging {}", rec.branch_name);
        git_cmd(repo, &["stash", "push", "-u", "-m", &smsg])
            .map_err(|e| format!("自动暂存主仓库未提交改动失败：{e}"))?;
        let next = sref();
        stashed = next.is_some() && next != prev;
    }

    let base_branch = validate_git_ref_arg("目标分支", &rec.base_branch)?;
    let mref = validate_git_ref_arg(
        "合入提交/分支",
        exp_head.map(str::trim).unwrap_or(&rec.branch_name),
    )?;
    let outcome: Result<String, String> = (|| {
        if git_current_branch(repo)? != base_branch && base_branch != "HEAD" {
            git_cmd(repo, &["checkout", &base_branch, "--"])?;
        }
        if mode == WMode::FastForward {
            git_cmd(repo, &["merge", "--ff-only", &mref])?;
        } else {
            git_cmd(repo, &["merge", "--squash", &mref])?;
            let t = msg.trim();
            let cmsg = if t.is_empty() {
                format!("merge(worktree): {}", rec.branch_name)
            } else {
                t.into()
            };
            git_cmd(repo, &["commit", "-m", &cmsg])?;
        }
        let h = git_head_oid(repo)?;
        ensure!(!h.trim().is_empty(), "合入后无法确认目标分支 HEAD 提交号");
        Ok(h)
    })();

    let merged_head = match outcome {
        Ok(h) => h,
        Err(e) => {
            let _ = git_cmd(repo, &["reset", "--merge"]);
            if stashed {
                let _ = git_cmd(repo, &["stash", "pop"]);
            }
            return Err(e);
        }
    };
    let warn = stashed.then(|| git_cmd(repo, &["stash", "pop"]).err()).flatten()
        .map(|e| format!("已合入成功，但恢复主仓暂存改动时存在同文件冲突（原暂存仍保留在 git stash list）：{e}"));
    rec.state = WSt::Merged {
        target_branch: rec.base_branch.clone(),
        merged_at: Utc::now().timestamp(),
        merge_mode: Some(mode),
        source_head: Some(head),
        merged_head: Some(merged_head.clone()),
    };
    Ok((merged_head, warn))
}

pub fn remove_managed_worktree(
    rec: &mut SessionWorktreeRecord,
    delete_branch: bool,
) -> Result<(), String> {
    remove_managed_worktree_with_policy(rec, delete_branch, false)
}

pub fn remove_managed_worktree_forced(
    rec: &mut SessionWorktreeRecord,
    delete_branch: bool,
) -> Result<(), String> {
    remove_managed_worktree_with_policy(rec, delete_branch, true)
}

type Prov = (String, Option<WMode>, Option<String>, Option<String>);

fn merged_prov(state: &WSt, def: &str) -> Option<Prov> {
    let pick = |s: &str| {
        if s.is_empty() {
            def.to_string()
        } else {
            s.to_string()
        }
    };
    match state {
        WSt::Merged {
            target_branch: t,
            merge_mode: m,
            source_head: s,
            merged_head: r,
            ..
        } => Some((pick(t), *m, s.clone(), r.clone())),
        WSt::PendingCleanup {
            merged_target_branch: t,
            merged_mode: m,
            merged_source_head: s,
            merged_result_head: r,
            ..
        } => Some((pick(t.as_deref().unwrap_or("")), *m, s.clone(), r.clone())),
        _ => None,
    }
}

fn verify_safe_cleanup(
    rec: &SessionWorktreeRecord,
    repo: &Path,
    wt: &Path,
    prov: Option<&Prov>,
) -> Result<Option<String>, String> {
    let Some((target, mode, src_opt, res_opt)) = prov else {
        return Err("安全清理拦截：目标 Worktree 尚未确认合入，禁止默认删除以防数据丢失".into());
    };
    ensure!(
        !wt.exists() || git_dirty_file_count_checked(wt)? == 0,
        "安全清理拦截：目标 Worktree 存在未提交改动，已保留现场供恢复"
    );
    let mut heads: Vec<String> = wt
        .exists()
        .then(|| git_head_oid(wt))
        .transpose()?
        .into_iter()
        .collect();
    let b = &rec.branch_name;
    if !b.is_empty() && b != target {
        if let Some(oid) = git_branch_head_oid(repo, b)?.filter(|o| !heads.contains(o)) {
            heads.push(oid);
        }
    }
    let mut sq_src = None;
    for cur in &heads {
        let is_anc = !target.is_empty() && git_is_ancestor_checked(repo, cur, target)?;
        let sc = short(cur);
        if *mode == Some(WMode::Squash) {
            let src = src_opt
                .as_ref()
                .ok_or("安全清理拦截：Squash 合入缺少源提交记录，已保留副本和分支供人工核对")?;
            let res = res_opt.as_ref().ok_or(
                "安全清理拦截：Squash 合入缺少目标结果提交记录，已保留副本和分支供人工核对",
            )?;
            if !is_anc {
                ensure!(
                    cur == src,
                    "安全清理拦截：副本在 Squash 合入后存在新增未合入提交（当前 {sc} != 已合入源提交 {}），已保留副本和分支",
                    short(src)
                );
                ensure!(
                    git_is_ancestor_checked(repo, res, target)?,
                    "安全清理拦截：Squash 合入结果提交 {} 不在目标分支 `{target}` 历史中，已保留副本和分支",
                    short(res)
                );
                sq_src = Some(src.clone());
            }
        } else {
            if let Some(src) = src_opt.as_ref().filter(|s| cur != *s && !is_anc) {
                return Err(format!(
                    "安全清理拦截：副本在合入后存在新增未合入提交（当前 {sc} != 已合入源提交 {}），已保留副本和分支",
                    short(src)
                ));
            }
            ensure!(
                is_anc,
                "安全清理拦截：副本提交 {sc} 尚未包含在目标分支 `{target}` 中，禁止默认清理"
            );
        }
    }
    Ok(sq_src)
}

pub fn remove_managed_worktree_with_policy(
    rec: &mut SessionWorktreeRecord,
    delete_branch: bool,
    force: bool,
) -> Result<(), String> {
    let (repo, wt) = (Path::new(&rec.repo_root), Path::new(&rec.worktree_path));
    let prov = merged_prov(&rec.state, &rec.base_branch);
    let sq_src = if force {
        None
    } else {
        verify_safe_cleanup(rec, repo, wt, prov.as_ref())?
    };
    let fail = |rec: &mut SessionWorktreeRecord, err: String, msg: String| -> Result<(), String> {
        let attempts = match rec.state {
            WSt::PendingCleanup { attempts, .. } => attempts,
            _ => 0,
        } + 1;
        let (mt, mm, ms, mr) = prov
            .clone()
            .map_or((None, None, None, None), |(t, m, s, r)| (Some(t), m, s, r));
        rec.state = WSt::PendingCleanup {
            last_error: err,
            attempts,
            merged_target_branch: mt,
            merged_mode: mm,
            merged_source_head: ms,
            merged_result_head: mr,
        };
        Err(msg)
    };
    if wt.exists() {
        let args: &[&str] = if force {
            &["worktree", "remove", "--force", "--", &rec.worktree_path]
        } else {
            &["worktree", "remove", "--", &rec.worktree_path]
        };
        if let Err(err) = git_cmd(repo, args) {
            if !force {
                return fail(
                    rec,
                    err.clone(),
                    format!("安全清理 Worktree 失败，已保留现场并登记待重试队列：{err}"),
                );
            }
            if let Err(fe) = fs::remove_dir_all(wt) {
                return fail(
                    rec,
                    format!("{err}; {fe}"),
                    format!("强制清理 Worktree 失败，已登记待重试队列：{err}"),
                );
            }
            let _ = git_cmd(repo, &["worktree", "prune"]);
        }
    } else {
        let _ = git_cmd(repo, &["worktree", "prune"]);
    }
    let br = &rec.branch_name;
    if delete_branch
        && !br.is_empty()
        && !br.starts_with('-')
        && br != &rec.base_branch
        && git_branch_head_oid(repo, br)?.is_some()
    {
        if force {
            if git_cmd(repo, &["branch", "-d", "--", br]).is_err() {
                let _ = git_cmd(repo, &["branch", "-D", "--", br]);
            }
        } else if let Some(ref oid) = sq_src {
            let refn = format!("refs/heads/{br}");
            if let Err(e) = git_cmd(repo, &["update-ref", "-d", &refn, oid]) {
                return fail(
                    rec,
                    e.clone(),
                    format!("安全清理 Squash 分支失败（分支可能已产生新提交），已保留分支：{e}"),
                );
            }
        } else if let Err(e) = git_cmd(repo, &["branch", "-d", "--", br]) {
            let msg = format!("安全删除分支 `{br}` 被拒绝（可能含未合入提交），已保留分支：{e}");
            return fail(rec, e, msg);
        }
    }
    Ok(())
}

#[cfg(unix)]
fn set_tree_readonly_unix(root: &Path, readonly: bool) {
    use std::os::unix::fs::PermissionsExt;
    let chmod = |p: &Path, dir: bool| {
        if let Ok(m) = fs::symlink_metadata(p) {
            let mut perms = m.permissions();
            let mode = if readonly {
                perms.mode() & !0o222
            } else {
                perms.mode() | if dir { 0o700 } else { 0o200 }
            };
            perms.set_mode(mode);
            let _ = fs::set_permissions(p, perms);
        }
    };
    let mut dirs = Vec::new();
    for e in walkdir::WalkDir::new(root).into_iter().flatten() {
        if e.path_is_symlink() {
            continue;
        }
        if e.file_type().is_dir() && readonly {
            dirs.push(e.into_path());
        } else {
            chmod(e.path(), e.file_type().is_dir());
        }
    }
    for d in dirs.into_iter().rev() {
        chmod(&d, true);
    }
}

pub fn create_readonly_snapshot_worktree(
    data_dir: &Path,
    repo_path: &Path,
    base_rev: &str,
    slug: &str,
) -> Result<PathBuf, String> {
    let repo = git_repo_root(repo_path)?;
    let tag = format!("ro-{}-{}", sanitize_worktree_slug(slug), uid(6));
    let ro = data_dir.join("worktrees").join(tag);
    if let Some(p) = ro.parent() {
        fs::create_dir_all(p).map_err(|e| format!("无法创建只读副本父目录：{e}"))?;
    }
    let rev = match base_rev.trim() {
        "" => "HEAD".to_string(),
        r => validate_git_ref_arg("快照基准提交", r)?,
    };
    let ro_s = ro.to_string_lossy();
    git_cmd(&repo, &["worktree", "add", "--detach", "--", &ro_s, &rev])?;
    #[cfg(unix)]
    set_tree_readonly_unix(&ro, true);
    Ok(ro)
}

fn escape_seatbelt_string(raw: &str) -> String {
    raw.replace(['\n', '\r'], "")
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
}

pub fn build_readonly_repo_sandbox_profile(repo_root: &Path, snapshot_dir: &Path) -> String {
    let mut denied = Vec::new();
    let mut push = |p: &Path| {
        for c in [Some(p.to_path_buf()), fs::canonicalize(p).ok()]
            .into_iter()
            .flatten()
        {
            let s = c.to_string_lossy().into_owned();
            if !s.is_empty() && !denied.contains(&s) {
                denied.push(s);
            }
        }
    };
    push(repo_root);
    push(snapshot_dir);
    if let Ok(gd) = git_cmd(repo_root, &["rev-parse", "--git-common-dir"]) {
        let g = PathBuf::from(&gd);
        push(&if g.is_absolute() {
            g
        } else {
            repo_root.join(&g)
        });
    }
    let mut denied_literals = Vec::new();
    let app_dir = snaildock_platform::app_data_dir();
    for sensitive in [
        "settings.json",
        "workspace_state.json",
        "session_worktrees.json",
        "trusted_worktree_configs.json",
        "orchestration_runs.json",
        "ctl_identities.json",
    ] {
        let p = app_dir.join(sensitive);
        for c in [
            Some(p.clone()),
            fs::canonicalize(&app_dir).ok().map(|d| d.join(sensitive)),
        ]
        .into_iter()
        .flatten()
        {
            let s = c.to_string_lossy().into_owned();
            if !s.is_empty() && !denied_literals.contains(&s) {
                denied_literals.push(s);
            }
        }
    }
    let body: String = denied
        .iter()
        .map(|p| format!("  (subpath \"{}\")\n", escape_seatbelt_string(p)))
        .chain(
            denied_literals
                .iter()
                .map(|p| format!("  (literal \"{}\")\n", escape_seatbelt_string(p))),
        )
        .collect();
    // Also deny file-link so a sandboxed worker cannot hard-link a repo file into /tmp and mutate its inode.
    format!("(version 1)\n(allow default)\n(deny file-link)\n(deny file-write*\n{body})\n")
}

pub fn wrap_command_for_readonly_isolation(
    program: &str,
    args: &[String],
    repo_root: &Path,
    snapshot_dir: &Path,
) -> Result<(String, Vec<String>), String> {
    ensure!(
        snapshot_dir.is_dir(),
        "只读隔离校验失败：快照目录不存在（{}）",
        snapshot_dir.display()
    );
    let (cr, cs) = (canon(repo_root), canon(snapshot_dir));
    ensure!(
        cs != cr && !cs.starts_with(&cr),
        "只读隔离校验失败：工作目录 `{}` 位于主仓库 `{}` 内，拒绝启动",
        cs.display(),
        cr.display()
    );
    #[cfg(target_os = "macos")]
    {
        const SE: &str = "/usr/bin/sandbox-exec";
        ensure!(
            Path::new(SE).is_file(),
            "只读隔离校验失败：未找到 /usr/bin/sandbox-exec"
        );
        let prof = build_readonly_repo_sandbox_profile(repo_root, snapshot_dir);
        let mut out = vec!["-p".into(), prof, program.into()];
        out.extend(args.iter().cloned());
        Ok((SE.into(), out))
    }
    #[cfg(not(target_os = "macos"))]
    Ok((program.into(), args.to_vec()))
}

pub fn remove_readonly_snapshot_worktree(repo_path: &Path, ro_dir: &Path) -> Result<(), String> {
    if !ro_dir.exists() {
        if let Ok(r) = git_repo_root(repo_path) {
            let _ = git_cmd(&r, &["worktree", "prune"]);
        }
        return Ok(());
    }
    #[cfg(unix)]
    set_tree_readonly_unix(ro_dir, false);
    let root = git_repo_root(repo_path)?;
    let s = ro_dir.to_string_lossy();
    if git_cmd(&root, &["worktree", "remove", "--force", &s]).is_err() {
        fs::remove_dir_all(ro_dir).map_err(|e| format!("清理只读快照目录失败：{e}"))?;
        let _ = git_cmd(&root, &["worktree", "prune"]);
    }
    Ok(())
}

pub fn retry_pending_worktree_cleanups(store: &mut WorktreeStoreFile) -> usize {
    let mut cleaned = Vec::new();
    for r in &mut store.worktrees {
        if matches!(r.state, WSt::PendingCleanup { .. }) && remove_managed_worktree(r, true).is_ok()
        {
            cleaned.push(r.worktree_id.clone());
        }
    }
    store
        .worktrees
        .retain(|r| !cleaned.contains(&r.worktree_id));
    cleaned.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestRepo {
        repo: PathBuf,
        data_dir: PathBuf,
    }
    impl TestRepo {
        fn new(tag: &str) -> Self {
            let repo = std::env::temp_dir().join(format!("snaildock-wt-{tag}-{}", uid(8)));
            let data_dir = repo.with_extension("data");
            fs::create_dir_all(&repo).unwrap();
            for a in [
                &["init", "-b", "main"][..],
                &["config", "user.email", "t@i.local"],
                &["config", "user.name", "T"],
            ] {
                git_cmd(&repo, a).unwrap();
            }
            fs::write(repo.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
            fs::write(repo.join("README.md"), "# Demo\n").unwrap();
            git_cmd(&repo, &["add", "."]).unwrap();
            git_cmd(&repo, &["commit", "-m", "initial"]).unwrap();
            Self { repo, data_dir }
        }
        fn wt(
            &self,
            slug: &str,
            base: Option<&str>,
            sid: &str,
        ) -> (SessionWorktreeRecord, PathBuf) {
            let r = create_managed_worktree(&self.data_dir, &self.repo, slug, base, sid).unwrap();
            let p = PathBuf::from(&r.worktree_path);
            (r, p)
        }
    }
    impl Drop for TestRepo {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.repo);
            let _ = fs::remove_dir_all(&self.data_dir);
        }
    }

    fn commit(dir: &Path, name: &str, body: &str, msg: &str) -> String {
        fs::write(dir.join(name), body).unwrap();
        git_cmd(dir, &["add", name]).unwrap();
        git_cmd(dir, &["commit", "-m", msg]).unwrap();
        git_head_oid(dir).unwrap()
    }

    fn ro_sh(repo: &Path, ro: &Path, cmd: &str) -> Output {
        let args = [String::from("-c"), cmd.to_string()];
        let (wp, wa) = wrap_command_for_readonly_isolation("/bin/sh", &args, repo, ro).unwrap();
        Command::new(&wp)
            .current_dir(ro)
            .args(&wa)
            .output()
            .unwrap()
    }

    fn err_has<T: std::fmt::Debug>(r: Result<T, String>, s: &str) {
        assert!(r.unwrap_err().contains(s));
    }

    fn has_br(repo: &Path, b: &str) -> bool {
        git_branch_head_oid(repo, b).unwrap().is_some()
    }

    #[test]
    fn worktree_ff_squash_rebase_conflict_autostash_and_setup_commands() {
        let tr = TestRepo::new("life");
        let m = execute_local_worktree_merge;
        let mv = execute_local_worktree_merge_verified;
        let mo = execute_local_worktree_merge_with_options;
        let rm = remove_managed_worktree;
        let plain = tr.data_dir.join("plain");
        fs::create_dir_all(&plain).unwrap();
        assert!(detect_rust_shared_cargo_target(&plain).is_none());
        assert!(!git_tree_oid(&tr.repo, "HEAD").unwrap().is_empty());
        assert!(git_is_ancestor_checked(&tr.repo, "bad", "HEAD").is_err());

        let (mut r1, wt) = tr.wt("Feature Login", None, "s1");
        let setup_out = run_worktree_setup_commands(&wt, &["printf 'ready'".into()]).unwrap();
        assert_eq!(setup_out, vec!["ready"]);
        assert!(run_worktree_setup_commands(&wt, &["exit 7".into()]).is_err());
        assert!(m(&mut r1, WMode::FastForward, "").is_err());

        let h1 = commit(&wt, "feat.txt", "v1\n", "v1");
        fs::write(tr.repo.join("m.tmp"), "d").unwrap();
        fs::write(wt.join("w.tmp"), "d").unwrap();
        let (cs, ps, ds) = (
            vec![("s2".into(), "C".into())],
            vec![("s1".into(), vec![3000])],
            vec!["d.md".into()],
        );
        assert_eq!(
            prepare_worktree_merge_plan(&r1, cs, ps, ds)
                .unwrap()
                .blockers
                .len(),
            5
        );
        assert!(m(&mut r1, WMode::FastForward, "").is_err());
        fs::remove_file(wt.join("w.tmp")).unwrap();
        assert!(m(&mut r1, WMode::FastForward, "").is_err());
        fs::remove_file(tr.repo.join("m.tmp")).unwrap();

        let h2 = commit(&wt, "feat.txt", "v2\n", "v2");
        err_has(mv(&mut r1, WMode::FastForward, "", Some(&h1)), "版本漂移");
        mv(&mut r1, WMode::FastForward, "", Some(&h2)).unwrap();
        assert!(tr.repo.join("feat.txt").exists());
        rm(&mut r1, true).unwrap();

        let (mut r2, wt2) = tr.wt("Squash", Some("main"), "s2");
        commit(&tr.repo, "conflict.txt", "main\n", "m");
        commit(&wt2, "conflict.txt", "wt\n", "w");
        assert!(m(&mut r2, WMode::FastForward, "").is_err());
        fs::write(wt2.join("dirty_rb"), "x").unwrap();
        assert!(sync_worktree_rebase(&mut r2).is_err());
        fs::remove_file(wt2.join("dirty_rb")).unwrap();
        err_has(sync_worktree_rebase(&mut r2), "变基冲突");
        assert_eq!(r2.state, WSt::Active);

        git_cmd(&wt2, &["reset", "--hard", "HEAD~1"]).unwrap();
        commit(&wt2, "wt_clean.rs", "pub fn ok() {}\n", "clean");
        sync_worktree_rebase(&mut r2).unwrap();
        assert!(matches!(r2.state, WSt::SyncVerified { .. }));

        fs::write(tr.repo.join("README.md"), "# Demo\nedit\n").unwrap();
        fs::write(tr.repo.join("untracked.md"), "n\n").unwrap();
        assert!(mo(&mut r2, WMode::Squash, "", None, false).is_err());
        let (_, warn) = mo(&mut r2, WMode::Squash, "", None, true).unwrap();
        assert!(
            warn.is_none()
                && tr.repo.join("wt_clean.rs").exists()
                && tr.repo.join("untracked.md").exists()
        );
        fs::remove_file(tr.repo.join("untracked.md")).unwrap();
        git_cmd(&tr.repo, &["checkout", "--", "README.md"]).unwrap();
        rm(&mut r2, true).unwrap();
    }

    #[test]
    fn safe_vs_forced_cleanup_late_commits_and_pending_orphan_retry() {
        let tr = TestRepo::new("clean");
        let mv = execute_local_worktree_merge_verified;
        let (rm, rmf) = (remove_managed_worktree, remove_managed_worktree_forced);
        let (mut unm, unmd) = tr.wt("Unm", Some("main"), "su");
        commit(&unmd, "u.txt", "wip\n", "wip");
        assert!(rm(&mut unm, true).is_err());
        rmf(&mut unm, true).unwrap();
        assert!(!unmd.exists());

        let (mut ff, ffd) = tr.wt("LateFF", Some("main"), "sf");
        let h1 = commit(&ffd, "ff.txt", "v1\n", "v1");
        mv(&mut ff, WMode::FastForward, "", Some(&h1)).unwrap();
        commit(&ffd, "late.txt", "l\n", "l");
        assert!(rm(&mut ff, true).is_err() && ffd.exists() && has_br(&tr.repo, &ff.branch_name));
        rmf(&mut ff, true).unwrap();

        let (mut sq, sqd) = tr.wt("LateSq", Some("main"), "ss");
        let src = commit(&sqd, "sq.txt", "v1\n", "v1");
        mv(&mut sq, WMode::Squash, "feat: sq", Some(&src)).unwrap();
        commit(&sqd, "late.txt", "l\n", "l");
        assert!(rm(&mut sq, true).is_err());
        git_cmd(&sqd, &["reset", "--hard", &src]).unwrap();
        fs::write(sqd.join("dirty.tmp"), "x").unwrap();
        assert!(rm(&mut sq, true).is_err());
        fs::remove_file(sqd.join("dirty.tmp")).unwrap();
        rm(&mut sq, true).unwrap();
        assert!(!sqd.exists() && !has_br(&tr.repo, &sq.branch_name));

        let (mut orph, orphd) = tr.wt("Orph", Some("main"), "so");
        let oh = git_head_oid(&orphd).unwrap();
        let mk_m = |m, s, r| WSt::Merged {
            target_branch: "main".into(),
            merged_at: 1,
            merge_mode: Some(m),
            source_head: s,
            merged_head: r,
        };
        let mk_p = |e: &str, m, s| WSt::PendingCleanup {
            last_error: e.into(),
            attempts: 1,
            merged_target_branch: Some("main".into()),
            merged_mode: m,
            merged_source_head: s,
            merged_result_head: None,
        };
        let states = [
            mk_m(WMode::Squash, None, Some("abc".into())),
            mk_p("e", Some(WMode::Squash), Some(oh.clone())),
            mk_m(WMode::Squash, Some(oh.clone()), None),
            mk_m(WMode::FastForward, None, None),
        ];
        for st in states {
            orph.state = st;
            let cur = commit(&orphd, "g.txt", "g\n", "g");
            if let WSt::Merged {
                ref mut source_head,
                ref mut merged_head,
                merge_mode,
                ..
            } = orph.state
            {
                if source_head.is_some() {
                    *source_head = Some(cur.clone());
                    if merge_mode == Some(WMode::Squash) {
                        *merged_head = Some(cur);
                    }
                }
            }
            assert!(rm(&mut orph, false).is_err());
            git_cmd(&orphd, &["reset", "--hard", &oh]).unwrap();
        }

        let (mut lk, ld) = tr.wt("Locked", Some("main"), "sl");
        let lh = commit(&ld, ".gitignore", "build.tmp\n", "ig");
        mv(&mut lk, WMode::FastForward, "", Some(&lh)).unwrap();
        git_cmd(&tr.repo, &["worktree", "lock", &lk.worktree_path]).unwrap();
        assert!(rm(&mut lk, true).is_err());
        assert!(matches!(lk.state, WSt::PendingCleanup { attempts: 1, .. }));
        git_cmd(&tr.repo, &["worktree", "unlock", &lk.worktree_path]).unwrap();
        fs::remove_dir_all(&ld).unwrap();
        rm(&mut lk, true).unwrap();

        orph.state = mk_p("EBUSY", None, Some(oh));
        let mut store = WorktreeStoreFile {
            worktrees: vec![orph],
        };
        assert_eq!(retry_pending_worktree_cleanups(&mut store), 1);
        assert!(store.worktrees.is_empty());
    }

    #[test]
    fn readonly_snapshot_and_seatbelt_process_isolation() {
        assert_eq!(escape_seatbelt_string("a\\b\"c\nd"), "a\\\\b\\\"cd");
        assert!(validate_git_ref_arg("branch", "main").is_ok());
        assert!(validate_git_ref_arg("branch", "--exec=pwn").is_err());
        assert!(validate_git_ref_arg("branch", "-b").is_err());
        assert!(validate_git_ref_arg("branch", "a b").is_err());
        let tr = TestRepo::new("ro");
        let ro = create_readonly_snapshot_worktree(&tr.data_dir, &tr.repo, "", "ro-step").unwrap();
        let prof = build_readonly_repo_sandbox_profile(&tr.repo, &ro);
        assert!(prof.contains("(deny file-link)") && prof.contains("orchestration_runs.json"));
        assert_eq!(git_current_branch(&ro).unwrap(), "HEAD");
        assert!(
            fs::write(ro.join("README.md"), "x").is_err()
                && fs::write(ro.join("new.txt"), "x").is_err()
        );
        let w = wrap_command_for_readonly_isolation;
        assert!(w("/bin/sh", &[], &tr.repo, &tr.repo).is_err());
        assert!(w("/bin/sh", &[], &tr.repo, &tr.data_dir.join("missing")).is_err());
        let rout = ro_sh(&tr.repo, &ro, "cat README.md");
        if rout.status.success() || !String::from_utf8_lossy(&rout.stderr).contains("sandbox_apply")
        {
            assert!(rout.status.success());
        }
        let pwn = tr.repo.join("pwn.txt");
        let wout = ro_sh(&tr.repo, &ro, &format!("touch '{}'", pwn.display()));
        assert!(!wout.status.success() && !pwn.exists());
        remove_readonly_snapshot_worktree(&tr.repo, &ro).unwrap();
        assert!(!ro.exists());
        remove_readonly_snapshot_worktree(&tr.repo, &ro).unwrap();
    }
}
