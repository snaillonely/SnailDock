use std::path::PathBuf;
use std::process::Command;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

#[test]
fn s05_gitignore_blocks_signing_secrets_caches_and_release_records_without_excluding_public_files()
{
    let root = repo_root();

    // 1. All synthetic sensitive key/cert/keychain/cache/staging filenames MUST be matched by `.gitignore`.
    let must_ignore = [
        "scripts/__pycache__/sync_pricing.cpython-315.pyc",
        "scripts/helper.pyc",
        "scripts/helper.pyo",
        "scripts/helper.pyd",
        "AuthKey_SYNTH12345.p8",
        "certs/developer-id-synth.p12",
        "certs/developer-id-synth.pfx",
        "SnailDock.mobileprovision",
        "SnailDock_Direct.provisionprofile",
        "snaildock-signing.keychain",
        "snaildock-signing.keychain-db",
        "release-ed25519.pkcs8",
        "ed25519.private.pem",
        "ed25519.private.key",
        "ed25519.private.der",
        ".dev-trust/profile.json",
        "dev-trust/dev-ed25519.pkcs8",
        ".signing/apple.p8",
        "secrets/token.txt",
        "credentials/notary.json",
        "release_context.json",
        "sub/release_outputs.json",
        "unsigned_release_payload.json",
        "build_manifest.json",
        "upgrade_gate_report.json",
        "notary_submission_app.json",
        "notary_submission_dmg.json",
        "notary_log_dmg_redacted.json",
    ];

    for sample in must_ignore {
        let out = Command::new("git")
            .current_dir(&root)
            .args(["check-ignore", "-v", "--no-index", sample])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "synthetic sensitive/cache path '{sample}' MUST be ignored by .gitignore"
        );
    }

    // 2. Public verification sources, entitlements, certificates/public keys, and test suites MUST NOT be ignored!
    let must_not_ignore = [
        "scripts/entitlements.plist",
        "scripts/sign_release_envelope.py",
        "scripts/sync_pricing.py",
        "crates/snaildock-update/src/trust.rs",
        "fixtures/public-verify-key.pem",
        "fixtures/public-root-ca.crt",
        "assets/pricing.json",
    ];
    for public_path in must_not_ignore {
        let out = Command::new("git")
            .current_dir(&root)
            .args(["check-ignore", "-v", "--no-index", public_path])
            .output()
            .unwrap();
        assert!(
            !out.status.success(),
            "public/tracked path '{public_path}' MUST NOT be accidentally ignored by .gitignore: {}",
            String::from_utf8_lossy(&out.stdout)
        );
    }

    // 3. Audit `git ls-files` so no private key/certificate/keychain/staging file is tracked in Git.
    let ls_out = Command::new("git")
        .current_dir(&root)
        .args(["ls-files"])
        .output()
        .unwrap();
    assert!(ls_out.status.success());
    let tracked = String::from_utf8(ls_out.stdout).unwrap();
    for line in tracked.lines() {
        let lower = line.to_ascii_lowercase();
        for forbidden_suffix in [
            ".p8",
            ".p12",
            ".pfx",
            ".mobileprovision",
            ".provisionprofile",
            ".keychain",
            ".keychain-db",
            ".pkcs8",
            ".private.pem",
            ".private.key",
            ".private.der",
            "release_context.json",
            "release_outputs.json",
            ".pyc",
            ".pyo",
            ".pyd",
            ".ds_store",
        ] {
            assert!(
                !lower.ends_with(forbidden_suffix) && !lower.contains("__pycache__/"),
                "forbidden sensitive/cache/staging file '{line}' is tracked in git ls-files!"
            );
        }
    }
    assert!(
        tracked.lines().any(|l| l == "scripts/sync_pricing.py"),
        "scripts/sync_pricing.py MUST remain tracked after S08 cache untrack"
    );
}
