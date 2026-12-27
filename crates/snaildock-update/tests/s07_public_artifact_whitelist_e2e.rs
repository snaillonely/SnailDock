use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use snaildock_update::{
    encode_hex_lower, generate_ed25519_keypair, sha256_bytes_hex, sign_release_payload,
    AppleSignaturePolicy, ArchiveSpec, BundleSpec, ComponentId, ComponentSpec, ProtocolRange,
    ReleaseChannel, ReleasePayload, TrustRoot, TrustedPublicKey, PRODUCT_NAME, STABLE_BUNDLE_ID,
    UPDATE_ENGINE_SCHEMA_V1,
};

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
    let p = std::env::temp_dir().join(format!("sd-s07-{label}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).unwrap();
    p
}

fn sha256_hex(bytes: &[u8]) -> String {
    sha256_bytes_hex(bytes)
}

#[test]
fn s07_public_audit_bundles_and_release_notes_enforce_whitelist_while_preserving_doc07_signed_envelope()
{
    let root = repo_root();
    let gate_sh = root.join("scripts/release_gate_macos.sh");
    let dir = temp_dir("whitelist");

    // 1. Build a genuine signed Doc 07 `snaildock-release.json` + synthetic DMG and confirm the signed
    //    payload contract stays 100% intact across S07 public artifact export & draft staging!
    let dmg_bytes = b"synthetic-signed-dmg-binary-stream-s07";
    let dmg_sha = sha256_hex(dmg_bytes);
    let tree_sha = "a".repeat(64);
    let commit_sha = "1234567890abcdef1234567890abcdef12345678";
    let short_sha = &commit_sha[..12];

    let (priv_pkcs8, pub_raw) = generate_ed25519_keypair().unwrap();
    let mut components = Vec::new();
    for cid in ComponentId::ALL {
        let mut protocols = BTreeMap::new();
        match cid {
            ComponentId::Shell => {
                protocols.insert("surface".into(), ProtocolRange(1, 1));
                protocols.insert("control".into(), ProtocolRange(1, 1));
            }
            ComponentId::UiWorker => {
                protocols.insert("surface".into(), ProtocolRange(1, 1));
                protocols.insert("mux".into(), ProtocolRange(1, 1));
                protocols.insert("cored".into(), ProtocolRange(1, 1));
            }
            ComponentId::Muxd => {
                protocols.insert("mux".into(), ProtocolRange(1, 1));
            }
            ComponentId::Cored | ComponentId::Hook => {
                protocols.insert("cored".into(), ProtocolRange(1, 1));
            }
        }
        components.push(ComponentSpec {
            id: cid,
            path: cid.bundle_rel_path().into(),
            sha256: "b".repeat(64),
            size: 4096,
            code_id: cid.expected_code_id(STABLE_BUNDLE_ID),
            build_id: format!("{}-0.1.8-b310", cid.as_str()),
            protocols,
            activation_epoch: (cid == ComponentId::Shell).then_some(1),
            handoff_read: matches!(
                cid,
                ComponentId::UiWorker | ComponentId::Muxd | ComponentId::Cored
            )
            .then_some(ProtocolRange(1, 1)),
            handoff_write: matches!(
                cid,
                ComponentId::UiWorker | ComponentId::Muxd | ComponentId::Cored
            )
            .then_some(1),
            db_read: (cid == ComponentId::Cored).then_some(ProtocolRange(1, 1)),
            db_write: (cid == ComponentId::Cored).then_some(1),
        });
    }
    let payload = ReleasePayload {
        schema: UPDATE_ENGINE_SCHEMA_V1,
        product: PRODUCT_NAME.into(),
        bundle_id: STABLE_BUNDLE_ID.into(),
        channel: ReleaseChannel::Stable,
        platform: "macos".into(),
        arch: "arm64".into(),
        version: "0.1.8".into(),
        build: 310,
        release_tag: "v0.1.8".into(),
        commit: commit_sha.into(),
        published_at: "2026-12-27T11:00:00Z".into(),
        key_id: "release-2026".into(),
        min_macos: "13.0".into(),
        min_update_engine_schema: UPDATE_ENGINE_SCHEMA_V1,
        apple_team_id: "TEAM777777".into(),
        archive: ArchiveSpec {
            format: "dmg".into(),
            asset_name: "SnailDock-0.1.8-310-macos-arm64.dmg".into(),
            size: dmg_bytes.len() as u64,
            sha256: dmg_sha.clone(),
        },
        bundle: BundleSpec {
            name: "SnailDock.app".into(),
            tree_sha256: tree_sha.clone(),
            entry_count: 10,
            total_file_bytes: 20480,
            components,
        },
    };
    let (_env_struct, signed_env_bytes) =
        sign_release_payload(&priv_pkcs8, "release-2026", &payload).unwrap();
    let signed_env_json = String::from_utf8(signed_env_bytes).unwrap();
    let env_sha = sha256_hex(signed_env_json.as_bytes());
    let trust = TrustRoot {
        channel: ReleaseChannel::Stable,
        bundle_id: STABLE_BUNDLE_ID.into(),
        trusted_keys: vec![TrustedPublicKey {
            key_id: "release-2026".into(),
            public_key_bytes: pub_raw,
            public_key_hex: encode_hex_lower(&pub_raw),
        }],
        apple_team_id: Some("TEAM777777".into()),
        apple_signature_policy: AppleSignaturePolicy::DeveloperIdNotarized,
        github_repo: "snaillonely/SnailDock".into(),
    };
    let verified = trust.verify_envelope_bytes(signed_env_json.as_bytes()).unwrap();

    // 2. Populate internal runner staging directory (`chmod 0700`) with ALL internal fields that MUST
    //    NEVER leak into public downloadable Actions artifacts or Release Notes!
    let internal_dir = dir.join("internal-staging");
    fs::create_dir_all(&internal_dir).unwrap();
    fs::set_permissions(&internal_dir, fs::Permissions::from_mode(0o700)).unwrap();

    let dmg_path = internal_dir.join("SnailDock-0.1.8-310-macos-arm64.dmg");
    let env_path = internal_dir.join("snaildock-release.json");
    fs::write(&dmg_path, dmg_bytes).unwrap();
    fs::write(&env_path, signed_env_json.as_bytes()).unwrap();

    let dirty_subject = "fix(release): debug /Users/SYNTH_COMMIT_USER/work/SnailDock and /private/var/folders/SYNTH_VAR_TMP/x via https://hooks.example/run?token=SYNTH_SUBJ_TOK_88 by author_synth@private-mail.example (<script>alert(1)</script>)";
    let internal_ctx = serde_json::json!({
        "schema": 1,
        "channel": "stable",
        "protected_branch": "main",
        "version": "0.1.8",
        "build": 310,
        "release_tag": "v0.1.8",
        "bundle_id": "com.isnailbook.snaildock",
        "app_name": "SnailDock",
        "commit": commit_sha,
        "short_commit": short_sha,
        "source_commit_subject": dirty_subject,
        "cargo_target_dir": "/Users/SYNTH_RUNNER_HOST/runner/_temp/cargo-target-99",
        "out_dir": "/Users/SYNTH_RUNNER_HOST/runner/_temp/release-out-99",
        "app_bundle": "/Users/SYNTH_RUNNER_HOST/runner/_temp/release-out-99/SnailDock.app",
        "dmg_path": dmg_path.to_string_lossy(),
        "unsigned_payload_path": "/Users/SYNTH_RUNNER_HOST/runner/_temp/release-out-99/unsigned_release_payload.json",
        "envelope_path": env_path.to_string_lossy(),
        "archive_name": "SnailDock-0.1.8-310-macos-arm64.dmg",
        "archive_size": dmg_bytes.len(),
        "archive_sha256": dmg_sha,
        "dmg_sha256": dmg_sha,
        "envelope_signed": true,
        "envelope_sha256": env_sha,
        "release_id": verified.release_id,
        "tree_sha256": tree_sha,
        "apple_team_id": "SYNTH_INTERNAL_TEAM_ID_99",
        "rustc_version": "rustc 1.96.0; host: aarch64-apple-darwin; /Users/SYNTH_RUNNER_HOST/.rustup",
        "notarize": true,
        "draft_action": "created_fresh_draft",
        "draft_readback_verified": true,
        "notary_submissions": {
            "app": {
                "kind": "app",
                "submission_id": "SYNTH_NOTARY_SUBMISSION_UUID_APP_01",
                "status": "Accepted"
            },
            "dmg": {
                "kind": "dmg",
                "submission_id": "SYNTH_NOTARY_SUBMISSION_UUID_DMG_02",
                "status": "Accepted"
            }
        }
    });
    let ctx_path = internal_dir.join("release_context.json");
    fs::write(&ctx_path, serde_json::to_vec_pretty(&internal_ctx).unwrap()).unwrap();
    fs::write(
        internal_dir.join("release_outputs.json"),
        serde_json::to_vec_pretty(&internal_ctx).unwrap(),
    )
    .unwrap();
    fs::write(
        internal_dir.join("notary_submission_dmg.json"),
        r#"{"kind":"dmg","submission_id":"SYNTH_NOTARY_SUBMISSION_UUID_DMG_02","status":"Accepted"}"#,
    )
    .unwrap();
    fs::write(
        internal_dir.join("notary_log_dmg_redacted.json"),
        r#"{"internal_log_marker":"SYNTH_INTERNAL_NOTARY_LOG_BODY_03"}"#,
    )
    .unwrap();

    let upg_report_ok = serde_json::json!({
        "mode": "full_archived_upgrade_boot_verified",
        "full_upgrade_verified": true,
        "boot_receipt_verified": true,
        "isolation_containment_verified": true,
        "archived_old_release_found": true,
        "signature_policy": "developer_id_notarized",
        "notarization_status": "stapled_and_spctl_accepted",
        "verified_release_count_in_store": 2,
        "high_water_build": 310,
        "from_release": {
            "release_tag": "v0.1.7",
            "version": "0.1.7",
            "build": 300,
            "release_id": "c".repeat(64),
            "archive_sha256": "d".repeat(64),
            "tree_sha256": "e".repeat(64),
            "internal_mount_path": "/private/var/folders/SYNTH_UPG_INTERNAL_PATH"
        },
        "to_release": {
            "release_tag": "v0.1.8",
            "version": "0.1.8",
            "build": 310,
            "release_id": verified.release_id,
            "archive_sha256": dmg_sha,
            "tree_sha256": tree_sha
        },
        "transactions": {
            "apply_tx_id": "SYNTH_INTERNAL_TX_UUID_77"
        },
        "runtime_verification": {
            "old_shell_pid": 91827,
            "new_shell_pid": 91899
        }
    });
    let upg_ok_path = internal_dir.join("upgrade_gate_report.json");
    fs::write(&upg_ok_path, serde_json::to_vec_pretty(&upg_report_ok).unwrap()).unwrap();

    let forbidden_markers = [
        "SYNTH_COMMIT_USER",
        "SYNTH_VAR_TMP",
        "SYNTH_SUBJ_TOK_88",
        "author_synth@private-mail.example",
        "<script>",
        "SYNTH_RUNNER_HOST",
        "SYNTH_INTERNAL_TEAM_ID_99",
        "SYNTH_NOTARY_SUBMISSION_UUID_APP_01",
        "SYNTH_NOTARY_SUBMISSION_UUID_DMG_02",
        "SYNTH_INTERNAL_NOTARY_LOG_BODY_03",
        "SYNTH_UPG_INTERNAL_PATH",
        "SYNTH_INTERNAL_TX_UUID_77",
        "91827",
    ];

    // 3. Export BOTH success bundles (`handoff` + `public-audit`) and a failure bundle (`Invalid` notary
    //    + LKG rollback), zip and unpack them into a clean download inspection directory (matching
    //    GitHub Actions artifact download & unpack), and verify contents, names, and field whitelists!
    let handoff_export = dir.join("export-handoff-ok");
    let audit_ok_export = dir.join("export-audit-ok");
    assert!(Command::new("bash")
        .args([
            gate_sh.to_str().unwrap(),
            "export-public-release-audit",
            "--context",
            ctx_path.to_str().unwrap(),
            "--notary-dir",
            internal_dir.to_str().unwrap(),
            "--mode",
            "handoff",
            "--out-dir",
            handoff_export.to_str().unwrap(),
        ])
        .status()
        .unwrap()
        .success());
    fs::copy(&dmg_path, handoff_export.join("SnailDock-0.1.8-310-macos-arm64.dmg")).unwrap();
    fs::copy(&env_path, handoff_export.join("snaildock-release.json")).unwrap();

    assert!(Command::new("bash")
        .args([
            gate_sh.to_str().unwrap(),
            "export-public-release-audit",
            "--context",
            ctx_path.to_str().unwrap(),
            "--upgrade-report",
            upg_ok_path.to_str().unwrap(),
            "--notary-dir",
            internal_dir.to_str().unwrap(),
            "--mode",
            "public-audit",
            "--out-dir",
            audit_ok_export.to_str().unwrap(),
        ])
        .status()
        .unwrap()
        .success());

    // Failure case: notary rejected DMG (`Invalid`) + upgrade rolled back to LKG!
    let fail_internal = dir.join("internal-fail");
    fs::create_dir_all(&fail_internal).unwrap();
    let mut fail_ctx = internal_ctx.clone();
    fail_ctx["envelope_signed"] = serde_json::json!(false);
    fail_ctx["draft_readback_verified"] = serde_json::json!(false);
    let fail_ctx_p = fail_internal.join("release_context.json");
    fs::write(&fail_ctx_p, serde_json::to_vec_pretty(&fail_ctx).unwrap()).unwrap();
    fs::write(
        fail_internal.join("notary_submission_dmg.json"),
        r#"{"kind":"dmg","submission_id":"SYNTH_NOTARY_SUBMISSION_UUID_DMG_02","status":"Invalid"}"#,
    )
    .unwrap();
    fs::write(
        fail_internal.join("notary_log_dmg_redacted.json"),
        r#"{"internal_log_marker":"SYNTH_INTERNAL_NOTARY_LOG_BODY_03"}"#,
    )
    .unwrap();
    let mut upg_fail = upg_report_ok.clone();
    upg_fail["mode"] = serde_json::json!("candidate_boot_failed_rolled_back_to_lkg");
    upg_fail["full_upgrade_verified"] = serde_json::json!(false);
    upg_fail["boot_receipt_verified"] = serde_json::json!(false);
    upg_fail["rolled_back_to_lkg"] = serde_json::json!(true);
    let upg_fail_p = fail_internal.join("upgrade_gate_report.json");
    fs::write(&upg_fail_p, serde_json::to_vec_pretty(&upg_fail).unwrap()).unwrap();

    let audit_fail_export = dir.join("export-audit-fail");
    assert!(Command::new("bash")
        .args([
            gate_sh.to_str().unwrap(),
            "export-public-release-audit",
            "--context",
            fail_ctx_p.to_str().unwrap(),
            "--upgrade-report",
            upg_fail_p.to_str().unwrap(),
            "--notary-dir",
            fail_internal.to_str().unwrap(),
            "--mode",
            "public-audit",
            "--outcome",
            "failed",
            "--out-dir",
            audit_fail_export.to_str().unwrap(),
        ])
        .status()
        .unwrap()
        .success());

    let zip_and_unpack = |src_dir: &Path, name: &str| -> PathBuf {
        let zip_file = dir.join(format!("{name}.zip"));
        let unpack_dir = dir.join(format!("unpacked-{name}"));
        assert!(Command::new("/usr/bin/ditto")
            .args([
                "-c",
                "-k",
                src_dir.to_str().unwrap(),
                zip_file.to_str().unwrap(),
            ])
            .status()
            .unwrap()
            .success());
        fs::create_dir_all(&unpack_dir).unwrap();
        assert!(Command::new("/usr/bin/ditto")
            .args([
                "-x",
                "-k",
                zip_file.to_str().unwrap(),
                unpack_dir.to_str().unwrap(),
            ])
            .status()
            .unwrap()
            .success());
        unpack_dir
    };

    let unp_handoff = zip_and_unpack(&handoff_export, "signed-release");
    let unp_ok = zip_and_unpack(&audit_ok_export, "macos-release-audit-ok");
    let unp_fail = zip_and_unpack(&audit_fail_export, "macos-release-audit-fail");

    // Verify exact filenames inside each unpacked zip bundle!
    let list_names = |d: &Path| -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(d)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    };
    assert_eq!(
        list_names(&unp_handoff),
        vec![
            "SnailDock-0.1.8-310-macos-arm64.dmg",
            "public_release_handoff.json",
            "snaildock-release.json"
        ]
    );
    assert_eq!(list_names(&unp_ok), vec!["public_release_audit.json"]);
    assert_eq!(list_names(&unp_fail), vec!["public_release_audit.json"]);

    for p in [
        unp_handoff.join("public_release_handoff.json"),
        unp_ok.join("public_release_audit.json"),
        unp_fail.join("public_release_audit.json"),
    ] {
        let txt = fs::read_to_string(&p).unwrap();
        for m in forbidden_markers {
            assert!(
                !txt.contains(m),
                "unpacked public artifact {} leaked forbidden internal marker '{m}':\n{txt}",
                p.display()
            );
        }
    }

    let ok_json: serde_json::Value =
        serde_json::from_slice(&fs::read(unp_ok.join("public_release_audit.json")).unwrap())
            .unwrap();
    assert_eq!(ok_json["outcome"].as_str(), Some("succeeded"));
    assert_eq!(ok_json["version"].as_str(), Some("0.1.8"));
    assert_eq!(ok_json["build"].as_u64(), Some(310));
    assert_eq!(ok_json["notarization"]["app_status"].as_str(), Some("Accepted"));
    assert_eq!(ok_json["notarization"]["dmg_status"].as_str(), Some("Accepted"));
    assert_eq!(
        ok_json["upgrade_gate"]["full_upgrade_verified"].as_bool(),
        Some(true)
    );
    assert!(ok_json.get("dmg_path").is_none());
    assert!(ok_json.get("notary_submissions").is_none());
    assert!(ok_json.get("apple_team_id").is_none());

    let fail_json: serde_json::Value =
        serde_json::from_slice(&fs::read(unp_fail.join("public_release_audit.json")).unwrap())
            .unwrap();
    assert_eq!(fail_json["outcome"].as_str(), Some("failed"));
    assert_eq!(
        fail_json["notarization"]["dmg_status"].as_str(),
        Some("Invalid")
    );
    assert_eq!(
        fail_json["upgrade_gate"]["rolled_back_to_lkg"].as_bool(),
        Some(true)
    );

    // Confirm unpacked `snaildock-release.json` is byte-identical and passes Doc 07 cryptographic verification!
    let unpacked_env_raw = fs::read_to_string(unp_handoff.join("snaildock-release.json")).unwrap();
    assert_eq!(unpacked_env_raw, signed_env_json);
    let reverified = trust.verify_envelope_bytes(unpacked_env_raw.as_bytes()).unwrap();
    assert_eq!(reverified.release_id, verified.release_id);

    // 4. Test `stage-and-verify-draft` Release Notes sanitization with a mock `gh` CLI & mock verifier!
    let captured_notes = dir.join("captured_release_notes.md");
    let mock_gh = dir.join("mock-gh");
    fs::write(
        &mock_gh,
        format!(
            r#"#!/usr/bin/env python3
import os, pathlib, shutil, sys
args = sys.argv[1:]
dmg_src = pathlib.Path({dmg:?})
env_src = pathlib.Path({env:?})
notes_out = pathlib.Path({notes:?})
if args[:2] == ["release", "view"]:
    sys.exit(1)
if args[:2] == ["release", "create"]:
    idx = args.index("--notes")
    notes_out.write_text(args[idx + 1], encoding="utf-8")
    sys.exit(0)
if args[:2] == ["release", "download"]:
    d_idx = args.index("--dir")
    dst = pathlib.Path(args[d_idx + 1])
    dst.mkdir(parents=True, exist_ok=True)
    shutil.copy2(dmg_src, dst / dmg_src.name)
    shutil.copy2(env_src, dst / "snaildock-release.json")
    sys.exit(0)
sys.exit(1)
"#,
            dmg = dmg_path.to_string_lossy(),
            env = env_path.to_string_lossy(),
            notes = captured_notes.to_string_lossy(),
        ),
    )
    .unwrap();
    fs::set_permissions(&mock_gh, fs::Permissions::from_mode(0o755)).unwrap();

    let mock_verify = dir.join("mock-verify-bin");
    fs::write(&mock_verify, "#!/bin/sh\necho '{\"verified\":true}'\nexit 0\n").unwrap();
    fs::set_permissions(&mock_verify, fs::Permissions::from_mode(0o755)).unwrap();

    let dl_dir = dir.join("draft-dl");
    let st_draft = Command::new("bash")
        .args([
            gate_sh.to_str().unwrap(),
            "stage-and-verify-draft",
            "--context",
            ctx_path.to_str().unwrap(),
            "--verify-bin",
            mock_verify.to_str().unwrap(),
            "--download-dir",
            dl_dir.to_str().unwrap(),
            "--gh-bin",
            mock_gh.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        st_draft.status.success(),
        "stage-and-verify-draft failed: {}",
        String::from_utf8_lossy(&st_draft.stderr)
    );
    let notes_txt = fs::read_to_string(&captured_notes).unwrap();
    assert!(notes_txt.contains("v0.1.8"));
    assert!(notes_txt.contains("snaildock-release.json"));
    for m in forbidden_markers {
        assert!(
            !notes_txt.contains(m),
            "Release Notes leaked forbidden internal/sensitive marker '{m}':\n{notes_txt}"
        );
    }

    // 5. Static audit of `.github/workflows/release-macos.yml` `actions/upload-artifact` blocks & retention!
    let wf = fs::read_to_string(root.join(".github/workflows/release-macos.yml")).unwrap();
    let upload_blocks: Vec<&str> = wf.split("uses: actions/upload-artifact@").skip(1).collect();
    assert_eq!(upload_blocks.len(), 5, "expected 5 upload-artifact steps in release-macos.yml");
    for blk in &upload_blocks {
        let step_body = blk.split("\n      - name:").next().unwrap_or(blk);
        assert!(
            step_body.contains("retention-days:"),
            "every upload-artifact step must declare explicit retention-days:\n{step_body}"
        );
        for forbidden_upload in [
            "release_outputs.json",
            "notary_submission_",
            "notary_log_",
            "upgrade_gate_report.json",
            "JOB_OUT_DIR",
        ] {
            assert!(
                !step_body.contains(forbidden_upload),
                "upload-artifact step must NOT upload internal staging record '{forbidden_upload}':\n{step_body}"
            );
        }
    }
    assert!(wf.contains("public_release_handoff.json"));
    assert!(wf.contains("public_release_audit.json"));

    let _ = fs::remove_dir_all(&dir);
}
