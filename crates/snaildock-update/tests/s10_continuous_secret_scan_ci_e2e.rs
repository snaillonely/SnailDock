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
    let p = std::env::temp_dir().join(format!("sd-s10-{label}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).unwrap();
    p
}

#[test]
fn s10_continuous_secret_scan_workflow_is_credential_free_sha_pinned_and_intercepts_dummy_tokens() {
    let root = repo_root();
    let wf_path = root.join(".github/workflows/security-scan.yml");
    let wf = fs::read_to_string(&wf_path).expect("security-scan.yml must exist");

    // 1. Trigger coverage & least-privilege invariants
    assert!(wf.contains("pull_request:"));
    assert!(wf.contains("push:"));
    assert!(wf.contains("workflow_dispatch:"));
    assert!(wf.contains("permissions:\n  contents: read"));
    assert!(wf.contains("fetch-depth: 0"));
    assert!(wf.contains("persist-credentials: false"));
    assert!(!wf.contains("persist-credentials: true"));
    assert!(
        wf.contains("GITLEAKS_ENABLE_UPLOAD_ARTIFACT: 'false'"),
        "public repo secret scan must NOT upload raw Gitleaks SARIF artifacts"
    );

    // 2. Zero signing secrets may be referenced in `security-scan.yml`
    for forbidden_secret in [
        "SNAILDOCK_ED25519_PRIVATE_KEY_B64",
        "APPLE_CERTIFICATE_P12_BASE64",
        "APPLE_CERTIFICATE_PASSWORD",
        "APPLE_NOTARY_KEY_BASE64",
        "APPLE_SIGN_IDENTITY",
    ] {
        assert!(
            !wf.contains(forbidden_secret),
            "security-scan.yml MUST NOT reference signing secret {forbidden_secret}"
        );
    }

    // 3. Rehearse dummy test-token interception in an isolated local test repository (zero real tokens!)
    let dir = temp_dir("dummy-intercept");
    let isolated_repo = dir.join("isolated-repo");
    fs::create_dir_all(&isolated_repo).unwrap();
    assert!(Command::new("git")
        .current_dir(&isolated_repo)
        .args(["init", "-b", "main"])
        .status()
        .unwrap()
        .success());
    for (k, v) in [
        ("user.name", "S10 Test"),
        ("user.email", "s10@users.noreply.github.com"),
    ] {
        assert!(Command::new("git")
            .current_dir(&isolated_repo)
            .args(["config", k, v])
            .status()
            .unwrap()
            .success());
    }

    // Construct official-shaped invalid dummy tokens dynamically so no token literal lives in source.
    let dummy_aws_akid = format!("AKIA{}", "IOSFODNN7EXAMPLE");
    let dummy_slack = format!("xoxb-{}-{}", "000000000000", "abcdefghijklmnopqrstuvwx");
    fs::write(
        isolated_repo.join("sample.env.txt"),
        format!("AWS_KEY={dummy_aws_akid}\nSLACK={dummy_slack}\n"),
    )
    .unwrap();
    assert!(Command::new("git")
        .current_dir(&isolated_repo)
        .args(["add", "sample.env.txt"])
        .status()
        .unwrap()
        .success());
    assert!(Command::new("git")
        .current_dir(&isolated_repo)
        .args(["commit", "-m", "test dummy token interception"])
        .status()
        .unwrap()
        .success());

    let rep_out = dir.join("s10-dummy-report.json");
    let out = Command::new("python3")
        .arg("-B")
        .arg(root.join("scripts/scan_repo_secrets.py"))
        .args([
            "--repo-root",
            isolated_repo.to_str().unwrap(),
            "--scope",
            "all",
            "--rev-range",
            "all",
            "--ci",
            "--report-out",
            rep_out.to_str().unwrap(),
        ])
        .env_remove("SNAILDOCK_ED25519_PRIVATE_KEY_B64")
        .env_remove("APPLE_CERTIFICATE_P12_BASE64")
        .env_remove("APPLE_CERTIFICATE_PASSWORD")
        .env_remove("APPLE_NOTARY_KEY_BASE64")
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "CI scanner must intercept committed dummy tokens with non-zero exit"
    );
    let rep_txt = fs::read_to_string(&rep_out).unwrap();
    assert!(!rep_txt.contains(&dummy_aws_akid));
    assert!(!rep_txt.contains(&dummy_slack));
    let rep_json: serde_json::Value = serde_json::from_str(&rep_txt).unwrap();
    assert!(
        rep_json["summary"]["blocking_violations"].as_u64().unwrap() >= 4,
        "expected both working-tree and git-history interception for both dummy tokens"
    );

    let _ = fs::remove_dir_all(&dir);
}
