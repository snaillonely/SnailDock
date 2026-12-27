use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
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
    let p = std::env::temp_dir().join(format!("sd-s06-{label}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).unwrap();
    p
}

fn assert_zero_markers(context: &str, text: &str, markers: &[&str]) {
    for m in markers {
        assert!(
            !text.contains(m),
            "S06 redaction violation in {context}: found synthetic marker '{m}' in output:\n{text}"
        );
    }
}

#[test]
fn s06_codesign_identity_resolution_and_dev_script_converge_logs_without_leaking_identities_or_paths()
{
    let root = repo_root();
    let dir = temp_dir("codesign-logs");
    let bundle_sh = root.join("scripts/bundle_macos_app.sh");
    let hot_sh = root.join("scripts/hot_upgrade_macos.sh");

    let fake_security = dir.join("mock-security");
    fs::write(
        &fake_security,
        r#"#!/usr/bin/env python3
import os, sys
mode = os.environ.get("MOCK_SEC_MODE", "ambiguous")
if sys.argv[1:4] == ["find-identity", "-v", "-p"]:
    if mode == "ambiguous":
        print('  1) AAAA1111BBBB2222CCCC3333DDDD4444EEEE5555 "Developer ID Application: SYNTH_CN_ALPHA (TEAM_SYNTH_A1)"')
        print('  2) FFFF66667777888899990000AAAABBBBCCCCDDDD "Developer ID Application: SYNTH_CN_ALPHA_DUP (TEAM_SYNTH_A2)"')
        print('     2 valid identities found')
    elif mode == "missing":
        print('  1) 1234567890ABCDEF1234567890ABCDEF12345678 "Apple Development: SYNTH_UNRELATED_CERT (TEAM_SYNTH_U9)"')
        print('     1 valid identities found')
        sys.stderr.write("keychain hint: /Users/SYNTH_LOCAL_OWNER/Library/Keychains/login.keychain-db\n")
    elif mode == "single":
        print('  1) 9999888877776666555544443333222211110000 "Developer ID Application: SYNTH_CN_UNIQUE (TEAM_SYNTH_OK)"')
        print('     1 valid identities found')
    sys.exit(0)
sys.exit(0)
"#,
    )
    .unwrap();
    fs::set_permissions(&fake_security, fs::Permissions::from_mode(0o755)).unwrap();

    let markers = [
        "SYNTH_CN_ALPHA",
        "SYNTH_CN_ALPHA_DUP",
        "TEAM_SYNTH_A1",
        "TEAM_SYNTH_A2",
        "AAAA1111BBBB2222CCCC3333DDDD4444EEEE5555",
        "FFFF66667777888899990000AAAABBBBCCCCDDDD",
        "SYNTH_UNRELATED_CERT",
        "TEAM_SYNTH_U9",
        "1234567890ABCDEF1234567890ABCDEF12345678",
        "SYNTH_LOCAL_OWNER",
        "SYNTH_CN_UNIQUE",
        "TEAM_SYNTH_OK",
        "9999888877776666555544443333222211110000",
        "SYNTH_XTRACE_SECRET_VAL",
    ];

    // 1. Ambiguous identity match (>1): reports count + stable error code, ZERO CNs/SHA-1s, even if invoked with `bash -x`!
    let out_amb = dir.join("out-amb");
    let tgt_amb = dir.join("tgt-amb");
    fs::create_dir_all(&out_amb).unwrap();
    fs::create_dir_all(&tgt_amb).unwrap();
    let r_amb = Command::new("bash")
        .arg("-x")
        .arg(&bundle_sh)
        .args([
            "release",
            "--channel",
            "dev",
            "--build",
            "500",
            "--skip-build",
            "--defer-envelope-signing",
            "--out-dir",
            out_amb.to_str().unwrap(),
            "--target-dir",
            tgt_amb.to_str().unwrap(),
        ])
        .env("SNAILDOCK_SECURITY_BIN", &fake_security)
        .env("MOCK_SEC_MODE", "ambiguous")
        .env("APPLE_SIGN_IDENTITY", "Developer ID Application: SYNTH_CN_ALPHA")
        .env("SYNTH_TRACE_PROBE", "SYNTH_XTRACE_SECRET_VAL")
        .output()
        .unwrap();
    assert!(!r_amb.status.success());
    let amb_combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&r_amb.stdout),
        String::from_utf8_lossy(&r_amb.stderr)
    );
    assert!(amb_combined.contains("ERR_CODESIGN_IDENTITY_AMBIGUOUS"));
    assert!(amb_combined.contains("matched 2"));
    assert_zero_markers("ambiguous codesign identity", &amb_combined, &markers);

    // 2. Zero matching identities: reports matched=0 + total_valid=1 + stable error code, ZERO raw keychain dump!
    let out_miss = dir.join("out-miss");
    fs::create_dir_all(&out_miss).unwrap();
    let r_miss = Command::new("bash")
        .arg(&bundle_sh)
        .args([
            "release",
            "--channel",
            "dev",
            "--build",
            "501",
            "--skip-build",
            "--defer-envelope-signing",
            "--out-dir",
            out_miss.to_str().unwrap(),
            "--target-dir",
            tgt_amb.to_str().unwrap(),
        ])
        .env("SNAILDOCK_SECURITY_BIN", &fake_security)
        .env("MOCK_SEC_MODE", "missing")
        .env("APPLE_SIGN_IDENTITY", "Developer ID Application: SYNTH_CN_ALPHA")
        .output()
        .unwrap();
    assert!(!r_miss.status.success());
    let miss_combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&r_miss.stdout),
        String::from_utf8_lossy(&r_miss.stderr)
    );
    assert!(miss_combined.contains("ERR_CODESIGN_IDENTITY_NOT_FOUND"));
    assert!(miss_combined.contains("matched=0"));
    assert!(miss_combined.contains("total_valid=1"));
    assert_zero_markers("missing codesign identity", &miss_combined, &markers);

    // 3. Single valid identity + missing notary key file: resolves identity cleanly (status=ok, matched=1,
    // ZERO SHA-1 fingerprint printed!) and fails at notary key check without echoing raw secret path!
    let out_notary_miss = dir.join("out-notary-miss");
    fs::create_dir_all(&out_notary_miss).unwrap();
    let r_notary_miss = Command::new("bash")
        .arg(&bundle_sh)
        .args([
            "release",
            "--channel",
            "dev",
            "--build",
            "502",
            "--notarize",
            "--skip-build",
            "--defer-envelope-signing",
            "--out-dir",
            out_notary_miss.to_str().unwrap(),
            "--target-dir",
            tgt_amb.to_str().unwrap(),
        ])
        .env("SNAILDOCK_SECURITY_BIN", &fake_security)
        .env("MOCK_SEC_MODE", "single")
        .env("APPLE_SIGN_IDENTITY", "Developer ID Application: SYNTH_CN_UNIQUE")
        .env("APPLE_NOTARY_KEY_PATH", "/Users/SYNTH_LOCAL_OWNER/.signing/AuthKey_SECRET99.p8")
        .env("APPLE_NOTARY_KEY_ID", "KID1")
        .env("APPLE_NOTARY_ISSUER_ID", "ISS1")
        .output()
        .unwrap();
    assert!(!r_notary_miss.status.success());
    let nm_combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&r_notary_miss.stdout),
        String::from_utf8_lossy(&r_notary_miss.stderr)
    );
    assert!(nm_combined.contains("ERR_NOTARY_KEY_PATH_MISSING"));
    assert!(!nm_combined.contains("AuthKey_SECRET99.p8"));
    assert_zero_markers("missing notary key path", &nm_combined, &markers);

    // 4. Single valid identity proceeds past identity resolution (fails later on missing prebuilt binary)
    // and prints `CODESIGN_IDENTITY_RESOLVED` without SHA-1 or certificate CN!
    let out_single = dir.join("out-single");
    fs::create_dir_all(&out_single).unwrap();
    let r_single = Command::new("bash")
        .arg(&bundle_sh)
        .args([
            "release",
            "--channel",
            "dev",
            "--build",
            "503",
            "--skip-build",
            "--defer-envelope-signing",
            "--out-dir",
            out_single.to_str().unwrap(),
            "--target-dir",
            tgt_amb.to_str().unwrap(),
        ])
        .env("SNAILDOCK_SECURITY_BIN", &fake_security)
        .env("MOCK_SEC_MODE", "single")
        .env("APPLE_SIGN_IDENTITY", "Developer ID Application: SYNTH_CN_UNIQUE")
        .output()
        .unwrap();
    assert!(!r_single.status.success());
    let single_combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&r_single.stdout),
        String::from_utf8_lossy(&r_single.stderr)
    );
    assert!(single_combined.contains("CODESIGN_IDENTITY_RESOLVED"));
    assert_zero_markers("single codesign identity resolution", &single_combined, &markers);

    // 5. `hot_upgrade_macos.sh` formats `$HOME` as `~` and NEVER prints personal username or private key filename!
    let synth_home = dir.join("Users/SYNTH_PERSONAL_DEV_HOME");
    let dev_data = synth_home.join("Library/Application Support/SnailDockDev-s06");
    fs::create_dir_all(dev_data.join("dev-trust")).unwrap();
    // Create ONLY profile.json (without dev-ed25519.pkcs8) and replace `cargo` on PATH with a no-op stub
    // so we reach the dev-trust validation branch instantaneously without compiling the workspace!
    fs::write(
        dev_data.join("dev-trust/profile.json"),
        r#"{"bundle_id":"com.isnailbook.snaildock.dev.s06","key_id":"dev-k1","apple_signature_policy":"isolated_dev_ad_hoc"}"#,
    )
    .unwrap();
    let stub_bin = dir.join("stub-bin");
    fs::create_dir_all(&stub_bin).unwrap();
    let fake_cargo = stub_bin.join("cargo");
    fs::write(&fake_cargo, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&fake_cargo, fs::Permissions::from_mode(0o755)).unwrap();
    let path_env = format!(
        "{}:{}",
        stub_bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );

    let r_hot = Command::new("bash")
        .arg("-x")
        .arg(&hot_sh)
        .args(["debug", "--offline", "--profile", "s06"])
        .env("HOME", &synth_home)
        .env("PATH", &path_env)
        .env("CARGO_TARGET_DIR", dir.join("fake-target"))
        .env_remove("APPLE_SIGN_IDENTITY")
        .output()
        .unwrap();
    assert!(!r_hot.status.success());
    let hot_combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&r_hot.stdout),
        String::from_utf8_lossy(&r_hot.stderr)
    );
    assert!(hot_combined.contains("ERR_DEV_TRUST_INCOMPLETE"));
    assert!(hot_combined.contains("~/Library/Application Support/SnailDockDev-s06/dev-trust"));
    assert_zero_markers(
        "hot_upgrade_macos.sh dev trust diagnostic",
        &hot_combined,
        &["SYNTH_PERSONAL_DEV_HOME", "dev-ed25519.pkcs8"],
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn s06_notary_stdout_stderr_timeout_corrupt_json_and_rejection_logs_scrub_all_synthetic_secrets() {
    let root = repo_root();
    let dir = temp_dir("notary-redaction");
    let gate_sh = root.join("scripts/release_gate_macos.sh");

    let mock_xcrun = dir.join("mock-xcrun");
    fs::write(
        &mock_xcrun,
        r#"#!/usr/bin/env python3
import json, os, sys

mode = os.environ.get("MOCK_NOTARY_MODE", "reject_multiline")
args = sys.argv[1:]
tool = args[0]

LEAK_BLOB = """Warning: retrying https://notary-user:SYNTH_URL_PASS_01@notary.apple.example/v1/upload?X-Amz-Signature=SYNTH_QUERY_SIG_02&token=SYNTH_QUERY_TOK_03
Authorization: Bearer SYNTH_BEARER_04
Proxy-Authorization: Basic SYNTH_BASIC_05
Authorization: AWS4-HMAC-SHA256 Credential=SYNTH_AWS_CRED_06/20261227/us-east-1/s3/aws4_request, Signature=SYNTH_AWS_SIG_07
Cookie: session=SYNTH_COOKIE_08
{"X-Amz-Security-Token": "SYNTH_JSON_STS_09", "access_token": "SYNTH_JSON_AT_10"}
Signer: "Developer ID Application: SYNTH_REAL_DEVELOPER_11 (SYNTH_TEAM_12)"
Account: synth_owner_13@personal-mail.example
Local path: /Users/SYNTH_LOCAL_USER_14/private/AuthKey.p8
-----BEGIN PRIVATE KEY-----
SYNTH_PEM_BODY_LINE_15_ABCDEF
-----END PRIVATE KEY-----"""

if tool == "notarytool":
    act = args[1]
    if act == "submit":
        if mode == "submit_fail":
            sys.stderr.write("HTTP 401 Unauthorized during submit:\n" + LEAK_BLOB + "\n")
            sys.exit(1)
        elif mode == "submit_bad_json":
            sys.stderr.write("stderr preface: " + LEAK_BLOB + "\n")
            print("NOT_VALID_JSON_AT_ALL <<< " + LEAK_BLOB)
            sys.exit(0)
        else:
            sys.stderr.write("submit warning: https://notary.apple.example/pre?sig=SYNTH_QUERY_SIG_02\n")
            print(json.dumps({
                "id": f"sub-{mode}",
                "status": "In Progress",
                "upload_url": "https://upload.s3.amazonaws.com/obj?X-Amz-Security-Token=SYNTH_JSON_STS_09"
            }))
            sys.exit(0)
    elif act == "wait":
        if mode == "wait_timeout":
            sys.stderr.write("Timeout polling:\n" + LEAK_BLOB + "\n")
            sys.exit(124)
        elif mode == "wait_bad_json":
            print("CORRUPT_WAIT_PAYLOAD\n" + LEAK_BLOB)
            sys.exit(0)
        elif mode == "reject_multiline":
            sys.stderr.write("stderr during wait: Authorization: Bearer SYNTH_BEARER_04\n")
            print(json.dumps({"id": args[2], "status": "Invalid"}))
            sys.exit(0)
    elif act == "info":
        print(json.dumps({"id": args[2], "status": "In Progress"}))
        sys.exit(0)
    elif act == "log":
        sys.stderr.write("fetching log from https://notary-user:SYNTH_URL_PASS_01@logs.apple.example/fetch?tok=SYNTH_QUERY_TOK_03\n")
        print("Apple Notary Rejection Report:\n" + LEAK_BLOB)
        sys.exit(0)
elif tool == "stapler":
    sys.exit(0)
"#,
    )
    .unwrap();
    fs::set_permissions(&mock_xcrun, fs::Permissions::from_mode(0o755)).unwrap();

    let markers = [
        "SYNTH_URL_PASS_01",
        "SYNTH_QUERY_SIG_02",
        "SYNTH_QUERY_TOK_03",
        "SYNTH_BEARER_04",
        "SYNTH_BASIC_05",
        "SYNTH_AWS_CRED_06",
        "SYNTH_AWS_SIG_07",
        "SYNTH_COOKIE_08",
        "SYNTH_JSON_STS_09",
        "SYNTH_JSON_AT_10",
        "SYNTH_REAL_DEVELOPER_11",
        "SYNTH_TEAM_12",
        "synth_owner_13@personal-mail.example",
        "SYNTH_LOCAL_USER_14",
        "SYNTH_PEM_BODY_LINE_15_ABCDEF",
    ];

    let run_case = |case_mode: &str, kind: &str, expected_code: &str| -> (String, PathBuf, PathBuf) {
        let case_dir = dir.join(format!("case-{case_mode}"));
        fs::create_dir_all(&case_dir).unwrap();
        let target = case_dir.join("candidate.dmg");
        fs::write(&target, format!("payload-{case_mode}")).unwrap();
        let summary = case_dir.join("step_summary.md");
        let out_dir = case_dir.join("out");

        let res = Command::new("bash")
            .arg("-x")
            .arg(&gate_sh)
            .args([
                "notary-submit-and-wait",
                "--target-file",
                target.to_str().unwrap(),
                "--staple-target",
                target.to_str().unwrap(),
                "--kind",
                kind,
                "--out-dir",
                out_dir.to_str().unwrap(),
                "--xcrun-bin",
                mock_xcrun.to_str().unwrap(),
                "--",
                "--key-id",
                "KID_SYNTH",
            ])
            .env("MOCK_NOTARY_MODE", case_mode)
            .env("GITHUB_STEP_SUMMARY", &summary)
            .output()
            .unwrap();
        assert!(
            !res.status.success(),
            "mode {case_mode} must fail closed"
        );
        let stdout_s = String::from_utf8_lossy(&res.stdout);
        let stderr_s = String::from_utf8_lossy(&res.stderr);
        let summary_s = fs::read_to_string(&summary).unwrap_or_default();
        let combined = format!("STDOUT:\n{stdout_s}\nSTDERR:\n{stderr_s}\nSUMMARY:\n{summary_s}");
        assert!(
            combined.contains(expected_code),
            "mode {case_mode} must preserve diagnostic error code {expected_code}; got:\n{combined}"
        );
        assert!(
            summary_s.contains(expected_code) && summary_s.contains(kind),
            "step summary must record stage, kind, and error code without secrets: {summary_s}"
        );
        assert_zero_markers(case_mode, &combined, &markers);
        (combined, out_dir, summary)
    };

    // 1. Submit non-zero exit with multi-line stderr secrets
    run_case("submit_fail", "app", "ERR_NOTARY_SUBMIT_FAILED");

    // 2. Submit exit 0 with malformed/non-JSON output + stderr secrets
    run_case("submit_bad_json", "app", "ERR_NOTARY_SUBMIT_BAD_JSON");

    // 3. Wait timeout (exit 124) with stderr secrets -> persists recoverable state + zero marker leaks
    let (_, timeout_out, _) = run_case("wait_timeout", "app", "ERR_NOTARY_WAIT_TIMEOUT_OR_FAILED");
    assert!(
        timeout_out.join("notary_submission_app.json").is_file(),
        "recoverable submission state must still be saved on timeout"
    );

    // 4. Wait exit 0 with corrupt JSON
    run_case("wait_bad_json", "dmg", "ERR_NOTARY_WAIT_BAD_JSON");

    // 5. Rejection (`Invalid`) with multi-line notary log attachment -> verify 0600 file permissions & zero markers!
    let (_, reject_out, _) = run_case("reject_multiline", "dmg", "ERR_NOTARY_REJECTED");
    let log_file = reject_out.join("notary_log_dmg_redacted.json");
    assert!(log_file.is_file(), "redacted notary rejection log must be written");
    let mode_bits = fs::metadata(&log_file).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode_bits, 0o600, "redacted notary log must keep 0600 permissions");
    let log_contents = fs::read_to_string(&log_file).unwrap();
    assert!(log_contents.contains("<REDACTED"));
    assert_zero_markers("notary_log_dmg_redacted.json", &log_contents, &markers);

    let _ = fs::remove_dir_all(Path::new(&dir));
}
