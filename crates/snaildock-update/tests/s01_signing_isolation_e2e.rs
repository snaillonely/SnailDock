use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

use base64::Engine as _;
use snaildock_update::{
    encode_hex_lower, generate_ed25519_keypair, init_or_load_dev_trust_profile,
    parse_release_envelope, sign_release_payload, AppleSignaturePolicy, ReleasePayload,
    DEV_BUNDLE_ID,
};

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn locate_snaildock_bin() -> PathBuf {
    snaildock_sys::locate_workspace_binary("snaildock")
}

fn make_temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "sd-s01-{label}-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// Compile a tiny `arm64` Mach-O probe binary for candidate helper roles (`ui_worker`, `muxd`,
/// `cored`, `hook`). Whenever executed (`--release-info` or any other argument), it checks whether
/// ANY synthetic secret marker or signing/token env var is visible in its process environment and
/// appends ONLY a boolean existence record (`{"role":..., "secret_present": bool}`) to `ledger_path`
/// — never recording secret values.
fn compile_env_probe_macho(
    out_bin: &Path,
    role: &str,
    version: &str,
    build: u64,
    protocols_json: &str,
    ledger_path: &Path,
) {
    fs::create_dir_all(out_bin.parent().unwrap()).unwrap();
    let c_src = out_bin.with_extension("probe.c");
    let ri_escaped = format!(
        r#"{{"role":"{role}","version":"{version}","build":{build},"protocols":{protocols_json}}}"#
    )
    .replace('\\', "\\\\")
    .replace('"', "\\\"");
    let ledger_escaped = ledger_path
        .to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");

    let code = format!(
        r#"#include <stdio.h>
#include <stdlib.h>
#include <string.h>

extern char **environ;

static int has_sensitive_env(void) {{
    const char *keys[] = {{
        "SNAILDOCK_ED25519_PRIVATE_KEY_B64",
        "SYNTH_S01_ED25519_KEY_B64",
        "SYNTH_S01_SECRET_MARKER",
        "APPLE_CERTIFICATE_P12_BASE64",
        "APPLE_CERTIFICATE_PASSWORD",
        "APPLE_NOTARY_KEY_BASE64",
        "APPLE_NOTARY_KEY_PATH",
        "APPLE_SIGNING_KEYCHAIN_PATH",
        "GH_TOKEN",
        "GITHUB_TOKEN",
        NULL
    }};
    for (int i = 0; keys[i] != NULL; i++) {{
        const char *v = getenv(keys[i]);
        if (v != NULL && v[0] != '\0') {{
            return 1;
        }}
    }}
    if (environ != NULL) {{
        for (char **ep = environ; *ep != NULL; ep++) {{
            if (strstr(*ep, "SYNTH_MARKER_S01_") != NULL) {{
                return 1;
            }}
        }}
    }}
    return 0;
}}

int main(int argc, char **argv) {{
    int present = has_sensitive_env();
    FILE *f = fopen("{ledger_escaped}", "a");
    if (f != NULL) {{
        fprintf(f, "{{\"role\":\"{role}\",\"secret_present\":%s}}\n", present ? "true" : "false");
        fclose(f);
    }}
    if (argc >= 2 && strcmp(argv[1], "--release-info") == 0) {{
        puts("{ri_escaped}");
        return 0;
    }}
    return 0;
}}
"#
    );
    fs::write(&c_src, code).unwrap();
    let status = Command::new("/usr/bin/clang")
        .args([
            "-arch",
            "arm64",
            "-mmacosx-version-min=13.0",
            "-O2",
            c_src.to_str().unwrap(),
            "-o",
            out_bin.to_str().unwrap(),
        ])
        .status()
        .expect("invoke /usr/bin/clang for arm64 probe");
    assert!(status.success(), "clang failed compiling probe Mach-O");
    let _ = fs::remove_file(&c_src);
    fs::set_permissions(out_bin, fs::Permissions::from_mode(0o755)).unwrap();
}

fn assert_dir_contains_no_needle(dir: &Path, needles: &[&str]) {
    if !dir.exists() {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_dir() {
            assert_dir_contains_no_needle(&path, needles);
        } else if ft.is_file() {
            if let Ok(bytes) = fs::read(&path) {
                for needle in needles {
                    if !needle.is_empty() {
                        assert!(
                            !bytes
                                .windows(needle.len())
                                .any(|w| w == needle.as_bytes()),
                            "forbidden secret marker leaked into artifact file {}",
                            path.display()
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn s01_synthetic_marker_isolated_from_build_deps_candidate_probes_and_verifiers_only_read_by_signer()
{
    let root = repo_root();
    let snaildock_bin = locate_snaildock_bin();
    let dir = make_temp_dir("isolation");

    let app_version = {
        let out = Command::new("bash")
            .args([
                root.join("scripts/bump_patch_version.sh").to_str().unwrap(),
                "--print",
            ])
            .output()
            .unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    let build_num: u64 = 701;

    // Synthetic marker + ephemeral Ed25519 keypair (never printed; only boolean existence checked).
    let synth_marker = format!("SYNTH_MARKER_S01_{}", uuid::Uuid::new_v4().simple());
    let (pkcs8_bytes, pub_bytes) = generate_ed25519_keypair().unwrap();
    let pkcs8_b64 = base64::engine::general_purpose::STANDARD.encode(&pkcs8_bytes);
    let pub_hex = encode_hex_lower(&pub_bytes);

    // 1. Verify dependency `build.rs` cannot observe signing env vars when built under scrubbed packager wrapper!
    let dep_proj = dir.join("dep-probe-crate");
    fs::create_dir_all(dep_proj.join("src")).unwrap();
    let dep_probe_record = dir.join("dep_build_rs_existence.json");
    fs::write(
        dep_proj.join("Cargo.toml"),
        "[package]\nname = \"s01-dep-probe\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(dep_proj.join("src/lib.rs"), "pub fn ok() -> bool { true }\n").unwrap();
    fs::write(
        dep_proj.join("build.rs"),
        format!(
            r#"use std::fs;
fn main() {{
    let has_ed = std::env::var("SNAILDOCK_ED25519_PRIVATE_KEY_B64").is_ok()
        || std::env::var("SYNTH_S01_ED25519_KEY_B64").is_ok();
    let has_apple = std::env::var("APPLE_CERTIFICATE_P12_BASE64").is_ok()
        || std::env::var("APPLE_NOTARY_KEY_BASE64").is_ok();
    fs::write(
        {rec:?},
        format!("{{{{\x22ed25519_present\x22:{{has_ed}},\x22apple_present\x22:{{has_apple}}}}}}\n"),
    ).unwrap();
}}
"#,
            rec = dep_probe_record.to_string_lossy()
        ),
    )
    .unwrap();
    let dep_target = dir.join("dep-target");
    let dep_build = Command::new("bash")
        .args([
            "-c",
            "eval \"$(sed -n '/^run_scrubbed_no_secrets()/,/^}/p' \"$1\")\"; PRIVATE_KEY_ENV=SYNTH_S01_ED25519_KEY_B64 run_scrubbed_no_secrets cargo check --offline --manifest-path \"$2\" --target-dir \"$3\"",
            "--",
            root.join("scripts/bundle_macos_app.sh").to_str().unwrap(),
            dep_proj.join("Cargo.toml").to_str().unwrap(),
            dep_target.to_str().unwrap(),
        ])
        .env("SNAILDOCK_ED25519_PRIVATE_KEY_B64", &pkcs8_b64)
        .env("SYNTH_S01_ED25519_KEY_B64", &pkcs8_b64)
        .env("APPLE_CERTIFICATE_P12_BASE64", &synth_marker)
        .env("APPLE_NOTARY_KEY_BASE64", &synth_marker)
        .output()
        .unwrap();
    assert!(
        dep_build.status.success(),
        "dep probe cargo check failed: {}",
        String::from_utf8_lossy(&dep_build.stderr)
    );
    let dep_obs: serde_json::Value =
        serde_json::from_slice(&fs::read(&dep_probe_record).unwrap()).unwrap();
    assert_eq!(
        dep_obs["ed25519_present"].as_bool(),
        Some(false),
        "dependency build.rs MUST NOT see Ed25519 signing env var"
    );
    assert_eq!(
        dep_obs["apple_present"].as_bool(),
        Some(false),
        "dependency build.rs MUST NOT see Apple signing/notary env vars"
    );

    // 2. Prepare fake target dir with real `snaildock` (stamped or matching version/build via wrapper?
    // Wait: real `snaildock` compiled with default build=patch; let's use `patch` from `app_version` as `build_num`
    // so real `snaildock --release-info` matches `(app_version, build_num)` directly without any C wrapper on `snaildock`!).
    let patch_build: u64 = app_version
        .split('.')
        .nth(2)
        .unwrap()
        .parse::<u64>()
        .unwrap()
        .max(1);
    let _ = build_num;
    let target_root = dir.join("cargo-target");
    let bin_dir = target_root.join("aarch64-apple-darwin/debug");
    fs::create_dir_all(&bin_dir).unwrap();
    fs::copy(&snaildock_bin, bin_dir.join("snaildock")).unwrap();
    fs::set_permissions(bin_dir.join("snaildock"), fs::Permissions::from_mode(0o755)).unwrap();

    let probe_ledger = dir.join("candidate_probe_ledger.jsonl");
    for (bin_name, role, protos) in [
        (
            "snaildock-ui-worker",
            "ui_worker",
            r#"{"surface":[1,1],"mux":[1,1],"cored":[1,1]}"#,
        ),
        ("snaildock-muxd", "muxd", r#"{"mux":[1,1]}"#),
        ("snaildock-cored", "cored", r#"{"cored":[1,1]}"#),
        ("snaildock-hook", "hook", r#"{"cored":[1,1]}"#),
    ] {
        compile_env_probe_macho(
            &bin_dir.join(bin_name),
            role,
            &app_version,
            patch_build,
            protos,
            &probe_ledger,
        );
    }

    // 3. `record-build-manifest` MUST fail closed if any signing secret is in the build environment,
    //    and succeed cleanly when the build environment is credential-free!
    let head_commit = {
        let g = Command::new("git")
            .current_dir(&root)
            .args(["rev-parse", "--short=12", "HEAD"])
            .output()
            .unwrap();
        let dirty = !Command::new("git")
            .current_dir(&root)
            .args(["status", "--porcelain"])
            .output()
            .unwrap()
            .stdout
            .is_empty();
        let base = String::from_utf8(g.stdout).unwrap().trim().to_string();
        if dirty {
            format!("{base}-dirty")
        } else {
            base
        }
    };
    let seed_ctx = dir.join("seed_context.json");
    fs::write(
        &seed_ctx,
        serde_json::to_vec_pretty(&serde_json::json!({
            "channel": "dev",
            "version": app_version,
            "build": patch_build,
            "release_tag": format!("dev-{app_version}-b{patch_build}"),
            "commit": head_commit,
        }))
        .unwrap(),
    )
    .unwrap();
    let manifest_path = dir.join("build_manifest.json");

    let dirty_env_rec = Command::new("bash")
        .args([
            root.join("scripts/release_gate_macos.sh").to_str().unwrap(),
            "record-build-manifest",
            "--context",
            seed_ctx.to_str().unwrap(),
            "--bin-dir",
            bin_dir.to_str().unwrap(),
            "--out",
            manifest_path.to_str().unwrap(),
        ])
        .env("SNAILDOCK_ED25519_PRIVATE_KEY_B64", &synth_marker)
        .output()
        .unwrap();
    assert!(
        !dirty_env_rec.status.success(),
        "record-build-manifest MUST reject build environments holding signing secrets"
    );

    let clean_rec = Command::new("bash")
        .args([
            root.join("scripts/release_gate_macos.sh").to_str().unwrap(),
            "record-build-manifest",
            "--context",
            seed_ctx.to_str().unwrap(),
            "--bin-dir",
            bin_dir.to_str().unwrap(),
            "--out",
            manifest_path.to_str().unwrap(),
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
        clean_rec.status.success(),
        "clean record-build-manifest failed: {}",
        String::from_utf8_lossy(&clean_rec.stderr)
    );

    // Tamper check: altering a binary byte MUST fail `verify-build-provenance` before signing!
    let orig_hook = fs::read(bin_dir.join("snaildock-hook")).unwrap();
    let mut tampered_hook = orig_hook.clone();
    tampered_hook.push(0);
    fs::write(bin_dir.join("snaildock-hook"), &tampered_hook).unwrap();
    let tamper_check = Command::new("bash")
        .args([
            root.join("scripts/release_gate_macos.sh").to_str().unwrap(),
            "verify-build-provenance",
            "--context",
            seed_ctx.to_str().unwrap(),
            "--manifest",
            manifest_path.to_str().unwrap(),
            "--bin-dir",
            bin_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        !tamper_check.status.success(),
        "tampered binary MUST be rejected by verify-build-provenance"
    );
    fs::write(bin_dir.join("snaildock-hook"), &orig_hook).unwrap();

    // 4. Phase A: Package `.app` + `.dmg` + `unsigned_release_payload.json` with `--defer-envelope-signing`!
    //    First confirm `--defer-envelope-signing` rejects `SNAILDOCK_ED25519_PRIVATE_KEY_B64` if leaked into env.
    let out_deferred = dir.join("out-deferred");
    let leak_attempt = Command::new("bash")
        .args([
            root.join("scripts/bundle_macos_app.sh").to_str().unwrap(),
            "debug",
            "--channel",
            "dev",
            "--build",
            &patch_build.to_string(),
            "--adhoc-dev",
            "--skip-build",
            "--defer-envelope-signing",
            "--expected-build-manifest",
            manifest_path.to_str().unwrap(),
            "--target-dir",
            target_root.to_str().unwrap(),
            "--out-dir",
            out_deferred.to_str().unwrap(),
        ])
        .env("SNAILDOCK_ED25519_PRIVATE_KEY_B64", &synth_marker)
        .output()
        .unwrap();
    assert!(
        !leak_attempt.status.success(),
        "--defer-envelope-signing MUST reject SNAILDOCK_ED25519_PRIVATE_KEY_B64 in Apple signing phase"
    );

    // Run `--defer-envelope-signing` without Ed25519 key (while injecting unrelated APPLE/GH markers
    // to prove candidate `--release-info` and `pack-envelope --unsigned-payload-out` STILL see `false`!).
    let deferred_ok = Command::new("bash")
        .args([
            root.join("scripts/bundle_macos_app.sh").to_str().unwrap(),
            "debug",
            "--channel",
            "dev",
            "--build",
            &patch_build.to_string(),
            "--adhoc-dev",
            "--skip-build",
            "--defer-envelope-signing",
            "--expected-build-manifest",
            manifest_path.to_str().unwrap(),
            "--target-dir",
            target_root.to_str().unwrap(),
            "--out-dir",
            out_deferred.to_str().unwrap(),
        ])
        .env_remove("SNAILDOCK_ED25519_PRIVATE_KEY_B64")
        .env("APPLE_CERTIFICATE_PASSWORD", &synth_marker)
        .env("GH_TOKEN", &synth_marker)
        .output()
        .unwrap();
    assert!(
        deferred_ok.status.success(),
        "bundle_macos_app.sh --defer-envelope-signing failed: {}",
        String::from_utf8_lossy(&deferred_ok.stderr)
    );
    assert!(!out_deferred.join("snaildock-release.json").exists());
    assert!(out_deferred.join("unsigned_release_payload.json").is_file());

    // 5. Phase B: Sign `unsigned_release_payload.json` ONLY in the isolated trusted Python signer!
    let dev_data_dir = dir.join("dev-trust-data");
    let (mut dev_prof, _) = init_or_load_dev_trust_profile(
        &dev_data_dir,
        Some(DEV_BUNDLE_ID),
        None,
        AppleSignaturePolicy::IsolatedDevAdHoc,
    )
    .unwrap();
    dev_prof.key_id = "dev-local-1".into();
    dev_prof.public_key_hex = pub_hex.clone();
    fs::write(
        dev_data_dir.join("dev-trust/profile.json"),
        serde_json::to_vec_pretty(&dev_prof).unwrap(),
    )
    .unwrap();

    let ctx_val: serde_json::Value =
        serde_json::from_slice(&fs::read(out_deferred.join("release_context.json")).unwrap())
            .unwrap();
    let dmg_path = PathBuf::from(ctx_val["dmg_path"].as_str().unwrap());
    let unsigned_path = PathBuf::from(ctx_val["unsigned_payload_path"].as_str().unwrap());
    let signed_env_path = out_deferred.join("snaildock-release.json");
    let signer_existence_path = dir.join("signer_key_existence.json");

    let sign_out = Command::new("python3")
        .args([
            root.join("scripts/sign_release_envelope.py").to_str().unwrap(),
            "--unsigned-payload",
            unsigned_path.to_str().unwrap(),
            "--dmg",
            dmg_path.to_str().unwrap(),
            "--out",
            signed_env_path.to_str().unwrap(),
            "--key-id",
            "dev-local-1",
            "--private-key-env",
            "SYNTH_S01_ED25519_KEY_B64",
            "--release-context",
            out_deferred.join("release_context.json").to_str().unwrap(),
            "--expected-pubkey-spec",
            &format!("dev-local-1={pub_hex}"),
            "--existence-assertion-out",
            signer_existence_path.to_str().unwrap(),
        ])
        .env("SYNTH_S01_ED25519_KEY_B64", &pkcs8_b64)
        .output()
        .unwrap();
    assert!(
        sign_out.status.success(),
        "sign_release_envelope.py failed: {}",
        String::from_utf8_lossy(&sign_out.stderr)
    );

    // Confirm ONLY the dedicated signing step observed `key_present == true`!
    let signer_obs: serde_json::Value =
        serde_json::from_slice(&fs::read(&signer_existence_path).unwrap()).unwrap();
    assert_eq!(signer_obs["key_present"].as_bool(), Some(true));
    assert_eq!(signer_obs["source"].as_str(), Some("env"));

    // Confirm bit-for-bit signature equivalence between `sign_release_envelope.py` and `ring`!
    let raw_signed_env = fs::read(&signed_env_path).unwrap();
    let (parsed_py_env, parsed_raw_payload) = parse_release_envelope(&raw_signed_env).unwrap();
    let parsed_payload_struct: ReleasePayload =
        serde_json::from_slice(&parsed_raw_payload).unwrap();
    let (rust_env, _) =
        sign_release_payload(&pkcs8_bytes, "dev-local-1", &parsed_payload_struct).unwrap();
    assert_eq!(
        parsed_py_env.signature.value_b64, rust_env.signature.value_b64,
        "standalone Python RFC 8032 Ed25519 signature MUST match ring bit-for-bit"
    );

    // 6. Phase C: Also test direct `bundle_macos_app.sh --private-key-env SYNTH_S01_ED25519_KEY_B64`
    //    to prove candidate `--release-info` and `pack-envelope` STILL observe `secret_present == false`!
    let out_direct = dir.join("out-direct");
    let direct_ok = Command::new("bash")
        .args([
            root.join("scripts/bundle_macos_app.sh").to_str().unwrap(),
            "debug",
            "--channel",
            "dev",
            "--build",
            &patch_build.to_string(),
            "--adhoc-dev",
            "--skip-build",
            "--private-key-env",
            "SYNTH_S01_ED25519_KEY_B64",
            "--target-dir",
            target_root.to_str().unwrap(),
            "--out-dir",
            out_direct.to_str().unwrap(),
        ])
        .env("SYNTH_S01_ED25519_KEY_B64", &pkcs8_b64)
        .env("APPLE_CERTIFICATE_PASSWORD", &synth_marker)
        .output()
        .unwrap();
    assert!(
        direct_ok.status.success(),
        "direct bundle_macos_app.sh failed: {}",
        String::from_utf8_lossy(&direct_ok.stderr)
    );

    // 7. Phase D: Run `snaildock update verify-local` in scrubbed mode and confirm full verification!
    let verify_out = Command::new(&snaildock_bin)
        .args([
            "update",
            "verify-local",
            dmg_path.to_str().unwrap(),
            signed_env_path.to_str().unwrap(),
            "--data-dir",
            dev_data_dir.to_str().unwrap(),
            "--json",
        ])
        .env_remove("SYNTH_S01_ED25519_KEY_B64")
        .env_remove("SNAILDOCK_ED25519_PRIVATE_KEY_B64")
        .output()
        .unwrap();
    assert!(
        verify_out.status.success(),
        "verify-local failed: {}",
        String::from_utf8_lossy(&verify_out.stderr)
    );
    let verify_json: serde_json::Value = serde_json::from_slice(&verify_out.stdout).unwrap();
    assert_eq!(verify_json["ok"].as_bool(), Some(true));

    // Assert EVERY candidate binary invocation recorded `secret_present == false`!
    let ledger_lines = fs::read_to_string(&probe_ledger).unwrap();
    let records: Vec<serde_json::Value> = ledger_lines
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(
        records.len() >= 16,
        "expected candidate probe records from pre-package and post-mount checks, got {}",
        records.len()
    );
    for rec in &records {
        assert_eq!(
            rec["secret_present"].as_bool(),
            Some(false),
            "candidate child process leaked sensitive env: {rec}"
        );
    }

    // Assert ZERO occurrences of synthetic marker or private key base64 in outputs, cache, or logs!
    let needles = [synth_marker.as_str(), pkcs8_b64.as_str()];
    assert_dir_contains_no_needle(&out_deferred, &needles);
    assert_dir_contains_no_needle(&out_direct, &needles);
    assert_dir_contains_no_needle(&dep_target, &needles);
    for out_blob in [
        &deferred_ok.stdout,
        &deferred_ok.stderr,
        &sign_out.stdout,
        &sign_out.stderr,
        &direct_ok.stdout,
        &direct_ok.stderr,
        &verify_out.stdout,
        &verify_out.stderr,
    ] {
        let txt = String::from_utf8_lossy(out_blob);
        for n in needles {
            assert!(!txt.contains(n), "secret marker leaked into command output");
        }
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn s01_missing_credentials_fail_timeout_and_cancel_cleanup_keychain_p12_and_p8() {
    let root = repo_root();
    let gate = root.join("scripts/release_gate_macos.sh");
    let bundle = root.join("scripts/bundle_macos_app.sh");
    let dir = make_temp_dir("cred-cleanup");
    let synth_marker = format!("SYNTH_KEY_MATERIAL_{}", uuid::Uuid::new_v4().simple());
    let synth_b64 = base64::engine::general_purpose::STANDARD.encode(synth_marker.as_bytes());

    // 1. `--channel stable` without `--skip-build` MUST fail closed immediately!
    let stable_build = Command::new("bash")
        .args([
            bundle.to_str().unwrap(),
            "release",
            "--channel",
            "stable",
            "--build",
            "999",
            "--out-dir",
            dir.join("stable-out").to_str().unwrap(),
            "--target-dir",
            dir.join("stable-target").to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!stable_build.status.success());
    assert!(String::from_utf8_lossy(&stable_build.stderr).contains("--skip-build"));

    // 2. Build a mock `security` tool supporting normal import, mid-import failure, and slow-cancel!
    let mock_sec = dir.join("mock-security.sh");
    let sec_state = dir.join("sec-state.txt");
    fs::write(&sec_state, "/Users/test/Library/Keychains/login.keychain-db\n").unwrap();
    fs::write(
        &mock_sec,
        format!(
            r#"#!/usr/bin/env bash
set -euo pipefail
STATE_FILE="{st}"
MODE="${{MOCK_SECURITY_MODE:-ok}}"
SUB="$1"
shift
case "${{SUB}}" in
  list-keychains)
    if [[ "${{1:-}}" == "-d" && "${{2:-}}" == "user" && "${{3:-}}" == "-s" ]]; then
      shift 3
      : > "${{STATE_FILE}}"
      for kc in "$@"; do printf '%s\n' "${{kc}}" >> "${{STATE_FILE}}"; done
    else
      while IFS= read -r ln; do
        [[ -n "${{ln}}" ]] && printf '    "%s"\n' "${{ln}}"
      done < "${{STATE_FILE}}"
    fi
    ;;
  default-keychain)
    ;;
  create-keychain)
    KC="${{@: -1}}"
    printf 'TEMP_KEYCHAIN_STUB\n' > "${{KC}}"
    ;;
  set-keychain-settings|unlock-keychain|set-key-partition-list)
    ;;
  import)
    if [[ "${{MODE}}" == "fail_import" ]]; then
      echo "security: SecKeychainItemImport failed (synthetic test error)" >&2
      exit 42
    fi
    if [[ "${{MODE}}" == "hang_import" ]]; then
      sleep 5
    fi
    ;;
  find-identity)
    if [[ "${{MODE}}" == "zero_identities" ]]; then
      echo "     0 valid identities found"
    else
      echo '  1) 0123456789ABCDEF0123456789ABCDEF01234567 "Developer ID Application: Synthetic Test (TEAM123456)"'
      echo "     1 valid identities found"
    fi
    ;;
  delete-keychain)
    rm -f "${{@: -1}}"
    ;;
esac
"#,
            st = sec_state.to_string_lossy()
        ),
    )
    .unwrap();
    fs::set_permissions(&mock_sec, fs::Permissions::from_mode(0o755)).unwrap();

    // 3. Injecting `SNAILDOCK_ED25519_PRIVATE_KEY_B64` into Apple certificate import MUST fail closed!
    let t_ed_leak = dir.join("creds-ed-leak");
    let r_ed = Command::new("bash")
        .args([
            gate.to_str().unwrap(),
            "import-apple-signing-credentials",
            "--temp-dir",
            t_ed_leak.to_str().unwrap(),
            "--security-bin",
            mock_sec.to_str().unwrap(),
        ])
        .env("SNAILDOCK_ED25519_PRIVATE_KEY_B64", &synth_b64)
        .env("APPLE_CERTIFICATE_P12_BASE64", &synth_b64)
        .env("APPLE_CERTIFICATE_PASSWORD", "pw")
        .env("APPLE_SIGN_IDENTITY", "Developer ID Application")
        .env("APPLE_NOTARY_KEY_BASE64", &synth_b64)
        .env("APPLE_NOTARY_KEY_ID", "KID")
        .env("APPLE_NOTARY_ISSUER_ID", "ISS")
        .output()
        .unwrap();
    assert!(!r_ed.status.success());
    assert!(!t_ed_leak.join("apple-cert.p12").exists());
    assert!(!t_ed_leak.join("apple-notary-key.p8").exists());

    // 4. Missing required credential -> fail closed, zero files created!
    let t_missing = dir.join("creds-missing");
    let r_miss = Command::new("bash")
        .args([
            gate.to_str().unwrap(),
            "import-apple-signing-credentials",
            "--temp-dir",
            t_missing.to_str().unwrap(),
            "--security-bin",
            mock_sec.to_str().unwrap(),
        ])
        .env_remove("SNAILDOCK_ED25519_PRIVATE_KEY_B64")
        .env("APPLE_CERTIFICATE_P12_BASE64", &synth_b64)
        .env_remove("APPLE_NOTARY_KEY_BASE64")
        .output()
        .unwrap();
    assert!(!r_miss.status.success());
    assert!(!t_missing.join("apple-cert.p12").exists());
    assert!(!t_missing.join("apple-notary-key.p8").exists());
    assert!(!t_missing.join("snaildock-signing.keychain-db").exists());

    // 5. Mid-import failure AFTER `.p12` & `.keychain-db` were written -> internal trap cleans all files & restores keychain list!
    let t_fail = dir.join("creds-fail");
    let r_fail = Command::new("bash")
        .args([
            gate.to_str().unwrap(),
            "import-apple-signing-credentials",
            "--temp-dir",
            t_fail.to_str().unwrap(),
            "--security-bin",
            mock_sec.to_str().unwrap(),
        ])
        .env_remove("SNAILDOCK_ED25519_PRIVATE_KEY_B64")
        .env("MOCK_SECURITY_MODE", "fail_import")
        .env("APPLE_CERTIFICATE_P12_BASE64", &synth_b64)
        .env("APPLE_CERTIFICATE_PASSWORD", "pw")
        .env("APPLE_SIGN_IDENTITY", "Developer ID Application")
        .env("APPLE_NOTARY_KEY_BASE64", &synth_b64)
        .env("APPLE_NOTARY_KEY_ID", "KID")
        .env("APPLE_NOTARY_ISSUER_ID", "ISS")
        .output()
        .unwrap();
    assert!(!r_fail.status.success());
    assert!(!t_fail.join("apple-cert.p12").exists());
    assert!(!t_fail.join("apple-notary-key.p8").exists());
    assert!(!t_fail.join("snaildock-signing.keychain-db").exists());
    assert_eq!(
        fs::read_to_string(&sec_state).unwrap().trim(),
        "/Users/test/Library/Keychains/login.keychain-db"
    );

    // 6. Timeout / SIGTERM cancellation during import + `cleanup-apple-signing-credentials` sweep!
    let t_cancel = dir.join("creds-cancel");
    let mut child = Command::new("bash")
        .args([
            gate.to_str().unwrap(),
            "import-apple-signing-credentials",
            "--temp-dir",
            t_cancel.to_str().unwrap(),
            "--security-bin",
            mock_sec.to_str().unwrap(),
        ])
        .env_remove("SNAILDOCK_ED25519_PRIVATE_KEY_B64")
        .env("MOCK_SECURITY_MODE", "hang_import")
        .env("APPLE_CERTIFICATE_P12_BASE64", &synth_b64)
        .env("APPLE_CERTIFICATE_PASSWORD", "pw")
        .env("APPLE_SIGN_IDENTITY", "Developer ID Application")
        .env("APPLE_NOTARY_KEY_BASE64", &synth_b64)
        .env("APPLE_NOTARY_KEY_ID", "KID")
        .env("APPLE_NOTARY_ISSUER_ID", "ISS")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    // Wait until temporary keychain file appears, then simulate hard job timeout/cancellation (SIGKILL) + post-step cleanup!
    for _ in 0..50 {
        if t_cancel.join("snaildock-signing.keychain-db").exists() {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    unsafe {
        libc::kill(child.id() as i32, libc::SIGKILL);
    }
    let _ = child.wait();
    assert!(Command::new("bash")
        .args([
            gate.to_str().unwrap(),
            "cleanup-apple-signing-credentials",
            "--temp-dir",
            t_cancel.to_str().unwrap(),
            "--security-bin",
            mock_sec.to_str().unwrap(),
        ])
        .status()
        .unwrap()
        .success());
    assert!(!t_cancel.join("apple-cert.p12").exists());
    assert!(!t_cancel.join("apple-notary-key.p8").exists());
    assert!(!t_cancel.join("snaildock-signing.keychain-db").exists());
    assert_eq!(
        fs::read_to_string(&sec_state).unwrap().trim(),
        "/Users/test/Library/Keychains/login.keychain-db"
    );

    // 7. Happy path import -> verify `.p12` is immediately deleted, `.p8` is `0600`, stdout never leaks identity CN/markers,
    //    and `cleanup-apple-signing-credentials` removes `.p8` and `.keychain-db` cleanly!
    let t_ok = dir.join("creds-ok");
    let gh_env = dir.join("github_env.txt");
    let r_ok = Command::new("bash")
        .args([
            gate.to_str().unwrap(),
            "import-apple-signing-credentials",
            "--temp-dir",
            t_ok.to_str().unwrap(),
            "--github-env",
            gh_env.to_str().unwrap(),
            "--security-bin",
            mock_sec.to_str().unwrap(),
        ])
        .env_remove("SNAILDOCK_ED25519_PRIVATE_KEY_B64")
        .env("MOCK_SECURITY_MODE", "ok")
        .env("APPLE_CERTIFICATE_P12_BASE64", &synth_b64)
        .env("APPLE_CERTIFICATE_PASSWORD", "pw")
        .env("APPLE_SIGN_IDENTITY", "Developer ID Application")
        .env("APPLE_NOTARY_KEY_BASE64", &synth_b64)
        .env("APPLE_NOTARY_KEY_ID", "KID")
        .env("APPLE_NOTARY_ISSUER_ID", "ISS")
        .output()
        .unwrap();
    assert!(
        r_ok.status.success(),
        "happy import failed: {}",
        String::from_utf8_lossy(&r_ok.stderr)
    );
    assert!(
        !t_ok.join("apple-cert.p12").exists(),
        "decoded .p12 MUST be deleted immediately after keychain import"
    );
    assert!(t_ok.join("apple-notary-key.p8").is_file());
    assert_eq!(
        fs::metadata(t_ok.join("apple-notary-key.p8"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    let ok_stdout = String::from_utf8_lossy(&r_ok.stdout);
    assert!(!ok_stdout.contains("Synthetic Test"));
    assert!(!ok_stdout.contains(&synth_marker));
    assert!(ok_stdout.contains("valid_identities=1"));

    assert!(Command::new("bash")
        .args([
            gate.to_str().unwrap(),
            "cleanup-apple-signing-credentials",
            "--temp-dir",
            t_ok.to_str().unwrap(),
            "--security-bin",
            mock_sec.to_str().unwrap(),
        ])
        .status()
        .unwrap()
        .success());
    assert!(!t_ok.join("apple-notary-key.p8").exists());
    assert!(!t_ok.join("snaildock-signing.keychain-db").exists());

    // 8. Static invariant check on `.github/workflows/release-macos.yml`:
    //    - 3 separated jobs (`build-and-test`, `sign-and-notarize`, `verify-and-publish`);
    //    - `Swatinem/rust-cache` ONLY in `build-and-test` (before `sign-and-notarize`);
    //    - `SNAILDOCK_ED25519_PRIVATE_KEY_B64` bound ONLY to the `sign_release_envelope.py` step!
    let wf = fs::read_to_string(root.join(".github/workflows/release-macos.yml")).unwrap();
    let idx_job1 = wf.find("  build-and-test:").expect("build-and-test job");
    let idx_job2 = wf
        .find("  sign-and-notarize:")
        .expect("sign-and-notarize job");
    let idx_job3 = wf
        .find("  verify-and-publish:")
        .expect("verify-and-publish job");
    assert!(idx_job1 < idx_job2 && idx_job2 < idx_job3);

    let job1_txt = &wf[idx_job1..idx_job2];
    let job2_txt = &wf[idx_job2..idx_job3];
    let job3_txt = &wf[idx_job3..];

    assert!(job1_txt.contains("Swatinem/rust-cache"));
    assert!(!job2_txt.contains("Swatinem/rust-cache"));
    assert!(!job3_txt.contains("Swatinem/rust-cache"));
    assert!(!job1_txt.contains("SNAILDOCK_ED25519_PRIVATE_KEY_B64"));
    assert!(!job1_txt.contains("APPLE_CERTIFICATE_P12_BASE64"));
    assert!(!job1_txt.contains("APPLE_NOTARY_KEY_BASE64"));
    assert!(!job3_txt.contains("SNAILDOCK_ED25519_PRIVATE_KEY_B64"));
    assert!(!job3_txt.contains("APPLE_CERTIFICATE_P12_BASE64"));

    // Inside Job 2, `secrets.SNAILDOCK_ED25519_PRIVATE_KEY_B64` must appear ONCE (the dedicated signer step)
    // and Job 2 must NEVER run `cargo build` or `cargo test`!
    assert_eq!(
        wf.matches("secrets.SNAILDOCK_ED25519_PRIVATE_KEY_B64").count(),
        1,
        "secrets.SNAILDOCK_ED25519_PRIVATE_KEY_B64 must be injected in exactly ONE step"
    );
    assert!(!job2_txt.contains("cargo build"));
    assert!(!job2_txt.contains("cargo test"));

    let _ = fs::remove_dir_all(&dir);
}
