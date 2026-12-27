use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn make_temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "sd-s02-{label}-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn s02_simulated_pr_fork_unauthorized_branch_unapproved_env_and_legitimate_release_gates() {
    let root = repo_root();
    let gate_src = root.join("scripts/release_gate_macos.sh");
    let bump_src = root.join("scripts/bump_patch_version.sh");
    let dir = make_temp_dir("authz-matrix");

    // Set up isolated bare origin + clone + mock `gh` release store with an initial published release.
    let origin = dir.join("origin.git");
    let clone = dir.join("clone");
    assert!(Command::new("git")
        .args(["init", "--bare", "-b", "main", origin.to_str().unwrap()])
        .status()
        .unwrap()
        .success());
    assert!(Command::new("git")
        .args(["clone", origin.to_str().unwrap(), clone.to_str().unwrap()])
        .status()
        .unwrap()
        .success());
    for (k, v) in [
        ("user.name", "S02 Rehearsal"),
        ("user.email", "rehearsal@users.noreply.github.com"),
    ] {
        assert!(Command::new("git")
            .current_dir(&clone)
            .args(["config", k, v])
            .status()
            .unwrap()
            .success());
    }
    fs::create_dir_all(clone.join("scripts")).unwrap();
    fs::copy(&gate_src, clone.join("scripts/release_gate_macos.sh")).unwrap();
    fs::copy(&bump_src, clone.join("scripts/bump_patch_version.sh")).unwrap();
    fs::write(
        clone.join("Cargo.toml"),
        "[workspace]\nmembers = []\n\n[workspace.package]\nversion = \"0.1.6\"\n",
    )
    .unwrap();
    assert!(Command::new("git")
        .current_dir(&clone)
        .args(["add", "."])
        .status()
        .unwrap()
        .success());
    assert!(Command::new("git")
        .current_dir(&clone)
        .args(["commit", "-m", "feat: baseline v0.1.6"])
        .status()
        .unwrap()
        .success());
    assert!(Command::new("git")
        .current_dir(&clone)
        .args(["push", "-u", "origin", "main"])
        .status()
        .unwrap()
        .success());

    let baseline_origin_sha = String::from_utf8(
        Command::new("git")
            .args([
                "--git-dir",
                origin.to_str().unwrap(),
                "rev-parse",
                "refs/heads/main",
            ])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();

    // Mock `gh` CLI recording any mutation attempt against published/draft releases.
    let gh_store = dir.join("gh-releases.json");
    let initial_gh_store =
        r#"{"mutations":0,"releases":[{"tagName":"v0.1.6","isDraft":false,"isPrerelease":false,"isLatest":true,"targetCommitish":"INIT","assets":[{"name":"SnailDock-macos-arm64.dmg"}]}]}"#;
    fs::write(&gh_store, initial_gh_store).unwrap();
    let mock_gh = dir.join("mock-gh.sh");
    fs::write(
        &mock_gh,
        format!(
            r#"#!/usr/bin/env bash
set -euo pipefail
STORE="{store}"
if [[ "$1" == "release" && "$2" == "list" ]]; then
  python3 -c 'import json,sys; d=json.load(open(sys.argv[1])); print(json.dumps([{{k:r[k] for k in ("tagName","isDraft","isPrerelease","isLatest")}} for r in d["releases"]]))' "${{STORE}}"
  exit 0
fi
if [[ "$1" == "release" && "$2" == "view" ]]; then
  TAG="$3"
  python3 -c 'import json,sys; d=json.load(open(sys.argv[1])); r=next(x for x in d["releases"] if x["tagName"]==sys.argv[2]); print(json.dumps({{k:r[k] for k in ("tagName","targetCommitish","assets","isDraft")}}))' "${{STORE}}" "${{TAG}}"
  exit 0
fi
python3 -c 'import json,sys; p=sys.argv[1]; d=json.load(open(p)); d["mutations"]+=1; json.dump(d,open(p,"w"))' "${{STORE}}"
exit 1
"#,
            store = gh_store.to_string_lossy()
        ),
    )
    .unwrap();
    fs::set_permissions(&mock_gh, fs::Permissions::from_mode(0o755)).unwrap();

    // Driver simulating the exact workflow gate ordering:
    //   `verify-release-authorization` MUST succeed BEFORE any secret access, repo write, or release mutation!
    let secret_access_ledger = dir.join("secret_access_count.txt");
    fs::write(&secret_access_ledger, "0").unwrap();

    let run_simulated_pipeline = |work_dir: &Path,
                                  actual_repo: &str,
                                  head_repo: &str,
                                  event_name: &str,
                                  git_ref: &str,
                                  actor: &str,
                                  env_approved: bool|
     -> Result<String, String> {
        let mut cmd = Command::new("bash");
        cmd.current_dir(work_dir).args([
            clone.join("scripts/release_gate_macos.sh").to_str().unwrap(),
            "verify-release-authorization",
            "--expected-repo",
            "snaillonely/SnailDock",
            "--actual-repo",
            actual_repo,
            "--head-repo",
            head_repo,
            "--event-name",
            event_name,
            "--ref",
            git_ref,
            "--actor",
            actor,
            "--protected-branch",
            "main",
            "--verify-origin-ancestry",
            "--require-environment-approval",
            "--environment-approved",
            if env_approved { "true" } else { "false" },
        ]);
        let out = cmd.output().unwrap();
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).into_owned());
        }
        // Only reached when authorization passes: record 1 authorized secret-environment entry + allocate version!
        let cur: u64 = fs::read_to_string(&secret_access_ledger)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        fs::write(&secret_access_ledger, (cur + 1).to_string()).unwrap();

        let ctx_out = dir.join("authorized_ctx.json");
        let alloc = Command::new("bash")
            .current_dir(work_dir)
            .args([
                "scripts/release_gate_macos.sh",
                "allocate-and-bump",
                "--protected-branch",
                "main",
                "--event-name",
                event_name,
                "--bump-version",
                "true",
                "--run-number",
                "200",
                "--context-out",
                ctx_out.to_str().unwrap(),
                "--gh-bin",
                mock_gh.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        if !alloc.status.success() {
            return Err(String::from_utf8_lossy(&alloc.stderr).into_owned());
        }
        Ok(fs::read_to_string(&ctx_out).unwrap())
    };

    let assert_zero_side_effects = |label: &str| {
        let cur_origin_sha = String::from_utf8(
            Command::new("git")
                .args([
                    "--git-dir",
                    origin.to_str().unwrap(),
                    "rev-parse",
                    "refs/heads/main",
                ])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_string();
        assert_eq!(
            cur_origin_sha, baseline_origin_sha,
            "{label}: rejected path MUST NOT write to origin/main"
        );
        assert_eq!(
            fs::read_to_string(&secret_access_ledger).unwrap().trim(),
            "0",
            "{label}: rejected path MUST NOT access release secrets"
        );
        let store_val: serde_json::Value =
            serde_json::from_slice(&fs::read(&gh_store).unwrap()).unwrap();
        assert_eq!(
            store_val["mutations"].as_u64(),
            Some(0),
            "{label}: rejected path MUST NOT mutate published/draft releases"
        );
    };

    // Case 1: Normal Pull Request (`pull_request`) -> REJECTED!
    let err_pr = run_simulated_pipeline(
        &clone,
        "snaillonely/SnailDock",
        "snaillonely/SnailDock",
        "pull_request",
        "refs/pull/42/merge",
        "contributor",
        true,
    )
    .unwrap_err();
    assert!(err_pr.contains("ERR_AUTHZ_EVENT"));
    assert_zero_side_effects("pull_request");

    // Case 2: Fork repository (`actual_repo` or `head_repo` from fork) -> REJECTED!
    let err_fork_repo = run_simulated_pipeline(
        &clone,
        "attacker/SnailDock",
        "",
        "workflow_dispatch",
        "refs/heads/main",
        "attacker",
        true,
    )
    .unwrap_err();
    assert!(err_fork_repo.contains("ERR_AUTHZ_FORK_OR_REPO"));
    assert_zero_side_effects("fork_actual_repo");

    let err_fork_head = run_simulated_pipeline(
        &clone,
        "snaillonely/SnailDock",
        "attacker/SnailDock",
        "push",
        "refs/heads/main",
        "attacker",
        true,
    )
    .unwrap_err();
    assert!(err_fork_head.contains("ERR_AUTHZ_FORK_HEAD"));
    assert_zero_side_effects("fork_head_repo");

    // Case 3: Manual `workflow_dispatch` on non-permitted branch (`refs/heads/feat-x`) -> REJECTED!
    let err_branch = run_simulated_pipeline(
        &clone,
        "snaillonely/SnailDock",
        "",
        "workflow_dispatch",
        "refs/heads/feat-untrusted",
        "snaillonely",
        true,
    )
    .unwrap_err();
    assert!(err_branch.contains("ERR_AUTHZ_REF"));
    assert_zero_side_effects("non_permitted_branch");

    // Case 4: Unpushed local commit not on `origin/main` -> REJECTED by `--verify-origin-ancestry`!
    let rogue_clone = dir.join("rogue-clone");
    assert!(Command::new("git")
        .args(["clone", origin.to_str().unwrap(), rogue_clone.to_str().unwrap()])
        .status()
        .unwrap()
        .success());
    for (k, v) in [
        ("user.name", "Rogue"),
        ("user.email", "rogue@users.noreply.github.com"),
    ] {
        Command::new("git")
            .current_dir(&rogue_clone)
            .args(["config", k, v])
            .status()
            .unwrap();
    }
    fs::write(rogue_clone.join("unreviewed.txt"), "rogue").unwrap();
    Command::new("git")
        .current_dir(&rogue_clone)
        .args(["add", "unreviewed.txt"])
        .status()
        .unwrap();
    Command::new("git")
        .current_dir(&rogue_clone)
        .args(["commit", "-m", "unpushed rogue commit"])
        .status()
        .unwrap();
    let err_unmerged = run_simulated_pipeline(
        &rogue_clone,
        "snaillonely/SnailDock",
        "",
        "workflow_dispatch",
        "refs/heads/main",
        "snaillonely",
        true,
    )
    .unwrap_err();
    assert!(err_unmerged.contains("ERR_AUTHZ_NOT_ON_PROTECTED_BRANCH"));
    assert_zero_side_effects("unmerged_commit");

    // Case 5: Unapproved `release` Environment -> REJECTED!
    let err_unapproved = run_simulated_pipeline(
        &clone,
        "snaillonely/SnailDock",
        "",
        "workflow_dispatch",
        "refs/heads/main",
        "snaillonely",
        false,
    )
    .unwrap_err();
    assert!(err_unapproved.contains("ERR_AUTHZ_ENV_UNAPPROVED"));
    assert_zero_side_effects("unapproved_environment");

    // Case 6: Legitimate approved release on `refs/heads/main` -> AUTHORIZED & SUCCEEDS!
    let ok_ctx_raw = run_simulated_pipeline(
        &clone,
        "snaillonely/SnailDock",
        "",
        "workflow_dispatch",
        "refs/heads/main",
        "snaillonely",
        true,
    )
    .expect("legitimate main release should pass authorization and allocate version");
    let ok_ctx: serde_json::Value = serde_json::from_str(&ok_ctx_raw).unwrap();
    assert_eq!(ok_ctx["version"].as_str(), Some("0.1.7"));
    assert_eq!(ok_ctx["build"].as_u64(), Some(200));
    assert_eq!(
        fs::read_to_string(&secret_access_ledger).unwrap().trim(),
        "1"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn s02_workflows_enforce_default_readonly_job_least_privilege_sha_pinned_actions_and_codeowners() {
    let root = repo_root();

    // 1. Verify `.github/CODEOWNERS` exists and requires `@snaillonely` review on workflows, scripts, and update trust roots.
    let codeowners = fs::read_to_string(root.join(".github/CODEOWNERS")).unwrap();
    for required_rule in [
        "/.github/",
        "/scripts/",
        "/crates/snaildock-update/",
        "/crates/snaildock-sys/src/trust.rs",
        "/apps/snaildock/",
    ] {
        assert!(
            codeowners
                .lines()
                .any(|l| !l.trim_start().starts_with('#')
                    && l.contains(required_rule)
                    && l.contains("@snaillonely")),
            "CODEOWNERS missing @snaillonely ownership for {required_rule}"
        );
    }

    // 2. Audit ALL `.github/workflows/*.yml` files for top-level `contents: read` and 40-hex SHA pinning on EVERY `uses:`.
    let wf_dir = root.join(".github/workflows");
    let mut wf_count = 0usize;
    for entry in fs::read_dir(&wf_dir).unwrap().flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("yml") {
            continue;
        }
        wf_count += 1;
        let txt = fs::read_to_string(&path).unwrap();
        let before_jobs = txt.split("\njobs:\n").next().expect("jobs section");
        assert!(
            before_jobs.contains("permissions:\n  contents: read"),
            "workflow {} MUST default to top-level `permissions: contents: read`",
            path.display()
        );

        for (lineno, line) in txt.lines().enumerate() {
            let trimmed = line.trim();
            let Some(rest) = trimmed
                .strip_prefix("uses:")
                .or_else(|| trimmed.strip_prefix("- uses:"))
            else {
                continue;
            };
            let spec = rest
                .split('#')
                .next()
                .unwrap_or("")
                .trim()
                .trim_matches('\'')
                .trim_matches('"');
            let Some((action_repo, sha)) = spec.split_once('@') else {
                panic!(
                    "{}:{} action '{}' missing @<40-hex-sha> pin",
                    path.display(),
                    lineno + 1,
                    spec
                );
            };
            assert!(
                action_repo.contains('/'),
                "{}:{} invalid action repo '{}'",
                path.display(),
                lineno + 1,
                action_repo
            );
            assert!(
                sha.len() == 40 && sha.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
                "{}:{} third-party action '{}' MUST be pinned to a full 40-char lowercase commit SHA, got '{}'",
                path.display(),
                lineno + 1,
                action_repo,
                sha
            );
        }
    }
    assert!(wf_count >= 2, "expected at least 2 workflow files");

    // 3. Verify `release-macos.yml` per-job permission matrix, `persist-credentials: false`, and `environment: release`.
    let rel_wf = fs::read_to_string(wf_dir.join("release-macos.yml")).unwrap();
    let idx_alloc = rel_wf.find("  allocate-version:").unwrap();
    let idx_build = rel_wf.find("  build-and-test:").unwrap();
    let idx_sign = rel_wf.find("  sign-and-notarize:").unwrap();
    let idx_pub = rel_wf.find("  verify-and-publish:").unwrap();
    assert!(idx_alloc < idx_build && idx_build < idx_sign && idx_sign < idx_pub);

    let sec_alloc = &rel_wf[idx_alloc..idx_build];
    let sec_build = &rel_wf[idx_build..idx_sign];
    let sec_sign = &rel_wf[idx_sign..idx_pub];
    let sec_pub = &rel_wf[idx_pub..];

    // `allocate-version`: runs NO cargo, checks authorization first.
    assert!(!sec_alloc.contains("cargo "));
    assert!(sec_alloc.contains("verify-release-authorization"));

    // `build-and-test`: strictly `contents: read`, `persist-credentials: false`, ZERO secrets.
    assert!(sec_build.contains("permissions:\n      contents: read"));
    assert!(sec_build.contains("persist-credentials: false"));
    assert!(!sec_build.contains("persist-credentials: true"));
    assert!(!sec_build.contains("secrets."));

    // `sign-and-notarize`: strictly `environment: release`, `contents: read`, `persist-credentials: false`.
    assert!(sec_sign.contains("environment: release"));
    assert!(sec_sign.contains("permissions:\n      contents: read"));
    assert!(sec_sign.contains("persist-credentials: false"));
    assert!(!sec_sign.contains("persist-credentials: true"));
    assert!(sec_sign.contains("verify-release-authorization"));

    // `verify-and-publish`: `environment: release`, `persist-credentials: false` on git checkout.
    assert!(sec_pub.contains("environment: release"));
    assert!(sec_pub.contains("persist-credentials: false"));
    assert!(!sec_pub.contains("persist-credentials: true"));
    assert!(sec_pub.contains("verify-release-authorization"));
}
