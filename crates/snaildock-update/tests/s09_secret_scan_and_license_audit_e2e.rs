use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn temp_dir(label: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let p = std::env::temp_dir().join(format!("sd-s09-{label}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).unwrap();
    p
}

#[test]
fn s09_secret_scanner_enforces_credential_free_ci_external_report_redaction_and_clean_repo_scan() {
    let root = repo_root();
    let scanner = root.join("scripts/scan_repo_secrets.py");
    let dir = temp_dir("scanner");

    // 1. Refuses to run in `--ci` mode if signing credentials are present in environment!
    let bad_ci = Command::new("python3")
        .arg("-B")
        .arg(&scanner)
        .args(["--repo-root", root.to_str().unwrap(), "--scope", "working-tree", "--ci"])
        .env("SNAILDOCK_ED25519_PRIVATE_KEY_B64", "SYNTH_CI_ENV_LEAK_PROBE")
        .output()
        .unwrap();
    assert!(!bad_ci.status.success());
    assert!(String::from_utf8_lossy(&bad_ci.stderr).contains("ERR_SCAN_ENV_NOT_CREDENTIAL_FREE"));

    // 2. Refuses to write `--report-out` inside the repository working tree!
    let inside_rep = root.join("dist/forbidden-in-repo-scan-report.json");
    let bad_rep = Command::new("python3")
        .arg("-B")
        .arg(&scanner)
        .args([
            "--repo-root",
            root.to_str().unwrap(),
            "--scope",
            "working-tree",
            "--report-out",
            inside_rep.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!bad_rep.status.success());
    assert!(String::from_utf8_lossy(&bad_rep.stderr).contains("ERR_REPORT_INSIDE_REPO"));
    assert!(!inside_rep.exists());

    // 3. Synthetic isolated Git repository: catches injected GitHub PAT, PEM key, and personal path
    //    across working tree and Git history while NEVER printing raw secret material in stdout or report!
    let test_repo = dir.join("test-repo");
    fs::create_dir_all(&test_repo).unwrap();
    assert!(Command::new("git")
        .current_dir(&test_repo)
        .args(["init", "-b", "main"])
        .status()
        .unwrap()
        .success());
    for (k, v) in [
        ("user.name", "Scanner Test"),
        ("user.email", "scanner@users.noreply.github.com"),
    ] {
        assert!(Command::new("git")
            .current_dir(&test_repo)
            .args(["config", k, v])
            .status()
            .unwrap()
            .success());
    }
    // Build synthetic tokens dynamically so the literal secret test string does not appear in repo source.
    let fake_gh_pat = format!("ghp_{}", "A1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6Q7r8");
    let fake_pem_hdr = format!("-----BEGIN {}-----", "PRIVATE KEY");
    fs::write(
        test_repo.join("committed.txt"),
        format!("token = {fake_gh_pat}\n"),
    )
    .unwrap();
    assert!(Command::new("git")
        .current_dir(&test_repo)
        .args(["add", "committed.txt"])
        .status()
        .unwrap()
        .success());
    assert!(Command::new("git")
        .current_dir(&test_repo)
        .args(["commit", "-m", "initial synthetic commit"])
        .status()
        .unwrap()
        .success());
    // Delete secret in second commit so it ONLY lives in git history, and add an untracked PEM + personal path!
    fs::write(test_repo.join("committed.txt"), "clean = true\n").unwrap();
    assert!(Command::new("git")
        .current_dir(&test_repo)
        .args(["add", "committed.txt"])
        .status()
        .unwrap()
        .success());
    assert!(Command::new("git")
        .current_dir(&test_repo)
        .args(["commit", "-m", "remove committed token"])
        .status()
        .unwrap()
        .success());
    let fake_user_root = format!("/{}", "Users");
    fs::write(
        test_repo.join("untracked_leak.txt"),
        format!("{fake_pem_hdr}\npath={fake_user_root}/realperson_xyz99/work\n"),
    )
    .unwrap();

    let synth_report_path = dir.join("synth-report.json");
    let detect_run = Command::new("python3")
        .arg("-B")
        .arg(&scanner)
        .args([
            "--repo-root",
            test_repo.to_str().unwrap(),
            "--scope",
            "all",
            "--report-out",
            synth_report_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        !detect_run.status.success(),
        "scanner MUST fail closed when working-tree or historical secrets exist"
    );
    let detect_stdout = String::from_utf8_lossy(&detect_run.stdout);
    let detect_report_txt = fs::read_to_string(&synth_report_path).unwrap();
    // Crucial redaction assertion: raw token, PEM header, and personal username MUST NOT appear in stdout or report!
    for raw_secret in [
        fake_gh_pat.as_str(),
        "realperson_xyz99",
    ] {
        assert!(!detect_stdout.contains(raw_secret));
        assert!(!detect_report_txt.contains(raw_secret));
    }
    let rep_json: serde_json::Value = serde_json::from_str(&detect_report_txt).unwrap();
    assert_eq!(rep_json["summary"]["historical_secret_hits"].as_u64(), Some(1));
    assert!(rep_json["summary"]["working_tree_secret_hits"].as_u64().unwrap() >= 1);
    assert_eq!(
        rep_json["summary"]["working_tree_privacy_path_hits"].as_u64(),
        Some(1)
    );

    // 4. Real SnailDock repository full working-tree + all-history scan (`--ci` mode, external report):
    //    MUST report 0 working-tree secrets, 0 historical secrets, and 0 working-tree privacy path hits!
    let real_report_path = dir.join("real-repo-s09-report.json");
    let real_run = Command::new("python3")
        .arg("-B")
        .arg(&scanner)
        .args([
            "--repo-root",
            root.to_str().unwrap(),
            "--scope",
            "all",
            "--rev-range",
            "all",
            "--ci",
            "--report-out",
            real_report_path.to_str().unwrap(),
        ])
        .env_remove("SNAILDOCK_ED25519_PRIVATE_KEY_B64")
        .env_remove("APPLE_CERTIFICATE_P12_BASE64")
        .env_remove("APPLE_CERTIFICATE_PASSWORD")
        .env_remove("APPLE_NOTARY_KEY_BASE64")
        .env_remove("APPLE_NOTARY_KEY_PATH")
        .env_remove("APPLE_SIGNING_KEYCHAIN_PATH")
        .output()
        .unwrap();
    assert!(
        real_run.status.success(),
        "real repo S09 secret scan failed: stdout={}\nstderr={}",
        String::from_utf8_lossy(&real_run.stdout),
        String::from_utf8_lossy(&real_run.stderr)
    );
    let real_rep: serde_json::Value =
        serde_json::from_slice(&fs::read(&real_report_path).unwrap()).unwrap();
    assert_eq!(real_rep["is_shallow_repository"].as_bool(), Some(false));
    assert_eq!(
        real_rep["summary"]["working_tree_secret_hits"].as_u64(),
        Some(0)
    );
    assert_eq!(
        real_rep["summary"]["historical_secret_hits"].as_u64(),
        Some(0)
    );
    assert_eq!(
        real_rep["summary"]["working_tree_privacy_path_hits"].as_u64(),
        Some(0)
    );
    let wt_scanned = real_rep["inventory"]["working_tree_files_scanned"]
        .as_u64()
        .unwrap();
    let hist_scanned = real_rep["inventory"]["historical_blobs_scanned"]
        .as_u64()
        .unwrap();
    assert!(wt_scanned >= 380);
    assert!(hist_scanned >= wt_scanned);

    // 5. Verify bundled third-party license attribution files remain present and intact.
    assert!(root.join(".gitleaks.toml").is_file());
    assert!(root.join("vendor/gpui/LICENSE-APACHE").is_file());
    assert!(root.join("assets/fonts/LICENSES.md").is_file());
    assert!(root.join("assets/icons/LICENSES.md").is_file());

    let _ = fs::remove_dir_all(&dir);
}
